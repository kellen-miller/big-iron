//! Who votes. A consensus group of 3 survives one loss; a group of 2 or 4 survives no more than a
//! group of 1 or 3 does, with more machines whose loss matters. So the voters are always an odd
//! number, and every machine beyond that is a non-voting member: a full machine that receives the
//! state but does not vote. The leader changes the membership one step at a time, and
//! [`next_change`] says what the next step is. It never gives up a voter without putting another
//! in its place.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crate::state::{MachineStatus, NodeId, State};

/// A member is responsive when it acknowledged the leader at most this long ago.
pub const RESPONSIVE_WITHIN: Duration = Duration::from_secs(2);

/// A responsive member is ready to vote when it is at most this many log entries behind.
pub const READY_LAG: u64 = 8;

/// What the leader sees of one other member.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Observation {
    /// How long since the member last acknowledged the leader.
    pub silent_for: Duration,
    /// How many log entries the member is behind the leader.
    pub behind: u64,
}

/// One step the leader takes to change the membership.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MembershipChange {
    /// Start replicating to a registered machine as a non-voting member.
    AddLearner(NodeId),
    /// Stop replicating to a non-voting member and remove it from the membership.
    DropLearner(NodeId),
    /// Make these the voters.
    SetVoters(BTreeSet<NodeId>),
}

/// Whether `node` acknowledged `leader` within [`RESPONSIVE_WITHIN`], by what `leader` sees in
/// `seen`. The leader itself is always responsive; a member absent from `seen` is not.
pub(crate) fn is_responsive(
    node: NodeId,
    leader: NodeId,
    seen: &BTreeMap<NodeId, Observation>,
) -> bool {
    node == leader
        || seen
            .get(&node)
            .is_some_and(|observation| observation.silent_for <= RESPONSIVE_WITHIN)
}

/// The next membership step for `leader`, given what it sees of the other members in `seen`, or
/// `None` when the membership should stay as it is. The first rule that matches wins:
///
/// 1. `Finish` of `specs/Placement.tla`: a change of voters that is half done is finished, before
///    anything else. openraft changes the voters with two log entries; if the call that wrote the
///    first was cut off, the group still needs a majority of the old voters as well, until some
///    leader writes the second.
/// 2. The lowest-numbered `Joining` machine that is not yet a member becomes a non-voting member.
///    The specification leaves joining out: every machine is a member from the start.
/// 3. The lowest-numbered non-voting member that is `Down` and not responsive is dropped. The
///    specification has no action for it, because non-voting members are not part of any
///    majority and dropping one changes nothing it checks. It waits until the machine has gone
///    silent, because a machine learns that it was marked down through replication: dropped
///    while it still listens, it might never find out and would keep running.
/// 4. `Replace(d, s)` of `specs/Placement.tla`: the lowest-numbered voter that is `Down` and not
///    responsive is swapped for the lowest-numbered ready non-voting member that is `Up` (not
///    down, and not draining), and the voter set keeps its size. A `Down` voter that still acknowledges the leader is left
///    alone until it stops: swapping it out while it still answers is the one case in which a
///    replacement could strand the mainframe. A `Down` voter with no replacement stays a voter.
/// 5. `Grow(s1, s2)` of `specs/Placement.tla`: when no voter is down, every voter is responsive
///    and at least two `Up` non-voting members are ready, the two lowest-numbered ready ones
///    become voters. Growing needs one more vote than before, so the leader must see every voter.
#[must_use]
pub fn next_change(
    state: &State,
    leader: NodeId,
    seen: &BTreeMap<NodeId, Observation>,
) -> Option<MembershipChange> {
    if state.replaced_voters().is_some() {
        return Some(MembershipChange::SetVoters(state.voters().clone()));
    }

    let voters = state.voters();
    let learners = state.learners();
    let joining = state.machines().find(|(node, record)| {
        record.status == MachineStatus::Joining
            && !voters.contains(node)
            && !learners.contains(node)
    });
    if let Some((node, _)) = joining {
        return Some(MembershipChange::AddLearner(node));
    }

    let down = |node: NodeId| {
        state
            .machine(node)
            .is_some_and(|record| record.status == MachineStatus::Down)
    };
    let responsive = |node: NodeId| is_responsive(node, leader, seen);
    // The leader is never behind itself.
    let ready = |node: NodeId| {
        responsive(node)
            && (node == leader
                || seen
                    .get(&node)
                    .is_some_and(|observation| observation.behind <= READY_LAG))
    };
    let non_voters = || {
        learners
            .iter()
            .copied()
            .filter(|node| !voters.contains(node))
    };

    if let Some(gone) = non_voters().find(|node| down(*node) && !responsive(*node)) {
        return Some(MembershipChange::DropLearner(gone));
    }

    // Only a non-voting member that is `Up` becomes a voter: one that is down never comes back,
    // and one that is draining is on its way out.
    let up = |node: NodeId| {
        state
            .machine(node)
            .is_some_and(|record| record.status == MachineStatus::Up)
    };
    let mut spares = non_voters().filter(|node| up(*node) && ready(*node));
    if voters.iter().any(|node| down(*node)) {
        let dead = voters
            .iter()
            .copied()
            .find(|node| down(*node) && !responsive(*node))?;
        let spare = spares.next()?;
        return Some(MembershipChange::SetVoters(
            voters
                .iter()
                .copied()
                .filter(|node| *node != dead)
                .chain([spare])
                .collect(),
        ));
    }

    if !voters.contains(&leader) || !voters.iter().all(|node| responsive(*node)) {
        return None;
    }

    let promoted: Vec<NodeId> = spares.take(2).collect();
    if promoted.len() < 2 {
        return None;
    }

    Some(MembershipChange::SetVoters(
        voters.iter().copied().chain(promoted).collect(),
    ))
}

// The failure tests build their mainframes with this module's fixture.
#[cfg(test)]
pub(crate) mod tests;
