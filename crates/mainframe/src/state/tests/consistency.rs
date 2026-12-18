//! A state that was read must be consistent, and its counters end rather than wrap.

use std::collections::{BTreeMap, BTreeSet};

use big_iron_proto::generated::bigiron::v1 as proto;
use buffa::Message as _;

use super::apps::{deploy, incarnation_of, mainframe, name, place};
use super::{FOUNDER, NOW, assert_rejected_without_change};
use crate::app::AppName;
use crate::state::{
    AppCommand, Command, DrainRecord, MachineCommand, MachineRecord, MachineStatus, Move,
    MoveCommand, NodeId, Outcome, Placement, RestartReason, State,
};
use crate::wire::tests::refused;
use crate::wire::{WireError, WireFault};

/// The machine named `learner`: up, and not the founder.
const LEARNER: NodeId = 20;
/// A machine marked down.
const GONE: NodeId = 22;
/// A node id no machine has.
const NOBODY: NodeId = 99;

/// One field of a consistent state changed, and the field the reader must name.
struct Corruption {
    field: &'static str,
    change: fn(&mut State),
}

fn corrupt(field: &'static str, change: fn(&mut State)) -> Corruption {
    Corruption { field, change }
}

fn begin(id: u64, app: &str) -> Command {
    Command::Move(MoveCommand::Begin {
        id,
        app: name(app),
        to: LEARNER,
        now: NOW,
    })
}

fn complete(app: &str, id: u64) -> Command {
    Command::Move(MoveCommand::Complete {
        app: name(app),
        id,
        frozen_millis: 1400,
        now: NOW,
    })
}

/// `web` moved to the learner by move 1 and restarted there, `api` on its way there by move 2,
/// and `idle` deployed and not placed. The incarnations given are 1 to 3.
fn consistent() -> State {
    let mut state = mainframe();
    let commands = [
        deploy("web", 8080, b"wasm"),
        deploy("api", 8081, b"wasm"),
        deploy("idle", 8082, b"wasm"),
        place("web", FOUNDER),
        place("api", FOUNDER),
        begin(1, "web"),
        complete("web", 1),
    ];
    for command in &commands {
        assert_eq!(state.apply(command), Outcome::Applied, "{command}");
    }

    let restart = Command::App(AppCommand::NoteRestart {
        app: name("web"),
        incarnation: incarnation_of(&state, "web"),
        reason: RestartReason::Trapped,
        at: NOW,
    });
    for command in [restart, begin(2, "api")] {
        assert_eq!(state.apply(&command), Outcome::Applied, "{command}");
    }

    state
}

fn read_back(state: &State) -> Result<State, WireError> {
    let bytes = proto::State::from(state.clone()).encode_to_vec();
    State::try_from(proto::State::decode_from_slice(&bytes).expect("decode"))
}

fn placement<'a>(state: &'a mut State, app: &str) -> &'a mut Placement {
    state.placements.get_mut(&name(app)).expect("placed")
}

fn moving(state: &mut State) -> &mut Move {
    state.moves.get_mut(&name("api")).expect("moving")
}

fn record(state: &mut State, node: NodeId) -> &mut MachineRecord {
    state.machines.get_mut(&node).expect("registered")
}

/// A drain that began before move `first_move_id`, of no app.
fn drained(first_move_id: u64) -> DrainRecord {
    DrainRecord {
        first_move_id,
        apps: BTreeSet::new(),
    }
}

/// Sets `node` draining since move `first_move_id`, without the rest of the drain's rule.
fn draining(state: &mut State, node: NodeId, first_move_id: u64) {
    let record = record(state, node);
    record.status = MachineStatus::Draining;
    record.drain = Some(drained(first_move_id));
}

/// Puts the entry of `from` under the name `to`.
fn rename<V>(entries: &mut BTreeMap<AppName, V>, from: &str, to: &str) {
    let entry = entries.remove(&name(from)).expect("entry");
    entries.insert(name(to), entry);
}

fn assert_refused(corruptions: &[Corruption]) {
    let state = consistent();
    for (index, Corruption { field, change }) in corruptions.iter().enumerate() {
        let mut corrupted = state.clone();
        change(&mut corrupted);

        let fault = refused(read_back(&corrupted), field);

        assert_eq!(fault, WireFault::Inconsistent, "case {index}: {field}");
    }
}

#[test]
fn a_consistent_state_is_read() {
    assert!(read_back(&consistent()).is_ok());
}

#[test]
fn a_placement_that_contradicts_the_state_is_refused() {
    assert_refused(&[
        corrupt("PlacementEntry.app", |s| {
            rename(&mut s.placements, "api", "ghost");
        }),
        corrupt("PlacementEntry.node", |s| placement(s, "api").node = NOBODY),
        corrupt("PlacementEntry.node", |s| placement(s, "api").node = GONE),
        corrupt("PlacementEntry.incarnation", |s| {
            placement(s, "api").incarnation = 0;
        }),
        corrupt("PlacementEntry.incarnation", |s| {
            placement(s, "api").incarnation = 4;
        }),
        // The incarnation of `web`.
        corrupt("PlacementEntry.incarnation", |s| {
            placement(s, "api").incarnation = 3;
        }),
        corrupt("PlacementEntry.carried", |s| {
            placement(s, "api").carried = Some(0);
        }),
        corrupt("PlacementEntry.carried", |s| {
            placement(s, "api").carried = Some(3);
        }),
    ]);
}

#[test]
fn a_restart_that_contradicts_the_state_is_refused() {
    assert_refused(&[
        corrupt("RestartEntry.app", |s| {
            rename(&mut s.restarts, "web", "ghost");
        }),
        // `idle` has no placement.
        corrupt("UnitRestart.incarnation", |s| {
            rename(&mut s.restarts, "web", "idle");
        }),
        corrupt("UnitRestart.incarnation", |s| {
            s.restarts.get_mut(&name("web")).expect("noted").incarnation = 1;
        }),
    ]);
}

#[test]
fn a_move_that_contradicts_the_state_is_refused() {
    assert_refused(&[
        corrupt("MoveEntry.app", |s| rename(&mut s.moves, "api", "ghost")),
        corrupt("MoveEntry.app", |s| rename(&mut s.moves, "api", "idle")),
        corrupt("MoveEntry.id", |s| moving(s).id = 0),
        // Begun, but not the last: the id of the move of `web`.
        corrupt("MoveEntry.id", |s| moving(s).id = 1),
        corrupt("MoveEntry.id", |s| moving(s).id = 3),
        corrupt("MoveEntry.to", |s| moving(s).to = NOBODY),
        corrupt("MoveEntry.to", |s| moving(s).to = GONE),
        // The machine `api` is placed on.
        corrupt("MoveEntry.to", |s| moving(s).to = FOUNDER),
        corrupt("State.moves", |s| {
            let second = *moving(s);
            s.moves.insert(name("web"), second);
        }),
    ]);
}

#[test]
fn a_drain_that_contradicts_the_state_is_refused() {
    assert_refused(&[
        // The learner is up and never drained; the founder drains with no record of it.
        corrupt("MachineRecord.drain", |s| {
            record(s, LEARNER).drain = Some(drained(1))
        }),
        corrupt("MachineRecord.drain", |s| {
            record(s, FOUNDER).status = MachineStatus::Draining;
        }),
        // The next move id is 3.
        corrupt("DrainRecord.first_move_id", |s| draining(s, FOUNDER, 4)),
        corrupt("DrainRecord.first_move_id", |s| draining(s, FOUNDER, 0)),
        corrupt("DrainRecord.first_move_id", |s| {
            record(s, GONE).drain = Some(drained(4));
        }),
        // `api` is on its way to the learner.
        corrupt("MoveEntry.to", |s| draining(s, LEARNER, 3)),
    ]);
}

#[test]
fn a_draining_machine_and_one_that_went_down_from_draining_are_read() {
    let mut state = consistent();
    // At its bounds: the drain began before move 1, or just now.
    draining(&mut state, FOUNDER, 1);
    assert!(read_back(&state).is_ok());
    draining(&mut state, FOUNDER, 3);
    assert!(read_back(&state).is_ok());

    record(&mut state, GONE).drain = Some(drained(2));
    assert!(read_back(&state).is_ok());

    let mut drained_by_commands = consistent();
    let command = Command::Machine(MachineCommand::Drain { node: FOUNDER });
    assert_eq!(drained_by_commands.apply(&command), Outcome::Applied);
    assert!(read_back(&drained_by_commands).is_ok());
}

#[test]
fn a_last_move_that_contradicts_the_state_is_refused() {
    assert_refused(&[
        corrupt("LastMoveEntry.app", |s| {
            rename(&mut s.last_moves, "web", "ghost");
        }),
        corrupt("LastMoveEntry.id", |s| {
            s.last_moves.get_mut(&name("web")).expect("ended").id = 0;
        }),
        corrupt("LastMoveEntry.id", |s| {
            s.last_moves.get_mut(&name("web")).expect("ended").id = 3;
        }),
        corrupt("LastMoveEntry.from", |s| {
            s.last_moves.get_mut(&name("web")).expect("ended").from = NOBODY;
        }),
        corrupt("LastMoveEntry.to", |s| {
            s.last_moves.get_mut(&name("web")).expect("ended").to = NOBODY;
        }),
    ]);
}

#[test]
fn counters_at_their_largest_value_reject_what_needs_another() {
    let mut full = consistent();
    full.last_move_id = u64::MAX;
    full.last_incarnation = u64::MAX;
    moving(&mut full).id = u64::MAX;
    let mut state = read_back(&full).expect("state");

    assert_eq!(state.next_move_id(), u64::MAX);
    for command in [
        complete("api", u64::MAX),
        deploy("web", 8080, b"new wasm"),
        place("idle", FOUNDER),
    ] {
        assert_rejected_without_change(&mut state, &command);
    }

    // With no move in progress, so that only the counter stands in the way.
    state.moves.clear();
    assert_rejected_without_change(&mut state, &begin(u64::MAX, "api"));
}
