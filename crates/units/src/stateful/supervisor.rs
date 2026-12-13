//! The supervisor: the task that enforces a stateful unit's deadlines from outside the store loop
//! and starts a fresh instance when the old one dies or is stuck, enforcing them meanwhile too.

use std::sync::Arc;
use std::time::SystemTime;

use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::Unit;
use crate::{Restart, RestartReason, STUCK_GRACE, UNIT_DEADLINE, UnitError};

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
