//! Calls a unit makes: an ordinary outbound `wasi:http` request, which the store's hook hands to
//! the [`Outbound`] the machine supplied when it started the units, after it has removed every
//! header the guest set that begins `x-big-iron-`. What the machine does with it, routing it to
//! another app or refusing it, is the machine's business; this crate only knows who calls.
//!
//! A call belongs to a request of its unit, its [`Origin`]. A stateless unit's store serves one
//! request, so its calls are that request's. A stateful unit's store serves several at once, and
//! what the host can see is which request's task sends a call: every guest task a request starts
//! belongs to the request's task group, the store's task-group hook hears when the store switches
//! into and out of a group (see `stateful::driver`), and the host's half of an outbound request
//! first runs in the group of the guest task that sends it, which is when the hook here is asked
//! to send it. That task need not be the one whose code made the call: a guest's runtime can run
//! work that one request started in the task of another, which woke it (`wstd` does). So:
//!
//! - A call is the request's whose task sends it: it ends with that request, and waits no longer
//!   than that request's deadline.
//! - A call is one hop deeper than the deepest request the store has in flight when it is sent,
//!   not than the request it belongs to. Were it the latter, a guest could make a deep request's
//!   call as a shallow one by having the shallow one wake the work, and call itself with no limit
//!   on depth while it kept one request from outside open.
//!
//! A call is bounded by its origin. It waits for its answer no later than the request's deadline.
//! From the moment it is sent it holds the body the guest sends, which the guest may still be
//! writing, and its place among the store's open calls, of which a store has [`UNIT_CALLS`]; one
//! more call is refused with an error the guest can handle. Once answered it holds the callee's
//! answer body too. The three go together, when the guest drops its answer, read or not, or when
//! the request ends, whichever comes first. Dropping the callee's body ends the callee's write;
//! the callee finishes on its own. When the request ends, a call still waiting stops too: with a
//! timeout if the request had reached its deadline, and otherwise with an error that says the
//! request has ended. A guest that still has an answer after its request ended reads that error
//! from it.
//!
//! A guest may still be writing the body of a call when the call is answered or refused: the
//! callee may answer before it has read it, or not read it at all. A WASI 0.2 guest takes the
//! answer only once it has written the whole body, so once whatever the [`Outbound`] made of the
//! body has gone, the host reads the rest and throws it away, a piece at a time, until the body
//! ends, the request reaches its deadline or the request ends.
//!
//! When a request ends depends on its unit:
//!
//! - A stateless request ends with its store, which goes once the guest has finished and its
//!   answer has been read to the end, when its caller drops the request or its answer body, or at
//!   its deadline, whether or not anyone reads its answer.
//! - A stateful request ends when it leaves flight (see `stateful`): its answer has been handed
//!   over, its body has ended or been dropped, and the guest's task for it has exited, which can
//!   be well after the answer, because work after the answer is still the request's. It ends at
//!   its deadline too, whatever the guest still does, and when its instance ends. An unload ends
//!   no request: those in flight finish, and their calls with them.
//!
//! A caller that drops a stateless unit's request, or its response body, ends it: the task that
//! runs the guest is told to stop, and once it has, which is just after the drop and not at once,
//! the store goes with the request's calls, and the request's turn, place and spot in the unit's
//! line are free again. A stateful unit's request does not end when its caller leaves: its calls
//! go when it ends, as above, and its turn once the guest's task for it has exited.

use std::convert::Infallible;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::task::{Context, Poll};

use bytes::Bytes;
use http_body::{Body, Frame};
use http_body_util::BodyExt;
use hyper::header::HeaderName;
use hyper::http::HeaderMap;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio::time::Instant;
use wasmtime_wasi_http::{RequestOptions, WasiBody, WasiHttpHooks};

use crate::limits::{UNIT_BODY_CHUNK, UNIT_CALLS};
use crate::{UnitBody, UnitError};

/// Every header that begins with this is the machine's: a guest cannot set one on a call, and a
/// request a unit is handed reads its hops from one.
const INTERNAL_PREFIX: &str = "x-big-iron-";
/// How many calls deep the request is: 0 for a request from outside, one more for each call.
const HOPS_HEADER: &str = "x-big-iron-hops";
/// What a call still waiting, or its open answer body, fails with once its request has ended; a
/// call still waiting when its request reached its deadline times out instead.
const ENDED: &str = "the request that made the call has ended";

/// Who makes a call: the app whose unit makes it, how many calls deep the call is, one more than
/// the deepest request its store has in flight, and when the time runs out of the request the
/// call belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub app: String,
    pub hops: u32,
    pub deadline: Instant,
}

/// Why the machine did not deliver a call. The guest sees it as a `wasi:http` error code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum OutboundRefusal {
    /// The call may not be made: it names no app this machine routes to, or goes too deep.
    #[error("the call is denied")]
    Denied,
    /// The call could not be delivered.
    #[error("the callee cannot be reached")]
    Unreachable,
    /// No answer came before the caller's deadline.
    #[error("no answer came in time")]
    TimedOut,
}

impl OutboundRefusal {
    fn error_code(self) -> wasmtime_wasi_http::Error {
        match self {
            OutboundRefusal::Denied => wasmtime_wasi_http::Error::HttpRequestDenied,
            OutboundRefusal::Unreachable => wasmtime_wasi_http::Error::DestinationUnavailable,
            OutboundRefusal::TimedOut => wasmtime_wasi_http::Error::HttpResponseTimeout,
        }
    }
}

/// The answer to a call, as it arrives: the response's status and headers, with its body
/// streaming behind them.
pub type OutboundReply =
    Pin<Box<dyn Future<Output = Result<hyper::Response<UnitBody>, OutboundRefusal>> + Send>>;

/// Where the calls of units go. The machine supplies the one implementation, which routes a call
/// to the app it names; it lives outside this crate because this crate cannot depend on the
/// machine's transport.
pub trait Outbound: Send + Sync + 'static {
    /// Delivers `request`, made by `from`, and answers with the callee's response. The request's
    /// target is the absolute URI the guest gave, and it carries no header that begins
    /// `x-big-iron-`. Nothing should happen until the reply is polled; dropping it gives the call
    /// up.
    fn call(&self, from: &Caller, request: hyper::Request<UnitBody>) -> OutboundReply;
}

/// How many calls deep the request is, from its `x-big-iron-hops` header: 0 without one.
pub(crate) fn hops(headers: &HeaderMap) -> Result<u32, UnitError> {
    let Some(value) = headers.get(HOPS_HEADER) else {
        return Ok(0);
    };
    value
        .to_str()
        .ok()
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| UnitError::InvalidRequest(format!("{HOPS_HEADER} is not a number")))
}

/// The request a call is made from, and what its calls hold until it ends.
pub(crate) struct Origin {
    caller: Caller,
    /// Has no permits; closed when the request ends, which stops its calls still waiting.
    ended: Semaphore,
    /// Set when the request ends, before `ended` is closed: whether it had reached its deadline.
    late: OnceLock<bool>,
    /// What the request's answered calls hold, until the guest drops their answers.
    calls: Mutex<Vec<CallSlot>>,
}

/// What an answered call holds, shared by the guest's [`AnswerBody`] and the call's [`Origin`]:
/// `None` once either has released it.
type CallSlot = Arc<Mutex<Option<CallParts>>>;

/// What an answered call holds, released together.
struct CallParts {
    /// The callee's answer body: `None` once the guest has read it to its end, or it failed.
    answer: Option<UnitBody>,
    /// The body of the call's request, which the guest may still be writing.
    _sent: SentSlot,
    /// The call's place among the store's open calls.
    _open: OwnedSemaphorePermit,
}

impl Origin {
    pub(crate) fn new(caller: Caller) -> Arc<Origin> {
        Arc::new(Origin {
            caller,
            ended: Semaphore::new(0),
            late: OnceLock::new(),
            calls: Mutex::new(Vec::new()),
        })
    }

    /// Ends the request's calls: those still waiting stop, and what the answered ones hold is
    /// dropped. Dropping a callee's answer body can lock the `requests` of the callee's unit, so
    /// this must not run while any unit's `requests` lock is held (see `stateful::Unit`).
    pub(crate) fn end(&self) {
        // The first end tells when the request ended.
        self.late
            .get_or_init(|| Instant::now() >= self.caller.deadline);
        self.ended.close();
        let calls = std::mem::take(&mut *self.calls.lock().unwrap_or_else(PoisonError::into_inner));
        for call in &calls {
            release(call);
        }
    }

    /// Keeps `parts` until the guest drops its answer or the request ends. Hands them back when it
    /// has ended already.
    fn hold(&self, parts: CallParts) -> Result<CallSlot, CallParts> {
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        if self.ended.is_closed() {
            return Err(parts);
        }

        // Forgets the calls the guest has let go of, which only this list still refers to.
        calls.retain(|call| Arc::strong_count(call) > 1);
        let call = Arc::new(Mutex::new(Some(parts)));
        calls.push(Arc::clone(&call));
        Ok(call)
    }

    /// What a call fails with once the request has ended: a timeout when the request had reached
    /// its deadline.
    fn ended_error(&self) -> wasmtime_wasi_http::Error {
        if self.late.get() == Some(&true) {
            wasmtime_wasi_http::Error::HttpResponseTimeout
        } else {
            wasmtime_wasi_http::Error::InternalError(Some(ENDED.to_owned()))
        }
    }
}

/// Drops what `call` holds, if it still holds it, once its lock is released: dropping the callee's
/// answer body can take other locks, its unit's `requests` among them.
fn release(call: &CallSlot) {
    let parts = call.lock().unwrap_or_else(PoisonError::into_inner).take();
    drop(parts);
}

/// What a store's calls are sent as, shared by the store's `wasi:http` hooks and whoever tells
/// them which requests the store runs.
pub(crate) type Running = Arc<Mutex<Sending>>;

/// The request whose task a store runs now, and the hops a call sent now is given.
pub(crate) struct Sending {
    /// A stateless unit's store has the one request it serves from the start; a stateful unit's
    /// has one only while a request's task runs.
    pub(crate) origin: Option<Arc<Origin>>,
    /// One more than the hops of the deepest request the store has in flight.
    pub(crate) hops: u32,
}

impl Sending {
    /// A store that runs `origin` and no other request: a stateless unit's.
    pub(crate) fn only(origin: Arc<Origin>) -> Running {
        let hops = origin.caller.hops;
        Arc::new(Mutex::new(Sending {
            origin: Some(origin),
            hops,
        }))
    }

    /// A store that runs no request yet: a stateful unit's, before its first.
    pub(crate) fn none() -> Running {
        Arc::new(Mutex::new(Sending {
            origin: None,
            hops: 0,
        }))
    }

    /// Takes the hops of calls from `in_flight`, the requests the store has in flight.
    pub(crate) fn deepest<'a>(&mut self, in_flight: impl Iterator<Item = &'a Arc<Origin>>) {
        self.hops = in_flight
            .map(|origin| origin.caller.hops)
            .max()
            .unwrap_or(0);
    }
}

/// The `wasi:http` hooks of a store: an outbound request is a call, which goes to the machine's
/// [`Outbound`]. Bodies the guest writes are cut into pieces of at most [`UNIT_BODY_CHUNK`].
pub(crate) struct CallHooks {
    pub(crate) outbound: Arc<dyn Outbound>,
    pub(crate) running: Running,
    /// [`UNIT_CALLS`] permits, of which a call holds one until the guest drops its answer or the
    /// request ends. A stateful unit has one set for all its instances; a stateless one a set per
    /// request.
    pub(crate) open: Arc<Semaphore>,
}

type Completion = Box<dyn Future<Output = Result<(), wasmtime_wasi_http::Error>> + Send>;
type Sent = Box<
    dyn Future<Output = Result<(hyper::Response<WasiBody>, Completion), wasmtime_wasi_http::Error>>
        + Send,
>;

impl WasiHttpHooks for CallHooks {
    fn send_request(
        &mut self,
        mut request: hyper::Request<WasiBody>,
        _options: Option<RequestOptions>,
        _done: Completion,
    ) -> Sent {
        let internal: Vec<HeaderName> = request
            .headers()
            .keys()
            .filter(|name| name.as_str().starts_with(INTERNAL_PREFIX))
            .cloned()
            .collect();
        for name in internal {
            request.headers_mut().remove(name);
        }

        // Guest code that runs for no request, such as its start, makes no call.
        let (origin, hops) = {
            let sending = self.running.lock().unwrap_or_else(PoisonError::into_inner);
            (sending.origin.clone(), sending.hops)
        };
        let Some(origin) = origin else {
            return Box::new(async { Err(wasmtime_wasi_http::Error::HttpRequestDenied) });
        };
        let Ok(open) = Arc::clone(&self.open).try_acquire_owned() else {
            return Box::new(async {
                Err(wasmtime_wasi_http::Error::InternalError(Some(format!(
                    "the unit has {UNIT_CALLS} calls open, as many as it may"
                ))))
            });
        };

        let (head, body) = request.into_parts();
        let sent: SentSlot = Arc::new(Mutex::new(Some(body)));
        let (reading, let_go) = oneshot::channel();
        let body = SentBody {
            sent: Arc::clone(&sent),
            _reading: reading,
        }
        .boxed_unsync();
        let caller = Caller {
            hops,
            ..origin.caller.clone()
        };
        // The machine starts routing the call once this is polled.
        let reply = self
            .outbound
            .call(&caller, hyper::Request::from_parts(head, body));
        Box::new(async move {
            let deadline = origin.caller.deadline;
            // The `Outbound`'s future goes once this ends, and with it whatever of the call's
            // request it kept.
            let answered = tokio::select! {
                biased;
                // `ended` has no permits, so waiting for one ends only when it is closed.
                _ = origin.ended.acquire() => return Err(origin.ended_error()),
                answered = tokio::time::timeout_at(deadline, reply) => {
                    answered.unwrap_or(Err(OutboundRefusal::TimedOut))
                }
            };

            // What the guest still sends once the `Outbound` lets go of the body is read and
            // thrown away, by a task of its own, so that the guest's write completes: a WASI 0.2
            // guest takes its answer, or a refusal, only once it has sent the whole request.
            let discarding =
                tokio::spawn(discard_rest(Arc::clone(&sent), let_go, Arc::clone(&origin)));
            let response = match answered {
                Ok(response) => response,
                Err(refusal) => {
                    // A guest whose write fails sees that, not the refusal.
                    drop(discarding.await);
                    return Err(refusal.error_code());
                }
            };
            let (head, answer) = response.into_parts();
            let parts = CallParts {
                answer: Some(answer),
                _sent: sent,
                _open: open,
            };
            // A request that has ended keeps nothing of the call: it goes with the error.
            let call = origin.hold(parts).map_err(|_unheld| origin.ended_error())?;
            let body = AnswerBody { call }.boxed_unsync();
            let done: Completion = Box::new(async { Ok(()) });
            Ok((hyper::Response::from_parts(head, body), done))
        })
    }

    fn p2_outgoing_body_chunk_size(&mut self) -> usize {
        UNIT_BODY_CHUNK
    }

    fn p3_outgoing_body_chunk_size(&mut self) -> usize {
        UNIT_BODY_CHUNK
    }
}

/// The body of a call's request as the guest writes it. The guest's writes fail once the body is
/// dropped, so the store's hook shares it with the [`Outbound`]: the guest sees a refusal or an
/// answer, not a broken write, even when the callee never reads what it sent.
type SentSlot = Arc<Mutex<Option<WasiBody>>>;

/// The body of a call's request as the [`Outbound`] reads it.
struct SentBody {
    sent: SentSlot,
    /// Goes with this reader, which tells the hook that it may read what is left: never two
    /// readers of one body at once.
    _reading: oneshot::Sender<Infallible>,
}

impl Body for SentBody {
    type Data = Bytes;
    type Error = UnitError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, UnitError>>> {
        poll_sent(&self.sent, cx).map_err(|error| UnitError::Failed(error.to_string()))
    }
}

/// The next piece of the body in `sent`; its end once nothing holds it any more.
fn poll_sent(
    sent: &SentSlot,
    cx: &mut Context<'_>,
) -> Poll<Option<Result<Frame<Bytes>, wasmtime_wasi_http::Error>>> {
    match sent.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
        Some(body) => Pin::new(body).poll_frame(cx),
        None => Poll::Ready(None),
    }
}

/// Once `let_go` says that the [`Outbound`]'s reader is gone, reads what is left of the body in
/// `sent` and throws it away, until it ends or fails, and drops it: no later than the deadline of
/// the request `origin`, and no later than the request's end. It holds no more of the body than
/// the piece it reads.
async fn discard_rest(sent: SentSlot, let_go: oneshot::Receiver<Infallible>, origin: Arc<Origin>) {
    let discarding = async {
        // Nothing is ever sent: this ends, with an error, once the reader drops the sender.
        drop(let_go.await);
        while let Some(Ok(_)) = std::future::poll_fn(|cx| poll_sent(&sent, cx)).await {}
    };
    tokio::select! {
        // `ended` has no permits, so waiting for one ends only when it is closed.
        _ = origin.ended.acquire() => {}
        _ = tokio::time::timeout_at(origin.caller.deadline, discarding) => {}
    }

    drop(sent.lock().unwrap_or_else(PoisonError::into_inner).take());
}

/// The body of a call's answer as the guest reads it. It ends with an error once the request that
/// made the call has ended. Dropping it releases what the call holds.
struct AnswerBody {
    call: CallSlot,
}

impl Body for AnswerBody {
    type Data = Bytes;
    type Error = wasmtime_wasi_http::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, wasmtime_wasi_http::Error>>> {
        let mut call = self.call.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(parts) = call.as_mut() else {
            return Poll::Ready(Some(Err(wasmtime_wasi_http::Error::InternalError(Some(
                ENDED.to_owned(),
            )))));
        };
        let Some(answer) = parts.answer.as_mut() else {
            return Poll::Ready(None);
        };
        let polled = Pin::new(answer)
            .poll_frame(cx)
            .map_err(|error| wasmtime_wasi_http::Error::InternalError(Some(error.to_string())));
        if matches!(polled, Poll::Ready(None | Some(Err(_)))) {
            // What is left of the answer goes now, not when the guest drops its handle, and once
            // the lock is released (see `release`).
            let finished = parts.answer.take();
            drop(call);
            drop(finished);
        }

        polled
    }
}

impl Drop for AnswerBody {
    fn drop(&mut self) {
        release(&self.call);
    }
}
