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

/// A machine serves apps only while it was in contact with the mainframe at most this long ago.
/// It backs `SelfStop(m)` of `specs/Placement.tla` for a machine that cannot hear the mainframe,
/// and so cannot learn that it was marked down. It is shorter than [`FAILURE_GRACE`] so that a
/// machine cut off from the mainframe stops serving before the leader can mark it down and start
/// its units elsewhere: otherwise an app could answer from two places, one of them stale.
pub const SERVE_LEASE: Duration = Duration::from_secs(10);

const _: () = assert!(
    SERVE_LEASE.as_nanos() < FAILURE_GRACE.as_nanos(),
    "a machine must stop serving before the leader gives its units away"
);

/// The machines `leader` marks down now, in node id order, given what it sees of the other
/// members in `seen`: every machine in `seen` that is not down, whether `Up`, `Joining` or
/// `Draining`, and has been silent for longer than [`FAILURE_GRACE`]. A draining machine is
/// suspected as any other: one that died while draining finishes nothing. Implements both
/// `Detect(m)` and `Suspect(m)` of `specs/Placement.tla`, which the leader cannot tell apart.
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
