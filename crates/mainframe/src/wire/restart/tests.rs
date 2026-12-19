//! Restarts and incarnations on the wire: in commands, in the state and in the status.

use big_iron_proto::generated::bigiron::v1 as proto;
use buffa::{EnumValue, Message as _};

use super::restart_reason;
use crate::app::{AppName, Component};
use crate::state::tests::info;
use crate::state::{
    AppCommand, AppRecord, AppStatusLine, Command, MachineRecord, MachineStatus, Placement,
    RestartReason, State, Status, StorageStatus, UnitRestart,
};
use crate::wire::WireFault;
use crate::wire::tests::refused;

const REASONS: [RestartReason; 3] = [
    RestartReason::Trapped,
    RestartReason::OutOfMemory,
    RestartReason::Stuck,
];

fn app(name: &str) -> AppName {
    name.parse().expect("app name")
}

#[test]
fn a_noted_restart_round_trips_with_every_reason() {
    for reason in REASONS {
        let command = Command::App(AppCommand::NoteRestart {
            app: app("web"),
            incarnation: 7,
            reason,
            at: 1_800_000_000,
        });
        let bytes = proto::Command::from(command).encode_to_vec();
        let message = proto::Command::decode_from_slice(&bytes).expect("decode");
        let Command::App(AppCommand::NoteRestart {
            app: read_app,
            incarnation,
            reason: read_reason,
            at,
        }) = Command::try_from(message).expect("command")
        else {
            panic!("a noted restart reads back as one");
        };
        assert_eq!(read_app, app("web"));
        assert_eq!((incarnation, read_reason, at), (7, reason, 1_800_000_000));
    }
}

#[test]
fn placements_the_counter_and_restarts_survive_a_snapshot() {
    let mut state = State::default();
    state.apps.insert(
        app("web"),
        AppRecord {
            port: 8080,
            component: Component::new(b"wasm".to_vec()),
        },
    );
    state.machines.insert(
        3,
        MachineRecord {
            info: info("alpha"),
            status: MachineStatus::Up,
            drain: None,
        },
    );
    state.last_move_id = 5;
    state.placements.insert(
        app("web"),
        Placement {
            node: 3,
            incarnation: 9,
            carried: Some(5),
        },
    );
    state.last_incarnation = 12;
    state.restarts.insert(
        app("web"),
        UnitRestart {
            incarnation: 9,
            reason: RestartReason::Stuck,
            at: 42,
        },
    );

    let bytes = proto::State::from(state.clone()).encode_to_vec();
    let read =
        State::try_from(proto::State::decode_from_slice(&bytes).expect("decode")).expect("state");

    assert_eq!(read.placements, state.placements);
    assert_eq!(read.last_incarnation, 12);
    assert_eq!(read.restarts, state.restarts);
}

#[test]
fn a_status_line_carries_its_last_restart() {
    let restart = UnitRestart {
        incarnation: 4,
        reason: RestartReason::OutOfMemory,
        at: 99,
    };
    let component = Component::new(b"wasm".to_vec());
    for last_restart in [None, Some(restart)] {
        let line = AppStatusLine {
            name: app("web"),
            port: 8080,
            placed_on: Some("alpha".to_owned()),
            digest: component.digest_hex(),
            last_restart,
            incarnation: Some(4),
            moving: None,
            last_move: None,
        };
        let status = Status {
            machines: Vec::new(),
            voters: Vec::new(),
            replaced_voters: None,
            apps: vec![line.clone()],
            storage: StorageStatus { used: 4, budget: 8 },
            last_move_id: 6,
        };
        let bytes = proto::Status::try_from(status)
            .expect("message")
            .encode_to_vec();
        let read = Status::try_from(proto::Status::decode_from_slice(&bytes).expect("decode"))
            .expect("status");

        assert_eq!(read.apps, [line]);
        assert_eq!(read.last_move_id, 6);
    }
}

#[test]
fn a_restart_reason_that_is_unspecified_or_unknown_is_refused() {
    assert_eq!(
        refused(
            restart_reason(
                "UnitRestart.reason",
                EnumValue::Known(proto::RestartReason::RESTART_REASON_UNSPECIFIED)
            ),
            "UnitRestart.reason"
        ),
        WireFault::Unspecified
    );
    assert_eq!(
        refused(
            restart_reason("UnitRestart.reason", EnumValue::Unknown(99)),
            "UnitRestart.reason"
        ),
        WireFault::UnknownValue
    );

    let mut message = proto::NoteUnitRestartCommand {
        app: "web".to_owned(),
        incarnation: 1,
        ..Default::default()
    };
    message.reason = EnumValue::Unknown(99);
    let command = proto::Command {
        kind: Some(message.into()),
        ..Default::default()
    };
    assert_eq!(
        refused(Command::try_from(command), "NoteUnitRestartCommand.reason"),
        WireFault::UnknownValue
    );
}
