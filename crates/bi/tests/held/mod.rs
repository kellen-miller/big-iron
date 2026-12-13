//! A request that stays in the counter app's unit for as long as a test says: `POST /hold` with a
//! body the test has not ended. The app answers it, and counts, once the body ends. A unit gives a
//! request at most 30 s, so a test ends it within that.

use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};

use hyper::body::{Body, Bytes, Frame, Incoming};
use hyper::header::HOST;
use hyper::{Request, Response};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::app_reply::Reply;
use crate::app_requests::{REQUEST_LIMIT, send, wait_for};
use crate::formation::TestResult;

/// A request body that has no bytes and ends when its sender is dropped.
pub(crate) struct Unended(mpsc::Receiver<Infallible>);

impl Body for Unended {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        self.0
            .poll_recv(context)
            .map(|sent| sent.map(|never| match never {}))
    }
}

/// A held request, on its way.
pub(crate) struct Held {
    /// Dropping it ends the request's body.
    end: mpsc::Sender<Infallible>,
    reply: JoinHandle<TestResult<Reply>>,
}

impl Held {
    /// Sends the request with `send`, which is given its body.
    pub(crate) fn sent<F>(send: impl FnOnce(Unended) -> F) -> Held
    where
        F: Future<Output = TestResult<Response<Incoming>>> + Send + 'static,
    {
        let (end, body) = mpsc::channel(1);
        let answer = send(Unended(body));
        let reply = tokio::spawn(async move { Reply::read(answer.await?, REQUEST_LIMIT).await });
        Held { end, reply }
    }

    /// Sends the request to the app port at `entrance`.
    pub(crate) fn begin(entrance: SocketAddr) -> Held {
        Held::sent(|body| async move {
            let request = Request::post("/hold").header(HOST, "app.test").body(body)?;
            send(entrance, request).await
        })
    }

    /// [`Held::begin`], returning once the unit has the request.
    pub(crate) async fn start(entrance: SocketAddr) -> TestResult<Held> {
        let held = Held::begin(entrance);
        in_the_unit(entrance).await?;
        Ok(held)
    }

    /// Ends the request's body and returns the answer.
    pub(crate) async fn release(self) -> TestResult<Reply> {
        drop(self.end);
        self.reply.await?
    }
}

/// Waits until the unit reached at `entrance` has been handed a held request.
pub(crate) async fn in_the_unit(entrance: SocketAddr) -> TestResult {
    wait_for(entrance, "/history", "with the held request", |reply| {
        reply.body.contains("/hold")
    })
    .await?;
    Ok(())
}
