use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use big_iron_identity::{Authority, PendingIdentity};

use super::{MembershipChange, Observation, READY_LAG, RESPONSIVE_WITHIN, next_change};
use crate::failure::FAILURE_GRACE;
use crate::state::{Command, MachineCommand, MachineInfo, NodeId, OperatorGrant, Outcome, State};

pub(crate) const LEADER: NodeId = 1;
/// Seconds since the Unix epoch at which machines are commissioned and admitted.
const NOW: u64 = 1_800_000_000;

pub(crate) fn set(nodes: &[NodeId]) -> BTreeSet<NodeId> {
    nodes.iter().copied().collect()
}

/// A founded mainframe in which every listed node is registered, with the given voters and
/// non-voting members. Registered nodes in neither set stay `Joining`.
pub(crate) fn mainframe(voters: &[NodeId], learners: &[NodeId], joining: &[NodeId]) -> State {
    let authority = Authority::create().expect("authority");
    let mut state = State::default();
    state.set_membership(vec![set(&[LEADER])], BTreeSet::new());
    let info = |node: NodeId| MachineInfo {
        name: format!("machine-{node}"),
        address: "192.0.2.1:7443".parse().expect("address"),
        arch: "x86_64".to_owned(),
    };
    let key = || {
        PendingIdentity::generate()
            .expect("key")
            .public_key()
            .digest()
    };
    let found = Command::Found {
        authority,
        founder: LEADER,
        info: info(LEADER),
        operator: OperatorGrant {
            name: "ada".to_owned(),
            key: key(),
        },
    };
    assert_eq!(state.apply(&found), Outcome::Applied);

    let others = voters
        .iter()
        .chain(learners)
        .chain(joining)
        .filter(|node| **node != LEADER);
    for node in others {
        let key = key();
        let commission = Command::Machine(MachineCommand::Commission {
            code: key.code(),
            issued_at: NOW,
            expires_at: NOW + 900,
        });
        assert_eq!(state.apply(&commission), Outcome::Applied);
        let admit = Command::Machine(MachineCommand::Admit {
            key,
            node: *node,
            info: info(*node),
            now: NOW,
        });
        assert_eq!(state.apply(&admit), Outcome::Applied);
    }

    state.set_membership(vec![set(voters)], set(learners));
    state
}

pub(crate) fn ready() -> Observation {
    Observation {
        silent_for: Duration::from_millis(100),
        behind: 0,
    }
}

pub(crate) fn silent() -> Observation {
    Observation {
        silent_for: RESPONSIVE_WITHIN + Duration::from_millis(1),
        behind: 0,
    }
}

/// A member that has been silent for longer than the failure grace period.
pub(crate) fn gone() -> Observation {
    Observation {
        silent_for: FAILURE_GRACE + Duration::from_secs(1),
        behind: 0,
    }
}

pub(crate) fn seen(observations: &[(NodeId, Observation)]) -> BTreeMap<NodeId, Observation> {
    observations.iter().copied().collect()
}

fn voters(nodes: &[NodeId]) -> Option<MembershipChange> {
    Some(MembershipChange::SetVoters(set(nodes)))
}

pub(crate) fn mark_down(state: &mut State, node: NodeId) {
    assert_eq!(
        state.apply(&Command::Machine(MachineCommand::MarkDown { node })),
        Outcome::Applied
    );
}

#[test]
fn a_joining_machine_that_is_not_a_member_becomes_a_learner_lowest_first() {
    let state = mainframe(&[LEADER], &[], &[7, 5]);

    assert_eq!(
        next_change(&state, LEADER, &seen(&[])),
        Some(MembershipChange::AddLearner(5))
    );
}

#[test]
fn one_ready_non_voter_leaves_the_founder_the_only_voter() {
    let state = mainframe(&[LEADER], &[2], &[]);

    assert_eq!(next_change(&state, LEADER, &seen(&[(2, ready())])), None);
}

#[test]
fn two_ready_non_voters_both_become_voters() {
    let state = mainframe(&[LEADER], &[2, 3], &[]);

    assert_eq!(
        next_change(&state, LEADER, &seen(&[(2, ready()), (3, ready())])),
        voters(&[LEADER, 2, 3])
    );
}

#[test]
fn the_two_lowest_ready_non_voters_are_added() {
    let state = mainframe(&[LEADER, 2, 3], &[4, 5, 6, 7], &[]);
    let observed = seen(&[
        (2, ready()),
        (3, ready()),
        (4, silent()),
        (5, ready()),
        (6, ready()),
        (7, ready()),
    ]);

    assert_eq!(
        next_change(&state, LEADER, &observed),
        voters(&[LEADER, 2, 3, 5, 6])
    );
}

#[test]
fn a_non_voter_that_is_behind_silent_or_unseen_is_not_ready() {
    let state = mainframe(&[LEADER], &[2, 3], &[]);
    let behind = Observation {
        silent_for: Duration::ZERO,
        behind: READY_LAG + 1,
    };
    let at_the_limit = Observation {
        silent_for: RESPONSIVE_WITHIN,
        behind: READY_LAG,
    };

    assert_eq!(
        next_change(&state, LEADER, &seen(&[(2, ready()), (3, behind)])),
        None
    );
    assert_eq!(
        next_change(&state, LEADER, &seen(&[(2, ready()), (3, silent())])),
        None
    );
    assert_eq!(next_change(&state, LEADER, &seen(&[(2, ready())])), None);
    assert_eq!(
        next_change(&state, LEADER, &seen(&[(2, ready()), (3, at_the_limit)])),
        voters(&[LEADER, 2, 3])
    );
}

#[test]
fn three_voters_and_one_ready_non_voter_change_nothing() {
    let state = mainframe(&[LEADER, 2, 3], &[4], &[]);
    let observed = seen(&[(2, ready()), (3, ready()), (4, ready())]);

    assert_eq!(next_change(&state, LEADER, &observed), None);
}

#[test]
fn a_silent_voter_stops_growth() {
    let state = mainframe(&[LEADER, 2, 3], &[4, 5], &[]);
    let observed = seen(&[(2, ready()), (3, silent()), (4, ready()), (5, ready())]);

    assert_eq!(next_change(&state, LEADER, &observed), None);
}

#[test]
fn a_down_voter_stops_growth() {
    let mut state = mainframe(&[LEADER, 2, 3], &[4, 5], &[]);
    assert_eq!(
        state.apply(&Command::Machine(MachineCommand::MarkDown { node: 3 })),
        Outcome::Applied
    );
    let observed = seen(&[(2, ready()), (3, ready()), (4, ready()), (5, ready())]);

    assert_eq!(next_change(&state, LEADER, &observed), None);
}

#[test]
fn a_down_non_voter_never_becomes_a_voter() {
    let mut state = mainframe(&[LEADER], &[2, 3], &[]);
    assert_eq!(
        state.apply(&Command::Machine(MachineCommand::MarkDown { node: 2 })),
        Outcome::Applied
    );

    assert_eq!(
        next_change(&state, LEADER, &seen(&[(2, ready()), (3, ready())])),
        None
    );
}

#[test]
fn a_half_done_change_of_voters_is_finished_first() {
    let mut state = mainframe(&[LEADER, 2, 3], &[], &[9]);
    state.set_membership(vec![set(&[LEADER]), set(&[LEADER, 2, 3])], set(&[]));

    // A machine is joining and voter 3 is silent; finishing the change still comes first.
    let observed = seen(&[(2, ready()), (3, silent())]);
    assert_eq!(
        next_change(&state, LEADER, &observed),
        voters(&[LEADER, 2, 3])
    );
    assert_eq!(next_change(&state, 2, &seen(&[])), voters(&[LEADER, 2, 3]));
}

#[test]
fn every_new_voter_set_has_an_odd_size() {
    let observed = seen(&[
        (2, ready()),
        (3, ready()),
        (4, ready()),
        (5, ready()),
        (6, ready()),
    ]);
    // Voter 3 is down in the last three; it answers in `observed` and is silent in `dead`.
    let mut replaced = [
        mainframe(&[LEADER, 2, 3], &[4], &[]),
        mainframe(&[LEADER, 2, 3], &[4, 5, 6], &[]),
        mainframe(&[LEADER, 2, 3, 5, 6], &[4], &[]),
    ];
    for state in &mut replaced {
        mark_down(state, 3);
    }

    let cases = [
        mainframe(&[LEADER], &[2], &[]),
        mainframe(&[LEADER], &[2, 3], &[]),
        mainframe(&[LEADER], &[2, 3, 4], &[]),
        mainframe(&[LEADER, 2, 3], &[4], &[]),
        mainframe(&[LEADER, 2, 3], &[4, 5, 6], &[]),
    ];
    let mut dead = observed.clone();
    dead.insert(3, gone());

    let mut answers = 0;
    for (state, observed) in cases
        .iter()
        .map(|state| (state, &observed))
        .chain(replaced.iter().map(|state| (state, &dead)))
    {
        if let Some(MembershipChange::SetVoters(new)) = next_change(state, LEADER, observed) {
            assert_eq!(new.len() % 2, 1, "{new:?}");
            answers += 1;
        }
    }

    assert_eq!(answers, 6);
}

#[test]
fn a_down_non_voter_is_dropped_once_it_is_silent() {
    let mut state = mainframe(&[LEADER, 2, 3], &[4, 5], &[]);
    mark_down(&mut state, 5);
    mark_down(&mut state, 4);
    let voters_ready = [(2, ready()), (3, ready())];

    // Both still answer: they may not know yet that they are down.
    let answering = seen(&[voters_ready[0], voters_ready[1], (4, ready()), (5, ready())]);
    assert_eq!(next_change(&state, LEADER, &answering), None);

    // Silent, or no longer seen at all: the lowest is dropped first.
    let quiet = seen(&[voters_ready[0], voters_ready[1], (5, silent())]);
    assert_eq!(
        next_change(&state, LEADER, &quiet),
        Some(MembershipChange::DropLearner(4))
    );
}

#[test]
fn a_down_silent_voter_is_swapped_for_a_ready_non_voter() {
    let mut state = mainframe(&[LEADER, 2, 3], &[4], &[]);
    mark_down(&mut state, 3);

    let answer = next_change(
        &state,
        LEADER,
        &seen(&[(2, ready()), (3, gone()), (4, ready())]),
    );
    assert_eq!(answer, voters(&[LEADER, 2, 4]));
    // Silent just past the responsive window is enough; the grace period is the verdict's.
    assert_eq!(
        next_change(
            &state,
            LEADER,
            &seen(&[(2, ready()), (3, silent()), (4, ready())])
        ),
        voters(&[LEADER, 2, 4])
    );
    // A voter the leader no longer sees at all counts as silent.
    assert_eq!(
        next_change(&state, LEADER, &seen(&[(2, ready()), (4, ready())])),
        voters(&[LEADER, 2, 4])
    );
}

#[test]
fn a_draining_non_voter_never_becomes_a_voter() {
    let mut state = mainframe(&[LEADER, 2, 3], &[4, 5], &[]);
    assert_eq!(
        state.apply(&Command::Machine(MachineCommand::Drain { node: 4 })),
        Outcome::Applied
    );
    mark_down(&mut state, 3);
    let all_ready = [(2, ready()), (3, gone()), (4, ready()), (5, ready())];

    // The lowest ready non-voter is draining, so the next one takes the place.
    assert_eq!(
        next_change(&state, LEADER, &seen(&all_ready)),
        voters(&[LEADER, 2, 5])
    );
    // With only the draining one ready, nobody does.
    let only_draining = seen(&[(2, ready()), (3, gone()), (4, ready()), (5, silent())]);
    assert_eq!(next_change(&state, LEADER, &only_draining), None);
}

#[test]
fn a_down_voter_that_still_answers_is_not_swapped() {
    let mut state = mainframe(&[LEADER, 2, 3], &[4], &[]);
    mark_down(&mut state, 3);

    assert_eq!(
        next_change(
            &state,
            LEADER,
            &seen(&[(2, ready()), (3, ready()), (4, ready())])
        ),
        None
    );
}

#[test]
fn a_down_voter_with_no_ready_non_voter_stays_a_voter() {
    let mut state = mainframe(&[LEADER, 2, 3], &[4, 5], &[]);
    mark_down(&mut state, 3);
    mark_down(&mut state, 5);
    let behind = Observation {
        silent_for: Duration::ZERO,
        behind: READY_LAG + 1,
    };

    // 4 is behind and 5 is down but answering: neither replaces 3, and nothing is dropped.
    let observed = seen(&[(2, ready()), (3, gone()), (4, behind), (5, ready())]);
    assert_eq!(next_change(&state, LEADER, &observed), None);
    // With no non-voting member at all.
    let state = {
        let mut state = mainframe(&[LEADER, 2, 3], &[], &[]);
        mark_down(&mut state, 3);
        state
    };
    assert_eq!(
        next_change(&state, LEADER, &seen(&[(2, ready()), (3, gone())])),
        None
    );
}

#[test]
fn of_two_down_voters_the_lowest_is_swapped() {
    let mut state = mainframe(&[LEADER, 2, 3, 4, 5], &[6], &[]);
    mark_down(&mut state, 4);
    mark_down(&mut state, 3);
    let observed = seen(&[
        (2, ready()),
        (3, gone()),
        (4, gone()),
        (5, ready()),
        (6, ready()),
    ]);

    assert_eq!(
        next_change(&state, LEADER, &observed),
        voters(&[LEADER, 2, 4, 5, 6])
    );
}

#[test]
fn nothing_grows_while_a_voter_is_down() {
    let mut state = mainframe(&[LEADER, 2, 3], &[4, 5, 6], &[]);
    mark_down(&mut state, 3);
    let observed = seen(&[
        (2, ready()),
        (3, gone()),
        (4, ready()),
        (5, ready()),
        (6, ready()),
    ]);

    // One swap, never two more voters.
    assert_eq!(
        next_change(&state, LEADER, &observed),
        voters(&[LEADER, 2, 4])
    );
    let answering = seen(&[
        (2, ready()),
        (3, ready()),
        (4, ready()),
        (5, ready()),
        (6, ready()),
    ]);
    assert_eq!(next_change(&state, LEADER, &answering), None);
}

#[test]
fn a_half_done_change_is_finished_before_a_drop_or_a_swap() {
    let mut state = mainframe(&[LEADER, 2, 3], &[4, 5], &[]);
    mark_down(&mut state, 3);
    mark_down(&mut state, 5);
    state.set_membership(
        vec![set(&[LEADER, 2, 3]), set(&[LEADER, 2, 3])],
        set(&[4, 5]),
    );
    let observed = seen(&[(2, ready()), (3, gone()), (4, ready()), (5, gone())]);

    assert_eq!(
        next_change(&state, LEADER, &observed),
        voters(&[LEADER, 2, 3])
    );
}
