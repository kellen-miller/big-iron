//! How `bi` talks to machines: a gRPC client per endpoint, each over one connection that its first
//! call opens, and one way to make a call on each endpoint in order until a machine answers. The
//! TLS settings always come from `big_iron_identity`. Requests carry keys and components, so no
//! message is ever formatted.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use big_iron_identity::SERVER_NAME;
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

use crate::OperatorError;

/// How long one attempt at one endpoint may take, from connecting to reading the answer. Longer
/// than the 10 seconds a machine looks for a leader before it answers `Unavailable`.
const ATTEMPT_LIMIT: Duration = Duration::from_secs(15);
/// `bi` makes one call at a time on each connection.
const CALLS_WAITING: usize = 1;

/// What every connection to a machine is opened with: one set of TLS settings, the server name
/// every machine certificate carries, and the URI the calls go to.
pub(crate) struct Dialer {
    connector: TlsConnector,
    server_name: ServerName<'static>,
    authority: Uri,
}

impl Dialer {
    /// A dialer that connects with `tls`.
    ///
    /// # Errors
    ///
    /// `Encode` if the server name or the URI cannot be built.
    pub(crate) fn new(tls: Arc<ClientConfig>) -> Result<Dialer, OperatorError> {
        let encode = |error: &dyn std::fmt::Display| OperatorError::Encode {
            what: "the connection settings",
            reason: error.to_string(),
        };
        Ok(Dialer {
            connector: TlsConnector::from(tls),
            server_name: ServerName::try_from(SERVER_NAME).map_err(|error| encode(&error))?,
            authority: format!("https://{SERVER_NAME}")
                .parse()
                .map_err(|error| encode(&error))?,
        })
    }

    /// A client for each of `endpoints`, in order, made by `new` from a connection and the gRPC
    /// settings. Nothing connects yet: each connection opens on its client's first call and
    /// again after it breaks, with TCP and then TLS.
    pub(crate) fn clients<C>(
        &self,
        endpoints: impl IntoIterator<Item = SocketAddr>,
        new: impl Fn(SharedHttp2Connection, GrpcConfig) -> C,
    ) -> Vec<(SocketAddr, C)> {
        endpoints
            .into_iter()
            .map(|endpoint| {
                let connector = self.connector.clone();
                let server_name = self.server_name.clone();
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
                    Http2Connection::lazy_with_connector(opener, self.authority.clone())
                        .shared(CALLS_WAITING);
                let config = GrpcConfig::new(self.authority.clone()).with_protocol(Protocol::Grpc);
                (endpoint, new(connection, config))
            })
            .collect()
    }
}

/// Makes one call with `call` on each of `clients` in order and returns the first machine that
/// answered, with its answer: what it sent, or the error it refused with. A client that cannot
/// connect, does not answer within 15 seconds or answers `Unavailable` is skipped.
///
/// # Errors
///
/// `NoEndpoint` without clients; when no machine answered, `Unavailable` with the message of the
/// last machine that answered so, else `Unreached` with every endpoint and why the last failed.
pub(crate) async fn first_answer<C, T, Fut>(
    clients: &[(SocketAddr, C)],
    call: impl Fn(C, CallOptions) -> Fut,
) -> Result<(SocketAddr, Result<T, ConnectError>), OperatorError>
where
    C: Clone,
    Fut: Future<Output = Result<T, ConnectError>>,
{
    if clients.is_empty() {
        return Err(OperatorError::NoEndpoint);
    }

    let options = CallOptions::default().with_timeout(ATTEMPT_LIMIT);
    let no_answer = format!("no answer within {} seconds", ATTEMPT_LIMIT.as_secs());
    // The message of the last machine that answered `Unavailable`, and why the last endpoint
    // failed.
    let mut unavailable = None;
    let mut unreached = String::new();
    for (endpoint, client) in clients {
        let attempt = call(client.clone(), options.clone());
        match tokio::time::timeout(ATTEMPT_LIMIT, attempt).await {
            Ok(Ok(answer)) => return Ok((*endpoint, Ok(answer))),
            // A failure on this side, such as a connection that could not be opened, carries its
            // cause; an error a machine sent never does.
            Ok(Err(error)) if error.source_arc().is_some() => unreached = error.to_string(),
            Ok(Err(error)) if error.code == ErrorCode::DeadlineExceeded => {
                unreached.clone_from(&no_answer);
            }

            Ok(Err(error)) if error.code == ErrorCode::Unavailable => {
                unavailable = Some(error.message.unwrap_or_default());
            }

            Ok(Err(refused)) => return Ok((*endpoint, Err(refused))),
            Err(_) => unreached.clone_from(&no_answer),
        }
    }

    Err(match unavailable {
        Some(message) => OperatorError::Unavailable(message),
        None => OperatorError::Unreached {
            tried: clients
                .iter()
                .map(|(endpoint, _)| endpoint.to_string())
                .collect::<Vec<_>>()
                .join(", "),
            reason: unreached,
        },
    })
}
