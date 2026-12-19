//! One HTTP/1.1 connection to an app's port, held by a test for longer than one quick answer: a
//! client that keeps sending on it, and a client that reads a large answer slowly.

use std::net::SocketAddr;
use std::time::Duration;

use http_body_util::{BodyExt, Empty};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1::SendRequest;
use hyper::header::{CONNECTION, HOST};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::TcpSocket;
use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::app_reply::Reply;
use crate::app_requests::REQUEST_LIMIT;
use crate::formation::TestResult;

/// The receive buffer of a slow reader: small, so the machine cannot hand its kernel the whole
/// answer at once.
const SLOW_RECEIVE_BUFFER: u32 = 64 * 1024;
/// How fast a slow reader reads once it is slow, in bytes a second: so slowly that the few dozen
/// KiB the machine's HTTP connection buffers take far longer to be written than a machine takes
/// to stop.
const SLOW_RATE: u64 = 256 * 1024;
/// How long a slow reader may take for the whole answer.
const SLOW_LIMIT: Duration = Duration::from_secs(60);

/// What a client that kept sending on one connection got.
#[derive(Debug, Default)]
pub(crate) struct Kept {
    /// Requests answered 200, whole.
    pub(crate) answered: u32,
    /// Requests answered 503 with `retry-after`, whole.
    pub(crate) refused: u32,
}

/// What a slow reader got.
#[derive(Debug)]
pub(crate) struct ReadSlowly {
    pub(crate) status: StatusCode,
    /// The bytes of the body, all read without an error.
    pub(crate) bytes: usize,
}

/// A connection to the app's port at `entrance`, with a receive buffer of `receive_buffer` bytes
/// if one is given, and the task that drives it.
async fn connect(
    entrance: SocketAddr,
    receive_buffer: Option<u32>,
) -> TestResult<SendRequest<Empty<Bytes>>> {
    let socket = TcpSocket::new_v4()?;
    if let Some(size) = receive_buffer {
        socket.set_recv_buffer_size(size)?;
    }

    let tcp = socket.connect(entrance).await?;
    let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tcp)).await?;
    // Ends when the machine closes the connection or the sender is dropped.
    tokio::spawn(connection);
    Ok(sender)
}

/// `GET path`, for the app.
fn get(path: &str) -> TestResult<Request<Empty<Bytes>>> {
    Ok(Request::get(path)
        .header(HOST, "app.test")
        .body(Empty::new())?)
}

/// Sends `GET path` on one connection to the app's port at `entrance`, one request after another,
/// until the machine closes the connection. Every request sent must be answered whole: 200, or 503
/// with `retry-after`. The connection may end only after an answer that says `connection: close`,
/// or while no request is on it, in which case the next one is never sent. Anything else is a
/// request cut off, and an error.
pub(crate) async fn keep_sending(entrance: SocketAddr, path: &str) -> TestResult<Kept> {
    let mut sender = connect(entrance, None).await?;
    let mut kept = Kept::default();
    loop {
        // Closed while idle: nothing was sent.
        if sender.ready().await.is_err() {
            return Ok(kept);
        }

        let response = match sender.send_request(get(path)?).await {
            Ok(response) => response,
            Err(error) if error.is_canceled() => return Ok(kept),
            Err(error) => return Err(format!("a request was cut off: {error} {kept:?}").into()),
        };
        let closing = response
            .headers()
            .get(CONNECTION)
            .is_some_and(|value| value == "close");
        let reply = Reply::read(response, REQUEST_LIMIT)
            .await
            .map_err(|error| format!("an answer was cut off: {error} {kept:?}"))?;
        match reply.status {
            StatusCode::OK => kept.answered += 1,
            StatusCode::SERVICE_UNAVAILABLE if reply.retry_after => kept.refused += 1,
            _ => return Err(format!("an answer that is neither: {reply:?}").into()),
        }

        if closing {
            return Ok(kept);
        }
    }
}

/// `GET path` at the app's port at `entrance`, through a small receive buffer, reading the first
/// `fast` bytes of the body as they come and the rest at about [`SLOW_RATE`]. `headed` is sent
/// once the answer's head has arrived.
pub(crate) async fn read_slowly(
    entrance: SocketAddr,
    path: &str,
    fast: usize,
    headed: oneshot::Sender<()>,
) -> TestResult<ReadSlowly> {
    let mut sender = connect(entrance, Some(SLOW_RECEIVE_BUFFER)).await?;
    let response = tokio::time::timeout(REQUEST_LIMIT, sender.send_request(get(path)?)).await??;
    let status = response.status();
    // The test may have stopped waiting; the read goes on.
    let _told = headed.send(());

    let deadline = Instant::now() + SLOW_LIMIT;
    let mut body: Incoming = response.into_body();
    let mut bytes = 0;
    while let Some(frame) = tokio::time::timeout_at(deadline, body.frame()).await? {
        let Ok(data) = frame?.into_data() else {
            continue;
        };
        bytes += data.len();
        if bytes <= fast {
            continue;
        }

        let micros = u64::try_from(data.len())? * 1_000_000 / SLOW_RATE;
        tokio::time::sleep(Duration::from_micros(micros)).await;
    }

    Ok(ReadSlowly { status, bytes })
}
