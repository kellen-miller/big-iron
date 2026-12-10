use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use big_iron_identity::{Authority, Enrollment, EnrollmentKind, PendingIdentity};

use super::{MembershipChange, Observation, READY_LAG, RESPONSIVE_WITHIN, next_change};
use crate::state::{Claim, Command, MachineInfo, NodeId, Outcome, State};

const LEADER: NodeId = 1;

fn set(nodes: &[NodeId]) -> BTreeSet<NodeId> {
    nodes.iter().copied().collect()
}

/// A founded mainframe in which every listed node is registered, with the given voters and
/// non-voting members. Registered nodes in neither set stay `Joining`.
fn mainframe(voters: &[NodeId], learners: &[NodeId], joining: &[NodeId]) -> State {
    let authority = Authority::create().expect("authority");
    let mut state = State::default();
    state.set_membership(vec![set(&[LEADER])], BTreeSet::new());
    let info = |node: NodeId| MachineInfo {
        name: format!("machine-{node}"),
        address: "192.0.2.1:7443".parse().expect("address"),
        arch: "x86_64".to_owned(),
    };
    let found = Command::Found {
        authority: authority.clone(),
        founder: LEADER,
        info: info(LEADER),
    };
    assert_eq!(state.apply(&found), Outcome::Applied);

    let others = voters
        .iter()
        .chain(learners)
        .chain(joining)
        .filter(|node| **node != LEADER);
    for node in others {
        let enrollment = Enrollment::create(
            EnrollmentKind::Machine,
            authority.certificate().fingerprint(),
            Vec::new(),
            Duration::from_secs(600),
        )
        .expect("enrollment");
        let issue = Command::IssueEnrollment {
            id: enrollment.id,
            digest: enrollment.secret_digest(),
            kind: EnrollmentKind::Machine,
            expires_at: enrollment.expires_at,
        };
        assert_eq!(state.apply(&issue), Outcome::Applied);
        let redeem = Command::RedeemEnrollment {
            id: enrollment.id,
            key: PendingIdentity::generate()
                .expect("key")
                .public_key()
                .digest(),
            claim: Claim::Machine {
                node: *node,
                info: info(*node),
            },
        };
        assert_eq!(state.apply(&redeem), Outcome::Applied);
    }

    state.set_membership(vec![set(voters)], set(learners));
    state
}

fn ready() -> Observation {
    Observation {
        silent_for: Duration::from_millis(100),
        behind: 0,
    }
}

fn silent() -> Observation {
    Observation {
        silent_for: RESPONSIVE_WITHIN + Duration::from_millis(1),
        behind: 0,
    }
}

fn seen(observations: &[(NodeId, Observation)]) -> BTreeMap<NodeId, Observation> {
    observations.iter().copied().collect()
}

fn voters(nodes: &[NodeId]) -> Option<MembershipChange> {
    Some(MembershipChange::SetVoters(set(nodes)))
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
        state.apply(&Command::MarkMachineDown { node: 3 }),
        Outcome::Applied
    );
    let observed = seen(&[(2, ready()), (3, ready()), (4, ready()), (5, ready())]);

    assert_eq!(next_change(&state, LEADER, &observed), None);
}

#[test]
fn a_down_non_voter_never_becomes_a_voter() {
    let mut state = mainframe(&[LEADER], &[2, 3], &[]);
    assert_eq!(
        state.apply(&Command::MarkMachineDown { node: 2 }),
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
    let cases = [
        mainframe(&[LEADER], &[2], &[]),
        mainframe(&[LEADER], &[2, 3], &[]),
        mainframe(&[LEADER], &[2, 3, 4], &[]),
        mainframe(&[LEADER, 2, 3], &[4], &[]),
        mainframe(&[LEADER, 2, 3], &[4, 5, 6], &[]),
    ];

    let mut answers = 0;
    for state in &cases {
        if let Some(MembershipChange::SetVoters(new)) = next_change(state, LEADER, &observed) {
            assert_eq!(new.len() % 2, 1, "{new:?}");
            answers += 1;
        }
    }

    assert_eq!(answers, 3);
}
