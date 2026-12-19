//! The driver: the task that owns a stateful unit's store, runs the unit's requests in it side by
//! side, learns when their guest tasks exit, and captures the instance once the store is idle.
//!
//! Wasmtime tells the store's [`TaskExits`] hook when a call from the host starts a task group,
//! which every task the guest starts from that call joins, and when the group is finished: every
//! task in it has exited. The driver names the request just before it starts the request's task,
//! so the hook knows which request a group is, and the driver marks the request's guest task over
//! when the group finishes. Groups the driver did not name, such as the calls a capture makes,
//! belong to no request.
//!
//! The hook also hears when the store switches into a group and out of it, which it does each
//! time it runs a task of the group, guest or host. While a request's group is entered, the
//! store's `wasi:http` hooks know the request as the one whose task runs: a call the guest makes
//! is sent from the first run of the host's task for it, inside the group of the guest task that
//! sends it. That is not always the request whose code made the call (see [`crate::calls`]), so
//! the hook also keeps the hops of the deepest request whose group has not finished, which every
//! call is given.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::SystemTime;

use bytes::Bytes;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use http_body::{Body, Frame, SizeHint};
use http_body_util::BodyExt;
use tokio::sync::{OwnedSemaphorePermit, mpsc};
use wasmtime::AsContextMut;
use wasmtime::component::{Accessor, ResourceTableError, TaskGroupHook, TaskGroupId};
use wasmtime_wasi_http::handler::{Prepared, Proxy};
use wasmtime_wasi_http::{WasiBody, WasiHttpView};

use super::{CaptureOrder, Job, Started, Starting, Unit, Work};
use crate::calls::{Origin, Running};
use crate::limits::{OverMemory, UNIT_BODIES};
use crate::snapshot::capture_instance;
use crate::{CaptureError, Restart, RestartReason, UnitError, UnitState};

/// Wasmtime's hook into the guest tasks of one store, which reports the requests whose guest
/// task has exited.
pub(super) struct TaskExits {
    /// The request whose task the store starts next, set by the driver while it starts it.
    pub(super) starting: Starting,
    /// The requests whose tasks have not all exited, by task group: those the store has in flight.
    pub(super) running: HashMap<TaskGroupId, (u64, Arc<Origin>)>,
    /// What the store's calls are sent as: the request whose group the store has entered, and the
    /// hops of the deepest request in `running`.
    pub(super) entered: Running,
    /// Where a request goes once its task group has finished. The driver reads it only inside
    /// the store's loop, so the groups a dying store finishes all at once give no turn back: the
    /// supervisor fails those requests with the reason the store died.
    pub(super) exited: mpsc::UnboundedSender<u64>,
}

impl TaskGroupHook for TaskExits {
    fn handle_start(&mut self, id: TaskGroupId) -> wasmtime::Result<()> {
        if let Some(request) = self
            .starting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            self.running.insert(id, request);
            self.entered
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .deepest(self.running.values().map(|(_, origin)| origin));
        }

        Ok(())
    }

    fn handle_enter(&mut self, id: TaskGroupId) -> wasmtime::Result<()> {
        self.entered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .origin = self.running.get(&id).map(|(_, origin)| Arc::clone(origin));
        Ok(())
    }

    fn handle_exit(&mut self, _id: TaskGroupId) -> wasmtime::Result<()> {
        self.entered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .origin = None;
        Ok(())
    }

    fn handle_finish(&mut self, id: TaskGroupId) -> wasmtime::Result<()> {
        if let Some((request, _)) = self.running.remove(&id) {
            self.entered
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .deepest(self.running.values().map(|(_, origin)| origin));
            // A driver that has ended has nothing to be told.
            self.exited.send(request).unwrap_or_default();
        }

        Ok(())
    }
}

/// The driver: owns the instance's store and runs the requests of the unit's queue in it, side by
/// side, until the store dies or the task is ended from outside. An order to capture takes the
/// store out of `run_concurrent` once it is idle, for as long as the capture lasts. Returns why
/// the store died.
pub(crate) async fn drive(unit: Arc<Unit>, started: Started) -> Restart {
    let Started {
        mut store,
        service,
        instance,
        movable,
        handles,
        number,
        starting,
        mut exits,
    } = started;
    let proxy = Proxy::P3(service);
    let mut queue = unit.queue.lock().await;
    let ended = loop {
        let ended = store
            .run_concurrent(async |accessor| {
                serve_until_idle_capture(accessor, &proxy, &unit, &mut queue, &starting, &mut exits)
                    .await
            })
            .await;

        let (order, alone) = match ended {
            Ok(Ok(Some(taken))) => taken,
            Ok(Ok(None)) => break Ok(()),
            // The guest trapped, or can serve no more.
            Ok(Err(error)) | Err(error) => break Err(error),
        };
        let captured = if order.instance == number {
            capture_instance(&mut store, instance, &movable, handles).await
        } else {
            Err(CaptureError::Host(
                "the unit restarted before it was captured".to_owned(),
            ))
        };
        // A caller that has gone has nothing to be told. Another capture on the machine may run
        // only once this one has ended.
        drop(order.reply.send(captured));
        drop(alone);
    };

    let (reason, detail) = match ended {
        Ok(()) => (
            RestartReason::Trapped,
            "the instance stopped serving".to_owned(),
        ),
        Err(error) => {
            let reason = if error.is::<OverMemory>() {
                RestartReason::OutOfMemory
            } else {
                RestartReason::Trapped
            };
            (reason, format!("{error:#}"))
        }
    };
    Restart {
        reason,
        detail,
        at: SystemTime::now(),
    }
}

/// Runs the requests of `queue` in the store, and marks a request's guest task over when the
/// store's hook reports its exit, until an order to capture finds the store idle; returns that
/// order, with the machine's capture permit it took. An order whose deadline passes first is
/// answered [`CaptureError::Busy`], and serving goes on. Fails when the instance can take no
/// further request.
async fn serve_until_idle_capture(
    accessor: &Accessor<UnitState>,
    proxy: &Proxy,
    unit: &Arc<Unit>,
    queue: &mut mpsc::UnboundedReceiver<Work>,
    starting: &Mutex<Option<(u64, Arc<Origin>)>>,
    exits: &mut mpsc::UnboundedReceiver<u64>,
) -> wasmtime::Result<Option<(CaptureOrder, OwnedSemaphorePermit)>> {
    let mut serving = FuturesUnordered::new();
    loop {
        tokio::select! {
            Some(work) = queue.recv() => match work {
                // A request failed while it waited, by a restart, or past its deadline is not run.
                Work::Serve(job) => if unit.take(job.id) {
                    serving.push(serve(accessor, proxy, unit, starting, job));
                },
                // The caller holds every turn, so every request has left flight: the `serving`
                // futures have finished, and nothing a request started is left. A guest task
                // the store still runs is waited for, within the caller's patience. A caller
                // that gives up hands its turns back, so the wait ends then too, for the
                // requests that take them. An order whose caller gave up before this took its
                // permit is not carried out.
                Work::Capture(mut order) => {
                    let claimed = order.alone.lock().unwrap_or_else(PoisonError::into_inner).take();
                    let Some(alone) = claimed else { continue };
                    let idle = std::future::poll_fn(|cx| accessor.poll_no_interesting_tasks(cx));
                    let waited = tokio::select! {
                        () = order.reply.closed() => continue,
                        waited = tokio::time::timeout_at(order.deadline, idle) => waited,
                    };
                    if waited.is_ok() {
                        return Ok(Some((order, alone)));
                    }

                    drop(order.reply.send(Err(CaptureError::Busy)));
                }
            },
            Some(request) = exits.recv() => {
                unit.update(request, |request| request.guest_task = false);
            }
            Some(served) = serving.next(), if !serving.is_empty() => served?,
            else => return Ok(None),
        }
    }
}

/// The body of a request while the instance has it, which counts it among the
/// [`UNIT_BODIES`] until it is dropped.
struct CountedBody {
    body: WasiBody,
    _alive: OwnedSemaphorePermit,
}

impl Body for CountedBody {
    type Data = Bytes;
    type Error = wasmtime_wasi_http::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, wasmtime_wasi_http::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// Runs one request in the store and hands its answer to the caller, if the caller is still there.
/// Fails when the guest holds so many resources of the host that the request does not fit beside
/// them, or keeps so many bodies of requests that it may not have another: it could not be handed
/// any later one either.
async fn serve(
    accessor: &Accessor<UnitState>,
    proxy: &Proxy,
    unit: &Arc<Unit>,
    starting: &Mutex<Option<(u64, Arc<Origin>)>>,
    job: Job,
) -> wasmtime::Result<()> {
    let Job {
        id,
        origin,
        request,
        respond,
    } = job;
    let Ok(alive) = Arc::clone(&unit.bodies).try_acquire_owned() else {
        wasmtime::bail!("the unit keeps the bodies of {UNIT_BODIES} requests, as many as it may");
    };
    let request = request.map(|body| {
        CountedBody {
            body,
            _alive: alive,
        }
        .boxed_unsync()
    });
    let (sender, receiver) = futures::channel::oneshot::channel();
    let (prepared, started) = accessor.with(|mut store| {
        // The store's hook takes the id when the request's task starts, which it does here if
        // the request reaches the guest at all.
        *starting.lock().unwrap_or_else(PoisonError::into_inner) = Some((id, origin));
        let prepared = Prepared::new(
            store.as_context_mut(),
            proxy,
            request,
            UnitState::http,
            sender,
        );
        let unstarted = starting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        (prepared, unstarted.is_none())
    });
    let answer = match prepared {
        Ok(prepared) => match prepared.run(accessor, std::future::pending()).await {
            Ok(_) => receiver
                .await
                .map_err(|_| UnitError::Abandoned)
                .and_then(|reply| reply.map_err(|error| UnitError::Failed(format!("{error:#}")))),
            Err(error) => Err(UnitError::Host(format!("{error:#}"))),
        },
        Err(error) if matches!(error.downcast_ref(), Some(ResourceTableError::Full)) => {
            return Err(error.context("the unit holds as many host resources as it may"));
        }
        // The request never reached the guest. Its fault, if it is the request's, went to `receiver`.
        Err(error) => Err(match receiver.await {
            Ok(Err(cause)) => UnitError::InvalidRequest(format!("{cause:#}")),
            _ => UnitError::Host(format!("{error:#}")),
        }),
    };
    // A caller that has gone drops the answer, and with it the body's hold.
    drop(respond.send(unit.attach(id, answer)));
    unit.update(id, |request| {
        request.answering = false;
        // A request whose task never started has none to wait for.
        request.guest_task &= started;
    });
    Ok(())
}
