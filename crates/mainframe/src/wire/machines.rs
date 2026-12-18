//! The commands about machines, and the record of a drain, to and from the messages of
//! `proto/bigiron/v1/state.proto`.

use big_iron_proto::generated::bigiron::v1 as proto;
use buffa::EnumValue;
use proto::__buffa::oneof::{app_fate, command};

use super::moves::move_failure;
use super::{WireError, WireFault, app_name, ascending, identity, present};
use crate::state::{AppFate, DrainRecord, MachineCommand, MoveFailure};

impl From<MachineCommand> for command::Kind {
    fn from(command: MachineCommand) -> Self {
        match command {
            MachineCommand::Commission {
                code,
                issued_at,
                expires_at,
            } => command::Kind::from(proto::CommissionCommand {
                code: proto::JoinCode::from(code).into(),
                issued_at,
                expires_at,
                ..Default::default()
            }),

            MachineCommand::Admit {
                key,
                node,
                info,
                now,
            } => command::Kind::from(proto::AdmitMachineCommand {
                key: proto::KeyDigest::from(key).into(),
                node,
                info: proto::MachineInfo::from(info).into(),
                now,
                ..Default::default()
            }),

            MachineCommand::MarkDown { node } => {
                command::Kind::from(proto::MarkMachineDownCommand {
                    node,
                    ..Default::default()
                })
            }

            MachineCommand::Drain { node } => command::Kind::from(proto::DrainMachineCommand {
                node,
                ..Default::default()
            }),

            MachineCommand::FinishDrain { node } => {
                command::Kind::from(proto::FinishDrainCommand {
                    node,
                    ..Default::default()
                })
            }
        }
    }
}

/// Refuses a kind that is not about machines.
impl TryFrom<command::Kind> for MachineCommand {
    type Error = WireError;

    fn try_from(kind: command::Kind) -> Result<Self, Self::Error> {
        match kind {
            command::Kind::Commission(commission) => Ok(MachineCommand::Commission {
                code: identity("CommissionCommand.code", commission.code.into_option())?,
                issued_at: commission.issued_at,
                expires_at: commission.expires_at,
            }),

            command::Kind::AdmitMachine(admit) => Ok(MachineCommand::Admit {
                key: identity("AdmitMachineCommand.key", admit.key.into_option())?,
                node: admit.node,
                info: present("AdmitMachineCommand.info", admit.info.into_option())?.try_into()?,
                now: admit.now,
            }),

            command::Kind::MarkMachineDown(down) => {
                Ok(MachineCommand::MarkDown { node: down.node })
            }

            command::Kind::DrainMachine(drain) => Ok(MachineCommand::Drain { node: drain.node }),
            command::Kind::FinishDrain(finish) => {
                Ok(MachineCommand::FinishDrain { node: finish.node })
            }

            _ => Err(WireError {
                field: "Command.kind",
                fault: WireFault::UnknownValue,
            }),
        }
    }
}

/// The apps in ascending order, as the map holds them.
impl From<DrainRecord> for proto::DrainRecord {
    fn from(drain: DrainRecord) -> Self {
        proto::DrainRecord {
            apps: drain
                .apps
                .into_iter()
                .map(|(app, fate)| proto::DrainedApp {
                    app: app.into(),
                    fate: proto::AppFate::from(fate).into(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }
}

/// Refuses an app name outside the rule, apps out of strictly ascending order, and an app with
/// no fate or one this build does not know.
impl TryFrom<proto::DrainRecord> for DrainRecord {
    type Error = WireError;

    fn try_from(message: proto::DrainRecord) -> Result<Self, Self::Error> {
        let apps = message
            .apps
            .into_iter()
            .map(|drained| {
                let app = app_name("DrainedApp.app", drained.app)?;
                let fate = present("DrainedApp.fate", drained.fate.into_option())?;
                Ok((app, AppFate::try_from(fate)?))
            })
            .collect::<Result<Vec<_>, WireError>>()?;
        Ok(DrainRecord {
            apps: ascending("DrainRecord.apps", apps)?,
        })
    }
}

impl From<AppFate> for proto::AppFate {
    fn from(fate: AppFate) -> Self {
        let given_up = |failure: Option<MoveFailure>| {
            failure.map(|failure| proto::MoveFailure::from(failure).into())
        };
        let kind = match fate {
            AppFate::Staying { given_up: failure } => app_fate::Kind::from(proto::AppStaying {
                given_up: given_up(failure),
                ..Default::default()
            }),

            AppFate::Moved { to } => app_fate::Kind::from(proto::AppMoved {
                to,
                ..Default::default()
            }),

            AppFate::Left { given_up: failure } => app_fate::Kind::from(proto::AppLeft {
                given_up: given_up(failure),
                ..Default::default()
            }),
        };
        proto::AppFate {
            kind: Some(kind),
            ..Default::default()
        }
    }
}

/// Refuses a fate that is missing, and a reason this build does not know.
impl TryFrom<proto::AppFate> for AppFate {
    type Error = WireError;

    fn try_from(message: proto::AppFate) -> Result<Self, Self::Error> {
        let given_up = |field: &'static str, failure: Option<EnumValue<proto::MoveFailure>>| {
            failure
                .map(|failure| move_failure(field, failure))
                .transpose()
        };
        Ok(match present("AppFate.kind", message.kind)? {
            app_fate::Kind::Staying(staying) => AppFate::Staying {
                given_up: given_up("AppStaying.given_up", staying.given_up)?,
            },

            app_fate::Kind::Moved(moved) => AppFate::Moved { to: moved.to },
            app_fate::Kind::Left(left) => AppFate::Left {
                given_up: given_up("AppLeft.given_up", left.given_up)?,
            },
        })
    }
}
