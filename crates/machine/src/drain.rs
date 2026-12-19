//! The end of a drain, which is this machine's own to decide. The leader moves a draining
//! machine's units away (see `big_iron_mainframe::drain`); once nothing is placed on the machine
//! and no move is to or from it, [`run`] closes admission, waits until every answer the machine
//! owes has been written to its connection, and proposes `FinishDrain`.
//!
//! The machine finishes itself, rather than the leader marking it down as soon as its last unit
//! has moved, because a machine marked down stops at once. A request the machine let in and
//! passed on to the unit's new home would then lose its answer.
//!
//! The wait is bounded by [`IN_FLIGHT_LIMIT`], a little longer than the 60 seconds a request
//! passed to another machine may take, and the leader marks a drain down 120 seconds after it
//! first saw it, whatever is left.
//!
//! Once a machine is empty it stays so: the state places nothing on a draining machine, moves
//! nothing to it, and lets a draining machine only go down. So admission, once closed, is never
//! opened again.

use std::sync::Arc;
use std::time::Duration;

use big_iron_mainframe::{Command, MachineCommand, MachineStatus, NodeId, Outcome, State};

use crate::consensus::Consensus;
use crate::ingress::Ingress;

/// How long to wait, once admission is closed, for the requests let in to be answered and every
/// app connection to have written its last answer and closed. What is still running then (a
/// request that outlasts it, or a client that reads an answer more slowly than that) is cut off
/// when the machine stops, as by a machine that dies.
const IN_FLIGHT_LIMIT: Duration = Duration::from_secs(65);
/// How often `FinishDrain` is proposed, while the machine is still draining.
const PROPOSE_EVERY: Duration = Duration::from_secs(1);
/// How long one proposal may take before it is given up and made again.
const CALL_LIMIT: Duration = Duration::from_secs(5);

/// Where a machine's drain stands in the state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Progress {
    /// The machine is not draining: it never was, or it is down.
    NotDraining,
    /// It is draining and a unit is placed on it, or a move is to or from it.
    Holding,
    /// It is draining and holds nothing: only the requests through it are left.
    Empty,
}

fn progress(state: &State, node: NodeId) -> Progress {
    let draining = state
        .machine(node)
        .is_some_and(|record| record.status == MachineStatus::Draining);
    if !draining {
        return Progress::NotDraining;
    }

    let placed_here = state.apps().any(|(app, _)| {
        state
            .placement(app)
            .is_some_and(|placement| placement.node == node)
            || state.moving(app).is_some_and(|moving| moving.to == node)
    });
    if placed_here {
        Progress::Holding
    } else {
        Progress::Empty
    }
}

/// Finishes the drain of machine `node` once its state shows it empty, in three steps: closes
/// admission to `ingress`, waits until what was let in is over, at most [`IN_FLIGHT_LIMIT`], and
/// proposes `FinishDrain` every [`PROPOSE_EVERY`] for as long as the state shows the machine
/// draining. While the voters would be left without a majority the state rejects it; the
/// machine stays empty and closed, and proposes again until another voter that is down has been
/// replaced. It ends when the finish is applied or the machine is not draining any more, which
/// is when it is marked down: the machine is stopping.
pub(crate) async fn run(consensus: Arc<Consensus>, ingress: Arc<Ingress>, node: NodeId) {
    let mut states = consensus.state();
    // The borrow of the state ends with the statement, before anything else is awaited.
    if states
        .wait_for(|state| progress(state, node) == Progress::Empty)
        .await
        .is_err()
    {
        return;
    }

    // 1. Admission closes, in one step with the count of what it let in. From here every request
    //    that arrives, on an app's port, from another machine to `/unit/` or from a unit, is
    //    answered 503 with `retry-after: 1`. The ingress sees it too: it closes every app's port
    //    and tells every app connection to finish the request it serves, write the answer, and
    //    close.
    tracing::info!("this machine holds nothing any more: closing admission and its app ports");
    ingress.traffic.close();

    // 2. The wait for every request let in to be answered and every app connection to have
    //    closed after its last write.
    if tokio::time::timeout(IN_FLIGHT_LIMIT, ingress.traffic.quiet())
        .await
        .is_err()
    {
        tracing::warn!(
            "requests were still in flight after {IN_FLIGHT_LIMIT:?}: finishing the drain anyway"
        );
    }

    // 3. The finish, proposed until it applies. Nothing is let in while admission is closed and
    //    nothing reaches an empty draining machine, so what was quiet stays quiet: no proposal
    //    needs another wait before it.
    let mut refused = None;
    loop {
        let draining = progress(&states.borrow(), node) != Progress::NotDraining;
        if !draining || propose_finish(&consensus, node, &mut refused).await {
            return;
        }

        tokio::time::sleep(PROPOSE_EVERY).await;
    }
}

/// Proposes `FinishDrain` for `node` once, waiting at most [`CALL_LIMIT`], and says whether it
/// was applied. A rejection is expected while a voter that is down has not been replaced; it is
/// logged at info when it begins or its reason changes, with the state's reason, and otherwise
/// at debug, so the log says why the machine is still up without a line every second. `refused`
/// keeps the reason of the last rejection.
async fn propose_finish(consensus: &Consensus, node: NodeId, refused: &mut Option<String>) -> bool {
    let finish = Command::Machine(MachineCommand::FinishDrain { node });
    match tokio::time::timeout(CALL_LIMIT, consensus.propose_through_leader(finish)).await {
        Ok(Ok(Outcome::Applied)) => {
            tracing::info!("the end of the drain was accepted");
            return true;
        }

        Ok(Ok(Outcome::Rejected { reason })) => {
            if refused.as_deref() == Some(reason.as_str()) {
                tracing::debug!(%reason, "the end of the drain was refused again");
            } else {
                tracing::info!(
                    %reason,
                    "the end of the drain was refused; proposing it again every {PROPOSE_EVERY:?}"
                );
            }

            *refused = Some(reason);
        }

        Ok(Err(error)) => {
            tracing::warn!(%error, "could not propose the end of the drain; trying again");
        }

        Err(_) => {
            tracing::warn!(
                "proposing the end of the drain did not finish in {CALL_LIMIT:?}; trying again"
            );
        }
    }

    false
}

#[cfg(test)]
mod tests;
