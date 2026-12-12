//! A WASI 0.3 unit: one long-lived instance that serves several requests at once and keeps its
//! state between them. Two tasks serve it, both started by [`Units::load`](crate::Units::load):
//!
//! - [`drive`], the driver, owns the store. It takes requests from the unit's queue and runs them
//!   side by side inside `Store::run_concurrent`.
//! - [`supervise`], the supervisor, runs outside the store loop, because nothing inside it can be
//!   relied on while a guest computes: timers there do not fire and a guest cannot be cancelled.
//!   It ends a request's wait for its caller at [`UNIT_DEADLINE`], and when a request is still
//!   running [`STUCK_GRACE`] later it ends the driver task and starts a fresh instance. It also
//!   starts a fresh instance when the driver ends by itself: a trap, a panic or the memory cap
//!   kills the store, and every request in it.
//!
//! A request is in flight from the moment its turn is given until the guest's work on it has ended:
//! the guest has answered and its response body has ended or been dropped, whether or not the
//! caller is still there. The unit keeps that in [`Requests`], which the callers, the driver and
//! the supervisor share; the store is never consulted. A guest keeps no task of its own beyond its
//! handler (its runtime traps if it tries), so the answer and its body are all of a request's
//! work.
//!
//! The response body is the one part of a request that its caller can keep alive, by not reading
//! it: the HTTP server polls a body only while it can write to the connection. So at
//! [`UNIT_DEADLINE`] the supervisor ends the body itself. It empties the [`BodySlot`] that
//! [`GuestBody`] reads from, which drops the guest's stream: the guest's write fails, its task
//! ends, and the request leaves flight. A caller that reads on finds the deadline error.

use std::collections::BTreeMap;
use std::error::Error;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};

use bytes::Bytes;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use http_body::{Body, Frame};
use http_body_util::BodyExt;
use hyper::header::{HOST, HeaderValue};
use tokio::sync::{Notify, OnceCell, OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use wasmtime::component::{Accessor, Instance, Linker};
use wasmtime::{AsContextMut, Engine, Store};
use wasmtime_wasi_http::WasiBody;
use wasmtime_wasi_http::WasiHttpView;
use wasmtime_wasi_http::handler::{Prepared, Proxy};
use wasmtime_wasi_http::p3::bindings::{Service, ServicePre};

use crate::snapshot::capture_instance;
use crate::{
    CaptureError, Compiled, EpochTicks, Restart, RestartReason, STATEFUL_MEMORY, STATEFUL_TURNS,
    STUCK_GRACE, UNIT_DEADLINE, UnitBody, UnitError, UnitState, compile_blocking, new_store,
    request_body_error,
};

/// The restart feed, shared with [`Units`](crate::Units). Whoever asked for the feed last gets it.
pub(crate) type Feed = Arc<Mutex<mpsc::UnboundedSender<(String, Restart)>>>;

/// A stateful component compiled and linked, from which instances start.
pub(crate) struct Build {
    pub(crate) pre: ServicePre<UnitState>,
    /// The bytes Wizer instrumented the component from, when it did, or why it could not. A unit
    /// whose component Wizer refused runs the original and cannot be captured.
    pub(crate) movable: Result<Arc<[u8]>, String>,
}

/// A fresh instance, before its driver takes it over.
pub(crate) struct Started {
    store: Store<UnitState>,
    service: Service,
    /// The instance behind `service`, which capturing it reads.
    instance: Instance,
    movable: Result<Arc<[u8]>, String>,
    /// Entries the store's resource table held once the instance had started. A guest that holds
    /// a handle to a resource of the host later has more, which a snapshot cannot carry.
    handles: usize,
    /// How many instances the unit had started by now, this one included.
    number: u64,
}

/// What the driver is asked to do, in order with the requests.
enum Work {
    Serve(Job),
    /// Captures the instance, now that every turn is taken and nothing is in flight. Only the
    /// instance numbered `instance` is captured: a later one, which a restart started in
    /// between, has lost the state the caller means.
    Capture {
        instance: u64,
        reply: oneshot::Sender<Result<Vec<u8>, CaptureError>>,
    },
}

/// One WASI 0.3 component and the instance serving it.
pub(crate) struct Unit {
    app: String,
    engine: Engine,
    linker: Linker<UnitState>,
    ticks: Arc<EpochTicks>,
    /// The component the unit was deployed from, which every restart starts from.
    deployed: Arc<[u8]>,
    /// The deployed component, compiled. Ready from the start for a unit that was loaded; a unit
    /// that was restored from a snapshot starts from that instead, and compiles this when it
    /// first restarts, which most never do.
    fresh: OnceCell<Arc<Build>>,
    /// How many instances the unit has started.
    started: AtomicU64,
    /// Closed when the component is unloaded or replaced.
    gone: Arc<Semaphore>,
    /// [`STATEFUL_TURNS`] turns. A turn is held until the request has left [`Requests`]. Taking
    /// them all freezes the unit.
    pub(crate) turns: Arc<Semaphore>,
    requests: Mutex<Requests>,
    /// Wakes the supervisor when what it waits for may have changed.
    changed: Notify,
    /// Requests whose turn has come, and orders to capture, for the driver. One queue serves
    /// every instance the unit has over its life, so a request that arrives while the unit
    /// restarts waits for the new one.
    jobs: mpsc::UnboundedSender<Work>,
    queue: tokio::sync::Mutex<mpsc::UnboundedReceiver<Work>>,
    /// Why the unit could not start again, once it could not.
    dead: Mutex<Option<String>>,
    feed: Feed,
}

/// The requests in flight, by id. Ids grow with time, so the oldest comes first.
#[derive(Default)]
struct Requests {
    next: u64,
    by_id: BTreeMap<u64, InFlight>,
}

/// One request in flight.
struct InFlight {
    /// When its turn was given; its deadline counts from here.
    turn: Instant,
    _permit: OwnedSemaphorePermit,
    /// Whether the guest's handler is still running.
    answering: bool,
    /// The response body, until it has ended, been dropped or been cut off at the deadline.
    body: Option<BodySlot>,
    /// Where the supervisor sends the error that ends the request for its caller, once.
    fail: Option<oneshot::Sender<UnitError>>,
}

/// A request waiting for the driver.
struct Job {
    id: u64,
    request: hyper::Request<WasiBody>,
    respond: oneshot::Sender<Result<Answer, UnitError>>,
}

/// The guest's response body, shared by the caller's [`GuestBody`] and the request's [`InFlight`]
/// so that the supervisor can drop it at the deadline. `None` once it has been dropped.
type BodySlot = Arc<Mutex<Option<WasiBody>>>;

/// The guest's answer to a request: its head, and the body with the hold that keeps the request in
/// flight until the body has ended or been dropped.
struct Answer {
    response: hyper::Response<BodySlot>,
    hold: BodyHold,
}

/// The response body's share in keeping a request in flight.
struct BodyHold {
    unit: Arc<Unit>,
    id: u64,
}

impl Drop for BodyHold {
    fn drop(&mut self) {
        self.unit.update(self.id, |request| request.body = None);
    }
}

/// A turn given and not yet used. Dropping it unused gives the turn back.
struct Registered {
    unit: Arc<Unit>,
    id: u64,
    unused: bool,
}

impl Registered {
    /// Uses the turn: the request now belongs to the driver, which gives the turn back.
    fn use_turn(mut self) -> u64 {
        self.unused = false;
        self.id
    }
}

impl Drop for Registered {
    fn drop(&mut self) {
        if self.unused {
            self.unit.forget(self.id);
        }
    }
}

/// A request's turn on a stateful unit.
pub(crate) struct Turn {
    registered: Registered,
    /// Receives the error that ends the request for its caller.
    fail: oneshot::Receiver<UnitError>,
}

impl Unit {
    /// A unit with no instance yet. `fresh` is the deployed component compiled, if it is at hand.
    pub(crate) fn new(
        app: &str,
        linker: Linker<UnitState>,
        ticks: Arc<EpochTicks>,
        deployed: Arc<[u8]>,
        fresh: Option<Arc<Build>>,
        gone: Arc<Semaphore>,
        feed: Feed,
    ) -> Unit {
        let (jobs, queue) = mpsc::unbounded_channel();
        Unit {
            app: app.to_owned(),
            engine: linker.engine().clone(),
            linker,
            ticks,
            deployed,
            fresh: OnceCell::new_with(fresh),
            started: AtomicU64::new(0),
            gone,
            turns: Arc::new(Semaphore::new(STATEFUL_TURNS)),
            requests: Mutex::new(Requests::default()),
            changed: Notify::new(),
            jobs,
            queue: tokio::sync::Mutex::new(queue),
            dead: Mutex::new(None),
            feed,
        }
    }

    /// A fresh store with a fresh instance of `build` in it.
    pub(crate) async fn instantiate(&self, build: &Build) -> Result<Started, UnitError> {
        let invalid = |error: wasmtime::Error| UnitError::InvalidComponent(format!("{error:#}"));
        let mut store = new_store(&self.engine, &self.ticks, STATEFUL_MEMORY);
        let instance = build
            .pre
            .instance_pre()
            .instantiate_async(&mut store)
            .await
            .map_err(invalid)?;
        let service = Service::new(&mut store, &instance).map_err(invalid)?;
        store.data_mut().limits.started();
        let handles = store.data().table.len();
        Ok(Started {
            store,
            service,
            instance,
            movable: build.movable.clone(),
            handles,
            number: self.started.fetch_add(1, Ordering::SeqCst) + 1,
        })
    }

    /// A fresh instance of the deployed component, which is compiled first if that has not
    /// happened yet.
    async fn start_fresh(&self) -> Result<Started, UnitError> {
        let build = self
            .fresh
            .get_or_try_init(|| async {
                let compiled = compile_blocking(&self.engine, &self.linker, &self.deployed).await?;
                match compiled {
                    Compiled::Stateful(build) => Ok(Arc::new(build)),
                    Compiled::Stateless(_) => Err(UnitError::InvalidComponent(
                        "the deployed component is not stateful".to_owned(),
                    )),
                }
            })
            .await?;
        self.instantiate(build).await
    }

    /// Captures the instance, which the driver does once every turn is taken: the caller holds
    /// them all, so nothing is in flight and nothing new starts.
    pub(crate) async fn capture(&self) -> Result<Vec<u8>, CaptureError> {
        self.refuse_if_dead()
            .map_err(|error| CaptureError::Host(error.to_string()))?;
        let (reply, captured) = oneshot::channel();
        let instance = self.started.load(Ordering::SeqCst);
        self.jobs
            .send(Work::Capture { instance, reply })
            .map_err(|_| CaptureError::NotLoaded)?;
        tokio::select! {
            captured = captured => captured.unwrap_or_else(|_| {
                Err(CaptureError::Host("the instance ended while it was captured".to_owned()))
            }),
            // Closed when the unit is unloaded, which ends its driver.
            _ = self.gone.acquire() => Err(CaptureError::NotLoaded),
        }
    }

    /// Waits for a turn and gives it, with [`UNIT_DEADLINE`] counting from now.
    pub(crate) async fn admit(self: &Arc<Self>) -> Result<Turn, UnitError> {
        self.refuse_if_dead()?;

        // The semaphore is never closed, so the only way not to get a turn is to wait for one.
        let permit = Arc::clone(&self.turns)
            .acquire_owned()
            .await
            .map_err(|error| UnitError::Host(error.to_string()))?;
        let (fail, receiver) = oneshot::channel();
        let mut requests = self.requests();
        let id = requests.next;
        requests.next += 1;
        requests.by_id.insert(
            id,
            InFlight {
                turn: Instant::now(),
                _permit: permit,
                answering: true,
                body: None,
                fail: Some(fail),
            },
        );
        drop(requests);
        self.changed.notify_one();

        // Checked after the turn is registered: a unit that died or left before this point either
        // fails the registered request itself, or is seen here.
        let turn = Turn {
            registered: Registered {
                unit: Arc::clone(self),
                id,
                unused: true,
            },
            fail: receiver,
        };
        self.refuse_if_dead()?;
        if self.gone.is_closed() {
            return Err(UnitError::Gone);
        }

        Ok(turn)
    }

    fn refuse_if_dead(&self) -> Result<(), UnitError> {
        match &*self.dead.lock().unwrap_or_else(PoisonError::into_inner) {
            Some(reason) => Err(UnitError::InvalidComponent(reason.clone())),
            None => Ok(()),
        }
    }

    fn requests(&self) -> MutexGuard<'_, Requests> {
        self.requests.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether request `id` is still in flight.
    fn in_flight(&self, id: u64) -> bool {
        self.requests().by_id.contains_key(&id)
    }

    /// Hands a job to the driver, unless its request has already been failed.
    fn submit(&self, job: Job) -> bool {
        let requests = self.requests();
        requests.by_id.contains_key(&job.id) && self.jobs.send(Work::Serve(job)).is_ok()
    }

    /// Changes request `id`, if it is still in flight. The request leaves flight, and its turn is
    /// given back, when the guest's handler and the response body have both ended.
    fn update(&self, id: u64, change: impl FnOnce(&mut InFlight)) {
        let mut requests = self.requests();
        if let Some(request) = requests.by_id.get_mut(&id) {
            change(request);
            if !request.answering && request.body.is_none() {
                requests.by_id.remove(&id);
                drop(requests);
                self.changed.notify_one();
            }
        }
    }

    /// Puts the guest's response body in the caller's hands and in the request's flight record,
    /// where the supervisor can reach it. Fails when the request has already left flight.
    fn attach(
        self: &Arc<Self>,
        id: u64,
        response: hyper::Response<WasiBody>,
    ) -> Result<Answer, UnitError> {
        let mut requests = self.requests();
        let request = requests.by_id.get_mut(&id).ok_or(UnitError::Abandoned)?;
        let (head, body) = response.into_parts();
        let slot = BodySlot::new(Mutex::new(Some(body)));
        request.body = Some(Arc::clone(&slot));
        let hold = BodyHold {
            unit: Arc::clone(self),
            id,
        };

        Ok(Answer {
            response: hyper::Response::from_parts(head, slot),
            hold,
        })
    }

    /// Takes back a turn that was never used.
    fn forget(&self, id: u64) {
        self.requests().by_id.remove(&id);
        self.changed.notify_one();
    }

    /// Fails every request in flight with `error` and forgets them: the instance that served them
    /// is gone, so no work on them is left.
    fn fail_all(&self, error: &UnitError) {
        let failed = std::mem::take(&mut self.requests().by_id);
        for (_, request) in failed {
            if let Some(fail) = request.fail {
                drop(fail.send(error.clone()));
            }
        }

        self.changed.notify_one();
    }

    /// The next moment a request runs out of time or the unit is found stuck.
    fn next_check(&self) -> Option<Instant> {
        self.requests()
            .by_id
            .values()
            .map(|request| {
                if request.fail.is_some() {
                    request.turn + UNIT_DEADLINE
                } else {
                    request.turn + UNIT_DEADLINE + STUCK_GRACE
                }
            })
            .min()
    }

    /// Fails for their callers the requests past [`UNIT_DEADLINE`] and drops their response
    /// bodies, so that a caller that does not read cannot keep a request in flight. A guest still
    /// answering carries on. Returns whether any request is still in flight [`STUCK_GRACE`] after
    /// its deadline.
    fn enforce(&self, now: Instant) -> bool {
        let mut requests = self.requests();
        for request in requests.by_id.values_mut() {
            if now < request.turn + UNIT_DEADLINE {
                continue;
            }

            if let Some(fail) = request.fail.take() {
                drop(fail.send(UnitError::DeadlineExceeded));
            }

            // Dropping the body ends the guest's write; the guest's task then ends by itself.
            if let Some(body) = request.body.take() {
                drop(body.lock().unwrap_or_else(PoisonError::into_inner).take());
            }
        }

        requests
            .by_id
            .retain(|_, request| request.answering || request.body.is_some());
        let stuck = requests
            .by_id
            .values()
            .any(|request| now >= request.turn + UNIT_DEADLINE + STUCK_GRACE);
        drop(requests);
        self.changed.notify_one();

        stuck
    }

    /// Fails everything in flight, reports the restart and starts a fresh instance. Returns its
    /// driver, or `None` when the unit is gone or could not start again, in which case it is dead
    /// with the reason.
    async fn restart(
        self: &Arc<Self>,
        restart: Restart,
        error: UnitError,
    ) -> Option<JoinHandle<Restart>> {
        self.fail_all(&error);
        if self.gone.is_closed() {
            return None;
        }

        let reason = restart.reason;
        // A feed nobody reads any more is not an error.
        drop(
            self.feed
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .send((self.app.clone(), restart)),
        );
        match self.start_fresh().await {
            Ok(started) => Some(tokio::spawn(drive(Arc::clone(self), started))),
            Err(error) => {
                let reason = format!("could not start again after {reason:?}: {error}");
                *self.dead.lock().unwrap_or_else(PoisonError::into_inner) = Some(reason.clone());
                // Requests that took a turn while the new instance failed to start.
                self.fail_all(&UnitError::InvalidComponent(reason));
                None
            }
        }
    }
}

impl Turn {
    /// Hands `request` to the instance. Returns once the guest has answered with status and
    /// headers, or the request has failed for its caller; the body follows as the guest writes it.
    pub(crate) async fn handle<B>(
        self,
        request: hyper::Request<B>,
    ) -> Result<hyper::Response<UnitBody>, UnitError>
    where
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<Box<dyn Error + Send + Sync>>,
    {
        let Turn {
            registered,
            mut fail,
        } = self;

        // The guest sees the host of the request, which a request built without a `Host` header
        // still has in its target.
        let (mut parts, body) = request.into_parts();
        if !parts.headers.contains_key(HOST)
            && let Some(authority) = parts.uri.authority()
        {
            let host = HeaderValue::from_str(authority.as_str())
                .map_err(|error| UnitError::InvalidRequest(error.to_string()))?;
            parts.headers.insert(HOST, host);
        }

        let request =
            hyper::Request::from_parts(parts, body.map_err(request_body_error).boxed_unsync());
        let unit = Arc::clone(&registered.unit);
        let (respond, answer) = oneshot::channel();
        let job = Job {
            id: registered.use_turn(),
            request,
            respond,
        };
        if !unit.submit(job) {
            return Err(fail.await.unwrap_or(UnitError::Abandoned));
        }

        // The driver sends the answer. The supervisor sends a failure instead when the request
        // runs out of time or its instance ends, which a driver stuck in the guest cannot report.
        let answer = tokio::select! {
            answer = answer => answer,
            failed = &mut fail => return Err(failed.unwrap_or(UnitError::Abandoned)),
        };
        match answer {
            Ok(Ok(Answer { response, hold })) => Ok(response.map(|slot| {
                GuestBody {
                    slot,
                    fail: Some(fail),
                    hold: Some(hold),
                }
                .boxed_unsync()
            })),
            Ok(Err(error)) => Err(error),
            // The driver dropped the request: its instance ended. The supervisor says why.
            Err(_) => Err(fail.await.unwrap_or(UnitError::Abandoned)),
        }
    }
}

/// The guest's response body, cut off with an error when the request fails for its caller. It
/// keeps the request in flight until the body ends or is dropped, or until the supervisor drops
/// the guest's body at the deadline.
struct GuestBody {
    slot: BodySlot,
    fail: Option<oneshot::Receiver<UnitError>>,
    /// `None` once the body has ended, cleanly or with an error.
    hold: Option<BodyHold>,
}

impl GuestBody {
    /// The error the request has been failed with, if it has been failed.
    fn poll_failure(&mut self, cx: &mut Context<'_>) -> Option<UnitError> {
        match Pin::new(self.fail.as_mut()?).poll(cx) {
            Poll::Ready(Ok(error)) => Some(error),
            // Nothing will fail the request any more.
            Poll::Ready(Err(_)) => {
                self.fail = None;
                None
            }
            Poll::Pending => None,
        }
    }

    /// The next frame of the guest's body. The slot is locked only during this call.
    fn poll_guest(&self, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, UnitError>>> {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(inner) = slot.as_mut() else {
            // The supervisor dropped the guest's body at the deadline, after this poll saw no
            // error.
            return Poll::Ready(Some(Err(UnitError::DeadlineExceeded)));
        };
        Pin::new(inner)
            .poll_frame(cx)
            .map_err(|error| UnitError::Failed(error.to_string()))
    }
}

impl Body for GuestBody {
    type Data = Bytes;
    type Error = UnitError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, UnitError>>> {
        let this = self.get_mut();
        if this.hold.is_none() {
            return Poll::Ready(None);
        }

        let polled = match this.poll_failure(cx) {
            Some(error) => Poll::Ready(Some(Err(error))),
            None => this.poll_guest(cx),
        };
        if matches!(polled, Poll::Ready(None | Some(Err(_)))) {
            // The slot is unlocked before the hold is dropped: the supervisor locks the other way
            // round.
            this.hold = None;
        }

        polled
    }
}

/// The driver: owns the instance's store and runs the requests of the unit's queue in it, side by
/// side, until the store dies or the task is ended from outside. An order to capture takes the
/// store out of `run_concurrent` for as long as the capture lasts. Returns why the store died.
pub(crate) async fn drive(unit: Arc<Unit>, started: Started) -> Restart {
    let Started {
        mut store,
        service,
        instance,
        movable,
        handles,
        number,
    } = started;
    let proxy = Proxy::P3(service);
    let mut queue = unit.queue.lock().await;
    let ended = loop {
        let ended = store
            .run_concurrent(async |accessor| {
                let mut serving = FuturesUnordered::new();
                loop {
                    tokio::select! {
                        Some(work) = queue.recv() => match work {
                            Work::Serve(job) => {
                                // A request failed while it waited, by a restart, is not run.
                                if unit.in_flight(job.id) {
                                    serving.push(serve(accessor, &proxy, &unit, job));
                                }
                            }
                            // The caller holds every turn, so every request has ended: the
                            // `serving` futures finish in the poll that gives their turn back.
                            Work::Capture { instance, reply } => return Some((instance, reply)),
                        },
                        Some(()) = serving.next(), if !serving.is_empty() => {}
                        else => return None,
                    }
                }
            })
            .await;

        let (wanted, reply) = match ended {
            Ok(Some(order)) => order,
            Ok(None) => break Ok(()),
            Err(error) => break Err(error),
        };
        let captured = if wanted == number {
            capture_instance(&mut store, instance, &movable, handles).await
        } else {
            Err(CaptureError::Host(
                "the unit restarted before it was captured".to_owned(),
            ))
        };
        // A caller that has gone has nothing to be told.
        drop(reply.send(captured));
    };

    let detail = match ended {
        Ok(()) => "the instance stopped serving".to_owned(),
        Err(error) => format!("{error:#}"),
    };
    let reason = if store.data().limits.refused() {
        RestartReason::OutOfMemory
    } else {
        RestartReason::Trapped
    };
    Restart { reason, detail }
}

/// Runs one request in the store and hands its answer to the caller, if the caller is still there.
async fn serve(accessor: &Accessor<UnitState>, proxy: &Proxy, unit: &Arc<Unit>, job: Job) {
    let Job {
        id,
        request,
        respond,
    } = job;
    let (sender, receiver) = futures::channel::oneshot::channel();
    let prepared = accessor.with(|mut store| {
        Prepared::new(
            store.as_context_mut(),
            proxy,
            request,
            UnitState::http,
            sender,
        )
    });
    let answer = match prepared {
        Ok(prepared) => match prepared.run(accessor, std::future::pending()).await {
            Ok(_) => receiver.await.map_err(|_| UnitError::Abandoned),
            Err(error) => Err(UnitError::Host(format!("{error:#}"))),
        },
        // The request never reached the guest. Its fault, if it is the request's, went to `receiver`.
        Err(error) => Err(match receiver.await {
            Ok(Err(cause)) => UnitError::InvalidRequest(format!("{cause:#}")),
            _ => UnitError::Host(format!("{error:#}")),
        }),
    };

    let answer = match answer {
        Ok(Ok(response)) => unit.attach(id, response),
        Ok(Err(error)) => Err(UnitError::Failed(format!("{error:#}"))),
        Err(error) => Err(error),
    };
    // A caller that has gone drops the answer, and with it the body's hold.
    drop(respond.send(answer));
    unit.update(id, |request| request.answering = false);
}

/// The supervisor: runs outside the store loop until the unit is unloaded and nothing is in flight,
/// or is dead. `driver` is the unit's first driver.
pub(crate) async fn supervise(unit: Arc<Unit>, mut driver: JoinHandle<Restart>) {
    let mut closing = false;
    loop {
        let check = unit.next_check();
        tokio::select! {
            ended = &mut driver => {
                // A driver task that ended without a verdict panicked.
                let restart = ended.unwrap_or_else(|panic| Restart {
                    reason: RestartReason::Trapped,
                    detail: panic.to_string(),
                });
                let error = UnitError::Trapped(restart.detail.clone());
                let Some(next) = unit.restart(restart, error).await else { return };
                driver = next;
            }
            () = async {
                match check {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {
                if unit.enforce(Instant::now()) {
                    let Some(next) = replace_stuck(&unit, driver).await else { return };
                    driver = next;
                }
            }
            () = unit.changed.notified() => {}
            _ = unit.gone.acquire(), if !closing => closing = true,
        }

        if closing && unit.requests().by_id.is_empty() {
            driver.abort();
            return;
        }
    }
}

/// Ends the driver of a unit with a request still in flight long after its deadline, and starts
/// another. The driver task is ended from outside: that works even while a guest computes without
/// pause, because the engine makes every guest return to the scheduler on each epoch tick.
async fn replace_stuck(
    unit: &Arc<Unit>,
    driver: JoinHandle<Restart>,
) -> Option<JoinHandle<Restart>> {
    driver.abort();
    drop(driver.await);
    let restart = Restart {
        reason: RestartReason::Stuck,
        detail: format!(
            "a request was still in flight {STUCK_GRACE:?} after its deadline of {UNIT_DEADLINE:?}"
        ),
    };
    unit.restart(restart, UnitError::Restarted).await
}
