//! One TLS connection over loopback TCP, served and dialed inside a test, for the tests that
//! check what the two ends see of each other.

use std::error::Error;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ServerConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::client::TlsStream;
use tokio_rustls::{TlsAcceptor, TlsConnector};

/// How long each end of one connection may take.
const LIMIT: Duration = Duration::from_secs(10);

/// How each end of a connection finished.
pub(crate) struct Exchange {
    /// The client's end, once it has read the server's first bytes, or the error that stopped it.
    pub(crate) client: io::Result<TlsStream<TcpStream>>,
    /// The certificates the client presented as the server saw them, or the error that stopped
    /// the server.
    pub(crate) presented: io::Result<Option<Vec<CertificateDer<'static>>>>,
}

/// Serves one connection with `server` on a loopback port and dials it with `client`, asking for
/// the server called `name`, or by its IP address when `name` is `None`. The server writes two
/// bytes and the client reads them, so a refusal by either end shows in [`Exchange`]. Fails only
/// when the exchange cannot be set up or an end takes longer than [`LIMIT`].
pub(crate) async fn exchange(
    client: Arc<ClientConfig>,
    server: Arc<ServerConfig>,
    name: Option<ServerName<'static>>,
) -> Result<Exchange, Box<dyn Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let serving = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await?;
        let mut tls = TlsAcceptor::from(server).accept(tcp).await?;
        let presented = tls.get_ref().1.peer_certificates().map(<[_]>::to_vec);
        tls.write_all(b"ok").await?;
        tls.shutdown().await?;
        Ok::<_, io::Error>(presented)
    });

    let dialed = name.unwrap_or_else(|| ServerName::IpAddress(address.ip().into()));
    let dialing = async {
        let tcp = TcpStream::connect(address).await?;
        let mut tls = TlsConnector::from(client).connect(dialed, tcp).await?;
        let mut reply = [0; 2];
        tls.read_exact(&mut reply).await?;
        Ok::<_, io::Error>(tls)
    };
    let client = tokio::time::timeout(LIMIT, dialing).await?;
    let presented = tokio::time::timeout(LIMIT, serving).await??;
    Ok(Exchange { client, presented })
}
