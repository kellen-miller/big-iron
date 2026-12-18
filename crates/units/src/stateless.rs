//! A WASI 0.2 unit: every request gets a fresh store and instance, so no state survives between
//! requests. A request is held to [`UNIT_DEADLINE`] from its turn and to [`UNIT_MEMORY`] bytes:
//! its guest's work ends at the deadline, whether or not anyone reads its answer. Its store is its
//! own, so the calls its guest makes are the request's, and go with the store.

use std::error::Error;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use bytes::Bytes;
use http_body::{Body, Frame};
use http_body_util::BodyExt;
use tokio::sync::{AcquireError, OwnedSemaphorePermit, Semaphore, oneshot};
use tokio::task::{JoinError, JoinHandle};
use tokio::time::{Instant, Sleep};
use wasmtime::Engine;
use wasmtime_wasi_http::WasiHttpView;
use wasmtime_wasi_http::p2::bindings::ProxyPre;
use wasmtime_wasi_http::p2::bindings::http::types::Scheme;
use wasmtime_wasi_http::p2::body::HyperOutgoingBody;

use crate::calls::{CallHooks, Origin};
use crate::limits::UNIT_CALLS;
use crate::{
    Caller, EpochTicks, Outbound, Queue, UNIT_DEADLINE, UNIT_MEMORY, UnitBody, UnitError,
    UnitState, new_store, request_body_error,
};

/// A compiled WASI 0.2 component, prepared once so that each request only instantiates it.
pub(crate) struct Unit {
    pub(crate) engine: Engine,
    pub(crate) ticks: Arc<EpochTicks>,
    pub(crate) outbound: Arc<dyn Outbound>,
    pub(crate) pre: ProxyPre<UnitState>,
    /// [`UNIT_CONCURRENCY`](crate::UNIT_CONCURRENCY) turns, which capturing the unit takes all of
    /// to freeze it.
    pub(crate) turns: Arc<Semaphore>,
    /// As many permits again, which a request holds from before it waits for a place until it is
    /// done: however many requests a unit has, only these few stand in line for the machine's
    /// places. A capture takes none of them.
    pub(crate) line: Arc<Semaphore>,
}

/// One request's turn at its unit and place among the
/// [`UNIT_CONCURRENCY`](crate::UNIT_CONCURRENCY) places, taken together.
pub(crate) struct Turn {
    unit: Arc<Unit>,
    /// The app the unit is installed under, whose calls the request's are.
    app: String,
    held: Held,
    /// When the turn came; the deadline counts from here.
    started: Instant,
}

impl Unit {
    /// Gives a turn at the unit and one of the machine's `places`, with [`UNIT_DEADLINE`]
    /// counting from now. With [`Queue::Wait`] it waits for both; with
    /// [`Queue::OnlyWhileFrozen`], which [`Units::admit`](crate::Units::admit) gives once the unit
    /// is not frozen, it fails with [`UnitError::Full`] when either is taken.
    ///
    /// A request never waits for one of the two while it holds the other: a capture does not find
    /// a turn taken by a request that has started nothing, and a frozen unit's requests leave the
    /// places to other units.
    pub(crate) async fn admit(
        self: &Arc<Self>,
        app: &str,
        places: &Arc<Semaphore>,
        queue: Queue,
    ) -> Result<Turn, UnitError> {
        let held = match queue {
            Queue::Wait => self.wait_for_turn(places).await?,
            Queue::OnlyWhileFrozen => {
                let free = |semaphore: &Arc<Semaphore>| {
                    Arc::clone(semaphore)
                        .try_acquire_owned()
                        .map_err(|_| UnitError::Full)
                };
                Held {
                    _line: free(&self.line)?,
                    _place: free(places)?,
                    _turn: free(&self.turns)?,
                }
            }
        };

        Ok(Turn {
            unit: Arc::clone(self),
            app: app.to_owned(),
            held,
            started: Instant::now(),
        })
    }

    /// Waits for a place in the unit's line, then for a place and a turn together.
    async fn wait_for_turn(&self, places: &Arc<Semaphore>) -> Result<Held, UnitError> {
        // The semaphores are never closed, so the only way not to get a permit is to wait for one.
        let closed = |error: AcquireError| UnitError::Host(error.to_string());
        let line = Arc::clone(&self.line)
            .acquire_owned()
            .await
            .map_err(closed)?;
        let (turn, place) = loop {
            let place = Arc::clone(places).acquire_owned().await.map_err(closed)?;
            if let Ok(turn) = Arc::clone(&self.turns).try_acquire_owned() {
                break (turn, place);
            }

            // The unit is being captured or is frozen: give the place up, wait until the unit
            // gives turns again and ask anew.
            drop(place);
            drop(self.turns.acquire().await.map_err(closed)?);
        };

        Ok(Held {
            _line: line,
            _turn: turn,
            _place: place,
        })
    }
}

impl Turn {
    /// Hands `request` to a fresh instance of the component. Returns once the guest has produced
    /// status and headers; the body follows as the guest writes it. The request is `hops` calls
    /// deep.
    pub(crate) async fn handle<B>(
        self,
        request: hyper::Request<B>,
        hops: u32,
    ) -> Result<hyper::Response<UnitBody>, UnitError>
    where
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<Box<dyn Error + Send + Sync>>,
    {
        let deadline = self.started + UNIT_DEADLINE;
        let unit = self.unit;
        let caller = Caller {
            app: self.app,
            hops: hops.saturating_add(1),
            deadline,
        };
        let hooks = CallHooks {
            outbound: Arc::clone(&unit.outbound),
            running: Arc::new(Mutex::new(Some(Origin::new(caller)))),
            open: Arc::new(Semaphore::new(UNIT_CALLS)),
        };
        let mut store = new_store(&unit.engine, &unit.ticks, UNIT_MEMORY, hooks);

        let request = request.map(|body| body.map_err(request_body_error));
        let incoming = store
            .data_mut()
            .http()
            .new_incoming_request(Scheme::Http, request)
            .map_err(|error| UnitError::InvalidRequest(format!("{error:#}")))?;
        let (respond, response) = oneshot::channel();
        let outparam = store
            .data_mut()
            .http()
            .new_response_outparam(respond)
            .map_err(|error| UnitError::Host(format!("{error:#}")))?;

        // The task and the response body share the turn and the place, so they free only once the
        // guest has stopped and the body is complete or abandoned.
        let place = Arc::new(self.held);
        let task_place = Arc::clone(&place);
        let work = async move {
            let _place = task_place;
            let proxy = unit.pre.instantiate_async(&mut store).await?;
            // Every memory exists now, so the limiter keeps its records as few as they are.
            store.data_mut().limits.started();
            proxy
                .wasi_http_incoming_handler()
                .call_handle(&mut store, incoming, outparam)
                .await
        };
        // The guest's work ends at the deadline whether or not anyone reads its answer: the store
        // goes with it, and the calls in it.
        let mut guest = Guest {
            task: tokio::spawn(async move {
                match tokio::time::timeout_at(deadline, work).await {
                    Ok(ended) => ended.map_err(|trap| UnitError::Trapped(format!("{trap:#}"))),
                    Err(_) => Err(UnitError::DeadlineExceeded),
                }
            }),
            _place: place,
        };

        let response = match tokio::time::timeout_at(deadline, response).await {
            Ok(Ok(Ok(response))) => response,
            Ok(Ok(Err(code))) => return Err(UnitError::Failed(format!("{code:?}"))),
            // The guest dropped the response without setting it: it trapped or returned early.
            Ok(Err(_)) => {
                return Err(
                    match tokio::time::timeout_at(deadline, &mut guest.task).await {
                        Ok(ended) => guest_failure(ended),
                        Err(_) => UnitError::DeadlineExceeded,
                    },
                );
            }
            Err(_) => return Err(UnitError::DeadlineExceeded),
        };

        let (parts, body) = response.into_parts();
        let body = ResponseBody {
            body,
            deadline: Box::pin(tokio::time::sleep_until(deadline)),
            guest: Some(guest),
            cut: false,
        };
        Ok(hyper::Response::from_parts(parts, body.boxed_unsync()))
    }
}

/// A request's hold on the guest that serves it. Dropping it ends the task that drives the guest,
/// so a finished or abandoned request never leaves a guest running.
struct Guest {
    /// Fails with [`UnitError::DeadlineExceeded`] when the guest is still at work at the deadline.
    task: JoinHandle<Result<(), UnitError>>,
    _place: Arc<Held>,
}

/// What a request holds while its guest runs: its turn at the unit, its place and its spot in the
/// unit's line.
struct Held {
    _line: OwnedSemaphorePermit,
    _turn: OwnedSemaphorePermit,
    _place: OwnedSemaphorePermit,
}

impl Drop for Guest {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Why a guest task ended without delivering a complete response.
fn guest_failure(ended: Result<Result<(), UnitError>, JoinError>) -> UnitError {
    match ended {
        Ok(Ok(())) => UnitError::Abandoned,
        Ok(Err(error)) => error,
        Err(error) => UnitError::Trapped(error.to_string()),
    }
}

/// The guest's response body, cut off with an error at the deadline. It holds the guest until the
/// body ends.
struct ResponseBody {
    body: HyperOutgoingBody,
    deadline: Pin<Box<Sleep>>,
    /// `None` once the body has ended, cleanly or with an error.
    guest: Option<Guest>,
    /// Set when the guest stopped writing before finishing the body.
    cut: bool,
}

impl Body for ResponseBody {
    type Data = Bytes;
    type Error = UnitError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, UnitError>>> {
        let this = self.get_mut();
        let Some(guest) = this.guest.as_mut() else {
            return Poll::Ready(None);
        };

        if this.deadline.as_mut().poll(cx).is_ready() {
            this.guest = None;
            return Poll::Ready(Some(Err(UnitError::DeadlineExceeded)));
        }

        if !this.cut {
            match Pin::new(&mut this.body).poll_frame(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Some(Ok(frame))) => return Poll::Ready(Some(Ok(frame))),
                Poll::Ready(None) => {
                    this.guest = None;
                    return Poll::Ready(None);
                }
                // A trap drops the guest's store, which cuts the body; the task ends at the same
                // moment. Wait for it to learn why.
                Poll::Ready(Some(Err(_))) => this.cut = true,
            }
        }

        match Pin::new(&mut guest.task).poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(ended) => {
                this.guest = None;
                Poll::Ready(Some(Err(guest_failure(ended))))
            }
        }
    }
}
