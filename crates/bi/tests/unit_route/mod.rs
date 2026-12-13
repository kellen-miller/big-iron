//! One call on a machine's `/unit/` route, which only machines may make: a request over HTTP/2
//! with mutual TLS, to the mainframe's port.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use big_iron_identity::SERVER_NAME;
use http_body_util::Empty;
use hyper::body::{Body, Bytes, Incoming};
use hyper::header::{HOST, HeaderValue};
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
    let mut request = Request::get(path);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }

    send(tls, at, request.body(Empty::<Bytes>::new())?).await
}

/// [`get`] for any request, whose URI is the path on the machine.
pub(crate) async fn send<B>(
    tls: Arc<ClientConfig>,
    at: SocketAddr,
    mut request: Request<B>,
) -> TestResult<Response<Incoming>>
where
    B: Body<Data = Bytes> + Send + Unpin + 'static,
    B::Error: std::error::Error + Send + Sync,
{
    let tcp = TcpStream::connect(at).await?;
    let tls = TlsConnector::from(tls)
        .connect(ServerName::try_from(SERVER_NAME)?, tcp)
        .await?;
    let (mut sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls)).await?;
    tokio::spawn(connection);
    *request.uri_mut() = format!("https://{SERVER_NAME}{}", request.uri()).parse()?;
    // A machine passes the client's `host` header on: without one the unit has no host to see.
    request
        .headers_mut()
        .entry(HOST)
        .or_insert(HeaderValue::from_static("app.test"));
    Ok(tokio::time::timeout(CALL_LIMIT, sender.send_request(request)).await??)
}
