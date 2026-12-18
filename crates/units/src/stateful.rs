//! A WASI 0.3 unit: one long-lived instance that serves several requests at once and keeps its
//! state between them. Two tasks serve it, both started by [`Units::load`](crate::Units::load):
//!
//! - [`drive`], the driver, owns the store. It takes requests from the unit's queue and runs them
//!   side by side inside `Store::run_concurrent`.
//! - [`supervise`], the supervisor, runs outside the store loop, because nothing inside it can be
//!   relied on while a guest computes: timers there do not fire and a guest cannot be cancelled.
//!   It ends a request's wait for its caller at [`UNIT_DEADLINE`], and when a request is still
//!   in flight [`STUCK_GRACE`] later it ends the driver task and starts a fresh instance. It also
//!   starts a fresh instance when the driver ends by itself: a trap, a panic or the memory cap
//!   kills the store, and every request in it.
//!
//! A request is in flight from the moment its turn is given until nothing of it is left: the
//! driver has handed its answer to the caller, the response body has ended or been dropped, and
//! the guest task the request started has exited, with every task that one started. Until the
//! driver takes the request's job the guest has nothing of it, so a request whose deadline comes
//! first, because its caller never used the turn or because the unit was restarting, is failed
//! then and leaves flight; the driver does not run it, and it never counts as stuck. A guest can
//! answer, end its body and go on working, because Wasmtime separates a task returning its result
//! from the task exiting; that work keeps the request's turn and its deadline, so at most
//! [`STATEFUL_TURNS`] guest tasks exist at once and the supervisor treats work left after an
//! answer as it treats a handler that never answers. The unit keeps all this in [`Requests`],
//! which the callers, the driver and the supervisor share. Wasmtime's task-group hook tells the
//! driver when a request's task has exited (see [`driver`]).
//!
//! The response body is the one part of a request that its caller can keep alive, by not reading
//! it: the HTTP server polls a body only while it can write to the connection. So at
//! [`UNIT_DEADLINE`] the supervisor ends the body itself. It empties the [`BodySlot`] that the
//! caller's body reads from, which drops the guest's stream: the guest's write fails, and its
//! task can end. A caller that reads on finds the deadline error.
//!
//! A capture takes every turn, so no request is in flight, and the driver then waits, inside the
//! store loop, until Wasmtime reports no guest task left in the store before it reads the state.
//!
//! The supervisor enforces deadlines while it starts a fresh instance too: no driver runs then,
//! and a caller waits no longer than its deadline for a unit that is restarting.
//!
//! The calls a request's guest makes are the request's (see [`crate::calls`]): the driver tells
//! the store's task-group hook which request each group is, and that hook tells the store's
//! `wasi:http` hooks whose code runs. A request's calls end when it leaves flight, and at its
//! deadline, whatever the guest still does.
//!
//! A call waits for a turn at its callee only while the callee is frozen, and holds its caller's
//! turn meanwhile. A move of the caller therefore waits for the call as for any request in
//! flight, up to its patience, and is given up as busy when the call outlasts it; a unit that
//! calls itself while it is being captured is one such case.

mod caller;
mod driver;
mod supervisor;

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::{Notify, OnceCell, OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use wasmtime::component::{Instance, Linker};
use wasmtime::{Engine, Store};
use wasmtime_wasi_http::WasiBody;
use wasmtime_wasi_http::p3::bindings::{Service, ServicePre};

use crate::calls::{CallHooks, Origin};
use crate::limits::{UNIT_BODIES, UNIT_CALLS};
use crate::snapshot::Handles;
use crate::{
    CaptureError, Compiled, EpochTicks, Outbound, Queue, Restart, START_LIMIT, STATEFUL_MEMORY,
    STATEFUL_TURNS, STUCK_GRACE, UNIT_DEADLINE, UnitError, UnitId, UnitState, Units,
    compile_blocking, new_store,
};
pub(crate) use caller::Turn;
use caller::{Answer, BodyHold, BodySlot, Registered};
use driver::TaskExits;
pub(crate) use driver::drive;
pub(crate) use supervisor::supervise;

/// The restart feed, shared with [`Units`](crate::Units). Whoever asked for the feed last gets it.
pub(crate) type Feed = Arc<Mutex<mpsc::UnboundedSender<(UnitId, Restart)>>>;

/// A stateful component compiled and linked, from which instances start.
pub(crate) struct Build {
    pub(crate) pre: ServicePre<UnitState>,
    /// The component a capture of an instance rewrites, which is the deployed one, when Wizer
    /// instrumented what the instance runs, or why it could not. A unit whose component Wizer
    /// refused runs it as it is and cannot be captured.
    pub(crate) movable: Result<Arc<[u8]>, String>,
}

/// A fresh instance, before its driver takes it over.
pub(crate) struct Started {
    store: Store<UnitState>,
    service: Service,
    /// The instance behind `service`, which capturing it reads.
    instance: Instance,
    movable: Result<Arc<[u8]>, String>,
    /// What the host's tables held once the instance had started. A guest that holds a handle to
    /// something of the host later has more, which a snapshot cannot carry.
    handles: Handles,
    /// How many instances the unit had started by now, this one included.
    number: u64,
    /// Where the driver names the request whose task the store starts next; the store's
    /// [`TaskExits`] hook reads it.
    starting: Starting,
    /// The requests whose guest task has exited, from the store's [`TaskExits`] hook.
    exits: mpsc::UnboundedReceiver<u64>,
}

/// The request whose task the store starts next, with where its calls come from: the driver sets
/// it just before it starts the task, and the store's [`TaskExits`] hook takes it.
type Starting = Arc<Mutex<Option<(u64, Arc<Origin>)>>>;

/// What the driver is asked to do, in order with the requests.
enum Work {
    Serve(Job),
    Capture(CaptureOrder),
}

/// An order to capture the instance, given once every turn is taken, so that no request is in
/// flight and nothing new starts.
struct CaptureOrder {
    /// Only the instance with this number is captured: a later one, which a restart started in
    /// between, has lost the state the caller means.
    instance: u64,
    /// When the caller's patience runs out, which bounds the wait for an idle store.
    deadline: Instant,
    /// The machine's one capture at a time, until the driver or the caller takes it (see
    /// [`Claim`]). The driver holds it until it has answered the order: a caller that gives up
    /// while Wizer runs does not let a second one run beside it.
    alone: Alone,
    /// Closed when the caller gives up.
    reply: oneshot::Sender<Result<Vec<u8>, CaptureError>>,
}

/// The machine's capture permit while an order to capture waits for the driver.
type Alone = Arc<Mutex<Option<OwnedSemaphorePermit>>>;

/// A caller's hold on the permit of its order to capture. Whoever takes the permit first has the
/// order: the driver, which then captures, or the caller, which gives up and frees the permit at
/// once, so that a capture of another unit need not wait for a driver that is not reading its
/// queue, during a restart say. The driver skips an order without its permit. Dropping the claim
/// gives up.
struct Claim(Alone);

impl Claim {
    /// Takes the permit back and frees it. Returns whether the driver had yet to take the order.
    fn withdraw(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .is_some()
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.withdraw();
    }
}

/// One WASI 0.3 component and the instance serving it.
pub(crate) struct Unit {
    /// Which unit this is, as its restarts are reported.
    id: UnitId,
    engine: Engine,
    linker: Linker<UnitState>,
    ticks: Arc<EpochTicks>,
    outbound: Arc<dyn Outbound>,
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
    /// [`UNIT_BODIES`] permits, of which the body of a request holds one while the instance has
    /// it. An instance that ends drops its bodies with its store.
    bodies: Arc<Semaphore>,
    /// [`UNIT_CALLS`] permits, of which a call holds one from when it is sent until the guest
    /// drops its answer or the request ends. An instance that ends drops its calls with its store.
    calls: Arc<Semaphore>,
    /// The requests in flight. Nothing that can lock a unit's `requests` is dropped while this is
    /// locked: a request that leaves flight ends its [`Origin`] as it drops, which drops the
    /// answers of its calls, and the answer of a call to a stateful unit on this machine, this one
    /// included, locks that unit's `requests` as it drops; so can a guest's response body, which
    /// may be such an answer passed on. Whatever leaves the table, a record, an origin to end or a
    /// body, is taken out under the lock and dropped once it is released.
    requests: Mutex<Requests>,
    /// Wakes the supervisor when what it waits for may have changed.
    changed: Notify,
    /// Requests whose turn has come, and orders to capture, for the driver. One queue serves
    /// every instance the unit has over its life, so a request that arrives while the unit
    /// restarts waits for the new one. Closed when the unit cannot start again.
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

/// One request in flight. Its calls end when it leaves flight, which drops it, outside the lock
/// on [`Requests`].
struct InFlight {
    /// When its turn was given; its deadline counts from here.
    turn: Instant,
    _permit: OwnedSemaphorePermit,
    /// Whether the driver has taken the request's job, which it does only before the deadline.
    /// Until then the guest has nothing of the request.
    taken: bool,
    /// Whether the driver has yet to hand the caller the guest's answer, or why there is none.
    answering: bool,
    /// Whether the guest may still have a task for the request: until the task the request
    /// started has exited, with every task it started, or it is known that none started.
    guest_task: bool,
    /// The response body, until it has ended, been dropped or been cut off at the deadline.
    body: Option<BodySlot>,
    /// Where the supervisor sends the error that ends the request for its caller, once. Taken
    /// when the supervisor enforces the deadline.
    fail: Option<oneshot::Sender<UnitError>>,
    /// Where the request's calls come from, from when its caller hands it to the unit.
    origin: Option<Arc<Origin>>,
}

impl Drop for InFlight {
    fn drop(&mut self) {
        if let Some(origin) = &self.origin {
            origin.end();
        }
    }
}

impl InFlight {
    /// Whether nothing of the request is left, so that it leaves flight and gives its turn back.
    /// A request failed at its deadline before the driver took it never will be taken.
    fn over(&self) -> bool {
        let never_taken = !self.taken && self.fail.is_none();
        never_taken || (!self.answering && !self.guest_task && self.body.is_none())
    }
}

/// A request waiting for the driver.
struct Job {
    id: u64,
    origin: Arc<Origin>,
    request: hyper::Request<WasiBody>,
    respond: oneshot::Sender<Result<Answer, UnitError>>,
}

impl Unit {
    /// A unit of `units` with no instance yet, which uses their engine, epoch ticks, calls and
    /// restart feed. `fresh` is the deployed component compiled, if it is at hand.
    pub(crate) fn new(
        units: &Units,
        id: UnitId,
        deployed: Arc<[u8]>,
        fresh: Option<Arc<Build>>,
        gone: Arc<Semaphore>,
    ) -> Unit {
        let (jobs, queue) = mpsc::unbounded_channel();
        Unit {
            id,
            engine: units.engine.clone(),
            linker: units.linker.clone(),
            ticks: Arc::clone(&units.ticks),
            outbound: Arc::clone(&units.outbound),
            deployed,
            fresh: OnceCell::new_with(fresh),
            started: AtomicU64::new(0),
            gone,
            turns: Arc::new(Semaphore::new(STATEFUL_TURNS)),
            bodies: Arc::new(Semaphore::new(UNIT_BODIES)),
            calls: Arc::new(Semaphore::new(UNIT_CALLS)),
            requests: Mutex::new(Requests::default()),
            changed: Notify::new(),
            jobs,
            queue: tokio::sync::Mutex::new(queue),
            dead: Mutex::new(None),
            feed: Arc::clone(&units.feed),
        }
    }

    /// A fresh store with a fresh instance of `build` in it, and the hook that reports the exits
    /// of its guest tasks and tells the store's calls which request makes them.
    pub(crate) async fn instantiate(&self, build: &Build) -> Result<Started, UnitError> {
        let invalid = |error: wasmtime::Error| UnitError::InvalidComponent(format!("{error:#}"));
        let entered = Arc::new(Mutex::new(None));
        let hooks = CallHooks {
            outbound: Arc::clone(&self.outbound),
            running: Arc::clone(&entered),
            open: Arc::clone(&self.calls),
        };
        let mut store = new_store(&self.engine, &self.ticks, STATEFUL_MEMORY, hooks);
        let starting = Arc::new(Mutex::new(None));
        let (exited, exits) = mpsc::unbounded_channel();
        store.task_group_hook(TaskExits {
            starting: Arc::clone(&starting),
            running: HashMap::new(),
            entered,
            exited,
        });
        // Instantiating runs the guest's start code, which may never return. The guest yields on
        // every epoch tick, so dropping the future ends it.
        let instantiating = build.pre.instance_pre().instantiate_async(&mut store);
        let instance = tokio::time::timeout(START_LIMIT, instantiating)
            .await
            .map_err(|_| {
                UnitError::InvalidComponent(format!("it did not start within {START_LIMIT:?}"))
            })?
            .map_err(invalid)?;
        let service = Service::new(&mut store, &instance).map_err(invalid)?;
        store.data_mut().limits.started();
        let handles = Handles::held(&mut store);
        Ok(Started {
            store,
            service,
            instance,
            movable: build.movable.clone(),
            handles,
            number: self.started.fetch_add(1, Ordering::SeqCst) + 1,
            starting,
            exits,
        })
    }

    /// A fresh instance of the deployed component, which is compiled first if that has not
    /// happened yet.
    async fn start_fresh(&self) -> Result<Started, UnitError> {
        let build = self
            .fresh
            .get_or_try_init(|| async {
                let compiled =
                    compile_blocking(&self.engine, &self.linker, &self.deployed, &self.deployed)
                        .await?;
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

    /// Captures the instance, which the driver does once its store is idle. Both the wait for the
    /// driver to take the order and its wait for an idle store end at `deadline`; once the driver
    /// has taken the order, the capture runs to its end. The caller holds every turn, so no
    /// request is in flight and nothing new starts, and `alone`, the machine's permit to run
    /// Wizer.
    pub(crate) async fn capture(
        &self,
        deadline: Instant,
        alone: OwnedSemaphorePermit,
    ) -> Result<Vec<u8>, CaptureError> {
        self.refuse_if_dead()
            .map_err(|error| CaptureError::Host(error.to_string()))?;
        let (reply, captured) = oneshot::channel();
        let claim = Claim(Arc::new(Mutex::new(Some(alone))));
        let order = CaptureOrder {
            instance: self.started.load(Ordering::SeqCst),
            deadline,
            alone: Arc::clone(&claim.0),
            reply,
        };
        // The queue is closed only when the unit cannot start again.
        self.jobs
            .send(Work::Capture(order))
            .map_err(|_| CaptureError::Host("the unit could not start again".to_owned()))?;
        let answered = async {
            tokio::select! {
                captured = captured => captured.unwrap_or_else(|_| {
                    Err(CaptureError::Host("the instance ended while it was captured".to_owned()))
                }),
                // Closed when the unit is unloaded, which ends its driver.
                _ = self.gone.acquire() => Err(CaptureError::NotLoaded),
            }
        };
        tokio::pin!(answered);
        match tokio::time::timeout_at(deadline, &mut answered).await {
            Ok(answer) => answer,
            // No driver took the order in time: the permit is free from now on.
            Err(_) if claim.withdraw() => Err(CaptureError::Busy),
            // The driver has the order. It answers `Busy` itself if the store was not idle by the
            // deadline, and otherwise captures.
            Err(_) => answered.await,
        }
    }

    /// Gives a turn to a request for `app`, with [`UNIT_DEADLINE`] counting from now. With
    /// [`Queue::Wait`] it waits for one; with [`Queue::OnlyWhileFrozen`], which
    /// [`Units::admit`](crate::Units::admit) gives once the unit is not frozen, it fails with
    /// [`UnitError::Full`] when none is free.
    pub(crate) async fn admit(
        self: &Arc<Self>,
        app: &str,
        queue: Queue,
    ) -> Result<Turn, UnitError> {
        self.refuse_if_dead()?;

        let permit = match queue {
            // The semaphore is never closed, so the only way not to get a turn is to wait for one.
            Queue::Wait => Arc::clone(&self.turns)
                .acquire_owned()
                .await
                .map_err(|error| UnitError::Host(error.to_string()))?,
            Queue::OnlyWhileFrozen => Arc::clone(&self.turns)
                .try_acquire_owned()
                .map_err(|_| UnitError::Full)?,
        };
        let (fail, receiver) = oneshot::channel();
        let turn = Instant::now();
        let mut requests = self.requests();
        let id = requests.next;
        requests.next += 1;
        requests.by_id.insert(
            id,
            InFlight {
                turn,
                _permit: permit,
                taken: false,
                answering: true,
                guest_task: true,
                body: None,
                fail: Some(fail),
                origin: None,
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
            app: app.to_owned(),
            deadline: turn + UNIT_DEADLINE,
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

    /// Takes request `id` for the driver to run, if it may still run: it is in flight and its
    /// deadline has not come. A request failed while it waited, by a restart or at its deadline,
    /// is not run; one past its deadline is left to the supervisor, which fails it.
    fn take(&self, id: u64) -> bool {
        let mut requests = self.requests();
        let Some(request) = requests.by_id.get_mut(&id) else {
            return false;
        };
        if request.fail.is_none() || Instant::now() >= request.turn + UNIT_DEADLINE {
            return false;
        }

        request.taken = true;
        true
    }

    /// Hands a job to the driver, unless its request has already been failed, and records where
    /// its calls come from.
    fn submit(&self, job: Job) -> bool {
        let mut requests = self.requests();
        let Some(request) = requests.by_id.get_mut(&job.id) else {
            drop(requests);
            drop(job);
            return false;
        };
        request.origin = Some(Arc::clone(&job.origin));
        // A job the queue refuses comes back, with the request's body, which goes after the lock.
        let sent = self.jobs.send(Work::Serve(job));
        drop(requests);
        sent.is_ok()
    }

    /// Changes request `id`, if it is still in flight, and drops what `change` returns once the
    /// lock is released. The request leaves flight, and its turn is given back, once it is
    /// [over](InFlight::over).
    fn update<T>(&self, id: u64, change: impl FnOnce(&mut InFlight) -> T) {
        let mut requests = self.requests();
        let Some(request) = requests.by_id.get_mut(&id) else {
            return;
        };
        let taken = change(request);
        let over = request.over();
        let left = if over {
            requests.by_id.remove(&id)
        } else {
            None
        };
        drop(requests);
        drop(taken);
        drop(left);
        if over {
            self.changed.notify_one();
        }
    }

    /// Makes the driver's answer to request `id` the one its caller gets: the guest's response,
    /// with its body in the caller's hands and in the request's flight record, where the
    /// supervisor can reach it, or why there is none. Every answer, an error too, passes here,
    /// so that once the supervisor has enforced the deadline the caller gets the deadline error
    /// whatever comes after it, and a body is dropped, which ends the guest's write, once the lock
    /// is released. Fails too when the request has already left flight.
    fn attach(
        self: &Arc<Self>,
        id: u64,
        answer: Result<hyper::Response<WasiBody>, UnitError>,
    ) -> Result<Answer, UnitError> {
        let mut requests = self.requests();
        let refused = match requests.by_id.get(&id) {
            None => Some(UnitError::Abandoned),
            Some(request) if request.fail.is_none() => Some(UnitError::DeadlineExceeded),
            Some(_) => None,
        };
        if let Some(refused) = refused {
            drop(requests);
            drop(answer);
            return Err(refused);
        }

        let (head, body) = answer?.into_parts();
        let slot = BodySlot::new(Mutex::new(Some(body)));
        if let Some(request) = requests.by_id.get_mut(&id) {
            request.body = Some(Arc::clone(&slot));
        }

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
        // Dropped once the lock is released.
        let forgotten = self.requests().by_id.remove(&id);
        drop(forgotten);
        self.changed.notify_one();
    }

    /// Fails every request in flight with `error` and forgets them: the instance that served them
    /// is gone, so no work on them is left.
    fn fail_all(&self, error: &UnitError) {
        // Dropped once the lock is released.
        let failed = std::mem::take(&mut self.requests().by_id);
        for (_, mut request) in failed {
            if let Some(fail) = request.fail.take() {
                drop(fail.send(error.clone()));
            }
        }

        self.changed.notify_one();
    }

    /// Waits until the next moment a request runs out of time or the unit is found stuck, as the
    /// requests are now; forever while none is in flight. Whoever waits for it waits for
    /// [`Unit::changed`] too, which says that the moment may have moved.
    fn next_check(&self) -> impl Future<Output = ()> + use<> {
        let at = self
            .requests()
            .by_id
            .values()
            .map(|request| {
                if request.fail.is_some() {
                    request.turn + UNIT_DEADLINE
                } else {
                    request.turn + UNIT_DEADLINE + STUCK_GRACE
                }
            })
            .min();
        async move {
            match at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        }
    }

    /// Fails for their callers the requests past [`UNIT_DEADLINE`] and drops their response
    /// bodies, so that a caller that does not read cannot keep a request in flight. A request
    /// the driver never took leaves flight then (see [`InFlight::over`]). A guest still
    /// answering, or still working after its answer, carries on. Returns whether any request is
    /// still in flight [`STUCK_GRACE`] after its deadline, which only one the driver took can be.
    fn enforce(&self, now: Instant) -> bool {
        let mut requests = self.requests();
        let mut origins = Vec::new();
        let mut bodies = Vec::new();
        for request in requests.by_id.values_mut() {
            if now < request.turn + UNIT_DEADLINE {
                continue;
            }

            if let Some(fail) = request.fail.take() {
                drop(fail.send(UnitError::DeadlineExceeded));
            }

            origins.extend(request.origin.clone());
            bodies.extend(request.body.take());
        }

        let over: Vec<u64> = requests
            .by_id
            .iter()
            .filter(|(_, request)| request.over())
            .map(|(id, _)| *id)
            .collect();
        let left: Vec<InFlight> = over
            .iter()
            .filter_map(|id| requests.by_id.remove(id))
            .collect();
        let stuck = requests
            .by_id
            .values()
            .any(|request| now >= request.turn + UNIT_DEADLINE + STUCK_GRACE);
        drop(requests);

        // The guest may go on, but its calls stop.
        for origin in origins {
            origin.end();
        }

        // Dropping the body ends the guest's write; the guest's task can then end.
        for body in bodies {
            let cut = body.lock().unwrap_or_else(PoisonError::into_inner).take();
            drop(cut);
        }

        drop(left);
        self.changed.notify_one();

        stuck
    }

    /// Fails everything in flight, reports the restart and starts a fresh instance. Returns its
    /// driver, or `None` when the unit is gone, also while it starts, or could not start again.
    /// A unit that could not start again is dead with the reason: its queue is closed, and the
    /// orders to capture in it are answered with the reason.
    ///
    /// Wherever this leaves the unit without a driver, which ends the supervisor, it sees the
    /// unit gone or dead first and fails the requests after. That order is the safe one:
    /// [`Unit::admit`] registers a request before it looks whether the unit is gone or dead, so
    /// a request either registered before the failing, which fails it, or looks after this
    /// saw the unit gone or dead, and sees it too. Failing first and looking after would miss a
    /// request that registered in between, saw the unit there and queued its job, with no driver
    /// left to answer it and nobody to fail it: its caller would wait forever.
    async fn restart(
        self: &Arc<Self>,
        restart: Restart,
        error: UnitError,
    ) -> Option<JoinHandle<Restart>> {
        self.fail_all(&error);
        if self.gone.is_closed() {
            // Requests that registered since the failing above.
            self.fail_all(&UnitError::Gone);
            return None;
        }

        let reason = restart.reason;
        // A feed nobody reads any more is not an error.
        drop(
            self.feed
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .send((self.id, restart)),
        );
        let error = match self.start_enforcing().await? {
            Ok(started) => return Some(tokio::spawn(drive(Arc::clone(self), started))),
            Err(error) => error,
        };

        let reason = format!("could not start again after {reason:?}: {error}");
        *self.dead.lock().unwrap_or_else(PoisonError::into_inner) = Some(reason.clone());
        // Requests that took a turn while the new instance failed to start.
        self.fail_all(&UnitError::InvalidComponent(reason.clone()));
        // No driver holds the queue: the last one has ended, and no other will start.
        let mut queue = self.queue.lock().await;
        queue.close();
        while let Ok(work) = queue.try_recv() {
            if let Work::Capture(order) = work {
                drop(order.reply.send(Err(CaptureError::Host(reason.clone()))));
            }
        }

        None
    }

    /// Starts a fresh instance, which can take a compile and [`START_LIMIT`], and enforces the
    /// deadlines of the requests admitted meanwhile as at any other time. No driver runs, so none
    /// of them is taken and none can be stuck: each fails at its deadline and leaves flight.
    /// `None` when the unit is unloaded first, which ends the start, with every request failed.
    async fn start_enforcing(&self) -> Option<Result<Started, UnitError>> {
        let starting = self.start_fresh();
        tokio::pin!(starting);
        loop {
            let check = self.next_check();
            tokio::select! {
                biased;
                // `gone` has no permits, so waiting for one ends only when it is closed. Seen
                // first, failed after: see `restart`.
                _ = self.gone.acquire() => {
                    self.fail_all(&UnitError::Gone);
                    return None;
                }
                started = &mut starting => return Some(started),
                () = check => {
                    self.enforce(Instant::now());
                }
                () = self.changed.notified() => {}
            }
        }
    }
}
