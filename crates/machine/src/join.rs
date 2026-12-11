//! How a machine gets its identity, and how the mainframe hands one out. A founder makes the
//! mainframe's authority and issues its own certificate. A joiner asks any machine of the
//! mainframe, again and again, until an operator has commissioned its join code. Every machine
//! answers `/join` from its own copy of the state, and [`decide`] is the one rule behind each
//! answer.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use big_iron_identity::{
    Authority, Identity, IdentityError, JoinAddress, KeyDigest, PendingIdentity, PublicKey, Role,
    SERVER_NAME, join_tls,
};
use big_iron_mainframe::api::{JoinRequest, Joined, Refusal, Waiting};
use big_iron_mainframe::{Claim, Command, MachineInfo, NodeId, Outcome, State};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::header::CONTENT_TYPE;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;

use crate::consensus::Consensus;
use crate::transport::{
    Access, BodyError, RequestBody, ResponseBody, Route, json_response, read_json, refusal,
};

const JOIN_PATH: &str = "/join";
/// The largest `/join` body: a public key in base64 and a claim fit many times over.
const BODY_LIMIT: usize = 64 * 1024;
/// How long one attempt to ask an endpoint may take, from connecting to reading the answer.
const ATTEMPT_LIMIT: Duration = Duration::from_secs(15);
/// The pause after every endpoint of the join address was asked once.
const ROUND_PAUSE: Duration = Duration::from_secs(2);
/// The one message of every refusal, so a refusal tells a caller nothing about the state.
const REFUSED: &str = "join refused";

/// Why getting an identity failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum JoinError {
    #[error(transparent)]
    Identity(#[from] IdentityError),
    #[error("encode the join request: {0}")]
    Encode(String),
    /// The mainframe cannot read the request; asking again cannot help.
    #[error("the machine at {endpoint} cannot read this machine's join request: {message}")]
    BadRequest {
        endpoint: SocketAddr,
        message: String,
    },
}

/// What a founder starts with: its own identity and the new mainframe's authority.
pub(crate) struct Founding {
    pub(crate) identity: Identity,
    pub(crate) authority: Authority,
}

/// Creates a new authority, makes a key and issues this machine's certificate as `node`.
pub(crate) fn found(node: NodeId) -> Result<Founding, JoinError> {
    let authority = Authority::create()?;
    let key = PendingIdentity::generate()?;
    let certificate = authority.issue(&key.public_key(), &Role::Machine { node })?;
    let identity = key.complete(
        certificate,
        authority.certificate().clone(),
        &authority.certificate().fingerprint(),
    )?;
    Ok(Founding {
        identity,
        authority,
    })
}

/// Asks the mainframe at `address` to admit `key` as machine `node` with `info`, with no time
/// limit: it returns only when an operator has commissioned the key's join code and a machine of
/// the mainframe has answered with a certificate. Every attempt sends the same request, so a lost
/// answer costs nothing.
pub(crate) async fn request(
    key: PendingIdentity,
    address: &JoinAddress,
    node: NodeId,
    info: &MachineInfo,
) -> Result<Identity, JoinError> {
    // Accepts only a server whose certificate chains to the pinned authority, so the public key
    // and the claim go to the mainframe and to nobody else.
    let connector = TlsConnector::from(join_tls(&address.authority)?);
    let request = JoinRequest {
        key: key.public_key(),
        claim: Claim::Machine {
            node,
            info: info.clone(),
        },
    };
    let body = Bytes::from(
        serde_json::to_vec(&request).map_err(|error| JoinError::Encode(error.to_string()))?,
    );

    loop {
        for endpoint in &address.endpoints {
            let Some((status, answer)) = ask(&connector, *endpoint, body.clone()).await else {
                continue;
            };
            match read_answer(*endpoint, status, &answer) {
                Answer::Admitted(joined) => {
                    return Ok(key.complete(
                        joined.certificate,
                        joined.authority,
                        &address.authority,
                    )?);
                }

                Answer::BadRequest(message) => {
                    return Err(JoinError::BadRequest {
                        endpoint: *endpoint,
                        message,
                    });
                }

                Answer::AskAgain => {}
            }
        }

        tokio::time::sleep(ROUND_PAUSE).await;
    }
}

/// What one endpoint's answer to the join request means for the wait.
enum Answer {
    /// The machine admitted this one and sent its certificate.
    Admitted(Joined),
    /// The mainframe cannot read the request; asking again cannot help.
    BadRequest(String),
    /// Not admitted yet, or not by this endpoint: the next endpoint, then the next round.
    AskAgain,
}

/// Asks one `endpoint` to admit this machine, within [`ATTEMPT_LIMIT`]. An attempt that fails or
/// runs out of time is logged and gives no answer.
async fn ask(
    connector: &TlsConnector,
    endpoint: SocketAddr,
    body: Bytes,
) -> Option<(StatusCode, Bytes)> {
    match tokio::time::timeout(ATTEMPT_LIMIT, post_join(connector, endpoint, body)).await {
        Ok(Ok(answered)) => Some(answered),
        Ok(Err(error)) => {
            tracing::debug!(%endpoint, %error, "could not ask to join");
            None
        }

        Err(_) => {
            tracing::debug!(%endpoint, "no answer to the join request in time");
            None
        }
    }
}

/// Reads what `endpoint` answered, logging every answer that does not end the wait.
fn read_answer(endpoint: SocketAddr, status: StatusCode, answer: &[u8]) -> Answer {
    match status {
        StatusCode::OK => match serde_json::from_slice::<Joined>(answer) {
            Ok(joined) => Answer::Admitted(joined),
            Err(error) => {
                tracing::warn!(%endpoint, %error, "unreadable answer to the join request");
                Answer::AskAgain
            }
        },
        // A refusal never ends the wait. The usual cause is a commission that ran out
        // between the answering machine's check and its write, and a person can
        // commission the code again; one stale machine in the join address must not keep
        // this machine out for good.
        StatusCode::FORBIDDEN => {
            let message = refusal_message(answer);
            tracing::warn!(%endpoint, %message, "the mainframe refused to admit this machine; asking again");
            Answer::AskAgain
        }

        StatusCode::BAD_REQUEST => Answer::BadRequest(refusal_message(answer)),
        // 202 while the code is not commissioned, 503 and other errors: the next one.
        status => {
            tracing::debug!(%endpoint, %status, "not admitted yet");
            Answer::AskAgain
        }
    }
}

/// Sends one `POST /join` on a new connection to `endpoint` and reads the whole answer.
async fn post_join(
    connector: &TlsConnector,
    endpoint: SocketAddr,
    body: Bytes,
) -> Result<(StatusCode, Bytes), BodyError> {
    let tcp = TcpStream::connect(endpoint).await?;
    let tls = connector
        .connect(ServerName::try_from(SERVER_NAME)?, tcp)
        .await?;
    let (mut sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls)).await?;
    // Drives the connection until the answer is read and the sender is dropped.
    tokio::spawn(connection);
    let request = Request::post(format!("https://{SERVER_NAME}{JOIN_PATH}"))
        .header(CONTENT_TYPE, "application/json")
        .body(Full::new(body))?;
    let response = sender.send_request(request).await?;
    let status = response.status();
    let answer = response.into_body().collect().await?.to_bytes();
    Ok((status, answer))
}

/// The message of a refusal, or the raw text when it is not a [`Refusal`].
fn refusal_message(answer: &[u8]) -> String {
    serde_json::from_slice::<Refusal>(answer).map_or_else(
        |_| String::from_utf8_lossy(answer).into_owned(),
        |refusal| refusal.error,
    )
}

/// What a machine does with one `/join` request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    /// The key was admitted with this very claim: issue its certificate again.
    Issue,
    /// An operator commissioned the key's code: write the admission, then issue.
    Admit,
    /// Nothing is commissioned for the key: answer "waiting" and change nothing.
    Wait,
    Refuse,
}

/// The security rule of `/join`, from a machine's copy of the state and its clock. Nothing else
/// decides who gets a certificate.
pub(crate) fn decide(state: &State, key: &KeyDigest, claim: &Claim, now: u64) -> Decision {
    // 1. An admitted key gets its certificate again, but only for what it was admitted as.
    if let Some(admitted) = state.admission(key) {
        return if admitted == claim {
            Decision::Issue
        } else {
            Decision::Refuse
        };
    }

    // 2. The only operator is the one named when the mainframe was founded, admitted then.
    if let Claim::Operator { .. } = claim {
        return Decision::Refuse;
    }

    // 3. A live commission for the key's code lets this one machine in.
    if state
        .commission(&key.code())
        .is_some_and(|expiry| expiry > now)
    {
        return Decision::Admit;
    }

    // 4. Otherwise it waits.
    Decision::Wait
}

/// `POST /join`, open to anyone. See [`answer_join`].
pub(crate) fn route(consensus: &Arc<Consensus>) -> Route {
    let consensus = Arc::clone(consensus);
    Route::new(
        JOIN_PATH,
        Access::Anyone,
        BODY_LIMIT,
        move |_caller, request| {
            let consensus = Arc::clone(&consensus);
            async move { answer_join(&consensus, request).await }
        },
    )
}

/// Answers one `/join` request from this machine's copy of the state and its own clock. Only an
/// `Admit` writes to the replicated state, and a certificate leaves only after `Issue` or an
/// admission that was applied.
async fn answer_join(
    consensus: &Consensus,
    request: Request<RequestBody>,
) -> Response<ResponseBody> {
    let JoinRequest { key, claim } = match read_json(request).await {
        Ok(request) => request,
        Err(refused) => return refused,
    };
    let digest = key.digest();
    let now = unix_now();
    let state = Arc::clone(&consensus.state().borrow());
    let Some(authority) = state.authority() else {
        return refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "this machine has not caught up with the mainframe yet",
        );
    };

    match decide(&state, &digest, &claim, now) {
        Decision::Issue => issue(authority, &key, &claim),
        Decision::Wait => json_response(
            StatusCode::ACCEPTED,
            &Waiting {
                code: digest.code(),
            },
        ),
        Decision::Refuse => refusal(StatusCode::FORBIDDEN, REFUSED),
        Decision::Admit => admit(consensus, authority, &key, &claim, digest, now).await,
    }
}

/// Writes the admission of a commissioned key through the leader and, once it is applied,
/// answers with the certificate.
async fn admit(
    consensus: &Consensus,
    authority: &Authority,
    key: &PublicKey,
    claim: &Claim,
    digest: KeyDigest,
    now: u64,
) -> Response<ResponseBody> {
    let Claim::Machine { node, info } = claim else {
        return refusal(StatusCode::FORBIDDEN, REFUSED);
    };
    let admit = Command::AdmitMachine {
        key: digest,
        node: *node,
        info: info.clone(),
        now,
    };
    match consensus.propose_through_leader(admit).await {
        Ok(Outcome::Applied) => issue(authority, key, claim),
        Ok(Outcome::Rejected { reason }) => {
            tracing::info!(code = %digest.code(), %reason, "admission rejected");
            refusal(StatusCode::FORBIDDEN, REFUSED)
        }

        // No leader, or none that answered: the claimant asks again.
        Err(error) => refusal(StatusCode::SERVICE_UNAVAILABLE, &error.to_string()),
    }
}

/// Issues the certificate for `key` in the role `claim` names and answers with it.
fn issue(authority: &Authority, key: &PublicKey, claim: &Claim) -> Response<ResponseBody> {
    let role = match claim {
        Claim::Machine { node, .. } => Role::Machine { node: *node },
        Claim::Operator { name } => Role::Operator { name: name.clone() },
    };
    match authority.issue(key, &role) {
        Ok(certificate) => json_response(
            StatusCode::OK,
            &Joined {
                certificate,
                authority: authority.certificate().clone(),
            },
        ),
        Err(error) => refusal(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("could not issue the certificate: {error}"),
        ),
    }
}

/// This machine's clock in seconds since the Unix epoch, the unit of every time in the state.
pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

#[cfg(test)]
mod tests;
