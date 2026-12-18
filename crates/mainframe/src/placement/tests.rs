use big_iron_identity::{Authority, PendingIdentity};

use super::decide;
use crate::app::{AppName, Component};
use crate::state::tests::{info, set};
use crate::state::{AppCommand, Command, MachineCommand, NodeId, OperatorGrant, Outcome, State};

const FOUNDER: NodeId = 10;
/// Seconds since the Unix epoch at which commissions are issued.
const NOW: u64 = 1_800_000_000;

fn name(text: &str) -> AppName {
    text.parse().expect("app name")
}

fn apply(state: &mut State, command: &Command) {
    assert_eq!(state.apply(command), Outcome::Applied, "{command}");
}

/// A founded mainframe with the founder and `others` registered, the founder and `voters`
/// voting, `learners` members that do not vote, and every other machine still joining.
fn mainframe(others: &[NodeId], voters: &[NodeId], learners: &[NodeId]) -> State {
    let mut state = State::default();
    apply(
        &mut state,
        &Command::Found {
            authority: Authority::create().expect("authority"),
            founder: FOUNDER,
            info: info("founder"),
            operator: OperatorGrant {
                name: "ada".to_owned(),
                key: PendingIdentity::generate()
                    .expect("key")
                    .public_key()
                    .digest(),
            },
        },
    );
    for node in others {
        let key = PendingIdentity::generate()
            .expect("key")
            .public_key()
            .digest();
        apply(
            &mut state,
            &Command::Machine(MachineCommand::Commission {
                code: key.code(),
                issued_at: NOW,
                expires_at: NOW + 900,
            }),
        );
        apply(
            &mut state,
            &Command::Machine(MachineCommand::Admit {
                key,
                node: *node,
                info: info(&format!("machine-{node}")),
                now: NOW,
            }),
        );
    }

    let mut voting = set(voters);
    voting.insert(FOUNDER);
    state.set_membership(vec![voting], set(learners));
    state
}

fn deploy(state: &mut State, apps: &[&str]) {
    for (port, app) in (8080..).zip(apps) {
        apply(
            state,
            &Command::App(AppCommand::Deploy {
                name: name(app),
                port,
                component: Component::new(b"wasm".to_vec()),
            }),
        );
    }
}

/// The decided placements as (app, node).
fn decided(state: &State) -> Vec<(String, NodeId)> {
    decide(state)
        .into_iter()
        .map(|command| match command {
            Command::App(AppCommand::Place { app, node }) => (app.as_str().to_owned(), node),
            other => panic!("decide returned {other}"),
        })
        .collect()
}

fn pairs(expected: &[(&str, NodeId)]) -> Vec<(String, NodeId)> {
    expected
        .iter()
        .map(|(app, node)| ((*app).to_owned(), *node))
        .collect()
}

#[test]
fn one_app_and_three_machines_goes_to_the_lowest_node_id() {
    let mut state = mainframe(&[3, 7], &[3, 7], &[]);
    deploy(&mut state, &["hello"]);

    assert_eq!(decided(&state), pairs(&[("hello", 3)]));
}

#[test]
fn three_apps_over_three_machines_spread_one_each_in_name_order() {
    let mut state = mainframe(&[3, 7], &[3, 7], &[]);
    deploy(&mut state, &["charlie", "alpha", "bravo"]);

    assert_eq!(
        decided(&state),
        pairs(&[("alpha", 3), ("bravo", 7), ("charlie", FOUNDER)])
    );
}

#[test]
fn existing_placements_count_towards_the_load() {
    let mut state = mainframe(&[3, 7], &[3, 7], &[]);
    deploy(&mut state, &["alpha", "bravo"]);
    apply(
        &mut state,
        &Command::App(AppCommand::Place {
            app: name("bravo"),
            node: 3,
        }),
    );

    assert_eq!(decided(&state), pairs(&[("alpha", 7)]));
}

#[test]
fn joining_and_down_machines_are_never_chosen_and_a_non_voter_is() {
    // 3 is still joining, 5 is down, 7 is up and does not vote; the founder carries one unit.
    let mut state = mainframe(&[3, 5, 7], &[], &[5, 7]);
    apply(
        &mut state,
        &Command::Machine(MachineCommand::MarkDown { node: 5 }),
    );
    deploy(&mut state, &["alpha", "bravo", "charlie", "delta"]);
    apply(
        &mut state,
        &Command::App(AppCommand::Place {
            app: name("alpha"),
            node: FOUNDER,
        }),
    );

    assert_eq!(
        decided(&state),
        pairs(&[("bravo", 7), ("charlie", 7), ("delta", FOUNDER)])
    );
}

#[test]
fn a_machine_marked_down_is_never_chosen_and_its_units_are_placed_again() {
    let mut state = mainframe(&[3], &[3], &[]);
    deploy(&mut state, &["alpha", "bravo"]);
    for command in decide(&state) {
        apply(&mut state, &command);
    }

    let first = state.placement(&name("alpha")).copied().expect("placed");
    assert_eq!(first.node, 3);
    apply(
        &mut state,
        &Command::Machine(MachineCommand::MarkDown { node: 3 }),
    );

    assert_eq!(decided(&state), pairs(&[("alpha", FOUNDER)]));

    for command in decide(&state) {
        apply(&mut state, &command);
    }

    let second = state.placement(&name("alpha")).copied().expect("placed");
    assert_eq!(second.node, FOUNDER);
    assert!(second.incarnation > first.incarnation);
}

#[test]
fn a_draining_machine_is_never_chosen_and_its_units_do_not_count() {
    let mut state = mainframe(&[3, 7], &[3, 7], &[]);
    deploy(&mut state, &["alpha", "bravo", "charlie"]);
    apply(
        &mut state,
        &Command::App(AppCommand::Place {
            app: name("alpha"),
            node: 3,
        }),
    );
    apply(
        &mut state,
        &Command::Machine(MachineCommand::Drain { node: 3 }),
    );

    // 3 is the lowest node id and would otherwise take a unit; its own unit stays where it is.
    assert_eq!(
        decided(&state),
        pairs(&[("bravo", 7), ("charlie", FOUNDER)])
    );
    assert_eq!(
        state.placement(&name("alpha")).map(|placed| placed.node),
        Some(3)
    );
}

#[test]
fn with_no_machine_up_nothing_is_decided() {
    let mut state = mainframe(&[3], &[], &[]);
    deploy(&mut state, &["alpha"]);
    apply(
        &mut state,
        &Command::Machine(MachineCommand::MarkDown { node: FOUNDER }),
    );

    assert!(decide(&state).is_empty());
}

#[test]
fn when_everything_is_placed_nothing_is_decided() {
    let mut state = mainframe(&[3, 7], &[3, 7], &[]);
    deploy(&mut state, &["alpha", "bravo", "charlie", "delta"]);
    for command in decide(&state) {
        apply(&mut state, &command);
    }

    assert!(decide(&state).is_empty());
    assert!(state.apps().all(|(app, _)| state.placement(app).is_some()));
}

#[test]
fn with_no_apps_nothing_is_decided() {
    let state = mainframe(&[3], &[3], &[]);

    assert!(decide(&state).is_empty());
}
