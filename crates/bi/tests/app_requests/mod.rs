//! Plain HTTP/1.1 requests to an app's port, as the tests of apps send them: one request on a
//! fresh connection, and asking again until an app gives the answer a test waits for.

use std::error::Error;
use std::net::SocketAddr;
use std::time::Duration;

use http_body_util::Empty;
use hyper::body::{Body, Bytes, Incoming};
use hyper::header::HOST;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio::time::Instant;

use crate::app_reply::Reply;
use crate::formation::TestResult;

/// How long an app may take to answer 200 after it is deployed or redeployed.
pub(crate) const ANSWERS_WITHIN: Duration = Duration::from_secs(60);
/// The longest one request may take, from connecting to the end of the body.
pub(crate) const REQUEST_LIMIT: Duration = Duration::from_secs(40);
pub(crate) const POLL: Duration = Duration::from_millis(200);

/// Sends `request` on a fresh HTTP/1.1 connection to `address` and returns the response once its
/// status and headers have arrived.
pub(crate) async fn send<B>(
    address: SocketAddr,
    request: Request<B>,
) -> TestResult<Response<Incoming>>
where
    B: Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let tcp = TcpStream::connect(address).await?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tcp)).await?;
    // Drives the connection until the answer is read and the sender is dropped.
    tokio::spawn(connection);
    Ok(tokio::time::timeout(REQUEST_LIMIT, sender.send_request(request)).await??)
}

/// `GET path` on the app port at `address`.
pub(crate) async fn get(address: SocketAddr, path: &str) -> TestResult<Reply> {
    let request = Request::get(path)
        .header(HOST, "app.test")
        .body(Empty::<Bytes>::new())?;
    Reply::read(send(address, request).await?, REQUEST_LIMIT).await
}

/// Asks `GET path` at `address` until the answer passes `check`, for at most a minute. Failed
/// requests count as answers that do not pass.
pub(crate) async fn wait_for(
    address: SocketAddr,
    path: &str,
    what: &str,
    check: impl Fn(&Reply) -> bool,
) -> TestResult<Reply> {
    let deadline = Instant::now() + ANSWERS_WITHIN;
    loop {
        let last = match get(address, path).await {
            Ok(reply) if check(&reply) => return Ok(reply),
            Ok(reply) => format!("{reply:?}"),
            Err(error) => error.to_string(),
        };
        if Instant::now() >= deadline {
            return Err(format!("{address}{path} did not answer {what}; last: {last}").into());
        }

        tokio::time::sleep(POLL).await;
    }
}

/// Asks `GET path` at `address` until the app answers 200: a unit that is still starting is not
/// a failure.
pub(crate) async fn wait_ok(address: SocketAddr, path: &str) -> TestResult<Reply> {
    wait_for(address, path, "200", |reply| reply.status == StatusCode::OK).await
}
