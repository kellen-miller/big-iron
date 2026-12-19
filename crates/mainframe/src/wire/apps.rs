//! The commands about apps to and from the messages of `proto/bigiron/v1/state.proto`.

use big_iron_proto::generated::bigiron::v1 as proto;
use proto::__buffa::oneof::command;

use super::restart::restart_reason;
use super::{WireError, WireFault, app_name, port};
use crate::app::Component;
use crate::state::AppCommand;

impl From<AppCommand> for command::Kind {
    fn from(command: AppCommand) -> Self {
        match command {
            AppCommand::Deploy {
                name,
                port,
                component,
            } => command::Kind::from(proto::DeployAppCommand {
                name: name.into(),
                port: port.into(),
                component: component.bytes().to_vec(),
                ..Default::default()
            }),

            AppCommand::Place { app, node } => command::Kind::from(proto::PlaceUnitCommand {
                app: app.into(),
                node,
                ..Default::default()
            }),

            AppCommand::NoteRestart {
                app,
                incarnation,
                reason,
                at,
            } => command::Kind::from(proto::NoteUnitRestartCommand {
                app: app.into(),
                incarnation,
                reason: proto::RestartReason::from(reason).into(),
                at,
                ..Default::default()
            }),
        }
    }
}

/// Refuses a kind that is not about apps.
impl TryFrom<command::Kind> for AppCommand {
    type Error = WireError;

    fn try_from(kind: command::Kind) -> Result<Self, Self::Error> {
        match kind {
            command::Kind::DeployApp(deploy) => Ok(AppCommand::Deploy {
                name: app_name("DeployAppCommand.name", deploy.name)?,
                port: port("DeployAppCommand.port", deploy.port)?,
                component: Component::new(deploy.component),
            }),

            command::Kind::PlaceUnit(place) => Ok(AppCommand::Place {
                app: app_name("PlaceUnitCommand.app", place.app)?,
                node: place.node,
            }),

            command::Kind::NoteUnitRestart(note) => Ok(AppCommand::NoteRestart {
                app: app_name("NoteUnitRestartCommand.app", note.app)?,
                incarnation: note.incarnation,
                reason: restart_reason("NoteUnitRestartCommand.reason", note.reason)?,
                at: note.at,
            }),

            _ => Err(WireError {
                field: "Command.kind",
                fault: WireFault::UnknownValue,
            }),
        }
    }
}
