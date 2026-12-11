//! A founded machine and its operator, and the calls the join tests make on it, for the test
//! files that start machines on loopback in one process the way `main.rs` does and observe them
//! only through their methods. The test plays the operator by hand: it makes a key, starts the
//! founder with that key's digest, collects its certificate from `JoinService/Join`, and calls
//! `OperatorService` with it.

use std::error::Error;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use big_iron::config::MachineConfig;
use big_iron::machine::Machine;
use big_iron_identity::{AuthorityFingerprint, JoinCode, PendingIdentity, SERVER_NAME, join_tls};
use big_iron_mainframe::api::{
    CommissionRequest, CommissionResponse, JoinRequest, JoinResponse, Joined, MainframeStatus,
};
use big_iron_mainframe::{Claim, MachineInfo, NodeId, OperatorGrant, Outcome};
use big_iron_proto::connect::bigiron::v1::{JoinServiceClient, OperatorServiceClient};
use big_iron_proto::generated::bigiron::v1 as proto;
use connectrpc::client::{
    CallOptions, ClientConfig as GrpcConfig, Http2Connection, SharedHttp2Connection,
};
use connectrpc::{ConnectError, ErrorCode, Protocol};
use hyper::http::Uri;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;

pub(crate) type TestResult<T = ()> = Result<T, Box<dyn Error>>;
/// A machine's answer to a join request, or the error it refused with.
pub(crate) type JoinAnswer = Result<JoinResponse, ConnectError>;

pub(crate) const OPERATOR: &str = "ada";
/// Longer than the 10 seconds a machine looks for a leader before it answers `Unavailable`.
pub(crate) const CALL_LIMIT: Duration = Duration::from_secs(15);

/// A gRPC client made by `new` over a fresh connection to `to`, opened by its first call with
/// `tls`.
fn client<C>(
    tls: Arc<ClientConfig>,
    to: SocketAddr,
    new: impl FnOnce(SharedHttp2Connection, GrpcConfig) -> C,
) -> TestResult<C> {
    let connector = TlsConnector::from(tls);
    let opener = tower::service_fn(move |_: Uri| {
        let connector = connector.clone();
        async move {
            let tcp = TcpStream::connect(to).await?;
            let tls = connector
                .connect(
                    ServerName::try_from(SERVER_NAME).map_err(io::Error::other)?,
                    tcp,
                )
                .await?;
            Ok::<_, io::Error>(TokioIo::new(tls))
        }
    });
    let uri: Uri = format!("https://{SERVER_NAME}").parse()?;
    let connection = Http2Connection::lazy_with_connector(opener, uri.clone()).shared(1);
    Ok(new(
        connection,
        GrpcConfig::new(uri).with_protocol(Protocol::Grpc),
    ))
}

pub(crate) fn options() -> CallOptions {
    CallOptions::default().with_timeout(CALL_LIMIT)
}

/// One call of `JoinService/Join` on a fresh gRPC connection, as an anonymous client that trusts
/// only `authority`. The answer is converted; an error the machine sent is returned as it is.
pub(crate) async fn ask(
    to: SocketAddr,
    authority: &AuthorityFingerprint,
    request: impl Into<proto::JoinRequest>,
) -> TestResult<JoinAnswer> {
    let client = client(join_tls(authority)?, to, JoinServiceClient::new)?;
    let call = client.join_with_options(request.into(), options());
    match tokio::time::timeout(CALL_LIMIT, call).await? {
        Ok(answer) => Ok(Ok(JoinResponse::try_from(answer.into_owned())?)),
        Err(refused) => Ok(Err(refused)),
    }
}

/// The error code a machine refused with, if it refused.
pub(crate) fn refusal(answer: &JoinAnswer) -> Option<ErrorCode> {
    answer.as_ref().err().map(|error| error.code)
}

pub(crate) fn machine_request(key: &PendingIdentity, node: NodeId, name: &str) -> JoinRequest {
    JoinRequest {
        key: key.public_key(),
        claim: Claim::Machine {
            node,
            info: MachineInfo {
                name: name.to_owned(),
                address: SocketAddr::from(([127, 0, 0, 1], 9)),
                arch: "test".to_owned(),
            },
        },
    }
}

pub(crate) fn operator_request(key: &PendingIdentity, name: &str) -> JoinRequest {
    JoinRequest {
        key: key.public_key(),
        claim: Claim::Operator {
            name: name.to_owned(),
        },
    }
}

pub(crate) fn code(key: &PendingIdentity) -> JoinCode {
    key.public_key().digest().code()
}

/// The certificate an answer carries, if any.
pub(crate) fn joined(answer: JoinAnswer) -> Option<Joined> {
    match answer {
        Ok(JoinResponse::Joined(joined)) => Some(joined),
        _ => None,
    }
}

/// Whether an answer carries a certificate.
pub(crate) fn has_certificate(answer: &JoinAnswer) -> bool {
    matches!(answer, Ok(JoinResponse::Joined(_)))
}

pub(crate) fn is_waiting(answer: &JoinAnswer) -> bool {
    matches!(answer, Ok(JoinResponse::Waiting(_)))
}

/// The operator, with the certificate it collected from `JoinService/Join`.
pub(crate) struct Operator {
    pub(crate) tls: Arc<ClientConfig>,
}

impl Operator {
    async fn connect(key: &PendingIdentity, machine: &Machine) -> TestResult<Operator> {
        let authority = machine.join_address().authority;
        let request = operator_request(key, OPERATOR);
        let answer = ask(machine.address(), &authority, request).await?;
        let joined = joined(answer).ok_or("the operator was not admitted")?;
        let identity = key
            .clone()
            .complete(joined.certificate, joined.authority, &authority)?;
        Ok(Operator {
            tls: identity.client_tls()?,
        })
    }

    pub(crate) fn client(
        &self,
        at: SocketAddr,
    ) -> TestResult<OperatorServiceClient<SharedHttp2Connection>> {
        client(Arc::clone(&self.tls), at, OperatorServiceClient::new)
    }

    pub(crate) async fn status(&self, at: SocketAddr) -> TestResult<MainframeStatus> {
        let client = self.client(at)?;
        let call = client.get_status_with_options(proto::GetStatusRequest::default(), options());
        let answer = tokio::time::timeout(CALL_LIMIT, call).await??;
        Ok(MainframeStatus::try_from(answer.into_owned())?)
    }

    pub(crate) async fn commission(
        &self,
        at: SocketAddr,
        code: JoinCode,
    ) -> TestResult<CommissionResponse> {
        let request = CommissionRequest {
            code: code.to_string(),
        };
        let client = self.client(at)?;
        let call = client.commission_with_options(request.into(), options());
        let answer = tokio::time::timeout(CALL_LIMIT, call).await??;
        let commissioned = CommissionResponse::try_from(answer.into_owned())?;
        if commissioned.outcome != Outcome::Applied {
            return Err(format!("the commission was {:?}", commissioned.outcome).into());
        }

        Ok(commissioned)
    }
}

/// A founder and its operator.
pub(crate) struct Founded {
    pub(crate) machine: Machine,
    pub(crate) operator: Operator,
}

pub(crate) fn config(name: &str) -> MachineConfig {
    MachineConfig {
        name: name.to_owned(),
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        advertise: None,
        found: false,
        join: None,
        operator: None,
        interfaces: Vec::new(),
    }
}

/// A founder named `name` whose operator holds `operator_key`.
pub(crate) async fn found_with(name: &str, operator_key: &PendingIdentity) -> TestResult<Founded> {
    let config = MachineConfig {
        found: true,
        operator: Some(OperatorGrant {
            name: OPERATOR.to_owned(),
            key: operator_key.public_key().digest(),
        }),
        ..config(name)
    };
    let prepared = Machine::prepare(config).await?;
    assert_eq!(prepared.join_code(), None);
    let machine = prepared.start().await?;
    let operator = Operator::connect(operator_key, &machine).await?;
    Ok(Founded { machine, operator })
}

/// A founder named `name` whose operator holds a new key.
pub(crate) async fn found(name: &str) -> TestResult<Founded> {
    found_with(name, &PendingIdentity::generate()?).await
}
