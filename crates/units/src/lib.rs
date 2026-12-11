//! Running WebAssembly units with Wasmtime. This crate hides Wasmtime: callers load a component
//! under an app name and hand it HTTP requests.
//!
//! A unit is one running component. Every request gets a fresh store and instance, so no state
//! survives between requests. Each request is held to three limits: [`UNIT_DEADLINE`] of wall
//! time, one of [`UNIT_CONCURRENCY`] places, and [`UNIT_MEMORY`] bytes of linear memory.

use std::collections::HashMap;
use std::error::Error;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::thread;
use std::time::Duration;

use bytes::Bytes;
use http_body::{Body, Frame};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, LengthLimitError};
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio::task::{JoinError, JoinHandle};
use tokio::time::{Instant, Sleep};
use wasmtime::component::{Component, Linker, ResourceTable};
use wasmtime::{Config, Engine, ResourceLimiter, Store, UpdateDeadline};
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiView};
use wasmtime_wasi_http::p2::bindings::ProxyPre;
use wasmtime_wasi_http::p2::bindings::http::types::Scheme;
use wasmtime_wasi_http::p2::body::HyperOutgoingBody;
use wasmtime_wasi_http::{
    RequestOptions, WasiBody, WasiHttpCtx, WasiHttpCtxView, WasiHttpHooks, WasiHttpView,
};

/// Requests that may run in guests at once, across all apps.
pub const UNIT_CONCURRENCY: usize = 4;
/// Bytes one request's instance may hold, all its linear memories together.
pub const UNIT_MEMORY: usize = 32 * 1024 * 1024;
/// Time from the call to [`Units::handle`] to the last byte of the response body, including time
/// spent waiting for a place.
pub const UNIT_DEADLINE: Duration = Duration::from_secs(30);
/// Core instances one request's component may create.
const UNIT_INSTANCES: usize = 16;
/// Linear memories one request's instance may create. Equal to the instance cap: empty memories
/// cost nothing against [`UNIT_MEMORY`], but each reserves address space, so Wasmtime's default
/// of 10,000 would let a guest use up the machine's address space.
const UNIT_MEMORIES: usize = UNIT_INSTANCES;
/// Tables one request's instance may create.
const UNIT_TABLES: usize = 16;
/// Elements one table may grow to; each costs the host a pointer.
const UNIT_TABLE_ELEMENTS: usize = 100_000;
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
    /// The bytes are not a component that answers `wasi:http` requests with the interfaces a unit
    /// gets.
    #[error("not a usable component: {0}")]
    InvalidComponent(String),
    /// The request cannot be handed to a guest, for example because it names no host.
    #[error("the request cannot be handed to a unit: {0}")]
    InvalidRequest(String),
    /// The guest crashed.
    #[error("the unit trapped: {0}")]
    Trapped(String),
    /// The response was not complete within [`UNIT_DEADLINE`].
    #[error("the unit missed its deadline")]
    DeadlineExceeded,
    /// No place among the [`UNIT_CONCURRENCY`] freed up before the request's deadline.
    #[error("no place for the request freed up before its deadline")]
    Busy,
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

/// The WebAssembly engine and the components loaded on this machine, by app name.
pub struct Units {
    engine: Engine,
    linker: Linker<UnitState>,
    components: Mutex<HashMap<String, Arc<Loaded>>>,
    places: Arc<Semaphore>,
    ticks: Arc<EpochTicks>,
}

/// Keeps the epoch ticker thread running. The units hold one and every store holds a clone, so the
/// thread stops only once the units are dropped and no guest can run any more. Stopping it while
/// a guest still ran would strand that guest: without ticks it never yields again, so its task can
/// never be ended and holds its worker thread for good.
struct EpochTicks;

/// A compiled component, prepared once so that each request only instantiates it.
struct Loaded {
    digest: [u8; 32],
    pre: ProxyPre<UnitState>,
}

impl Units {
    /// Builds the engine and starts the thread that bumps its epoch every 100 ms. The thread stops
    /// once the units are dropped and the last request's guest has stopped.
    ///
    /// # Errors
    ///
    /// Returns [`UnitError::Host`] if Wasmtime cannot be configured or the thread cannot start.
    pub fn start() -> Result<Units, UnitError> {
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

        Ok(Units {
            engine,
            linker,
            components: Mutex::new(HashMap::new()),
            places: Arc::new(Semaphore::new(UNIT_CONCURRENCY)),
            ticks,
        })
    }

    /// Compiles `component` and loads it under `app`, replacing any component loaded under that
    /// name. Requests in flight finish on the component they started with.
    ///
    /// # Errors
    ///
    /// Returns [`UnitError::InvalidComponent`] if the bytes are not a component that exports the
    /// `wasi:http` incoming handler using only the interfaces a unit gets, and [`UnitError::Host`]
    /// if the compiling thread fails.
    pub async fn load(&self, app: &str, component: &[u8]) -> Result<(), UnitError> {
        let digest: [u8; 32] = Sha256::digest(component).into();
        let engine = self.engine.clone();
        let linker = self.linker.clone();
        let bytes = component.to_vec();

        // Compiling takes seconds of CPU, so it runs on a blocking thread, never on an async
        // worker.
        let pre = tokio::task::spawn_blocking(move || {
            let component = Component::from_binary(&engine, &bytes)?;
            ProxyPre::new(linker.instantiate_pre(&component)?)
        })
        .await
        .map_err(|error| UnitError::Host(format!("the compiling thread failed: {error}")))?
        .map_err(|error| UnitError::InvalidComponent(format!("{error:#}")))?;

        self.components
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(app.to_owned(), Arc::new(Loaded { digest, pre }));
        Ok(())
    }

    /// Unloads the component loaded under `app`, if any. Requests in flight finish.
    pub fn unload(&self, app: &str) {
        self.components
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(app);
    }

    /// Whether a component whose bytes have this SHA-256 digest is loaded under `app`.
    pub fn loaded(&self, app: &str, digest: &[u8; 32]) -> bool {
        self.components
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(app)
            .is_some_and(|loaded| loaded.digest == *digest)
    }

    /// Hands `request` to a fresh instance of the component loaded under `app`. Returns once the
    /// guest has produced status and headers; the body follows as the guest writes it.
    ///
    /// # Errors
    ///
    /// Returns [`UnitError::NotLoaded`] if nothing is loaded under `app`, [`UnitError::Busy`] if
    /// no place frees up before the deadline, [`UnitError::DeadlineExceeded`] if the guest
    /// produces no response in time, [`UnitError::Trapped`] if it crashes first,
    /// [`UnitError::Failed`] or [`UnitError::Abandoned`] if it answers with an error or not at
    /// all, [`UnitError::InvalidRequest`] if the request names no host, and [`UnitError::Host`]
    /// if the store cannot be set up.
    pub async fn handle<B>(
        &self,
        app: &str,
        request: hyper::Request<B>,
    ) -> Result<hyper::Response<UnitBody>, UnitError>
    where
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<Box<dyn Error + Send + Sync>>,
    {
        let deadline = Instant::now() + UNIT_DEADLINE;
        let loaded = self
            .components
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(app)
            .map(Arc::clone)
            .ok_or(UnitError::NotLoaded)?;

        // The semaphore is never closed, so the only way not to get a place is to run out of
        // time while waiting.
        let Ok(Ok(place)) =
            tokio::time::timeout_at(deadline, Arc::clone(&self.places).acquire_owned()).await
        else {
            return Err(UnitError::Busy);
        };

        let mut store = Store::new(
            &self.engine,
            UnitState {
                table: ResourceTable::new(),
                wasi: WasiCtx::builder().build(),
                http: WasiHttpCtx::new(),
                hooks: NoOutbound,
                limits: UnitLimits::default(),
                _ticks: Arc::clone(&self.ticks),
            },
        );
        store.limiter(|state| &mut state.limits);
        // On every epoch tick the guest yields to the async runtime and then carries on. The
        // deadline is enforced from outside, by ending the task that drives the guest. The yield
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

        // The task and the response body share the place, so it frees only once the guest has
        // stopped and the body is complete or abandoned.
        let place = Arc::new(place);
        let task_place = Arc::clone(&place);
        let mut guest = Guest {
            task: tokio::spawn(async move {
                let _place = task_place;
                let proxy = loaded.pre.instantiate_async(&mut store).await?;
                proxy
                    .wasi_http_incoming_handler()
                    .call_handle(&mut store, incoming, outparam)
                    .await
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
    task: JoinHandle<wasmtime::Result<()>>,
    _place: Arc<OwnedSemaphorePermit>,
}

impl Drop for Guest {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Why a guest task ended without delivering a complete response.
fn guest_failure(ended: Result<wasmtime::Result<()>, JoinError>) -> UnitError {
    match ended {
        Ok(Ok(())) => UnitError::Abandoned,
        Ok(Err(trap)) => UnitError::Trapped(format!("{trap:#}")),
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

/// Converts an error from the caller's request body into the one `wasi:http` hands the guest.
fn request_body_error(error: impl Into<Box<dyn Error + Send + Sync>>) -> wasmtime_wasi_http::Error {
    let error = error.into();
    if error.is::<LengthLimitError>() {
        wasmtime_wasi_http::Error::HttpRequestBodySize(None)
    } else {
        wasmtime_wasi_http::Error::InternalError(Some(error.to_string()))
    }
}

/// One request's store data: WASI with no files, environment, arguments or network, and
/// `wasi:http` with outbound requests refused.
struct UnitState {
    table: ResourceTable,
    wasi: WasiCtx,
    http: WasiHttpCtx,
    hooks: NoOutbound,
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

type Completion = Box<dyn Future<Output = Result<(), wasmtime_wasi_http::Error>> + Send>;
type Sent = Box<
    dyn Future<Output = Result<(hyper::Response<WasiBody>, Completion), wasmtime_wasi_http::Error>>
        + Send,
>;

/// Refuses every outbound request: a unit cannot call out.
struct NoOutbound;

impl WasiHttpHooks for NoOutbound {
    fn send_request(
        &mut self,
        _request: hyper::Request<WasiBody>,
        _options: Option<RequestOptions>,
        _done: Completion,
    ) -> Sent {
        Box::new(async { Err(wasmtime_wasi_http::Error::HttpRequestDenied) })
    }
}

/// Caps one request's instance at [`UNIT_MEMORY`] bytes across all of its linear memories, which
/// Wasmtime's `StoreLimits` counts one by one, and at a few instances and tables.
#[derive(Default)]
struct UnitLimits {
    /// Bytes of linear memory granted so far. A growth that was granted but then failed stays
    /// counted, which only makes the limit stricter.
    memory: usize,
}

impl ResourceLimiter for UnitLimits {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        // A growth past the memory's own maximum fails anyway; do not count it.
        if maximum.is_some_and(|maximum| desired > maximum) {
            return Ok(false);
        }

        let memory = self.memory.saturating_sub(current).saturating_add(desired);
        if memory > UNIT_MEMORY {
            return Ok(false);
        }

        self.memory = memory;
        Ok(true)
    }

    fn table_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(desired <= UNIT_TABLE_ELEMENTS)
    }

    fn instances(&self) -> usize {
        UNIT_INSTANCES
    }

    fn tables(&self) -> usize {
        UNIT_TABLES
    }

    fn memories(&self) -> usize {
        UNIT_MEMORIES
    }
}
