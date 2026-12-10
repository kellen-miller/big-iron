//! Who votes. A consensus group of 3 survives one loss; a group of 2 or 4 survives no more than a
//! group of 1 or 3 does, with more machines whose loss matters. So the voters are always an odd
//! number, and every machine beyond that is a non-voting member: a full machine that receives the
//! state but does not vote. The leader changes the membership one step at a time, and
//! [`next_change`] says what the next step is.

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
    /// Make these the voters.
    SetVoters(BTreeSet<NodeId>),
}

/// The next membership step for `leader`, given what it sees of the other members in `seen`, or
/// `None` when the membership should stay as it is. The first rule that matches wins:
///
/// 1. A change of voters that is half done is finished, before anything else. openraft changes
///    the voters with two log entries; if the call that wrote the first was cut off, the group
///    still needs a majority of the old voters as well, until some leader writes the second.
/// 2. The lowest-numbered `Joining` machine that is not yet a member becomes a non-voting member.
/// 3. When no voter is down, every voter is responsive and at least two non-voting members are
///    ready, the two lowest-numbered ready ones become voters. Growing needs one more vote than
///    before, so the leader must see every voter.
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

    // The leader is always responsive and never behind itself.
    let responsive = |node: NodeId| {
        node == leader
            || seen
                .get(&node)
                .is_some_and(|observation| observation.silent_for <= RESPONSIVE_WITHIN)
    };
    let ready = |node: NodeId| {
        responsive(node)
            && (node == leader
                || seen
                    .get(&node)
                    .is_some_and(|observation| observation.behind <= READY_LAG))
    };
    let any_voter_down = voters.iter().any(|node| {
        state
            .machine(*node)
            .is_some_and(|record| record.status == MachineStatus::Down)
    });
    if !voters.contains(&leader) || any_voter_down || !voters.iter().all(|node| responsive(*node)) {
        return None;
    }

    // A non-voting member that is down never becomes a voter.
    let promoted: Vec<NodeId> = learners
        .iter()
        .copied()
        .filter(|node| {
            !voters.contains(node)
                && state
                    .machine(*node)
                    .is_some_and(|record| record.status == MachineStatus::Up)
                && ready(*node)
        })
        .take(2)
        .collect();
    if promoted.len() < 2 {
        return None;
    }

    Some(MembershipChange::SetVoters(
        voters.iter().copied().chain(promoted).collect(),
    ))
}

#[cfg(test)]
mod tests;
