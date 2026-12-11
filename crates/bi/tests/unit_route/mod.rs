//! One call on a machine's `/unit/` route, which only machines may make: a request over HTTP/2
//! with mutual TLS, to the mainframe's port.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use big_iron_identity::SERVER_NAME;
use http_body_util::Empty;
use hyper::body::{Bytes, Incoming};
use hyper::header::HOST;
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;

use crate::formation::TestResult;

/// The longest one call may take, from connecting to the first bytes of the answer.
const CALL_LIMIT: Duration = Duration::from_secs(40);

/// `GET path` on the mainframe port at `at`, over HTTP/2 with `tls`, and with `headers`. Returns
/// once the status and headers have arrived.
pub(crate) async fn get(
    tls: Arc<ClientConfig>,
    at: SocketAddr,
    path: &str,
    headers: &[(&str, &str)],
) -> TestResult<Response<Incoming>> {
    let tcp = TcpStream::connect(at).await?;
    let tls = TlsConnector::from(tls)
        .connect(ServerName::try_from(SERVER_NAME)?, tcp)
        .await?;
    let (mut sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls)).await?;
    tokio::spawn(connection);
    // A machine passes the client's `host` header on: without one the unit has no host to see.
    let mut request = Request::get(format!("https://{SERVER_NAME}{path}")).header(HOST, "app.test");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }

    let request = request.body(Empty::<Bytes>::new())?;
    Ok(tokio::time::timeout(CALL_LIMIT, sender.send_request(request)).await??)
}
