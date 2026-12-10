//! Failure detection: which machines the leader marks down. The leader cannot tell a machine that
//! stopped from one that is only silent, so one rule covers both, and a wrong verdict costs a
//! machine: it is never used again, and its units start elsewhere.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::membership::{Observation, is_responsive};
use crate::state::{MachineStatus, NodeId, State};

/// A machine silent for longer than this is marked down. Long on purpose: emulated machines
/// stall for seconds at a time, and a wrong verdict costs a machine.
pub const FAILURE_GRACE: Duration = Duration::from_secs(15);

/// The machines `leader` marks down now, in node id order, given what it sees of the other
/// members in `seen`: every `Up` or `Joining` machine in `seen` that has been silent for longer
/// than [`FAILURE_GRACE`]. Implements both `Detect(m)` and `Suspect(m)` of `specs/Placement.tla`,
/// which the leader cannot tell apart.
///
/// It returns nothing unless the responsive voters, `leader` among them, are more than half of
/// the voters, so a leader that has lost its followers passes no verdict on them. It also returns
/// nothing while a change of voters is half done: the membership step finishes that change
/// first, and verdicts resume on the next wake.
#[must_use]
pub fn suspects(
    state: &State,
    leader: NodeId,
    seen: &BTreeMap<NodeId, Observation>,
) -> Vec<NodeId> {
    if state.replaced_voters().is_some() {
        return Vec::new();
    }

    let voters = state.voters();
    let responsive = voters
        .iter()
        .filter(|node| is_responsive(**node, leader, seen))
        .count();
    if 2 * responsive <= voters.len() {
        return Vec::new();
    }

    seen.iter()
        .filter(|(node, observation)| {
            **node != leader
                && observation.silent_for > FAILURE_GRACE
                && state
                    .machine(**node)
                    .is_some_and(|record| record.status != MachineStatus::Down)
        })
        .map(|(node, _)| *node)
        .collect()
}

#[cfg(test)]
mod tests;
