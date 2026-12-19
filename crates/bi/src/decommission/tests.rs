use std::collections::BTreeSet;

use big_iron_identity::{Authority, PendingIdentity};
use big_iron_mainframe::{
    AppCommand, AppFate, AppName, AppStatusLine, Command, Component, DrainRecord, MachineCommand,
    MachineInfo, MachineStatus, MachineStatusLine, MoveCommand, MoveFailure, NodeId, OperatorGrant,
    Outcome, State, Status, StorageStatus,
};

use std::time::Duration;

use tokio::time::Instant;

use super::{FOLLOW_FOR, Follow, fates, out_of_time, report, shown};

/// The node of the machine `first`.
const FIRST: NodeId = 1;
/// The node of the machine `third`, the one that drained.
const THIRD: NodeId = 3;
/// Seconds since the Unix epoch at which the commands of [`drained_by_commands`] are proposed.
const NOW: u64 = 1_800_000_000;

/// What `bi` prints for the machine `third` that is down in `status`.
fn printed(status: &Status) -> Vec<String> {
    report(status, &fates(status, THIRD), "third", THIRD)
}

/// One situation of an app at the end of a drain, and the line `bi` says of it.
struct Case {
    name: &'static str,
    /// What the drain's record says became of the app.
    fate: AppFate,
    /// The machine the app is placed on now.
    placed_on: Option<&'static str>,
    said: &'static str,
}

fn app_name(text: &str) -> AppName {
    text.parse().expect("app name")
}

fn machine(node: NodeId, name: &str, status: MachineStatus) -> MachineStatusLine {
    MachineStatusLine {
        node,
        name: name.to_owned(),
        address: "192.0.2.1:7443".parse().expect("address"),
        arch: "aarch64".to_owned(),
        status,
        voter: true,
        drain: None,
    }
}

fn app_line(name: &str, placed_on: Option<&str>) -> AppStatusLine {
    AppStatusLine {
        name: app_name(name),
        port: 8080,
        placed_on: placed_on.map(str::to_owned),
        digest: String::new(),
        last_restart: None,
        incarnation: placed_on.map(|_| 1),
        moving: None,
        last_move: None,
    }
}

/// A status in which `third` is down after a drain whose record is `drained`, if it drained.
fn status(drained: Option<&[(&str, AppFate)]>, apps: Vec<AppStatusLine>) -> Status {
    let mut third = machine(THIRD, "third", MachineStatus::Down);
    third.drain = drained.map(|held| DrainRecord {
        apps: held
            .iter()
            .map(|(app, fate)| (app_name(app), *fate))
            .collect(),
    });
    Status {
        machines: vec![
            machine(FIRST, "first", MachineStatus::Up),
            machine(2, "second", MachineStatus::Up),
            third,
        ],
        voters: vec![FIRST, 2],
        replaced_voters: None,
        apps,
        storage: StorageStatus { used: 0, budget: 0 },
        last_move_id: 9,
    }
}

#[test]
fn each_app_is_said_from_the_record_to_have_moved_or_restarted_fresh_and_why() {
    let left = |given_up| AppFate::Left { given_up };
    let cases = [
        Case {
            name: "a unit that moved",
            fate: AppFate::Moved { to: FIRST },
            placed_on: Some("first"),
            said: "app moved to first with its state",
        },
        Case {
            name: "a unit that moved, and was moved again since",
            fate: AppFate::Moved { to: FIRST },
            placed_on: Some("second"),
            said: "app moved to first with its state",
        },
        Case {
            name: "a unit given up for a reason that does not change",
            fate: left(Some(MoveFailure::HoldsHandles)),
            placed_on: Some("first"),
            said: "app restarted fresh on first: it holds resources that cannot be carried",
        },
        Case {
            name: "a unit given up as busy",
            fate: left(Some(MoveFailure::Busy)),
            placed_on: Some("second"),
            said: "app restarted fresh on second: it did not become idle in time",
        },
        Case {
            name: "a unit never tried",
            fate: left(None),
            placed_on: Some("first"),
            said: "app restarted fresh on first: the machine stopped before it could be moved",
        },
        Case {
            name: "an app that is not placed yet",
            fate: left(Some(MoveFailure::Busy)),
            placed_on: None,
            said: "app is waiting for a machine",
        },
    ];

    for case in cases {
        let said = printed(&status(
            Some(&[("app", case.fate)]),
            vec![app_line("app", case.placed_on)],
        ));
        assert_eq!(said, [case.said, "third is down"], "{}", case.name);
    }
}

#[test]
fn only_the_apps_the_drain_recorded_are_said_and_in_name_order() {
    let apps = vec![
        app_line("alpha", Some("first")),
        app_line("bravo", Some("first")),
        app_line("charlie", Some("first")),
    ];
    let left = AppFate::Left { given_up: None };

    let said = printed(&status(Some(&[("charlie", left), ("alpha", left)]), apps));

    assert_eq!(said.len(), 3, "{said:?}");
    assert!(said[0].starts_with("alpha "), "{said:?}");
    assert!(said[1].starts_with("charlie "), "{said:?}");
    assert_eq!(said[2], "third is down");
}

#[test]
fn a_machine_that_never_drained_is_only_said_to_be_down() {
    let apps = vec![app_line("app", Some("first"))];

    assert_eq!(printed(&status(None, apps)), ["third is down"]);
}

fn apply(state: &mut State, command: &Command) {
    assert_eq!(state.apply(command), Outcome::Applied, "{command}");
}

fn begin(state: &mut State, id: u64, to: NodeId) {
    let app = app_name("counter");
    let begin = MoveCommand::Begin {
        id,
        app,
        to,
        now: NOW,
    };
    apply(state, &Command::Move(begin));
}

fn complete(state: &mut State, id: u64) {
    let app = app_name("counter");
    let complete = MoveCommand::Complete {
        app,
        id,
        frozen_millis: 10,
        now: NOW,
    };
    apply(state, &Command::Move(complete));
}

/// The state of a mainframe of `first`, `second` and `third`, all voters, in which the counter
/// on `third` began moving to `first` before `third` began to drain, and the move completed during
/// the drain. Then `third` finished its drain, and the counter was moved again and deployed
/// again, neither of which is the drain's.
fn drained_by_commands() -> State {
    let mut state = State::default();
    state.set_membership(vec![BTreeSet::from([FIRST, 2, THIRD])], BTreeSet::new());
    let info = |name: &str| MachineInfo {
        name: name.to_owned(),
        address: "192.0.2.1:7443".parse().expect("address"),
        arch: "aarch64".to_owned(),
    };
    let key = || {
        PendingIdentity::generate()
            .expect("key")
            .public_key()
            .digest()
    };
    let found = Command::Found {
        authority: Authority::create().expect("authority"),
        founder: THIRD,
        info: info("third"),
        operator: OperatorGrant {
            name: "ada".to_owned(),
            key: key(),
        },
    };
    apply(&mut state, &found);
    for (node, name) in [(FIRST, "first"), (2, "second")] {
        let key = key();
        let code = key.code();
        let commission = MachineCommand::Commission {
            code,
            issued_at: NOW,
            expires_at: NOW + 900,
        };
        apply(&mut state, &Command::Machine(commission));
        let info = info(name);
        let admit = MachineCommand::Admit {
            key,
            node,
            info,
            now: NOW,
        };
        apply(&mut state, &Command::Machine(admit));
    }

    let deploy = AppCommand::Deploy {
        name: app_name("counter"),
        port: 8080,
        component: Component::new(b"wasm".to_vec()),
    };
    let deploy = Command::App(deploy);
    apply(&mut state, &deploy);
    let place = AppCommand::Place {
        app: app_name("counter"),
        node: THIRD,
    };
    apply(&mut state, &Command::App(place));
    begin(&mut state, 1, FIRST);
    let drain = MachineCommand::Drain { node: THIRD };
    apply(&mut state, &Command::Machine(drain));
    complete(&mut state, 1);
    let finish = MachineCommand::FinishDrain { node: THIRD };
    apply(&mut state, &Command::Machine(finish));
    begin(&mut state, 2, 2);
    complete(&mut state, 2);
    apply(&mut state, &deploy);
    state
}

#[test]
fn a_move_under_way_when_the_drain_began_is_said_to_have_kept_the_state() {
    let status = drained_by_commands().status();

    assert_eq!(
        printed(&status),
        ["counter moved to first with its state", "third is down"]
    );
}

#[test]
fn a_drain_that_did_not_end_says_what_the_last_status_showed() {
    let staying = AppFate::Staying { given_up: None };
    let mut draining = status(
        Some(&[("app", staying)]),
        vec![app_line("app", Some("third"))],
    );
    draining.machines[2].status = MachineStatus::Draining;

    let shown = shown(&draining, "third", THIRD);
    assert_eq!(shown, "third was draining and still held app");
    let said = out_of_time("third", Some(&shown), None);
    assert!(said.contains("not down after 200 seconds"), "{said}");
    assert!(said.contains(&shown), "{said}");
    assert!(said.contains("still under way"), "{said}");

    let unread = out_of_time("third", None, None);
    assert!(unread.contains("could not read the status"), "{unread}");
}

#[test]
fn after_contact_is_lost_the_message_says_so_and_not_that_the_drain_is_under_way() {
    let silent = FOLLOW_FOR - Duration::from_secs(3);

    let said = out_of_time(
        "third",
        Some("third was draining and still held app"),
        Some(silent),
    );

    assert!(
        said.contains("no machine has answered for 197 seconds"),
        "{said}"
    );
    assert!(
        said.contains("what was last seen: third was draining and still held app"),
        "{said}"
    );
    assert!(!said.contains("under way"), "{said}");
    assert!(!said.contains("is not down after"), "{said}");
}

/// A follow of the node `node` of the machine `third`, which has read nothing yet.
fn following(node: NodeId) -> Follow<'static> {
    Follow {
        name: "third",
        node,
        deadline: Instant::now() + FOLLOW_FOR,
        last: None,
        placed_by: None,
    }
}

#[test]
fn a_machine_of_the_same_name_that_joins_does_not_keep_the_follow_waiting() {
    let moved = AppFate::Moved { to: FIRST };
    let mut joined = status(
        Some(&[("app", moved)]),
        vec![app_line("app", Some("first"))],
    );
    joined
        .machines
        .push(machine(4, "third", MachineStatus::Joining));

    let lines = following(THIRD).read(&joined, Instant::now());

    let again = "another machine named third is not down (node 0000000000000004): run bi machine decommission third again to retire it";
    assert_eq!(
        lines.as_deref(),
        Some(
            ["app moved to first with its state", "third is down", again]
                .map(str::to_owned)
                .as_slice()
        )
    );
}

#[test]
fn the_node_followed_is_not_down_while_it_drains_whatever_a_machine_of_its_name_was_before() {
    let mut draining = status(None, vec![app_line("app", Some("third"))]);
    draining.machines[2].status = MachineStatus::Draining;
    draining
        .machines
        .push(machine(1_000, "third", MachineStatus::Down));

    assert_eq!(following(THIRD).read(&draining, Instant::now()), None);
}

#[test]
fn of_two_machines_of_one_name_the_lines_are_those_of_the_node_followed() {
    let busy = AppFate::Left {
        given_up: Some(MoveFailure::Busy),
    };
    let moved = AppFate::Moved { to: FIRST };
    let mut both = status(
        Some(&[("app", moved)]),
        vec![app_line("app", Some("first"))],
    );
    let mut earlier = machine(1_000, "third", MachineStatus::Down);
    earlier.drain = Some(DrainRecord {
        apps: [(app_name("app"), busy)].into(),
    });
    both.machines.push(earlier);

    assert_eq!(
        report(&both, &fates(&both, THIRD), "third", THIRD),
        ["app moved to first with its state", "third is down"]
    );
    assert_eq!(
        report(&both, &fates(&both, 1_000), "third", 1_000),
        [
            "app restarted fresh on first: it did not become idle in time",
            "third is down"
        ]
    );
}
