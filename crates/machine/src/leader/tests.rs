//! The time limit of moves and of drains, decided with instants rather than waited for.

use std::collections::BTreeSet;
use std::time::Duration;

use big_iron_mainframe::{Command, MachineCommand, MoveCommand, MoveFailure, State, drain};
use tokio::time::Instant;

use super::{DrainsSeen, EndsSeen, MovesSeen, overdue_drains, overdue_moves, resting_units};
use crate::join::unix_now;
use crate::two_machines::{OTHER, THIS, app, apply, placed_on};

/// A state with move 1 in progress, whose proposer read `started_at` from its clock.
fn moving_since(started_at: u64) -> State {
    let mut state = placed_on(THIS, b"a component");
    let begin = MoveCommand::Begin {
        id: 1,
        app: app(),
        to: OTHER,
        now: started_at,
    };
    apply(&mut state, &Command::Move(begin));
    state
}

/// Whether `commands` is the one abort of move 1 as timed out.
fn times_out(commands: &[Command]) -> bool {
    matches!(
        commands,
        [Command::Move(MoveCommand::Abort {
            id: 1,
            reason: MoveFailure::TimedOut,
            ..
        })]
    )
}

#[test]
fn a_move_is_timed_from_when_the_leader_saw_it_whatever_its_start_says() {
    let hours = 3 * 60 * 60;
    for started_at in [unix_now() - hours, unix_now() + hours] {
        let state = moving_since(started_at);
        let mut seen = MovesSeen::new();
        let first = Instant::now();
        for after in [0, 119] {
            let now = first + Duration::from_secs(after);
            let aborted = overdue_moves(&state, 1, now, &mut seen);
            assert!(aborted.is_empty(), "after {after} s: {aborted:?}");
        }

        let now = first + Duration::from_secs(121);
        assert!(times_out(&overdue_moves(&state, 1, now, &mut seen)));
    }
}

#[test]
fn a_machine_that_becomes_leader_starts_the_count_again() {
    let state = moving_since(unix_now());
    let mut seen = MovesSeen::new();
    let first = Instant::now();
    assert!(overdue_moves(&state, 1, first, &mut seen).is_empty());

    let again = first + Duration::from_secs(121);
    assert!(overdue_moves(&state, 2, again, &mut seen).is_empty());

    let now = again + Duration::from_secs(121);
    assert!(times_out(&overdue_moves(&state, 2, now, &mut seen)));
}

/// A state in which the machine [`THIS`] is draining.
fn draining() -> State {
    let mut state = placed_on(THIS, b"a component");
    apply(
        &mut state,
        &Command::Machine(MachineCommand::Drain { node: THIS }),
    );
    state
}

#[test]
fn a_drain_is_timed_from_when_the_leader_saw_it() {
    let state = draining();
    let mut seen = DrainsSeen::new();
    let first = Instant::now();
    assert!(overdue_drains(&state, 1, first, &mut seen).is_empty());

    let almost = first + Duration::from_secs(119);
    assert!(overdue_drains(&state, 1, almost, &mut seen).is_empty());

    let late = first + Duration::from_secs(121);
    assert_eq!(
        overdue_drains(&state, 1, late, &mut seen),
        BTreeSet::from([THIS])
    );
}

#[test]
fn a_machine_that_becomes_leader_starts_the_count_of_a_drain_again() {
    let state = draining();
    let mut seen = DrainsSeen::new();
    let first = Instant::now();
    assert!(overdue_drains(&state, 1, first, &mut seen).is_empty());

    let again = first + Duration::from_secs(121);
    assert!(overdue_drains(&state, 2, again, &mut seen).is_empty());

    let late = again + Duration::from_secs(121);
    assert_eq!(
        overdue_drains(&state, 2, late, &mut seen),
        BTreeSet::from([THIS])
    );
}

#[test]
fn a_machine_that_is_not_draining_is_never_overdue_and_is_forgotten() {
    let mut state = draining();
    let mut seen = DrainsSeen::new();
    let first = Instant::now();
    assert!(overdue_drains(&state, 1, first, &mut seen).is_empty());
    assert_eq!(seen.len(), 1);

    apply(
        &mut state,
        &Command::Machine(MachineCommand::MarkDown { node: THIS }),
    );
    let late = first + Duration::from_secs(300);
    assert!(overdue_drains(&state, 1, late, &mut seen).is_empty());
    assert!(seen.is_empty());
}

/// A state in which [`THIS`] is draining and move 1 of its unit, to [`OTHER`], is in progress.
fn draining_while_moving() -> State {
    let mut state = draining();
    let begin = MoveCommand::Begin {
        id: 1,
        app: app(),
        to: OTHER,
        now: unix_now(),
    };
    apply(&mut state, &Command::Move(begin));
    state
}

/// Gives up move 1 as busy, as a source whose clock read `at` proposes it.
fn give_up(state: &mut State, at: u64) {
    let abort = MoveCommand::Abort {
        app: app(),
        id: 1,
        reason: MoveFailure::Busy,
        now: at,
    };
    apply(state, &Command::Move(abort));
}

/// What the leader of term 1 proposes for the drains of `state` at `now`, as its loop does.
fn drain_step(
    state: &State,
    now: Instant,
    drains: &mut DrainsSeen,
    ends: &mut EndsSeen,
) -> Vec<Command> {
    let late = overdue_drains(state, 1, now, drains);
    let resting = resting_units(state, 1, now, ends);
    drain::decide(state, &late, &resting, unix_now())
}

#[test]
fn no_move_is_proposed_while_one_is_in_progress_and_the_next_comes_after_the_rest() {
    let mut state = draining_while_moving();
    let (mut drains, mut ends) = (DrainsSeen::new(), EndsSeen::new());
    let first = Instant::now();
    for tenth in 0..=10 {
        let now = first + Duration::from_millis(100 * tenth);
        let proposed = drain_step(&state, now, &mut drains, &mut ends);
        assert!(proposed.is_empty(), "at {now:?}: {proposed:?}");
    }

    give_up(&mut state, unix_now());
    let ended = first + Duration::from_secs(2);
    for after in [0, 1_900] {
        let now = ended + Duration::from_millis(after);
        let proposed = drain_step(&state, now, &mut drains, &mut ends);
        assert!(proposed.is_empty(), "{after} ms after: {proposed:?}");
    }

    let rested = ended + Duration::from_millis(2_100);
    let proposed = drain_step(&state, rested, &mut drains, &mut ends);
    assert!(
        matches!(
            &proposed[..],
            [Command::Move(MoveCommand::Begin {
                id: 2,
                to: OTHER,
                ..
            })]
        ),
        "{proposed:?}"
    );
}

#[test]
fn the_rest_runs_from_when_the_leader_saw_the_move_end_whatever_its_end_says() {
    let hours = 3 * 60 * 60;
    for at in [unix_now() - hours, unix_now() + hours] {
        let mut state = draining_while_moving();
        give_up(&mut state, at);
        let mut seen = EndsSeen::new();
        let first = Instant::now();
        for after in [0, 1_900] {
            let now = first + Duration::from_millis(after);
            let resting = resting_units(&state, 1, now, &mut seen);
            assert_eq!(resting, BTreeSet::from([app()]), "{after} ms after {at}");
        }

        let rested = first + Duration::from_millis(2_100);
        assert!(resting_units(&state, 1, rested, &mut seen).is_empty());
    }
}

#[test]
fn a_machine_that_becomes_leader_rests_an_ended_move_again() {
    let mut state = draining_while_moving();
    give_up(&mut state, unix_now());
    let mut seen = EndsSeen::new();
    let first = Instant::now();
    assert!(!resting_units(&state, 1, first, &mut seen).is_empty());

    let later = first + Duration::from_secs(3);
    assert!(resting_units(&state, 1, later, &mut seen).is_empty());
    assert!(!resting_units(&state, 2, later, &mut seen).is_empty());

    let rested = later + Duration::from_millis(2_100);
    assert!(resting_units(&state, 2, rested, &mut seen).is_empty());
}

#[test]
fn an_ended_move_is_forgotten_once_no_drain_can_ask_about_it() {
    let mut state = draining_while_moving();
    give_up(&mut state, unix_now());
    let mut seen = EndsSeen::new();
    let first = Instant::now();
    resting_units(&state, 1, first, &mut seen);
    assert_eq!(seen.len(), 1);

    apply(
        &mut state,
        &Command::Machine(MachineCommand::MarkDown { node: THIS }),
    );
    assert!(resting_units(&state, 1, first, &mut seen).is_empty());
    assert!(seen.is_empty());
}
