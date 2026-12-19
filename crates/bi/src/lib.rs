//! The `bi` command-line tool, the operator's tool. It is also a library so tests can drive a
//! mainframe the way a person would.
//!
//! Nothing secret passes between the operator and the mainframe. [`Operator::init`] makes the
//! operator's key and returns the grant the founder is started with; [`Operator::connect`] then
//! collects the operator's certificate with the gRPC method `bigiron.v1.JoinService/Join`; every
//! later call is a method of `bigiron.v1.OperatorService` with that certificate and mutual TLS.
//! Everything the operator holds lives in one operator file.

use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use big_iron_identity::{
    AuthorityFingerprint, DialError, Dialer, Identity, IdentityError, JoinAddress, JoinCode,
    PendingIdentity, is_operator_name, join_tls,
};
use big_iron_mainframe::api::{
    CommissionRequest, CommissionResponse, DecommissionRequest, DecommissionResponse,
    DeployRequest, JoinRequest, JoinResponse, Joined, MainframeStatus,
};
use big_iron_mainframe::{
    Claim, Component, MachineStatus, NodeId, OperatorGrant, Outcome, WireError,
};
use big_iron_proto::connect::bigiron::v1::{JoinServiceClient, OperatorServiceClient};
use big_iron_proto::generated::bigiron::v1 as proto;
use connectrpc::client::{CallOptions, SharedHttp2Connection};
use connectrpc::{ConnectError, ErrorCode};

mod client;
mod file;

use file::OperatorFile;

/// The most endpoints one join address lists.
const MOST_ENDPOINTS: usize = 8;

/// The client of one machine's `OperatorService`.
type OperatorClient = OperatorServiceClient<SharedHttp2Connection>;

/// Why an operator action failed. Every message is one plain sentence for a person.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum OperatorError {
    #[error("cannot {action} {path}: {source}")]
    File {
        action: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path} is not a readable operator file: {reason}")]
    Unreadable { path: PathBuf, reason: String },
    #[error("there is no operator key at {path}: run bi init first")]
    NoKey { path: PathBuf },
    #[error("{path} already holds a connected operator, and bi never overwrites it")]
    AlreadyConnected { path: PathBuf },
    #[error(
        "the operator key at {path} is still waiting for its certificate: run bi connect <join address>"
    )]
    StillWaiting { path: PathBuf },
    #[error("{path} is connected to the mainframe {connected}, not {asked}")]
    OtherMainframe {
        path: PathBuf,
        connected: AuthorityFingerprint,
        asked: AuthorityFingerprint,
    },
    /// The mainframe refused this operator's key: it was founded for another one.
    #[error(
        "the mainframe was not founded with this operator key: its first machine must be started with bi.operator={expected}"
    )]
    NotThisOperator { expected: String },
    #[error("there is no address to reach the mainframe at")]
    NoEndpoint,
    #[error("no machine answered at {tried} ({reason})")]
    Unreached { tried: String, reason: String },
    /// Every machine that answered could not serve the request now, such as without a leader.
    #[error("the mainframe could not answer: {0}")]
    Unavailable(String),
    /// The mainframe said no, with its reason: a command's rejected outcome, or a key it has not
    /// admitted. Asking another machine would not change it.
    #[error("refused: {0}")]
    Rejected(String),
    /// A machine refused the call with `code`, such as `InvalidArgument` for a request that breaks
    /// a rule or `NotFound` for a machine no one has, with the text of its refusal.
    #[error("refused: {message}")]
    Refused { code: ErrorCode, message: String },
    #[error("the machine at {endpoint} gave an unreadable answer: {reason}")]
    Answer {
        endpoint: SocketAddr,
        reason: String,
    },
    #[error("cannot encode {what}: {reason}")]
    Encode { what: &'static str, reason: String },
    /// A move was asked for, and nothing says whether it began.
    #[error("{0}; the move may have begun")]
    Unconfirmed(Box<OperatorError>),
    #[error("{0}")]
    Identity(#[from] IdentityError),
}

impl From<DialError> for OperatorError {
    fn from(error: DialError) -> Self {
        OperatorError::Encode {
            what: "the connection settings",
            reason: error.to_string(),
        }
    }
}

/// A connected operator: the authority's fingerprint, and a client of `OperatorService` with the
/// certificate's TLS settings for each address at which it reaches the mainframe.
pub struct Operator {
    name: String,
    authority: AuthorityFingerprint,
    dialer: Dialer,
    /// In the order they are asked.
    clients: Vec<(SocketAddr, OperatorClient)>,
}

impl Operator {
    /// Makes the operator's key and writes it with `name` to the operator file at `path`, and
    /// returns the grant the founder needs. A file that holds a key still waiting for its
    /// certificate is left as it is, and its grant is returned, whatever `name` is.
    ///
    /// # Errors
    ///
    /// Fails for a name that is not an operator name, a file that already holds a connected
    /// operator (it is never overwritten), a file that cannot be read or written, or key
    /// generation.
    pub fn init(path: &Path, name: &str) -> Result<OperatorGrant, OperatorError> {
        match OperatorFile::read(path)? {
            Some(OperatorFile::Waiting { name, key }) => {
                return Ok(OperatorGrant {
                    name,
                    key: key.public_key().digest(),
                });
            }

            Some(OperatorFile::Connected { .. }) => {
                return Err(OperatorError::AlreadyConnected {
                    path: path.to_owned(),
                });
            }

            None => {}
        }

        if !is_operator_name(name) {
            return Err(IdentityError::OperatorName(name.to_owned()).into());
        }

        let key = PendingIdentity::generate()?;
        let grant = OperatorGrant {
            name: name.to_owned(),
            key: key.public_key().digest(),
        };
        OperatorFile::Waiting {
            name: name.to_owned(),
            key: Box::new(key),
        }
        .write(path)?;
        Ok(grant)
    }

    /// Collects the operator's certificate from the mainframe at `address` and rewrites `path`
    /// with the complete identity, the authority's fingerprint and the endpoints used. `endpoints`, when not empty, replaces
    /// the addresses in `address`: the operator may reach machines at other addresses than the
    /// machines use among themselves. On a file that is already connected to the same mainframe
    /// it only checks that a machine answers at the new endpoints and stores them.
    ///
    /// # Errors
    ///
    /// Fails, leaving the file as it was, when the file holds no key or is connected to another
    /// mainframe, when no machine of the mainframe answers, when the mainframe was not founded
    /// with this key, or when the answer does not complete this key's identity.
    pub async fn connect(
        path: &Path,
        address: &JoinAddress,
        endpoints: Vec<SocketAddr>,
    ) -> Result<Operator, OperatorError> {
        let endpoints = if endpoints.is_empty() {
            address.endpoints.clone()
        } else {
            endpoints
        };
        let file = OperatorFile::read(path)?.ok_or_else(|| OperatorError::NoKey {
            path: path.to_owned(),
        })?;

        let (name, key) = match file {
            OperatorFile::Waiting { name, key } => (name, key),
            OperatorFile::Connected { name, identity, .. } => {
                return Operator::reconnect(path, address, endpoints, name, identity).await;
            }
        };

        let joined = ask_to_join(&key, &name, address, &endpoints).await?;
        let identity = (*key).complete(joined.certificate, joined.authority, &address.authority)?;
        let operator = Operator::connected(name.clone(), &identity, &endpoints)?;
        OperatorFile::connected(name, endpoints, identity).write(path)?;
        Ok(operator)
    }

    /// Connects a file that is already connected: checks that it is the mainframe at `address`
    /// and that a machine answers at `endpoints`, then stores them.
    async fn reconnect(
        path: &Path,
        address: &JoinAddress,
        endpoints: Vec<SocketAddr>,
        name: String,
        identity: Identity,
    ) -> Result<Operator, OperatorError> {
        let operator = Operator::connected(name.clone(), &identity, &endpoints)?;
        if operator.authority != address.authority {
            return Err(OperatorError::OtherMainframe {
                path: path.to_owned(),
                connected: operator.authority,
                asked: address.authority,
            });
        }

        // Store the new endpoints only once a machine has answered at them.
        operator.status().await?;
        OperatorFile::connected(name, endpoints, identity).write(path)?;
        Ok(operator)
    }

    /// Reads a connected operator back from `path`.
    ///
    /// # Errors
    ///
    /// Fails when the file is missing or unreadable, or still waits for its certificate.
    pub fn load(path: &Path) -> Result<Operator, OperatorError> {
        match OperatorFile::read(path)? {
            None => Err(OperatorError::NoKey {
                path: path.to_owned(),
            }),
            Some(OperatorFile::Waiting { .. }) => Err(OperatorError::StillWaiting {
                path: path.to_owned(),
            }),
            Some(OperatorFile::Connected {
                name,
                endpoints,
                identity,
                ..
            }) => Operator::connected(name, &identity, &endpoints),
        }
    }

    /// The operator for a complete identity, with the TLS settings of its certificate.
    fn connected(
        name: String,
        identity: &Identity,
        endpoints: &[SocketAddr],
    ) -> Result<Operator, OperatorError> {
        let dialer = Dialer::new(identity.client_tls()?)?;
        Ok(Operator {
            name,
            authority: identity.authority().fingerprint(),
            clients: dialer.clients(endpoints.iter().copied(), OperatorServiceClient::new),
            dialer,
        })
    }

    /// The operator name the certificate carries.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Reaches the mainframe at `endpoints` instead of the stored ones, without saving them.
    #[must_use]
    pub fn with_endpoints(self, endpoints: Vec<SocketAddr>) -> Operator {
        let clients = self.dialer.clients(endpoints, OperatorServiceClient::new);
        Operator { clients, ..self }
    }

    /// The mainframe's status, from `GetStatus`, as [`Operator::status_from`] chooses it.
    ///
    /// # Errors
    ///
    /// Fails as [`Operator::status_from`] does.
    pub async fn status(&self) -> Result<MainframeStatus, OperatorError> {
        Ok(self.status_from().await?.1)
    }

    /// The mainframe's status and the endpoint that gave it. A machine cut off from the
    /// mainframe may answer with what it last knew, so the endpoints are asked in order until
    /// one answers with `connected: true`. When every machine that answers is disconnected, the
    /// first answer is used.
    ///
    /// # Errors
    ///
    /// Fails when no machine answers, the first machine that answers refuses, or an answer is
    /// unreadable.
    pub async fn status_from(&self) -> Result<(SocketAddr, MainframeStatus), OperatorError> {
        let mut first = None;
        let mut rest = self.clients.as_slice();
        while !rest.is_empty() {
            let answered = client::first_answer(rest, |client, options| async move {
                let answer = client
                    .get_status_with_options(proto::GetStatusRequest::default(), options)
                    .await?;
                Ok(answer.into_owned())
            })
            .await;
            let (endpoint, answer) = match answered {
                Ok((endpoint, Ok(answer))) => (endpoint, answer),
                // A later machine that cannot answer does not undo an earlier answer.
                Ok(_) | Err(_) if first.is_some() => break,
                Ok((_, Err(refused))) => return Err(refusal(refused)),
                Err(error) => return Err(error),
            };
            let status =
                MainframeStatus::try_from(answer).map_err(|error| unreadable(endpoint, error))?;
            if status.connected {
                return Ok((endpoint, status));
            }

            // Ask the endpoints after the one that answered.
            let answered = rest
                .iter()
                .position(|(at, _)| *at == endpoint)
                .unwrap_or(rest.len());
            rest = rest.get(answered + 1..).unwrap_or_default();
            first.get_or_insert((endpoint, status));
        }

        first.ok_or(OperatorError::NoEndpoint)
    }

    /// The join address a new machine is given: the authority's fingerprint and the addresses of
    /// at most 8 machines that are up, in status order.
    ///
    /// # Errors
    ///
    /// Fails as [`Operator::status`] does, or when no machine is up.
    pub async fn join_address(&self) -> Result<JoinAddress, OperatorError> {
        let status = self.status().await?;
        let endpoints: Vec<SocketAddr> = status
            .status
            .machines
            .iter()
            .filter(|line| line.status == MachineStatus::Up)
            .map(|line| line.address)
            .take(MOST_ENDPOINTS)
            .collect();
        if endpoints.is_empty() {
            return Err(OperatorError::NoEndpoint);
        }

        Ok(JoinAddress {
            authority: self.authority,
            endpoints,
        })
    }

    /// Lets the one machine whose key has `code` join, for the 15 minutes the mainframe allows.
    /// The answer names the code and when the commission expires; its outcome is `Applied`.
    ///
    /// # Errors
    ///
    /// Fails when no machine answers, the mainframe refuses, or the answer is unreadable.
    pub async fn commission(&self, code: &JoinCode) -> Result<CommissionResponse, OperatorError> {
        let request = proto::CommissionRequest::from(CommissionRequest {
            code: code.to_string(),
        });
        let (endpoint, answer) = self
            .command(|client, options| {
                let request = request.clone();
                async move {
                    let answer = client.commission_with_options(request, options).await?;
                    Ok(answer.into_owned())
                }
            })
            .await?;
        let commissioned =
            CommissionResponse::try_from(answer).map_err(|error| unreadable(endpoint, error))?;
        if let Outcome::Rejected { reason } = commissioned.outcome {
            return Err(OperatorError::Rejected(reason));
        }

        Ok(commissioned)
    }

    /// Deploys `component` as the app `name` on `port`, or replaces the component of the app with
    /// that name. Returns once the mainframe has recorded it; placing it follows.
    ///
    /// # Errors
    ///
    /// Fails when no machine answers, or the mainframe refuses: an invalid name, a file that is
    /// not a WebAssembly component, a port that is reserved or taken, a component over 16 MiB or
    /// over the storage budget for apps.
    pub async fn deploy(
        &self,
        name: &str,
        port: u16,
        component: Vec<u8>,
    ) -> Result<(), OperatorError> {
        let request = proto::DeployRequest::from(DeployRequest {
            name: name.to_owned(),
            port,
            component: Component::new(component),
        });
        let (endpoint, answer) = self
            .command(|client, options| {
                let request = request.clone();
                async move {
                    let answer = client.deploy_with_options(request, options).await?;
                    Ok(answer.into_owned())
                }
            })
            .await?;
        applied(endpoint, Outcome::try_from(answer))
    }

    /// Starts the drain of the machine `name`, which retires it for good: its units move to other
    /// machines with their state, it finishes the requests passing through it, and then it is
    /// marked down and stops itself. Returns once the mainframe has recorded that the drain
    /// begins, and says which node it acted on: the one to follow in the status, since a name can
    /// outlive a machine (one that starts again joins under a new node). The node is `None` when
    /// every machine of that name was down already and nothing was proposed. To come back the
    /// machine is started again and commissioned like any new machine.
    ///
    /// # Errors
    ///
    /// Fails when no machine answers, or the mainframe refuses: no machine has that name, or
    /// retiring it would leave the voters without a majority. A machine that is draining or down
    /// already is a success, so a decommission can be repeated.
    pub async fn decommission(&self, name: &str) -> Result<Option<NodeId>, OperatorError> {
        let request = proto::DecommissionRequest::from(DecommissionRequest {
            name: name.to_owned(),
        });
        let (endpoint, answer) = self
            .command(|client, options| {
                let request = request.clone();
                async move {
                    let answer = client.decommission_with_options(request, options).await?;
                    Ok(answer.into_owned())
                }
            })
            .await?;
        let response =
            DecommissionResponse::try_from(answer).map_err(|error| unreadable(endpoint, error))?;
        applied(endpoint, Ok(response.outcome))?;
        Ok(response.node)
    }

    /// Asks the mainframe to move the unit of `app` to the machine named `machine`, and returns
    /// the move's id once the mainframe has recorded that the move begins. The machine that has
    /// the unit carries it out after that; the status shows the move in progress and, later, how
    /// it ended.
    ///
    /// Asking twice could move the unit twice, so this is sent once, to one machine: the one
    /// [`Operator::status_from`] chooses. Unlike the other commands it goes on to no other.
    ///
    /// # Errors
    ///
    /// Fails when no machine answers, or the mainframe refuses: an invalid app name, no machine
    /// of that name that is up, an app that is not deployed or placed, one already on that
    /// machine, or another move in progress. `Unconfirmed` when the request was sent and its
    /// answer does not say whether the move began.
    pub async fn move_app(&self, app: &str, machine: &str) -> Result<u64, OperatorError> {
        let request = proto::MoveRequest {
            app: app.to_owned(),
            machine: machine.to_owned(),
            ..Default::default()
        };
        let (chosen, _) = self.status_from().await?;
        let one = self
            .clients
            .iter()
            .find(|(endpoint, _)| *endpoint == chosen)
            .ok_or(OperatorError::NoEndpoint)?;
        let unconfirmed = |error| OperatorError::Unconfirmed(Box::new(error));
        let sent = client::first_answer(std::slice::from_ref(one), |client, options| {
            let request = request.clone();
            async move {
                let answer = client.move_with_options(request, options).await?;
                Ok(answer.into_owned())
            }
        })
        .await
        .map_err(unconfirmed)?;
        let (endpoint, answer) = match sent {
            (endpoint, Ok(answer)) => (endpoint, answer),
            // The codes a machine refuses a move with before it proposes anything.
            (_, Err(refused))
                if matches!(
                    refused.code,
                    ErrorCode::InvalidArgument
                        | ErrorCode::NotFound
                        | ErrorCode::FailedPrecondition
                        | ErrorCode::PermissionDenied
                ) =>
            {
                return Err(refusal(refused));
            }

            (_, Err(broken)) => return Err(unconfirmed(refusal(broken))),
        };
        let proto::MoveResponse {
            outcome, move_id, ..
        } = answer;
        let outcome = Outcome::try_from(outcome.into_option().unwrap_or_default())
            .map_err(|error| unconfirmed(unreadable(endpoint, error)))?;
        if let Outcome::Rejected { reason } = outcome {
            return Err(OperatorError::Rejected(reason));
        }

        move_id.ok_or_else(|| {
            unconfirmed(OperatorError::Answer {
                endpoint,
                reason: "an applied move has no id".to_owned(),
            })
        })
    }

    /// Makes one call with `call` at the first machine that answers, and returns that machine's
    /// endpoint and answer. Only a machine that cannot be reached, does not answer in time or
    /// answers `Unavailable` is passed over; a refusal is final.
    async fn command<T, Fut>(
        &self,
        call: impl Fn(OperatorClient, CallOptions) -> Fut,
    ) -> Result<(SocketAddr, T), OperatorError>
    where
        Fut: Future<Output = Result<T, ConnectError>>,
    {
        match client::first_answer(&self.clients, call).await? {
            (endpoint, Ok(answer)) => Ok((endpoint, answer)),
            (_, Err(refused)) => Err(refusal(refused)),
        }
    }
}

/// What a machine's refusal of an operator call tells the operator: its code and its text.
fn refusal(refused: ConnectError) -> OperatorError {
    OperatorError::Refused {
        code: refused.code,
        message: refused.message.unwrap_or_default(),
    }
}

/// Asks the machines at `endpoints` in order to admit `key` as the operator `name`, and returns
/// the certificate of the first that answers. The settings pinned to the authority of `address`
/// accept only a machine of that mainframe, so the key and name go to nobody else.
///
/// # Errors
///
/// `Rejected` when the mainframe has not admitted the key, `NotThisOperator` when it refuses the
/// key, `Refused` for any other refusal, `Answer` when the answer does not convert, and what
/// [`client::first_answer`] fails with when no machine answers.
async fn ask_to_join(
    key: &PendingIdentity,
    name: &str,
    address: &JoinAddress,
    endpoints: &[SocketAddr],
) -> Result<Joined, OperatorError> {
    let request = proto::JoinRequest::from(JoinRequest {
        key: key.public_key(),
        claim: Claim::Operator {
            name: name.to_owned(),
        },
    });
    let clients = Dialer::new(join_tls(&address.authority)?)?
        .clients(endpoints.iter().copied(), JoinServiceClient::new);
    let (endpoint, answer) = client::first_answer(&clients, |client, options| {
        let request = request.clone();
        async move {
            let answer = client.join_with_options(request, options).await?;
            Ok(answer.into_owned())
        }
    })
    .await?;
    match answer.map(JoinResponse::try_from) {
        Ok(Ok(JoinResponse::Joined(joined))) => Ok(joined),
        Ok(Ok(JoinResponse::Waiting(_))) => Err(OperatorError::Rejected(
            "the mainframe has not admitted this operator key".to_owned(),
        )),
        Ok(Err(error)) => Err(unreadable(endpoint, error)),
        Err(refused) if refused.code == ErrorCode::PermissionDenied => {
            Err(OperatorError::NotThisOperator {
                expected: format!("{name}:{}", key.public_key().digest()),
            })
        }

        Err(refused) => Err(OperatorError::Refused {
            code: refused.code,
            message: refused.to_string(),
        }),
    }
}

/// An answer from `endpoint` that does not convert.
fn unreadable(endpoint: SocketAddr, error: WireError) -> OperatorError {
    OperatorError::Answer {
        endpoint,
        reason: error.to_string(),
    }
}

/// Succeeds when the command's outcome, from `endpoint`, says it was applied.
fn applied(endpoint: SocketAddr, outcome: Result<Outcome, WireError>) -> Result<(), OperatorError> {
    match outcome {
        Ok(Outcome::Applied) => Ok(()),
        Ok(Outcome::Rejected { reason }) => Err(OperatorError::Rejected(reason)),
        Err(error) => Err(unreadable(endpoint, error)),
    }
}
