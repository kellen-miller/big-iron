use std::time::Duration;

use super::{FAILURE_GRACE, suspects};
use crate::membership::Observation;
use crate::membership::tests::{LEADER, gone, mainframe, mark_down, ready, seen, set, silent};
use crate::state::{Command, MachineCommand, MachineStatus, Outcome};

#[test]
fn nobody_silent_marks_nobody_down() {
    let state = mainframe(&[LEADER, 2, 3], &[], &[]);

    assert!(suspects(&state, LEADER, &seen(&[(2, ready()), (3, ready())])).is_empty());
    // Silent for a moment is not silent for the grace period.
    assert!(suspects(&state, LEADER, &seen(&[(2, ready()), (3, silent())])).is_empty());
}

#[test]
fn one_of_three_silent_past_the_grace_is_marked_down() {
    let state = mainframe(&[LEADER, 2, 3], &[], &[]);

    assert_eq!(
        suspects(&state, LEADER, &seen(&[(2, ready()), (3, gone())])),
        vec![3]
    );
}

#[test]
fn two_of_three_silent_marks_nobody_down() {
    let state = mainframe(&[LEADER, 2, 3], &[], &[]);

    // The leader alone is not a majority of the voters: it may be the one cut off.
    assert!(suspects(&state, LEADER, &seen(&[(2, gone()), (3, gone())])).is_empty());
    assert!(suspects(&state, LEADER, &seen(&[(2, silent()), (3, gone())])).is_empty());
    assert!(suspects(&state, LEADER, &seen(&[(3, gone())])).is_empty());
}

#[test]
fn a_machine_silent_for_less_than_the_grace_is_not_marked_down() {
    let state = mainframe(&[LEADER, 2, 3], &[], &[]);
    let at_the_limit = Observation {
        silent_for: FAILURE_GRACE,
        behind: 0,
    };
    let just_past = Observation {
        silent_for: FAILURE_GRACE + Duration::from_millis(1),
        behind: 0,
    };

    assert!(suspects(&state, LEADER, &seen(&[(2, ready()), (3, at_the_limit)])).is_empty());
    assert_eq!(
        suspects(&state, LEADER, &seen(&[(2, ready()), (3, just_past)])),
        vec![3]
    );
}

#[test]
fn a_down_machine_is_never_marked_down_again() {
    let mut state = mainframe(&[LEADER, 2, 3], &[4], &[]);
    mark_down(&mut state, 3);
    mark_down(&mut state, 4);

    assert!(
        suspects(
            &state,
            LEADER,
            &seen(&[(2, ready()), (3, gone()), (4, gone())])
        )
        .is_empty()
    );
}

#[test]
fn a_draining_machine_silent_past_the_grace_is_marked_down_as_any_other() {
    let mut state = mainframe(&[LEADER, 2, 3], &[], &[]);
    let drain = Command::Machine(MachineCommand::Drain { node: 3 });
    assert_eq!(state.apply(&drain), Outcome::Applied);
    assert!(
        suspects(&state, LEADER, &seen(&[(2, ready()), (3, silent())])).is_empty(),
        "a drain is not a verdict"
    );

    assert_eq!(
        suspects(&state, LEADER, &seen(&[(2, ready()), (3, gone())])),
        vec![3]
    );
    mark_down(&mut state, 3);
    assert_eq!(
        state.machine(3).map(|record| record.status),
        Some(MachineStatus::Down)
    );
}

#[test]
fn a_joining_machine_silent_past_the_grace_is_marked_down() {
    // The leader replicates to 4, but the state does not show it as a member yet.
    let state = mainframe(&[LEADER, 2, 3], &[], &[4]);

    assert_eq!(
        suspects(
            &state,
            LEADER,
            &seen(&[(2, ready()), (3, ready()), (4, gone())])
        ),
        vec![4]
    );
}

#[test]
fn a_silent_non_voter_is_marked_down_even_as_the_only_other_machine() {
    let state = mainframe(&[LEADER], &[2], &[]);

    assert_eq!(suspects(&state, LEADER, &seen(&[(2, gone())])), vec![2]);
}

#[test]
fn two_of_five_silent_are_both_marked_down() {
    let state = mainframe(&[LEADER, 2, 3, 4, 5], &[], &[]);
    let observed = seen(&[(2, gone()), (3, ready()), (4, ready()), (5, gone())]);

    assert_eq!(suspects(&state, LEADER, &observed), vec![2, 5]);
}

#[test]
fn nobody_is_marked_down_while_a_change_of_voters_is_half_done() {
    let mut state = mainframe(&[LEADER, 2, 3], &[4, 5], &[]);
    state.set_membership(
        vec![set(&[LEADER, 2, 3]), set(&[LEADER, 2, 3, 4, 5])],
        set(&[]),
    );
    let observed = seen(&[(2, ready()), (3, ready()), (4, ready()), (5, gone())]);

    assert!(suspects(&state, LEADER, &observed).is_empty());
}
