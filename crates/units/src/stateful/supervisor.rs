//! The supervisor: the task that enforces a stateful unit's deadlines from outside the store loop
//! and starts a fresh instance when the old one dies or is stuck, enforcing them meanwhile too.

use std::sync::{Arc, PoisonError};
use std::time::SystemTime;

use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::{InFlight, Started, Unit, Work, drive};
use crate::{CaptureError, Restart, RestartReason, STUCK_GRACE, UNIT_DEADLINE, UnitError};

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
                    at: SystemTime::now(),
                });
                let error = UnitError::Trapped(restart.detail.clone());
                let Some(next) = unit.restart(restart, error).await else { return };
                driver = next;
            }
            () = check => {
                if unit.enforce(Instant::now()) {
                    let Some(next) = replace_stuck(&unit, driver).await else { return };
                    driver = next;
                }
            }
            () = unit.changed.notified() => {}
            _ = unit.gone.acquire(), if !closing => closing = true,
        }

        // The unit was seen gone before the requests are looked at, as in `Unit::restart`, which
        // says why: a request that registers after this look sees the unit gone itself.
        if closing && unit.requests().by_id.is_empty() {
            driver.abort();
            return;
        }
    }
}

/// Ends the driver of a unit with a request still in flight long after its deadline, whether its
/// guest never answered or answered and kept working, and starts another. The driver task is
/// ended from outside: that works even while a guest computes without pause, because the engine
/// makes every guest return to the scheduler on each epoch tick.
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
        at: SystemTime::now(),
    };
    unit.restart(restart, UnitError::Restarted).await
}

impl Unit {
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

    /// Starts a fresh instance, which can take a compile and
    /// [`START_LIMIT`](crate::START_LIMIT), and enforces the deadlines of the requests admitted
    /// meanwhile as at any other time. No driver runs, so none of them is taken and none can be
    /// stuck: each fails at its deadline and leaves flight. `None` when the unit is unloaded
    /// first, which ends the start, with every request failed.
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
