//! Running WebAssembly units with Wasmtime. This crate hides Wasmtime: callers load a component,
//! install the unit under an app name, ask for a turn, and hand the turn an HTTP request.
//!
//! A unit is one loaded component, and it is one of two kinds, which [`Units::load`] reads from
//! what the component exports and reports as a [`UnitKind`]:
//!
//! - A WASI 0.2 component (`wasi:http/incoming-handler@0.2`) is stateless. Every request gets a
//!   fresh store and instance, so no state survives between requests. At most
//!   [`UNIT_CONCURRENCY`] requests run at once, across all stateless units, each with
//!   [`UNIT_MEMORY`] bytes of linear memory.
//! - A WASI 0.3 component (`wasi:http/handler@0.3`) is stateful. It is one instance that lives
//!   across requests and serves up to [`STATEFUL_TURNS`] of them at once, with [`STATEFUL_MEMORY`]
//!   bytes for its state and everything in flight together. A request keeps its turn until the
//!   guest's task for it has exited, which can be after the guest has answered. A supervisor
//!   starts a fresh instance when it traps, runs out of memory or gets stuck; its state is lost.
//!
//! What a unit may take of the machine is bounded. A guest that asks for more linear memory than
//! it may hold ends where it asks. Starting an instance, which runs the guest's start code, has
//! [`START_LIMIT`]. And what the host holds for a guest is limited, to less than two and three
//! quarter times the memory cap of a stateful unit: 256 resources such as requests, responses and header
//! maps, 16,384 streams, futures and waitable sets, 32 KiB in one header map, 128 KiB passed in
//! one call and, in a stateful unit, the bodies of 64 requests. A header map refuses a write past
//! its size with an error; every other of these limits traps the guest or, for the bodies, ends
//! it when it is handed one more. A stateless unit's next request starts afresh. A stateful unit
//! keeps what it holds across requests, so it is restarted as after any trap, with
//! [`RestartReason::Trapped`], also when it holds so much that the next request no longer fits
//! beside it.
//!
//! A request is served in two steps. [`Units::admit`] waits at most [`ADMIT_LIMIT`] for a turn and
//! [`Turn::handle`] runs the request, which has [`UNIT_DEADLINE`] from the turn to be answered. The
//! caller does not need to know which kind a unit is. A request from outside waits for a turn
//! ([`Queue::Wait`]); a call from a unit waits only while the unit is frozen for a move
//! ([`Queue::OnlyWhileFrozen`]), and is refused at once when no turn is free, so requests that
//! call their own app cannot hold every turn waiting for one.
//!
//! A unit may call another app: an outbound `wasi:http` request goes to the [`Outbound`] given to
//! [`Units::start`], which the machine supplies, with the [`Caller`] that makes it. A call is the
//! request's that made it, and goes with it (see [`calls`]).
//!
//! A unit can move between machines: [`Units::capture`] freezes it and returns a [`Snapshot`], and
//! [`Units::restore`] starts a unit from one, with its state.
//!
//! Every unit this crate starts, loaded or restored, has a [`UnitId`] of its own, never given to
//! another. [`Units::load`] and [`Units::restore`] hand the caller a [`Unit`] that nothing can
//! reach by name; [`Units::install`] puts it under an app's name, and dropping it uninstalled
//! stops it. The calls that act on one unit, [`Units::capture`], [`Units::resume`] and
//! [`Units::unload`], name it by its id, so a late call never acts on the unit that replaced the
//! one it meant. [`Units::restarts`] names the unit that restarted too.

pub mod calls;
mod limits;
mod runs;
mod snapshot;
mod stateful;
mod stateless;

use std::collections::HashMap;
use std::error::Error;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use http_body::Body;
use http_body_util::LengthLimitError;
use http_body_util::combinators::UnsyncBoxBody;
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time::Instant;
use wasmtime::component::{Component, Linker, ResourceTable};
use wasmtime::{Config, Engine, Store, UpdateDeadline};
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiView};
use wasmtime_wasi_http::p2::bindings::ProxyPre;
use wasmtime_wasi_http::p3::bindings::ServicePre;
use wasmtime_wasi_http::{WasiHttpCtx, WasiHttpCtxView, WasiHttpView};
use wasmtime_wizer::Wizer;

use calls::CallHooks;
pub use calls::{Caller, Outbound, OutboundRefusal, OutboundReply};
use limits::{UNIT_ASYNC_HANDLES, UNIT_CALL_BYTES, UNIT_FIELD_BYTES, UNIT_HANDLES, UnitLimits};
use snapshot::rewritable;
pub use snapshot::{CaptureError, RestoreError, Snapshot, SnapshotError};

/// Requests that may run in stateless units at once, across all of them.
pub const UNIT_CONCURRENCY: usize = 4;
/// Bytes of linear memory one request of a stateless unit may hold, all its memories together.
pub const UNIT_MEMORY: usize = 32 * 1024 * 1024;
/// Bytes of linear memory a stateful unit may hold, all its memories together: its state and
/// everything in flight on it. A guest that needs more dies, and the unit starts fresh.
pub const STATEFUL_MEMORY: usize = 64 * 1024 * 1024;
/// Requests one stateful unit serves at once. Further requests wait for a turn.
pub const STATEFUL_TURNS: usize = 16;
/// How long [`Units::admit`] waits for a turn.
pub const ADMIT_LIMIT: Duration = Duration::from_secs(25);
/// Time from a request's turn to the last byte of its response body. The request's caller is
/// failed when it runs out; a stateful unit's work on the request carries on, because Wasmtime
/// cannot cancel a guest task.
pub const UNIT_DEADLINE: Duration = Duration::from_secs(30);
/// How long a stateful unit may go on with a request after its [`UNIT_DEADLINE`] before the unit
/// is restarted, whether its guest has not answered yet or has answered and is still working on
/// it.
pub const STUCK_GRACE: Duration = Duration::from_secs(30);
/// How long starting an instance may take, which runs the guest's start code. A unit that does not
/// start in time is not a usable component.
pub const START_LIMIT: Duration = UNIT_DEADLINE;
/// How often the ticker thread bumps the engine's epoch. A running guest yields on every tick.
const EPOCH_TICK: Duration = Duration::from_millis(100);

/// A streamed response body. It ends with an error instead of ending cleanly when the guest traps
/// or runs out of time before finishing it.
pub type UnitBody = UnsyncBoxBody<Bytes, UnitError>;

/// Why a unit could not be loaded or could not answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UnitError {
    /// No component is loaded under the app name.
    #[error("no component is loaded under this app name")]
    NotLoaded,
    /// The unit was unloaded or replaced while the request waited for its turn. The request never
    /// reached the unit, so it may be sent again, to this machine or another: the machine's
    /// routing of requests relies on that.
    #[error("the unit left this machine")]
    Gone,
    /// The bytes are not a component that answers `wasi:http` requests with the interfaces a unit
    /// gets, or a stateful unit could not start (again).
    #[error("not a usable component: {0}")]
    InvalidComponent(String),
    /// The request cannot be handed to a guest, for example because it names no host.
    #[error("the request cannot be handed to a unit: {0}")]
    InvalidRequest(String),
    /// The guest crashed.
    #[error("the unit trapped: {0}")]
    Trapped(String),
    /// The unit was restarted because a request, perhaps another one, was stuck. Everything in
    /// flight when it happened fails with this.
    #[error("the unit was restarted while the request was in flight")]
    Restarted,
    /// The response was not complete within [`UNIT_DEADLINE`].
    #[error("the unit missed its deadline")]
    DeadlineExceeded,
    /// No turn freed up within [`ADMIT_LIMIT`].
    #[error("no turn freed up in time")]
    Busy,
    /// No turn was free for a request that may not wait for one ([`Queue::OnlyWhileFrozen`]).
    #[error("no turn is free")]
    Full,
    /// The guest answered with a `wasi:http` error instead of a response.
    #[error("the unit answered with an error: {0}")]
    Failed(String),
    /// The guest returned without completing its response.
    #[error("the unit returned without completing its response")]
    Abandoned,
    /// The host could not set up Wasmtime or a request.
    #[error("the unit host failed: {0}")]
    Host(String),
}

/// How a unit keeps state, decided by what its component exports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitKind {
    /// A WASI 0.2 component: a fresh instance for every request.
    Stateless,
    /// A WASI 0.3 component: one instance that lives across requests and serves several at once.
    Stateful,
}

/// How a request waits for its turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Queue {
    /// For as long as it takes, up to [`ADMIT_LIMIT`]: a request from outside.
    Wait,
    /// Only while the unit is frozen for a move, or a capture of it runs; then it takes a free
    /// turn or fails with [`UnitError::Full`]. For a call from a unit, which holds a turn of its
    /// own meanwhile: were it to wait for a free turn, requests calling their own app could hold
    /// every turn waiting for one.
    OnlyWhileFrozen,
}

/// Why a stateful unit started a fresh instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartReason {
    /// The guest crashed, reached a limit on what the host holds for it, or its task panicked. The
    /// requests in flight failed with [`UnitError::Trapped`].
    Trapped,
    /// The guest asked for memory beyond [`STATEFUL_MEMORY`], which ends it where it asked. The
    /// requests in flight failed with [`UnitError::Trapped`].
    OutOfMemory,
    /// A request was still in flight [`STUCK_GRACE`] after its deadline: its guest had not
    /// answered, or had answered and not finished. The requests in flight failed with
    /// [`UnitError::Restarted`].
    Stuck,
}

/// A stateful unit starting a fresh instance, with the state of the old one lost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restart {
    pub reason: RestartReason,
    /// What the guest or the supervisor reported, for people to read.
    pub detail: String,
    /// When the old instance ended.
    pub at: SystemTime,
}

/// The id the next unit gets: one count for the process, because [`Units::install`] takes a unit
/// of any [`Units`].
static NEXT_UNIT: AtomicU64 = AtomicU64::new(1);

/// Which unit a call means: one of its own for every unit any [`Units`] starts, never given again
/// in the process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UnitId(u64);

impl std::fmt::Display for UnitId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "unit {}", self.0)
    }
}

/// A unit that is started and that nothing can reach by name yet: [`Units::install`] puts it under
/// an app's name. Dropping it stops it, as unloading it would.
pub struct Unit {
    /// `None` once installed.
    loaded: Option<Arc<Loaded>>,
    id: UnitId,
    kind: UnitKind,
}

impl Unit {
    pub fn id(&self) -> UnitId {
        self.id
    }

    pub fn kind(&self) -> UnitKind {
        self.kind
    }
}

impl std::fmt::Debug for Unit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Unit")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl Drop for Unit {
    fn drop(&mut self) {
        if let Some(loaded) = self.loaded.take() {
            loaded.gone.close();
        }
    }
}

/// The WebAssembly engine and the units installed on this machine, by app name.
pub struct Units {
    engine: Engine,
    linker: Linker<UnitState>,
    components: Mutex<HashMap<String, Arc<Loaded>>>,
    /// The places of stateless units.
    places: Arc<Semaphore>,
    /// One permit, which a capture of a stateful unit holds while Wizer runs for it.
    capturing: Arc<Semaphore>,
    ticks: Arc<EpochTicks>,
    /// Where the calls of units go.
    outbound: Arc<dyn Outbound>,
    /// Where stateful units report their restarts.
    feed: stateful::Feed,
    /// The receiving end of the first feed, until [`Units::restarts`] takes it.
    unclaimed: Mutex<Option<mpsc::UnboundedReceiver<(UnitId, Restart)>>>,
}

/// Keeps the epoch ticker thread running. The units hold one and every store holds a clone, so the
/// thread stops only once the units are dropped and no guest can run any more. Stopping it while
/// a guest still ran would strand that guest: without ticks it never yields again, so its task can
/// never be ended and holds its worker thread for good.
struct EpochTicks;

/// A loaded component.
struct Loaded {
    id: UnitId,
    digest: [u8; 32],
    /// Closed when the component is unloaded or replaced, which ends the wait of every request
    /// still waiting for a turn.
    gone: Arc<Semaphore>,
    kind: Kind,
    /// Every turn of the unit, while it is frozen: nothing is in flight and [`Units::admit`]
    /// waits. A capture puts them here only once it has succeeded, and holds the lock while it
    /// runs.
    frozen: tokio::sync::Mutex<Option<OwnedSemaphorePermit>>,
    /// Woken when a frozen unit has given its turns back, by [`Units::resume`].
    thaw: Notify,
}

impl Loaded {
    /// Waits until the unit is neither frozen nor being captured, without waiting for a turn: a
    /// capture holds the lock while it runs, and a frozen unit is woken from when it resumes. An
    /// unloaded unit never resumes, which the caller's wait for `gone` ends.
    async fn thawed(&self) {
        loop {
            // Listening before looking, so that a thaw between the look and the wait is heard.
            let thaw = self.thaw.notified();
            tokio::pin!(thaw);
            thaw.as_mut().enable();
            if self.frozen.lock().await.is_none() {
                return;
            }

            thaw.await;
        }
    }

    /// What a capture waits for, until `deadline` or until the unit is unloaded or replaced.
    async fn within<F: Future>(
        &self,
        deadline: Instant,
        waiting: F,
    ) -> Result<F::Output, CaptureError> {
        // `gone` has no permits, so waiting for one ends only when it is closed.
        tokio::select! {
            biased;
            _ = self.gone.acquire() => Err(CaptureError::NotLoaded),
            waited = tokio::time::timeout_at(deadline, waiting) => {
                waited.map_err(|_| CaptureError::Busy)
            }
        }
    }
}

enum Kind {
    Stateless(Arc<stateless::Unit>),
    Stateful(Arc<stateful::Unit>),
}

impl Kind {
    /// The semaphore a request holds one permit of from its turn until the guest's work on it has
    /// ended, and how many permits there are.
    fn turns(&self) -> (&Arc<Semaphore>, u32) {
        let (turns, count) = match self {
            Kind::Stateless(unit) => (&unit.turns, UNIT_CONCURRENCY),
            Kind::Stateful(unit) => (&unit.turns, STATEFUL_TURNS),
        };
        (turns, u32::try_from(count).unwrap_or(u32::MAX))
    }

    fn unit_kind(&self) -> UnitKind {
        match self {
            Kind::Stateless(_) => UnitKind::Stateless,
            Kind::Stateful(_) => UnitKind::Stateful,
        }
    }
}

/// A component compiled and linked, not yet running.
enum Compiled {
    Stateless(ProxyPre<UnitState>),
    Stateful(stateful::Build),
}

impl Compiled {
    fn kind(&self) -> UnitKind {
        match self {
            Compiled::Stateless(_) => UnitKind::Stateless,
            Compiled::Stateful(_) => UnitKind::Stateful,
        }
    }
}

/// A request's place in a unit, from [`Units::admit`].
pub struct Turn {
    kind: TurnKind,
}

enum TurnKind {
    Stateless(stateless::Turn),
    Stateful(stateful::Turn),
}

impl Units {
    /// Builds the engine and starts the thread that bumps its epoch every 100 ms. The thread stops
    /// once the units are dropped and the last request's guest has stopped. Every call a unit
    /// makes goes to `outbound`.
    ///
    /// # Errors
    ///
    /// Returns [`UnitError::Host`] if Wasmtime cannot be configured or the thread cannot start.
    pub fn start(outbound: Arc<dyn Outbound>) -> Result<Units, UnitError> {
        // Async calls are always available in this Wasmtime; epoch interruption lets a running
        // guest yield on every tick.
        let mut config = Config::new();
        config.epoch_interruption(true);
        let engine = Engine::new(&config).map_err(|error| UnitError::Host(format!("{error:#}")))?;
        let mut linker = Linker::new(&engine);
        wasmtime_wasi::p2::add_to_linker_async(&mut linker)
            .map_err(|error| UnitError::Host(format!("{error:#}")))?;
        wasmtime_wasi_http::p2::add_only_http_to_linker_async(&mut linker)
            .map_err(|error| UnitError::Host(format!("{error:#}")))?;
        wasmtime_wasi::p3::clocks::add_to_linker(&mut linker)
            .map_err(|error| UnitError::Host(format!("{error:#}")))?;
        wasmtime_wasi::p3::random::add_to_linker(&mut linker)
            .map_err(|error| UnitError::Host(format!("{error:#}")))?;
        wasmtime_wasi::p3::cli::add_to_linker(&mut linker)
            .map_err(|error| UnitError::Host(format!("{error:#}")))?;
        wasmtime_wasi_http::p3::add_to_linker(&mut linker)
            .map_err(|error| UnitError::Host(format!("{error:#}")))?;

        // A real thread, not a tokio task: a guest that computes without pause occupies an async
        // worker, and a ticker that needed a free worker would never run. It stops once the
        // units and every store are gone.
        let ticks = Arc::new(EpochTicks);
        let wanted = Arc::downgrade(&ticks);
        let ticking = engine.clone();
        thread::Builder::new()
            .name("unit-epoch".to_owned())
            .spawn(move || {
                while wanted.strong_count() > 0 {
                    thread::sleep(EPOCH_TICK);
                    ticking.increment_epoch();
                }
            })
            .map_err(|error| UnitError::Host(format!("cannot start the epoch ticker: {error}")))?;

        let (sender, receiver) = mpsc::unbounded_channel();
        Ok(Units {
            engine,
            linker,
            components: Mutex::new(HashMap::new()),
            places: Arc::new(Semaphore::new(UNIT_CONCURRENCY)),
            capturing: Arc::new(Semaphore::new(1)),
            ticks,
            outbound,
            feed: Arc::new(Mutex::new(sender)),
            unclaimed: Mutex::new(Some(receiver)),
        })
    }

    /// Compiles `component` and starts a unit of it, which nothing can reach until
    /// [`Units::install`] puts it under an app's name. The unit says which kind it is.
    ///
    /// A stateful unit starts its instance here, and its driver and supervisor tasks with it, so
    /// a component that cannot start, or not within [`START_LIMIT`], gives no unit.
    ///
    /// # Errors
    ///
    /// Returns [`UnitError::InvalidComponent`] if the bytes are not a component that exports
    /// either `wasi:http/handler@0.3` or `wasi:http/incoming-handler@0.2` using only the
    /// interfaces a unit gets, or a stateful component cannot start, and [`UnitError::Host`] if
    /// the compiling thread fails.
    pub async fn load(&self, component: &[u8]) -> Result<Unit, UnitError> {
        let digest: [u8; 32] = Sha256::digest(component).into();
        let deployed: Arc<[u8]> = Arc::from(component);
        let compiled = compile_blocking(&self.engine, &self.linker, &deployed, &deployed).await?;
        self.start_unit(digest, deployed, compiled, false).await
    }

    /// Puts `unit` under `app`, replacing the unit installed under that name, if any: requests
    /// waiting for a turn on the old one fail with [`UnitError::Gone`], and requests in flight
    /// finish on the unit they started with.
    pub fn install(&self, app: &str, mut unit: Unit) {
        let Some(loaded) = unit.loaded.take() else {
            return;
        };
        let replaced = self
            .components
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(app.to_owned(), loaded);
        if let Some(replaced) = replaced {
            replaced.gone.close();
        }
    }

    /// Makes the unit for `compiled`, which is not under any app name yet. A stateful unit starts
    /// its instance here, and its driver and supervisor with it, after everything that can fail.
    /// `deployed` is the component the unit was deployed from. A restored unit, which starts from
    /// a snapshot instead, is frozen from the start: every turn is taken.
    async fn start_unit(
        &self,
        digest: [u8; 32],
        deployed: Arc<[u8]>,
        compiled: Compiled,
        restoring: bool,
    ) -> Result<Unit, UnitError> {
        let id = UnitId(NEXT_UNIT.fetch_add(1, Ordering::Relaxed));
        let gone = Arc::new(Semaphore::new(0));
        let (kind, started) = match compiled {
            Compiled::Stateless(pre) => {
                let unit = stateless::Unit {
                    engine: self.engine.clone(),
                    ticks: Arc::clone(&self.ticks),
                    outbound: Arc::clone(&self.outbound),
                    pre,
                    turns: Arc::new(Semaphore::new(UNIT_CONCURRENCY)),
                    line: Arc::new(Semaphore::new(UNIT_CONCURRENCY)),
                };
                (Kind::Stateless(Arc::new(unit)), None)
            }

            Compiled::Stateful(build) => {
                let build = Arc::new(build);
                // A restored unit compiles the deployed component only when it restarts.
                let fresh = (!restoring).then(|| Arc::clone(&build));
                let unit = Arc::new(stateful::Unit::new(
                    self,
                    id,
                    deployed,
                    fresh,
                    Arc::clone(&gone),
                ));
                let started = unit.instantiate(&build).await?;
                (Kind::Stateful(unit), Some(started))
            }
        };

        let frozen = if restoring {
            let (turns, count) = kind.turns();
            let every_turn = Arc::clone(turns)
                .try_acquire_many_owned(count)
                .map_err(|error| UnitError::Host(error.to_string()))?;
            Some(every_turn)
        } else {
            None
        };
        if let (Kind::Stateful(unit), Some(started)) = (&kind, started) {
            let driver = tokio::spawn(stateful::drive(Arc::clone(unit), started));
            tokio::spawn(stateful::supervise(Arc::clone(unit), driver));
        }

        let unit_kind = kind.unit_kind();
        let loaded = Loaded {
            id,
            digest,
            gone,
            kind,
            frozen: tokio::sync::Mutex::new(frozen),
            thaw: Notify::new(),
        };
        Ok(Unit {
            loaded: Some(Arc::new(loaded)),
            id,
            kind: unit_kind,
        })
    }

    /// The unit installed under `app`.
    fn find(&self, app: &str) -> Option<Arc<Loaded>> {
        self.components
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(app)
            .map(Arc::clone)
    }

    /// `unit`, while it is installed.
    fn find_unit(&self, unit: UnitId) -> Option<Arc<Loaded>> {
        self.components
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .find(|loaded| loaded.id == unit)
            .map(Arc::clone)
    }

    /// Unloads `unit`, if it is installed. A unit that was replaced or unloaded already is left
    /// alone, and so is whatever replaced it. Requests waiting for a turn fail with
    /// [`UnitError::Gone`]; requests in flight finish.
    pub fn unload(&self, unit: UnitId) {
        let mut components = self
            .components
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let app = components
            .iter()
            .find(|(_, loaded)| loaded.id == unit)
            .map(|(app, _)| app.clone());
        let removed = app.and_then(|app| components.remove(&app));
        drop(components);
        if let Some(removed) = removed {
            removed.gone.close();
        }
    }

    /// Whether a component whose bytes have this SHA-256 digest is loaded under `app`.
    pub fn loaded(&self, app: &str, digest: &[u8; 32]) -> bool {
        self.find(app)
            .is_some_and(|loaded| loaded.digest == *digest)
    }

    /// Waits for a turn at the unit loaded under `app`, as `queue` says. Hand the request to the
    /// turn with [`Turn::handle`]; its deadline counts from now. A stateless unit's turn comes
    /// with one of the machine's places for such units.
    ///
    /// # Errors
    ///
    /// Returns [`UnitError::NotLoaded`] if nothing is loaded under `app`, [`UnitError::Busy`] if
    /// no turn comes within [`ADMIT_LIMIT`], [`UnitError::Full`] if `queue` is
    /// [`Queue::OnlyWhileFrozen`] and no turn is free once the unit is not frozen,
    /// [`UnitError::Gone`] if the unit is unloaded or replaced while the request waits,
    /// [`UnitError::InvalidComponent`] if a stateful unit could not start again after a restart,
    /// and [`UnitError::Host`] if the unit host failed.
    pub async fn admit(&self, app: &str, queue: Queue) -> Result<Turn, UnitError> {
        let loaded = self.find(app).ok_or(UnitError::NotLoaded)?;

        let waiting = async {
            if queue == Queue::OnlyWhileFrozen {
                loaded.thawed().await;
            }

            match &loaded.kind {
                Kind::Stateless(unit) => unit
                    .admit(app, &self.places, queue)
                    .await
                    .map(TurnKind::Stateless),
                Kind::Stateful(unit) => unit.admit(app, queue).await.map(TurnKind::Stateful),
            }
        };

        // `gone` has no permits, so waiting for one ends only when it is closed.
        tokio::select! {
            biased;
            _ = loaded.gone.acquire() => Err(UnitError::Gone),
            turn = tokio::time::timeout(ADMIT_LIMIT, waiting) => {
                turn.unwrap_or(Err(UnitError::Busy)).map(|kind| Turn { kind })
            }
        }
    }

    /// The restarts of stateful units, as `(unit, restart)`, each reported once and in order,
    /// without polling. Restarts from before the first call are kept for it. A later call starts a
    /// new feed: it gets the restarts from then on, and the earlier receiver ends. The machine
    /// reads this to tell the mainframe why a unit restarted.
    pub fn restarts(&self) -> mpsc::UnboundedReceiver<(UnitId, Restart)> {
        if let Some(first) = self
            .unclaimed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            return first;
        }

        let (sender, receiver) = mpsc::unbounded_channel();
        *self.feed.lock().unwrap_or_else(PoisonError::into_inner) = sender;
        receiver
    }
}

impl Drop for Units {
    /// Unloads everything, which ends the supervisors of stateful units once their requests have.
    fn drop(&mut self) {
        let components = std::mem::take(
            &mut *self
                .components
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        for loaded in components.values() {
            loaded.gone.close();
        }
    }
}

impl Turn {
    /// Hands `request` to the unit. Returns once the guest has produced status and headers; the
    /// body follows as the guest writes it. The request has [`UNIT_DEADLINE`] from the turn. Its
    /// `x-big-iron-hops` header says how many calls deep it is, 0 without one; the calls its unit
    /// makes while it is in flight are at least one deeper (see [`calls`]).
    ///
    /// # Errors
    ///
    /// Returns [`UnitError::DeadlineExceeded`] if the guest produces no response in time,
    /// [`UnitError::Trapped`] if it crashes first (on a stateful unit, also when another request
    /// crashes it or it runs out of memory), [`UnitError::Restarted`] if a stateful unit is
    /// restarted because a request was stuck, [`UnitError::Failed`] or [`UnitError::Abandoned`]
    /// if it answers with an error or not at all, [`UnitError::InvalidRequest`] if the request
    /// names no host or its hops are not a number, and [`UnitError::Host`] if the store cannot be
    /// set up.
    pub async fn handle<B>(
        self,
        request: hyper::Request<B>,
    ) -> Result<hyper::Response<UnitBody>, UnitError>
    where
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<Box<dyn Error + Send + Sync>>,
    {
        let hops = calls::hops(request.headers())?;
        match self.kind {
            TurnKind::Stateless(turn) => turn.handle(request, hops).await,
            TurnKind::Stateful(turn) => turn.handle(request, hops).await,
        }
    }
}

/// Compiles `bytes` on a blocking thread, never on an async worker: it takes seconds of CPU.
/// `deployed` is the component the unit was deployed from, which is `bytes` except for a unit
/// restored from a snapshot.
async fn compile_blocking(
    engine: &Engine,
    linker: &Linker<UnitState>,
    bytes: &Arc<[u8]>,
    deployed: &Arc<[u8]>,
) -> Result<Compiled, UnitError> {
    let engine = engine.clone();
    let linker = linker.clone();
    let bytes = Arc::clone(bytes);
    let deployed = Arc::clone(deployed);
    tokio::task::spawn_blocking(move || compile(&engine, &linker, &bytes, &deployed))
        .await
        .map_err(|error| UnitError::Host(format!("the compiling thread failed: {error}")))?
}

/// Compiles `bytes` and links it, and reads from its exports which kind of unit it is.
///
/// A stateful unit has to be capturable, which the component can only be if Wizer instruments it:
/// that adds accessors for every memory and mutable global, at a cost of 3 to 4 % in speed. So
/// the instrumented component is compiled and run. If Wizer refuses it, or what it makes does not
/// compile, the original is compiled and run instead and the unit is not movable, for the reason
/// Wizer gave. A capture rewrites `deployed`, so a component Wizer could rewrite only into one
/// that cannot be restored, or whose state it could not read, is not movable either. A stateless
/// unit keeps no state to capture, and runs the original.
fn compile(
    engine: &Engine,
    linker: &Linker<UnitState>,
    bytes: &Arc<[u8]>,
    deployed: &Arc<[u8]>,
) -> Result<Compiled, UnitError> {
    let invalid = |error: wasmtime::Error| UnitError::InvalidComponent(format!("{error:#}"));
    let instrumented = Wizer::new()
        .instrument_component(bytes)
        .and_then(|(_context, wasm)| Component::from_binary(engine, &wasm));
    let (mut component, movable) = match instrumented {
        Ok(component) => (
            component,
            rewritable(deployed).map(|()| Arc::clone(deployed)),
        ),
        Err(refusal) => (
            Component::from_binary(engine, bytes).map_err(invalid)?,
            Err(format!("{refusal:#}")),
        ),
    };
    let component_type = component.component_type();
    let exports: Vec<&str> = component_type
        .exports(engine)
        .map(|(name, _)| name)
        .collect();
    let exports_with = |prefix: &str| exports.iter().any(|name| name.starts_with(prefix));
    let stateful = exports_with("wasi:http/handler@0.3.");
    let stateless = exports_with("wasi:http/incoming-handler@0.2.");
    if !stateful && !stateless {
        return Err(UnitError::InvalidComponent(
            "the component exports neither wasi:http/handler@0.3 nor wasi:http/incoming-handler@0.2"
                .to_owned(),
        ));
    }

    if stateful {
        let pre = linker.instantiate_pre(&component).map_err(invalid)?;
        return Ok(Compiled::Stateful(stateful::Build {
            pre: ServicePre::new(pre).map_err(invalid)?,
            movable,
        }));
    }

    if movable.is_ok() {
        component = Component::from_binary(engine, bytes).map_err(invalid)?;
    }

    let pre = linker.instantiate_pre(&component).map_err(invalid)?;
    Ok(Compiled::Stateless(ProxyPre::new(pre).map_err(invalid)?))
}

/// A store for one instance with no files, environment, arguments or network, capped at
/// `memory_cap` bytes of linear memory and at what [`limits`] lets the host hold for it, whose
/// outbound requests are calls that `hooks` hands on. On every epoch tick its guest yields to the
/// async runtime and then carries on.
fn new_store(
    engine: &Engine,
    ticks: &Arc<EpochTicks>,
    memory_cap: usize,
    hooks: CallHooks,
) -> Store<UnitState> {
    let mut table = ResourceTable::new();
    table.set_max_capacity(UNIT_HANDLES);
    let mut http = WasiHttpCtx::new();
    http.set_field_size_limit(UNIT_FIELD_BYTES);
    let mut store = Store::new(
        engine,
        UnitState {
            table,
            wasi: WasiCtx::builder().build(),
            http,
            hooks,
            limits: UnitLimits::new(memory_cap),
            _ticks: Arc::clone(ticks),
        },
    );
    store.limiter(|state| &mut state.limits);
    store.set_hostcall_fuel(UNIT_CALL_BYTES);
    // `None` only without concurrency support, which this engine has.
    if let Some(table) = store.concurrent_resource_table() {
        table.set_max_capacity(UNIT_ASYNC_HANDLES);
    }

    // The deadline is enforced from outside, by ending the task that drives the guest. The yield
    // is tokio's own: Wasmtime's built-in yield (`epoch_deadline_async_yield_and_update`)
    // wakes the task at once, and a worker that only ever finds spinning guests to run then
    // checks its timers so rarely that a 100 ms sleep takes seconds. `tokio::task::yield_now`
    // lets the worker drive its timers before it resumes the guest.
    store.set_epoch_deadline(1);
    store.epoch_deadline_callback(|_| {
        Ok(UpdateDeadline::YieldCustom(
            1,
            Box::pin(tokio::task::yield_now()),
        ))
    });
    store
}

/// Converts an error from the caller's request body into the one `wasi:http` hands the guest.
fn request_body_error(error: impl Into<Box<dyn Error + Send + Sync>>) -> wasmtime_wasi_http::Error {
    let error = error.into();
    if error.is::<LengthLimitError>() {
        wasmtime_wasi_http::Error::HttpRequestBodySize(None)
    } else {
        wasmtime_wasi_http::Error::InternalError(Some(error.to_string()))
    }
}

/// One store's data: WASI with no files, environment, arguments or network, and `wasi:http` whose
/// outbound requests are calls.
struct UnitState {
    table: ResourceTable,
    wasi: WasiCtx,
    http: WasiHttpCtx,
    hooks: CallHooks,
    limits: UnitLimits,
    _ticks: Arc<EpochTicks>,
}

impl WasiView for UnitState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl WasiHttpView for UnitState {
    fn http(&mut self) -> WasiHttpCtxView<'_> {
        WasiHttpCtxView {
            ctx: &mut self.http,
            table: &mut self.table,
            hooks: &mut self.hooks,
        }
    }
}
