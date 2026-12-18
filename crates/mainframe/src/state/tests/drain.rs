//! Draining a machine: how a drain begins, what it records, what it refuses, how it finishes, and
//! what the status and the wire carry of it. The machine drained is the founder, which has `web`
//! and `api`; the learner is the other machine up.

use std::collections::BTreeSet;

use big_iron_proto::generated::bigiron::v1 as proto;

use super::moves::{LATER, abort, applied, begin, complete, placed, read_back};
use super::{FOUNDER, NOW, assert_rejected_for, mark_down};
use crate::app::AppName;
use crate::placement::decide;
use crate::state::{
    AppCommand, Command, DrainRecord, LastMove, MachineCommand, MachineStatus, MachineStatusLine,
    Move, MoveEnd, MoveFailure, NodeId, State,
};
use crate::wire::tests::refused;
use crate::wire::{WireFault, encode_state};

/// The machine named `learner`: up, and not the founder.
const LEARNER: NodeId = 20;
/// A machine that is still joining.
const JOINER: NodeId = 21;
/// A machine marked down.
const GONE: NodeId = 22;
/// A node id no machine has.
const NOBODY: NodeId = 99;
const NOT_DRAINING: &str = "the machine is not draining";
const STILL_PLACED: &str = "a unit is still placed on the machine";
const STILL_MOVING: &str = "a move to or from the machine is in progress";

fn drain(node: NodeId) -> Command {
    Command::Machine(MachineCommand::Drain { node })
}

fn finish(node: NodeId) -> Command {
    Command::Machine(MachineCommand::FinishDrain { node })
}

fn name(app: &str) -> AppName {
    app.parse().expect("app name")
}

fn apps(names: &[&str]) -> BTreeSet<AppName> {
    names.iter().map(|app| name(app)).collect()
}

fn status_of(state: &State, node: NodeId) -> Option<MachineStatus> {
    state.machine(node).map(|record| record.status)
}

fn drain_of(state: &State, node: NodeId) -> Option<DrainRecord> {
    state.machine(node).and_then(|record| record.drain.clone())
}

fn node_of(state: &State, app: &str) -> Option<NodeId> {
    state.placement(&name(app)).map(|placement| placement.node)
}

/// [`placed`] with the founder draining.
fn draining() -> State {
    let mut state = placed();
    applied(&mut state, &drain(FOUNDER));
    state
}

#[test]
fn a_drain_records_the_next_move_id_and_the_apps_placed_on_the_machine() {
    let mut state = placed();
    // A move given up as busy before the drain is not one of the drain's: its id is lower.
    applied(&mut state, &begin(1, "api", LEARNER));
    applied(&mut state, &abort("api", 1, MoveFailure::Busy));

    applied(&mut state, &drain(FOUNDER));

    assert_eq!(status_of(&state, FOUNDER), Some(MachineStatus::Draining));
    assert_eq!(
        drain_of(&state, FOUNDER),
        Some(DrainRecord {
            first_move_id: 2,
            apps: apps(&["api", "web"]),
        })
    );
    assert_eq!(state.next_move_id(), 2);
    // It still has its units, and no other machine has a drain.
    assert_eq!(node_of(&state, "web"), Some(FOUNDER));
    assert_eq!(node_of(&state, "api"), Some(FOUNDER));
    assert_eq!(drain_of(&state, LEARNER), None);
}

#[test]
fn only_a_machine_that_is_up_begins_to_drain() {
    let mut state = placed();
    assert_rejected_for(&mut state, &drain(NOBODY), "no such machine");
    assert_rejected_for(&mut state, &drain(JOINER), "the machine is still joining");
    assert_rejected_for(&mut state, &drain(GONE), "the machine is down");

    applied(&mut state, &drain(FOUNDER));

    assert_rejected_for(
        &mut state,
        &drain(FOUNDER),
        "the machine is already draining",
    );
}

#[test]
fn a_drain_ends_a_move_towards_the_machine_as_superseded() {
    let mut state = placed();
    applied(&mut state, &begin(1, "web", LEARNER));
    applied(&mut state, &complete("web", 1));
    applied(&mut state, &begin(2, "web", FOUNDER));

    applied(&mut state, &drain(FOUNDER));

    assert_eq!(state.moving(&name("web")), None);
    assert_eq!(node_of(&state, "web"), Some(LEARNER));
    assert_eq!(
        state.last_move(&name("web")),
        Some(&LastMove {
            id: 2,
            from: LEARNER,
            to: FOUNDER,
            started_at: NOW,
            at: NOW,
            end: MoveEnd::Aborted(MoveFailure::Superseded),
        })
    );
    assert_eq!(
        drain_of(&state, FOUNDER),
        Some(DrainRecord {
            first_move_id: 3,
            apps: apps(&["api"]),
        })
    );
}

#[test]
fn a_move_away_from_a_draining_machine_goes_on_and_completes() {
    let mut state = placed();
    applied(&mut state, &begin(1, "web", LEARNER));

    applied(&mut state, &drain(FOUNDER));

    assert_eq!(
        state.moving(&name("web")),
        Some(&Move {
            id: 1,
            to: LEARNER,
            started_at: NOW
        })
    );
    applied(&mut state, &complete("web", 1));
    assert_eq!(node_of(&state, "web"), Some(LEARNER));
    applied(&mut state, &begin(2, "api", LEARNER));
}

#[test]
fn nothing_is_placed_on_or_moved_to_a_draining_machine() {
    let mut state = draining();

    let place_idle = |node| AppCommand::Place {
        app: name("idle"),
        node,
    };
    let decided = decide(&state);
    assert!(
        matches!(decided.as_slice(), [Command::App(place)] if *place == place_idle(LEARNER)),
        "{decided:?}"
    );
    assert_rejected_for(
        &mut state,
        &Command::App(place_idle(FOUNDER)),
        "the machine is not up",
    );

    applied(&mut state, &Command::App(place_idle(LEARNER)));
    assert_rejected_for(
        &mut state,
        &begin(1, "idle", FOUNDER),
        "the machine is not up",
    );
}

#[test]
fn finishing_a_drain_needs_a_draining_machine() {
    let mut state = placed();

    assert_rejected_for(&mut state, &finish(NOBODY), "no such machine");
    for node in [FOUNDER, JOINER, GONE] {
        assert_rejected_for(&mut state, &finish(node), NOT_DRAINING);
    }
}

#[test]
fn finishing_a_drain_is_rejected_while_a_unit_is_placed_on_the_machine() {
    let mut state = draining();
    assert_rejected_for(&mut state, &finish(FOUNDER), STILL_PLACED);

    // One unit of two moved away is not enough.
    applied(&mut state, &begin(1, "web", LEARNER));
    applied(&mut state, &complete("web", 1));

    assert_rejected_for(&mut state, &finish(FOUNDER), STILL_PLACED);
    assert_eq!(status_of(&state, FOUNDER), Some(MachineStatus::Draining));
}

#[test]
fn finishing_a_drain_is_rejected_while_a_move_from_the_machine_is_in_progress() {
    let mut state = draining();
    applied(&mut state, &begin(1, "web", LEARNER));
    applied(&mut state, &complete("web", 1));
    applied(&mut state, &begin(2, "api", LEARNER));

    assert_rejected_for(&mut state, &finish(FOUNDER), STILL_MOVING);

    applied(&mut state, &complete("api", 2));
    applied(&mut state, &finish(FOUNDER));
}

#[test]
fn finishing_a_drain_is_rejected_while_a_move_to_the_machine_is_in_progress() {
    let mut state = placed();
    applied(&mut state, &drain(LEARNER));
    // No command leaves a move towards a draining machine: the drain ends it and a begin is
    // refused. The move is set by hand to show that the finish looks for one when it is applied,
    // whatever its proposer saw.
    state.last_move_id = 1;
    state.moves.insert(
        name("web"),
        Move {
            id: 1,
            to: LEARNER,
            started_at: NOW,
        },
    );

    assert_rejected_for(&mut state, &finish(LEARNER), STILL_MOVING);
    assert_eq!(status_of(&state, LEARNER), Some(MachineStatus::Draining));
}

#[test]
fn finishing_an_empty_drain_marks_the_machine_down_and_keeps_its_record() {
    let mut state = draining();
    for (id, app) in [(1, "web"), (2, "api")] {
        applied(&mut state, &begin(id, app, LEARNER));
        applied(&mut state, &complete(app, id));
    }

    applied(&mut state, &finish(FOUNDER));

    assert_eq!(status_of(&state, FOUNDER), Some(MachineStatus::Down));
    let record = DrainRecord {
        first_move_id: 1,
        apps: apps(&["api", "web"]),
    };
    assert_eq!(drain_of(&state, FOUNDER), Some(record.clone()));
    assert_eq!(node_of(&state, "web"), Some(LEARNER));
    assert_eq!(node_of(&state, "api"), Some(LEARNER));
    assert_rejected_for(&mut state, &finish(FOUNDER), NOT_DRAINING);

    let read = read_back(&state);
    assert!(encode_state(&read) == encode_state(&state));
    assert_eq!(drain_of(&read, FOUNDER), Some(record));
}

#[test]
fn marking_a_draining_machine_down_keeps_its_record_and_clears_what_is_left() {
    let mut state = draining();
    applied(&mut state, &begin(1, "web", LEARNER));

    applied(&mut state, &mark_down(FOUNDER));

    assert_eq!(status_of(&state, FOUNDER), Some(MachineStatus::Down));
    assert_eq!(
        drain_of(&state, FOUNDER),
        Some(DrainRecord {
            first_move_id: 1,
            apps: apps(&["api", "web"]),
        })
    );
    assert_eq!(
        (node_of(&state, "web"), node_of(&state, "api")),
        (None, None)
    );
    assert_eq!(
        state.last_move(&name("web")).map(|last| last.end),
        Some(MoveEnd::Aborted(MoveFailure::Superseded))
    );
    assert_eq!(state.moves_in_progress(), 0);
    assert!(read_back(&state).machine(FOUNDER) == state.machine(FOUNDER));
}

#[test]
fn the_status_and_its_json_show_a_draining_machine_and_its_drain() {
    let mut state = draining();
    applied(&mut state, &begin(1, "web", LEARNER));
    applied(&mut state, &complete("web", 1));
    let status = state.status();
    let line = |node: NodeId| {
        status
            .machines
            .iter()
            .find(|line| line.node == node)
            .cloned()
            .expect("line")
    };
    let (founder, learner) = (line(FOUNDER), line(LEARNER));

    assert_eq!(founder.status, MachineStatus::Draining);
    assert_eq!(founder.drain, drain_of(&state, FOUNDER));
    assert_eq!(learner.drain, None);
    let json = serde_json::to_value(&founder).expect("json");
    assert_eq!(json["status"], "Draining");
    assert_eq!(
        json["drain"],
        serde_json::json!({ "first_move_id": 1, "apps": ["api", "web"] })
    );
    for line in [founder, learner] {
        let message = proto::MachineStatusLine::from(line.clone());
        assert_eq!(MachineStatusLine::try_from(message).expect("line"), line);
    }

    // The move that ended during the drain is still the app's last.
    assert_eq!(
        state.last_move(&name("web")).map(|last| (last.id, last.at)),
        Some((1, LATER))
    );
}

#[test]
fn a_drain_record_out_of_order_or_misnamed_is_refused() {
    let record = |apps: &[&str]| proto::DrainRecord {
        first_move_id: 1,
        apps: apps.iter().map(|app| (*app).to_owned()).collect(),
        ..Default::default()
    };

    for apps in [["web", "api"], ["api", "api"]] {
        assert_eq!(
            refused(DrainRecord::try_from(record(&apps)), "DrainRecord.apps"),
            WireFault::NotAscending
        );
    }

    assert_eq!(
        refused(DrainRecord::try_from(record(&["Web"])), "DrainRecord.apps"),
        WireFault::NotAppName
    );
}
