//! Draining a machine: how a drain begins, what `Drain` means in each status, what the record
//! keeps of each app, what a drain refuses, how it finishes, and what the status and the wire
//! carry of it. The machine drained is the founder, which has `web` and `api` and votes with the
//! learner and a third machine.

use std::collections::BTreeMap;

use big_iron_proto::generated::bigiron::v1 as proto;

use super::moves::{LATER, abort, applied, begin, complete, placed, read_back};
use super::{FOUNDER, NOW, assert_rejected_for, join, mark_down, set};
use crate::app::{AppName, Component};
use crate::placement::decide;
use crate::state::{
    AppCommand, AppFate, Command, DrainRecord, LastMove, MachineCommand, MachineStatus,
    MachineStatusLine, Move, MoveEnd, MoveFailure, NodeId, State,
};
use crate::wire::tests::refused;
use crate::wire::{WireFault, encode_state};

/// The machine named `learner`: up, and not the founder.
const LEARNER: NodeId = 20;
/// A machine that is still joining.
const JOINER: NodeId = 21;
/// A machine marked down.
const GONE: NodeId = 22;
/// The third voter.
const THIRD: NodeId = 23;
/// A node id no machine has.
const NOBODY: NodeId = 99;
const NOT_DRAINING: &str = "the machine is not draining";
const STILL_PLACED: &str = "a unit is still placed on the machine";
const STILL_MOVING: &str = "a move to or from the machine is in progress";
/// The fate of an app no move of which has ended in the drain.
const STAYING: AppFate = AppFate::Staying { given_up: None };

pub(super) fn drain(node: NodeId) -> Command {
    Command::Machine(MachineCommand::Drain { node })
}

pub(super) fn finish(node: NodeId) -> Command {
    Command::Machine(MachineCommand::FinishDrain { node })
}

fn name(app: &str) -> AppName {
    app.parse().expect("app name")
}

/// A drain's record of `apps`, each with its fate.
fn record_of(apps: &[(&str, AppFate)]) -> DrainRecord {
    DrainRecord {
        apps: apps.iter().map(|(app, fate)| (name(app), *fate)).collect(),
    }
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

/// [`placed`] with the founder, the learner and a third machine as the voters, so that any one
/// of them can be retired.
fn voting() -> State {
    let mut state = placed();
    join(&mut state, THIRD, "third");
    state.set_membership(vec![set(&[FOUNDER, LEARNER, THIRD])], set(&[GONE]));
    state
}

/// [`voting`] with the founder draining.
fn draining() -> State {
    let mut state = voting();
    applied(&mut state, &drain(FOUNDER));
    state
}

#[test]
fn a_drain_records_the_apps_placed_on_the_machine() {
    let mut state = voting();
    // A move given up as busy before the drain is not the drain's.
    applied(&mut state, &begin(1, "api", LEARNER));
    applied(&mut state, &abort("api", 1, MoveFailure::Busy));

    applied(&mut state, &drain(FOUNDER));

    assert_eq!(status_of(&state, FOUNDER), Some(MachineStatus::Draining));
    assert_eq!(
        drain_of(&state, FOUNDER),
        Some(record_of(&[("api", STAYING), ("web", STAYING)]))
    );
    // It still has its units, and no other machine has a drain.
    assert_eq!(node_of(&state, "web"), Some(FOUNDER));
    assert_eq!(node_of(&state, "api"), Some(FOUNDER));
    assert_eq!(drain_of(&state, LEARNER), None);
}

#[test]
fn a_drain_means_one_thing_in_every_status() {
    let mut state = voting();
    assert_rejected_for(&mut state, &drain(NOBODY), "no such machine");

    // A joining machine holds nothing: it is marked down, with no drain recorded.
    applied(&mut state, &drain(JOINER));
    assert_eq!(status_of(&state, JOINER), Some(MachineStatus::Down));
    assert_eq!(drain_of(&state, JOINER), None);

    // A machine down, or draining already, is left as it is, and the drain is not an error.
    applied(&mut state, &drain(FOUNDER));
    for node in [GONE, JOINER, FOUNDER] {
        let before = encode_state(&state);
        applied(&mut state, &drain(node));
        assert!(
            encode_state(&state) == before,
            "drain of {node} changed the state"
        );
    }

    assert_eq!(status_of(&state, FOUNDER), Some(MachineStatus::Draining));
}

#[test]
fn a_drain_ends_a_move_towards_the_machine_as_superseded() {
    let mut state = voting();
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
        Some(record_of(&[("api", STAYING)]))
    );
}

#[test]
fn a_move_under_way_when_the_drain_began_is_recorded_as_moved_and_stays_so() {
    let mut state = voting();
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
    let moved = AppFate::Moved { to: LEARNER };
    let expected = record_of(&[("api", STAYING), ("web", moved)]);
    assert_eq!(drain_of(&state, FOUNDER), Some(expected.clone()));

    // A later move of the app elsewhere, and a deploy of it, are not the drain's.
    applied(&mut state, &begin(2, "web", THIRD));
    applied(&mut state, &complete("web", 2));
    let deploy = AppCommand::Deploy {
        name: name("web"),
        port: 8080,
        component: Component::new(b"new wasm".to_vec()),
    };
    applied(&mut state, &Command::App(deploy));
    assert_eq!(state.last_move(&name("web")), None);
    assert_eq!(drain_of(&state, FOUNDER), Some(expected));
}

#[test]
fn a_move_given_up_during_the_drain_records_why_until_the_unit_moves() {
    let mut state = draining();
    applied(&mut state, &begin(1, "api", LEARNER));
    applied(&mut state, &abort("api", 1, MoveFailure::Busy));
    let busy = AppFate::Staying {
        given_up: Some(MoveFailure::Busy),
    };
    assert_eq!(
        drain_of(&state, FOUNDER),
        Some(record_of(&[("api", busy), ("web", STAYING)]))
    );

    // The target going down ends the next attempt, and that is why it was given up.
    applied(&mut state, &begin(2, "api", THIRD));
    applied(&mut state, &mark_down(THIRD));
    let target_failed = AppFate::Staying {
        given_up: Some(MoveFailure::TargetFailed),
    };
    assert_eq!(
        drain_of(&state, FOUNDER).map(|drain| drain.apps[&name("api")]),
        Some(target_failed)
    );

    applied(&mut state, &begin(3, "api", LEARNER));
    applied(&mut state, &complete("api", 3));
    assert_eq!(
        drain_of(&state, FOUNDER).map(|drain| drain.apps[&name("api")]),
        Some(AppFate::Moved { to: LEARNER })
    );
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
    let moved = AppFate::Moved { to: LEARNER };
    let record = record_of(&[("api", moved), ("web", moved)]);
    assert_eq!(drain_of(&state, FOUNDER), Some(record.clone()));
    assert_eq!(node_of(&state, "web"), Some(LEARNER));
    assert_eq!(node_of(&state, "api"), Some(LEARNER));
    assert_rejected_for(&mut state, &finish(FOUNDER), NOT_DRAINING);

    let read = read_back(&state);
    assert!(encode_state(&read) == encode_state(&state));
    assert_eq!(drain_of(&read, FOUNDER), Some(record));
}

#[test]
fn marking_a_draining_machine_down_records_the_apps_left_on_it() {
    let mut state = draining();
    applied(&mut state, &begin(1, "api", LEARNER));
    applied(&mut state, &abort("api", 1, MoveFailure::Busy));
    applied(&mut state, &begin(2, "web", LEARNER));

    applied(&mut state, &mark_down(FOUNDER));

    assert_eq!(status_of(&state, FOUNDER), Some(MachineStatus::Down));
    // The move cut off by the machine going down was not given up for a reason of the unit's.
    let busy = AppFate::Left {
        given_up: Some(MoveFailure::Busy),
    };
    let cut_off = AppFate::Left { given_up: None };
    assert_eq!(
        drain_of(&state, FOUNDER),
        Some(record_of(&[("api", busy), ("web", cut_off)]))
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
        serde_json::json!({ "apps": {
            "api": { "Staying": { "given_up": null } },
            "web": { "Moved": { "to": LEARNER } },
        } })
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

/// A drained app's message with `fate`.
fn drained_app(app: &str, fate: Option<proto::AppFate>) -> proto::DrainedApp {
    proto::DrainedApp {
        app: app.to_owned(),
        fate: fate.into(),
        ..Default::default()
    }
}

#[test]
fn a_drain_record_out_of_order_misnamed_or_without_a_fate_is_refused() {
    let staying = || Some(proto::AppFate::from(STAYING));
    let record = |apps: Vec<proto::DrainedApp>| proto::DrainRecord {
        apps,
        ..Default::default()
    };

    for apps in [["web", "api"], ["api", "api"]] {
        let apps = apps.map(|app| drained_app(app, staying())).to_vec();
        assert_eq!(
            refused(DrainRecord::try_from(record(apps)), "DrainRecord.apps"),
            WireFault::NotAscending
        );
    }

    let refusals = [
        (
            drained_app("Web", staying()),
            "DrainedApp.app",
            WireFault::NotAppName,
        ),
        (
            drained_app("web", None),
            "DrainedApp.fate",
            WireFault::Missing,
        ),
        (
            drained_app("web", Some(proto::AppFate::default())),
            "AppFate.kind",
            WireFault::Missing,
        ),
    ];
    for (app, field, fault) in refusals {
        assert_eq!(
            refused(DrainRecord::try_from(record(vec![app])), field),
            fault
        );
    }

    let unspecified = proto::AppFate {
        kind: Some(
            proto::AppStaying {
                given_up: Some(proto::MoveFailure::MOVE_FAILURE_UNSPECIFIED.into()),
                ..Default::default()
            }
            .into(),
        ),
        ..Default::default()
    };
    assert_eq!(
        refused(AppFate::try_from(unspecified), "AppStaying.given_up"),
        WireFault::Unspecified
    );
    // Every fate reads back as it was written.
    let record = DrainRecord {
        apps: BTreeMap::from([(name("web"), AppFate::Left { given_up: None })]),
    };
    assert_eq!(
        DrainRecord::try_from(proto::DrainRecord::from(record.clone())).expect("record"),
        record
    );
}
