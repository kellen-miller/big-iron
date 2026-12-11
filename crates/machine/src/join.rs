//! How a machine gets its identity, and how the mainframe hands one out. A founder makes the
//! mainframe's authority and issues its own certificate. A joiner asks any machine of the
//! mainframe, again and again, until an operator has commissioned its join code. Every machine
//! answers `bigiron.v1.JoinService/Join` from its own copy of the state, and [`decide`] is the
//! one rule behind each answer. Requests carry public keys and answers carry certificates, so no
//! message is ever formatted or logged.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use big_iron_identity::{
    Authority, Identity, IdentityError, JoinAddress, KeyDigest, PendingIdentity, PublicKey, Role,
    SERVER_NAME, join_tls,
};
use big_iron_mainframe::api::{JoinRequest, JoinResponse, Joined, Waiting};
use big_iron_mainframe::{Claim, Command, MachineInfo, NodeId, Outcome, State, WireError};
use big_iron_proto::connect::bigiron::v1::{
    JOIN_SERVICE_JOIN_SPEC, JoinService, JoinServiceClient,
};
use big_iron_proto::generated::bigiron::v1 as proto;
use connectrpc::client::{CallOptions, ClientConfig, Http2Connection, SharedHttp2Connection};
use connectrpc::{
    ConnectError, Encodable, ErrorCode, Protocol, RequestContext, Response, ServiceRequest,
    ServiceResult,
};
use hyper::http::Uri;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;

use crate::consensus::Consensus;
use crate::transport::{Access, DEFAULT_MESSAGE_LIMIT, GrpcMethod};

/// `Join`, open to anyone, with the default limit: a public key and a claim fit many times over.
pub(crate) const METHOD: GrpcMethod = GrpcMethod::new(
    JOIN_SERVICE_JOIN_SPEC.procedure,
    Access::Anyone,
    DEFAULT_MESSAGE_LIMIT,
);
/// How long one attempt to ask an endpoint may take, from connecting to reading the answer.
const ATTEMPT_LIMIT: Duration = Duration::from_secs(15);
/// The pause after every endpoint of the join address was asked once.
const ROUND_PAUSE: Duration = Duration::from_secs(2);
/// The joiner makes one call at a time on each connection.
const CALLS_WAITING: usize = 1;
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

/// A client of one endpoint's `JoinService`.
type JoinClient = JoinServiceClient<SharedHttp2Connection>;

/// Asks the mainframe at `address` to admit `key` as machine `node` with `info`, with no time
/// limit: it returns only when an operator has commissioned the key's join code and a machine of
/// the mainframe has answered with a certificate. Every attempt sends the same request, so a lost
/// answer costs nothing. It keeps asking on `waiting`, on `Unavailable`, on `PermissionDenied`,
/// on a timeout and on a connection failure, and stops only on `InvalidArgument`.
pub(crate) async fn request(
    key: PendingIdentity,
    address: &JoinAddress,
    node: NodeId,
    info: &MachineInfo,
) -> Result<Identity, JoinError> {
    // Accepts only a server whose certificate chains to the pinned authority, so the public key
    // and the claim go to the mainframe and to nobody else.
    let connector = TlsConnector::from(join_tls(&address.authority)?);
    let server_name =
        ServerName::try_from(SERVER_NAME).map_err(|error| JoinError::Encode(error.to_string()))?;
    let authority: Uri = format!("https://{SERVER_NAME}")
        .parse()
        .map_err(|error: hyper::http::uri::InvalidUri| JoinError::Encode(error.to_string()))?;
    let clients: Vec<(SocketAddr, JoinClient)> = address
        .endpoints
        .iter()
        .map(|endpoint| {
            let client = client(&connector, &server_name, &authority, *endpoint);
            (*endpoint, client)
        })
        .collect();

    let request = proto::JoinRequest::from(JoinRequest {
        key: key.public_key(),
        claim: Claim::Machine {
            node,
            info: info.clone(),
        },
    });
    let options = CallOptions::default().with_timeout(ATTEMPT_LIMIT);

    loop {
        for (endpoint, client) in &clients {
            match ask(*endpoint, client, &request, &options).await {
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

/// Sends `request` to the machine at `endpoint` and waits for its answer, within
/// [`ATTEMPT_LIMIT`]. An attempt that fails or runs out of time is logged and means ask again.
async fn ask(
    endpoint: SocketAddr,
    client: &JoinClient,
    request: &proto::JoinRequest,
    options: &CallOptions,
) -> Answer {
    let call = client.join_with_options(request.clone(), options.clone());
    match tokio::time::timeout(ATTEMPT_LIMIT, call).await {
        Ok(Ok(answer)) => read_answer(endpoint, JoinResponse::try_from(answer.into_owned())),
        // A refusal never ends the wait. The usual cause is a commission that ran out
        // between the answering machine's check and its write, and a person can
        // commission the code again; one stale machine in the join address must not keep
        // this machine out for good.
        Ok(Err(error)) if error.code == ErrorCode::PermissionDenied => {
            tracing::warn!(%endpoint, %error, "the mainframe refused to admit this machine; asking again");
            Answer::AskAgain
        }

        Ok(Err(error)) if error.code == ErrorCode::InvalidArgument => {
            Answer::BadRequest(error.message.unwrap_or_default())
        }

        // `Unavailable` without a leader, a failed connection and every other error: the
        // next endpoint.
        Ok(Err(error)) => {
            tracing::debug!(%endpoint, %error, "could not ask to join");
            Answer::AskAgain
        }

        Err(_) => {
            tracing::debug!(%endpoint, "no answer to the join request in time");
            Answer::AskAgain
        }
    }
}

/// Reads what `endpoint` answered, logging every answer that does not end the wait.
fn read_answer(endpoint: SocketAddr, answer: Result<JoinResponse, WireError>) -> Answer {
    match answer {
        Ok(JoinResponse::Joined(joined)) => Answer::Admitted(joined),
        Ok(JoinResponse::Waiting(_)) => {
            tracing::debug!(%endpoint, "not admitted yet");
            Answer::AskAgain
        }

        Err(error) => {
            tracing::warn!(%endpoint, %error, "unreadable answer to the join request");
            Answer::AskAgain
        }
    }
}

/// The `JoinService` client of the machine at `endpoint`. Its connection opens on the first call
/// and again after it breaks: TCP, then TLS with `connector`, the joiner's settings pinned to the
/// authority.
fn client(
    connector: &TlsConnector,
    server_name: &ServerName<'static>,
    authority: &Uri,
    endpoint: SocketAddr,
) -> JoinClient {
    let connector = connector.clone();
    let server_name = server_name.clone();
    let opener = tower::service_fn(move |_: Uri| {
        let connector = connector.clone();
        let server_name = server_name.clone();
        async move {
            let tcp = TcpStream::connect(endpoint).await?;
            let tls = connector.connect(server_name, tcp).await?;
            Ok::<_, io::Error>(TokioIo::new(tls))
        }
    });
    let connection =
        Http2Connection::lazy_with_connector(opener, authority.clone()).shared(CALLS_WAITING);
    JoinServiceClient::new(
        connection,
        ClientConfig::new(authority.clone()).with_protocol(Protocol::Grpc),
    )
}

/// What a machine does with one join request.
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

/// The security rule of `Join`, from a machine's copy of the state and its clock. Nothing else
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

/// The `JoinService` this machine serves, open to anyone: the caller may be anonymous, and its
/// certificate, if any, plays no part.
pub(crate) struct Admissions {
    pub(crate) consensus: Arc<Consensus>,
}

impl JoinService for Admissions {
    /// Answers one join request from this machine's copy of the state and its own clock. Only an
    /// `Admit` writes to the replicated state, and a certificate leaves only after `Issue` or an
    /// admission that was applied. A request that does not convert is refused with
    /// `InvalidArgument`, a refusal is `PermissionDenied`, and a machine that cannot decide now
    /// answers `Unavailable`.
    async fn join<'a>(
        &'a self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, proto::JoinRequest>,
    ) -> ServiceResult<impl Encodable<proto::JoinResponse> + Send + use<'a>> {
        let JoinRequest { key, claim } = JoinRequest::try_from(request.to_owned_message())
            .map_err(|error| {
                ConnectError::invalid_argument(format!(
                    "the join request does not convert: {error}"
                ))
            })?;
        let digest = key.digest();
        let now = unix_now();
        let state = Arc::clone(&self.consensus.state().borrow());
        let Some(authority) = state.authority() else {
            return Err(ConnectError::unavailable(
                "this machine has not caught up with the mainframe yet",
            ));
        };

        let answer = match decide(&state, &digest, &claim, now) {
            Decision::Issue => JoinResponse::Joined(issue(authority, &key, &claim)?),
            Decision::Wait => JoinResponse::Waiting(Waiting {
                code: digest.code(),
            }),
            Decision::Refuse => return Err(ConnectError::permission_denied(REFUSED)),
            Decision::Admit => admit(&self.consensus, authority, &key, &claim, digest, now).await?,
        };
        Response::ok(proto::JoinResponse::from(answer))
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
) -> Result<JoinResponse, ConnectError> {
    let Claim::Machine { node, info } = claim else {
        return Err(ConnectError::permission_denied(REFUSED));
    };
    let admit = Command::AdmitMachine {
        key: digest,
        node: *node,
        info: info.clone(),
        now,
    };
    match consensus.propose_through_leader(admit).await {
        Ok(Outcome::Applied) => Ok(JoinResponse::Joined(issue(authority, key, claim)?)),
        Ok(Outcome::Rejected { reason }) => {
            tracing::info!(code = %digest.code(), %reason, "admission rejected");
            Err(ConnectError::permission_denied(REFUSED))
        }

        // No leader, or none that answered: the claimant asks again.
        Err(error) => Err(ConnectError::unavailable(error.to_string())),
    }
}

/// Issues the certificate for `key` in the role `claim` names.
fn issue(authority: &Authority, key: &PublicKey, claim: &Claim) -> Result<Joined, ConnectError> {
    let role = match claim {
        Claim::Machine { node, .. } => Role::Machine { node: *node },
        Claim::Operator { name } => Role::Operator { name: name.clone() },
    };
    let certificate = authority.issue(key, &role).map_err(|error| {
        ConnectError::internal(format!("could not issue the certificate: {error}"))
    })?;
    Ok(Joined {
        certificate,
        authority: authority.certificate().clone(),
    })
}

/// This machine's clock in seconds since the Unix epoch, the unit of every time in the state.
pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

#[cfg(test)]
mod tests;
