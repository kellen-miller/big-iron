//! The rules for apps and placements.

use std::collections::BTreeSet;

use super::{FOUNDER, assert_rejected_without_change, founded, is_rejected, join, mark_down, set};
use crate::app::{AppName, Component};
use crate::state::{
    APPS_BUDGET, AppCommand, COMPONENT_LIMIT, Command, MachineStatus, NodeId, OVER_BUDGET, Outcome,
    RestartReason, State, UnitRestart,
};

pub(super) fn name(text: &str) -> AppName {
    text.parse().expect("app name")
}

pub(super) fn deploy(app: &str, port: u16, bytes: &[u8]) -> Command {
    Command::App(AppCommand::Deploy {
        name: name(app),
        port,
        component: Component::new(bytes.to_vec()),
    })
}

pub(super) fn place(app: &str, node: NodeId) -> Command {
    Command::App(AppCommand::Place {
        app: name(app),
        node,
    })
}

fn node_of(state: &State, app: &str) -> Option<NodeId> {
    state.placement(&name(app)).map(|placement| placement.node)
}

pub(super) fn incarnation_of(state: &State, app: &str) -> u64 {
    state
        .placement(&name(app))
        .map(|placement| placement.incarnation)
        .expect("the app is placed")
}

fn note_restart(app: &str, incarnation: u64, reason: RestartReason, at: u64) -> Command {
    Command::App(AppCommand::NoteRestart {
        app: name(app),
        incarnation,
        reason,
        at,
    })
}

/// A founded mainframe whose founder votes, with machine 20 up and not voting, 21 still joining
/// and 22 marked down.
pub(super) fn mainframe() -> State {
    let (mut state, _, _) = founded();
    for (node, machine) in [(20, "learner"), (21, "joiner"), (22, "gone")] {
        join(&mut state, node, machine);
    }

    state.set_membership(vec![set(&[FOUNDER])], set(&[20, 22]));
    assert_eq!(state.apply(&mark_down(22)), Outcome::Applied);
    state
}

#[test]
fn deploying_a_new_app_records_it_with_no_placement() {
    let mut state = mainframe();

    assert_eq!(
        state.apply(&deploy("hello", 8080, b"wasm")),
        Outcome::Applied
    );
    let record = state.app(&name("hello")).expect("app");
    assert_eq!(record.port, 8080);
    assert_eq!(record.component.bytes(), b"wasm");
    assert_eq!(state.placement(&name("hello")), None);
    let names: Vec<&str> = state.apps().map(|(app, _)| app.as_str()).collect();
    assert_eq!(names, ["hello"]);
}

#[test]
fn deploying_before_found_is_rejected() {
    let mut state = State::default();
    state.set_membership(vec![set(&[FOUNDER])], BTreeSet::new());

    assert_rejected_without_change(&mut state, &deploy("hello", 8080, b"wasm"));
}

#[test]
fn reserved_ports_are_rejected() {
    let mut state = mainframe();
    for port in [0, 80, 443, 1023, 7443] {
        assert_rejected_without_change(&mut state, &deploy("hello", port, b"wasm"));
    }

    assert_eq!(
        state.apply(&deploy("hello", 1024, b"wasm")),
        Outcome::Applied
    );
}

#[test]
fn a_port_another_app_uses_is_rejected() {
    let mut state = mainframe();
    assert_eq!(
        state.apply(&deploy("first", 8080, b"one")),
        Outcome::Applied
    );

    assert_rejected_without_change(&mut state, &deploy("second", 8080, b"two"));
    assert!(state.app(&name("second")).is_none());
}

#[test]
fn an_empty_or_oversized_component_is_rejected() {
    let mut state = mainframe();

    assert_rejected_without_change(&mut state, &deploy("hello", 8080, b""));
    let oversized = deploy("hello", 8080, &vec![1; COMPONENT_LIMIT + 1]);
    assert!(is_rejected(&state.apply(&oversized)));
    assert!(state.app(&name("hello")).is_none());

    let largest = deploy("hello", 8080, &vec![1; COMPONENT_LIMIT]);
    assert_eq!(state.apply(&largest), Outcome::Applied);
}

#[test]
fn deploying_again_on_the_same_port_replaces_the_component_and_keeps_the_machine() {
    let mut state = mainframe();
    assert_eq!(
        state.apply(&deploy("hello", 8080, b"old")),
        Outcome::Applied
    );
    assert_eq!(state.apply(&place("hello", 20)), Outcome::Applied);

    assert_eq!(
        state.apply(&deploy("hello", 8080, b"new")),
        Outcome::Applied
    );
    assert_eq!(
        state
            .app(&name("hello"))
            .map(|record| record.component.bytes()),
        Some(b"new".as_slice())
    );
    assert_eq!(node_of(&state, "hello"), Some(20));
}

#[test]
fn deploying_again_on_another_port_is_rejected() {
    let mut state = mainframe();
    assert_eq!(
        state.apply(&deploy("hello", 8080, b"old")),
        Outcome::Applied
    );

    assert_rejected_without_change(&mut state, &deploy("hello", 8081, b"new"));
}

#[test]
fn the_components_of_all_apps_must_fit_the_budget() {
    let mut state = mainframe();
    let full = vec![1; COMPONENT_LIMIT];
    assert_eq!(state.apply(&deploy("first", 8080, &full)), Outcome::Applied);
    assert_eq!(
        state.apply(&deploy("second", 8081, &full)),
        Outcome::Applied
    );

    let Outcome::Rejected { reason } = state.apply(&deploy("third", 8082, b"x")) else {
        panic!("a deploy over the budget was applied");
    };
    assert!(reason.starts_with(OVER_BUDGET), "{reason}");
    assert!(reason.contains(&APPS_BUDGET.to_string()), "{reason}");
    assert!(state.app(&name("third")).is_none());

    // Other rejections are told apart by their reason.
    let Outcome::Rejected { reason } = state.apply(&deploy("third", 7443, b"x")) else {
        panic!("a reserved port was applied");
    };
    assert!(!reason.starts_with(OVER_BUDGET), "{reason}");

    // Replacing a component with one of the same size counts the old one as gone.
    let refreshed = vec![2; COMPONENT_LIMIT];
    assert_eq!(
        state.apply(&deploy("second", 8081, &refreshed)),
        Outcome::Applied
    );

    let storage = state.status().storage;
    assert_eq!(
        storage.used,
        u64::try_from(2 * COMPONENT_LIMIT).expect("used")
    );
    assert_eq!(storage.budget, u64::try_from(APPS_BUDGET).expect("budget"));
}

#[test]
fn placing_needs_an_unplaced_app_and_an_up_machine() {
    let mut state = mainframe();
    assert_eq!(
        state.apply(&deploy("hello", 8080, b"wasm")),
        Outcome::Applied
    );

    assert_rejected_without_change(&mut state, &place("missing", FOUNDER));
    // Joining, down and unknown machines are not eligible.
    for node in [21, 22, 99] {
        assert_rejected_without_change(&mut state, &place("hello", node));
    }

    // A machine that does not vote is.
    assert_eq!(state.apply(&place("hello", 20)), Outcome::Applied);
    assert_eq!(node_of(&state, "hello"), Some(20));

    assert_rejected_without_change(&mut state, &place("hello", FOUNDER));
}

#[test]
fn marking_a_machine_down_clears_every_placement_on_it_and_only_those() {
    let mut state = mainframe();
    for (app, port, node) in [("a", 8080, 20), ("b", 8081, FOUNDER), ("c", 8082, 20)] {
        assert_eq!(state.apply(&deploy(app, port, b"wasm")), Outcome::Applied);
        assert_eq!(state.apply(&place(app, node)), Outcome::Applied);
    }

    assert_eq!(state.apply(&mark_down(20)), Outcome::Applied);
    assert_eq!(
        state.machine(20).map(|record| record.status),
        Some(MachineStatus::Down)
    );
    assert_eq!(node_of(&state, "a"), None);
    assert_eq!(node_of(&state, "b"), Some(FOUNDER));
    assert_eq!(node_of(&state, "c"), None);
    assert!(state.app(&name("a")).is_some());
}

#[test]
fn status_lists_apps_with_their_machine_and_digest_but_not_their_bytes() {
    let mut state = mainframe();
    let bytes = b"\x00asm a recognisable component body".to_vec();
    let component = Component::new(bytes.clone());
    assert_eq!(state.apply(&deploy("zeta", 9000, b"z")), Outcome::Applied);
    assert_eq!(
        state.apply(&deploy("alpha", 8080, &bytes)),
        Outcome::Applied
    );
    assert_eq!(state.apply(&place("alpha", 20)), Outcome::Applied);

    let status = state.status();
    let lines: Vec<(&str, u16, Option<&str>)> = status
        .apps
        .iter()
        .map(|line| (line.name.as_str(), line.port, line.placed_on.as_deref()))
        .collect();
    assert_eq!(
        lines,
        [("alpha", 8080, Some("learner")), ("zeta", 9000, None)]
    );
    assert_eq!(status.apps[0].digest, component.digest_hex());
    assert_eq!(
        status.storage.used,
        u64::try_from(bytes.len() + 1).expect("used")
    );

    // The status names the component only by its digest.
    let shown = format!("{status:?}");
    let listed = format!("{bytes:?}");
    assert!(!shown.contains(listed.trim_matches(['[', ']'])), "{shown}");
    assert!(!shown.contains("a recognisable component body"), "{shown}");
}

#[test]
fn app_commands_name_the_app_in_logs() {
    assert_eq!(
        deploy("hello", 8080, b"wasm").to_string(),
        "deploy app hello on port 8080"
    );
    assert_eq!(place("hello", 20).to_string(), "place app hello on node 20");
}

#[test]
fn every_placement_and_redeploy_takes_a_new_incarnation() {
    let mut state = mainframe();
    for (app, port) in [("a", 8080), ("b", 8081)] {
        assert_eq!(state.apply(&deploy(app, port, b"wasm")), Outcome::Applied);
        assert_eq!(state.apply(&place(app, 20)), Outcome::Applied);
    }

    let (a, b) = (incarnation_of(&state, "a"), incarnation_of(&state, "b"));
    assert!(b > a, "{a} then {b}");

    // The same bytes again still give the unit a new incarnation, on the same machine.
    assert_eq!(state.apply(&deploy("a", 8080, b"wasm")), Outcome::Applied);
    let redeployed = incarnation_of(&state, "a");
    assert!(redeployed > b, "{b} then {redeployed}");
    assert_eq!(node_of(&state, "a"), Some(20));
    assert_eq!(incarnation_of(&state, "b"), b);

    // A deploy that is rejected gives nothing away, and a unit placed again after its machine
    // was marked down gets an incarnation never used before.
    assert_rejected_without_change(&mut state, &deploy("a", 8081, b"wasm"));
    assert_eq!(state.apply(&mark_down(20)), Outcome::Applied);
    assert_eq!(state.apply(&place("a", FOUNDER)), Outcome::Applied);
    assert!(incarnation_of(&state, "a") > redeployed);
}

#[test]
fn deploying_an_app_that_is_not_placed_gives_it_no_incarnation() {
    let mut state = mainframe();
    assert_eq!(state.apply(&deploy("a", 8080, b"one")), Outcome::Applied);
    assert_eq!(state.apply(&deploy("a", 8080, b"two")), Outcome::Applied);

    assert_eq!(state.placement(&name("a")), None);
    assert_eq!(state.apply(&place("a", 20)), Outcome::Applied);
    assert_eq!(incarnation_of(&state, "a"), 1);
}

#[test]
fn a_restart_is_kept_for_the_incarnation_it_ran_under_and_cleared_by_a_redeploy() {
    let mut state = mainframe();
    assert_eq!(state.apply(&deploy("a", 8080, b"wasm")), Outcome::Applied);
    assert_eq!(state.apply(&place("a", 20)), Outcome::Applied);
    let running = incarnation_of(&state, "a");

    // Nothing is noted under another incarnation, or for an app that is not placed.
    let other = note_restart("a", running + 1, RestartReason::Stuck, 7);
    assert_rejected_without_change(&mut state, &other);
    let unplaced = note_restart("b", running, RestartReason::Stuck, 7);
    assert_rejected_without_change(&mut state, &unplaced);

    let first = note_restart("a", running, RestartReason::Trapped, 100);
    assert_eq!(state.apply(&first), Outcome::Applied);
    let second = note_restart("a", running, RestartReason::OutOfMemory, 200);
    assert_eq!(state.apply(&second), Outcome::Applied);
    let restart = UnitRestart {
        incarnation: running,
        reason: RestartReason::OutOfMemory,
        at: 200,
    };
    assert_eq!(state.status().apps[0].last_restart, Some(restart));

    // A deploy replaces the unit, so a restart of the old one is stale and the status is clear.
    assert_eq!(state.apply(&deploy("a", 8080, b"wasm")), Outcome::Applied);
    assert_eq!(state.status().apps[0].last_restart, None);
    let stale = note_restart("a", running, RestartReason::Stuck, 300);
    assert_rejected_without_change(&mut state, &stale);
}

#[test]
fn a_restart_does_not_outlive_the_placement_it_belongs_to() {
    let mut state = mainframe();
    for (app, port, node) in [("a", 8080, 20), ("b", 8081, FOUNDER)] {
        assert_eq!(state.apply(&deploy(app, port, b"wasm")), Outcome::Applied);
        assert_eq!(state.apply(&place(app, node)), Outcome::Applied);
        let incarnation = incarnation_of(&state, app);
        let restart = note_restart(app, incarnation, RestartReason::Trapped, 5);
        assert_eq!(state.apply(&restart), Outcome::Applied);
    }

    assert_eq!(state.apply(&mark_down(20)), Outcome::Applied);
    let restarted: Vec<bool> = state
        .status()
        .apps
        .iter()
        .map(|line| line.last_restart.is_some())
        .collect();
    assert_eq!(restarted, [false, true]);

    // Placed again, the unit starts with no restart of its own.
    assert_eq!(state.apply(&place("a", FOUNDER)), Outcome::Applied);
    assert_eq!(state.status().apps[0].last_restart, None);
}

#[test]
fn a_restart_note_older_than_the_one_kept_is_ignored() {
    let mut state = mainframe();
    assert_eq!(state.apply(&deploy("a", 8080, b"wasm")), Outcome::Applied);
    assert_eq!(state.apply(&place("a", 20)), Outcome::Applied);
    let running = incarnation_of(&state, "a");
    let newer = note_restart("a", running, RestartReason::Stuck, 200);
    assert_eq!(state.apply(&newer), Outcome::Applied);

    let older = note_restart("a", running, RestartReason::Trapped, 199);
    assert_rejected_without_change(&mut state, &older);

    // Of two notes with the same time, the later arrival is kept.
    let same_time = note_restart("a", running, RestartReason::OutOfMemory, 200);
    assert_eq!(state.apply(&same_time), Outcome::Applied);
    assert_eq!(
        state.status().apps[0].last_restart,
        Some(UnitRestart {
            incarnation: running,
            reason: RestartReason::OutOfMemory,
            at: 200,
        })
    );
}
