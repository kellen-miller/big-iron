//! The time limit of moves and of drains, decided with instants rather than waited for.

use std::collections::BTreeSet;
use std::time::Duration;

use big_iron_mainframe::{Command, MachineCommand, MoveCommand, MoveFailure, State};
use tokio::time::Instant;

use super::{DrainsSeen, MovesSeen, overdue_drains, overdue_moves};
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
