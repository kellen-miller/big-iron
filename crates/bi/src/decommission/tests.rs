use std::collections::BTreeSet;

use big_iron_mainframe::{
    AppName, AppStatusLine, DrainRecord, LastMoveStatus, MachineStatus, MachineStatusLine, MoveEnd,
    MoveFailure, Status, StorageStatus,
};

use super::{fates, out_of_time, report, shown};

/// The first move id of the drain these tests report.
const FIRST: u64 = 4;

/// What `bi` prints for the machine `third` that is down in `status`.
fn printed(status: &Status) -> Vec<String> {
    report(&fates(status, "third"), "third")
}

/// What happened last to an app's unit, as the status keeps it.
struct Last {
    from: &'static str,
    id: u64,
    end: MoveEnd,
}

/// One situation of an app at the end of a drain, and the line `bi` says of it.
struct Case {
    name: &'static str,
    /// The machine the app is placed on.
    placed_on: Option<&'static str>,
    last: Option<Last>,
    said: &'static str,
}

fn app_name(text: &str) -> AppName {
    text.parse().expect("app name")
}

fn machine(name: &str, status: MachineStatus, drain: Option<DrainRecord>) -> MachineStatusLine {
    MachineStatusLine {
        node: 1,
        name: name.to_owned(),
        address: "192.0.2.1:7443".parse().expect("address"),
        arch: "aarch64".to_owned(),
        status,
        voter: true,
        drain,
    }
}

fn app_line(name: &str, placed_on: Option<&str>, last: Option<Last>) -> AppStatusLine {
    AppStatusLine {
        name: app_name(name),
        port: 8080,
        placed_on: placed_on.map(str::to_owned),
        digest: String::new(),
        last_restart: None,
        incarnation: placed_on.map(|_| 1),
        moving: None,
        last_move: last.map(|last| LastMoveStatus {
            id: last.id,
            from: last.from.to_owned(),
            to: "first".to_owned(),
            started_at: 0,
            at: 0,
            end: last.end,
        }),
    }
}

/// A status in which `third` is down after a drain that held `apps`.
fn status(drained: Option<&[&str]>, apps: Vec<AppStatusLine>) -> Status {
    let drain = drained.map(|held| DrainRecord {
        first_move_id: FIRST,
        apps: held
            .iter()
            .map(|app| app_name(app))
            .collect::<BTreeSet<_>>(),
    });
    Status {
        machines: vec![
            machine("first", MachineStatus::Up, None),
            machine("third", MachineStatus::Down, drain),
        ],
        voters: vec![1],
        apps,
        storage: StorageStatus { used: 0, budget: 0 },
        last_move_id: 9,
    }
}

#[test]
fn each_app_is_said_to_have_moved_or_restarted_fresh_and_why() {
    let completed = MoveEnd::Completed { frozen_millis: 5 };
    let cases = [
        Case {
            name: "a completed move of the drain",
            placed_on: Some("first"),
            last: Some(Last {
                from: "third",
                id: FIRST,
                end: completed,
            }),
            said: "app moved to first with its state",
        },
        Case {
            name: "a move that was given up for a reason that does not change",
            placed_on: Some("first"),
            last: Some(Last {
                from: "third",
                id: FIRST + 1,
                end: MoveEnd::Aborted(MoveFailure::HoldsHandles),
            }),
            said: "app restarted fresh on first: it holds resources that cannot be carried",
        },
        Case {
            name: "a move given up as busy",
            placed_on: Some("first"),
            last: Some(Last {
                from: "third",
                id: FIRST,
                end: MoveEnd::Aborted(MoveFailure::Busy),
            }),
            said: "app restarted fresh on first: it did not become idle in time",
        },
        Case {
            name: "a move given up before the drain began",
            placed_on: Some("first"),
            last: Some(Last {
                from: "third",
                id: FIRST - 1,
                end: MoveEnd::Aborted(MoveFailure::HoldsHandles),
            }),
            said: "app restarted fresh on first: the machine stopped before it could be moved",
        },
        Case {
            name: "a move completed before the drain began",
            placed_on: Some("first"),
            last: Some(Last {
                from: "third",
                id: FIRST - 1,
                end: completed,
            }),
            said: "app restarted fresh on first: the machine stopped before it could be moved",
        },
        Case {
            name: "a move from another machine",
            placed_on: Some("first"),
            last: Some(Last {
                from: "second",
                id: FIRST + 1,
                end: completed,
            }),
            said: "app restarted fresh on first: the machine stopped before it could be moved",
        },
        Case {
            name: "no move at all",
            placed_on: Some("first"),
            last: None,
            said: "app restarted fresh on first: the machine stopped before it could be moved",
        },
        Case {
            name: "an app that is not placed yet",
            placed_on: None,
            last: None,
            said: "app is waiting for a machine",
        },
    ];

    for case in cases {
        let apps = vec![app_line("app", case.placed_on, case.last)];
        let said = printed(&status(Some(&["app"]), apps));
        assert_eq!(said, [case.said, "third is down"], "{}", case.name);
    }
}

#[test]
fn only_the_apps_the_drain_recorded_are_said_and_in_name_order() {
    let apps = vec![
        app_line("alpha", Some("first"), None),
        app_line("bravo", Some("first"), None),
        app_line("charlie", Some("first"), None),
    ];

    let said = printed(&status(Some(&["charlie", "alpha"]), apps));

    assert_eq!(said.len(), 3, "{said:?}");
    assert!(said[0].starts_with("alpha "), "{said:?}");
    assert!(said[1].starts_with("charlie "), "{said:?}");
    assert_eq!(said[2], "third is down");
}

#[test]
fn a_machine_that_never_drained_is_only_said_to_be_down() {
    let apps = vec![app_line("app", Some("first"), None)];

    assert_eq!(printed(&status(None, apps)), ["third is down"]);
}

#[test]
fn a_drain_that_did_not_end_says_what_the_last_status_showed() {
    let mut draining = status(Some(&["app"]), vec![app_line("app", Some("third"), None)]);
    draining.machines[1].status = MachineStatus::Draining;

    let shown = shown(&draining, "third");
    assert_eq!(shown, "third was draining and still held app");
    let said = out_of_time("third", Some(&shown));
    assert!(said.contains("not down after 200 seconds"), "{said}");
    assert!(said.contains(&shown), "{said}");
    assert!(said.contains("still under way"), "{said}");

    let unread = out_of_time("third", None);
    assert!(unread.contains("could not read the status"), "{unread}");
}
