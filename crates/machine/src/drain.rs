//! The end of a drain, which is this machine's own to decide. The leader moves a draining
//! machine's units away (see `big_iron_mainframe::drain`); once nothing is placed on the machine
//! and no move is to or from it, [`run`] closes its app ports, waits for the requests in flight
//! through it to be answered, and proposes `FinishDrain`.
//!
//! The machine finishes itself, rather than the leader marking it down as soon as its last unit
//! has moved, because a machine marked down stops at once. A request the machine accepted and
//! passed on to the unit's new home would then lose its answer.
//!
//! The wait for requests is bounded by [`IN_FLIGHT_LIMIT`], a little longer than the 60 seconds a
//! request passed to another machine may take, and the leader marks a drain down 120 seconds
//! after it first saw it, whatever is left.

use std::sync::Arc;
use std::time::Duration;

use big_iron_mainframe::{Command, MachineCommand, MachineStatus, NodeId, Outcome, State};

use crate::consensus::Consensus;
use crate::ingress::Ingress;

/// How long to wait for the requests in flight to be answered once the ports are closed.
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

/// Finishes the drain of machine `node` when its state shows it empty: closes the app ports of
/// `ingress`, waits until no request is in flight through it, at most [`IN_FLIGHT_LIMIT`], and
/// proposes `FinishDrain` every [`PROPOSE_EVERY`] for as long as the state shows the machine
/// still draining and empty. If a unit or a move reaches the machine before the proposal applies,
/// the state rejects it, and the ports open again and the wait for an empty machine starts over.
/// While the voters would be left without a majority, the state rejects it too; the machine stays
/// empty and closed, and proposes again until another voter that is down has been replaced.
/// It ends when the machine is not draining any more, which is when it is marked down, and the
/// ports stay closed: the machine is stopping.
pub(crate) async fn run(consensus: Arc<Consensus>, ingress: Arc<Ingress>, node: NodeId) {
    let mut states = consensus.state();
    loop {
        // The borrow of the state ends with the statement, before anything else is awaited.
        if states
            .wait_for(|state| progress(state, node) == Progress::Empty)
            .await
            .is_err()
        {
            return;
        }

        tracing::info!("this machine holds nothing any more: closing its app ports");
        ingress.traffic.stop_accepting();
        if tokio::time::timeout(IN_FLIGHT_LIMIT, ingress.traffic.idle())
            .await
            .is_err()
        {
            tracing::warn!(
                "requests were still in flight after {IN_FLIGHT_LIMIT:?}: finishing the drain anyway"
            );
        }

        loop {
            let now = progress(&states.borrow(), node);
            match now {
                Progress::Empty => {
                    propose_finish(&consensus, node).await;
                    tokio::time::sleep(PROPOSE_EVERY).await;
                }

                Progress::Holding => {
                    tracing::info!(
                        "a unit or a move reached this draining machine again: accepting again"
                    );
                    ingress.traffic.accept_again();
                    break;
                }

                Progress::NotDraining => return,
            }
        }
    }
}

/// Proposes `FinishDrain` for `node` once, waiting at most [`CALL_LIMIT`]. Whether it was
/// applied is read from the state, by [`run`], not from here: a rejection is expected when
/// something reached the machine after the proposer looked, or while a voter that is down has not
/// been replaced.
async fn propose_finish(consensus: &Consensus, node: NodeId) {
    let finish = Command::Machine(MachineCommand::FinishDrain { node });
    match tokio::time::timeout(CALL_LIMIT, consensus.propose_through_leader(finish)).await {
        Ok(Ok(Outcome::Applied)) => tracing::info!("proposed the end of the drain"),
        Ok(Ok(Outcome::Rejected { reason })) => {
            tracing::debug!(%reason, "the end of the drain was rejected");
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
}

#[cfg(test)]
mod tests;
