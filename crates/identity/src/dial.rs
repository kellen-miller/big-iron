//! How a client opens gRPC connections to machines: TCP, then TLS with the settings of an
//! identity, or of a joiner pinned to an authority.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use connectrpc::Protocol;
use connectrpc::client::{ClientConfig as GrpcConfig, Http2Connection, SharedHttp2Connection};
use hyper::http::Uri;
use hyper_util::rt::TokioIo;
use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::SERVER_NAME;

/// A client makes one call at a time on each connection.
const CALLS_WAITING: usize = 1;

/// The connection settings could not be built.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct DialError(String);

/// What every connection to a machine is opened with: one set of TLS settings, the server name
/// every machine certificate carries, and the URI the calls go to.
pub struct Dialer {
    connector: TlsConnector,
    server_name: ServerName<'static>,
    authority: Uri,
}

impl Dialer {
    /// A dialer that connects with `tls`.
    ///
    /// # Errors
    ///
    /// Fails if the server name or the URI cannot be built.
    pub fn new(tls: Arc<ClientConfig>) -> Result<Dialer, DialError> {
        Ok(Dialer {
            connector: TlsConnector::from(tls),
            server_name: ServerName::try_from(SERVER_NAME)
                .map_err(|error| DialError(error.to_string()))?,
            authority: format!("https://{SERVER_NAME}")
                .parse()
                .map_err(|error: hyper::http::uri::InvalidUri| DialError(error.to_string()))?,
        })
    }

    /// A client for each of `endpoints`, in order, made by `new` from a connection and the gRPC
    /// settings. Nothing connects yet: each connection opens on its client's first call and
    /// again after it breaks, with TCP and then TLS.
    pub fn clients<C>(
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
