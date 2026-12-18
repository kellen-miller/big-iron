//! The commands about machines, and the record of a drain, to and from the messages of
//! `proto/bigiron/v1/state.proto`.

use big_iron_proto::generated::bigiron::v1 as proto;
use proto::__buffa::oneof::command;

use super::{WireError, WireFault, app_name, ascending_set, identity, present};
use crate::state::{DrainRecord, MachineCommand};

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

/// The apps in ascending order, as the set holds them.
impl From<DrainRecord> for proto::DrainRecord {
    fn from(drain: DrainRecord) -> Self {
        proto::DrainRecord {
            first_move_id: drain.first_move_id,
            apps: drain.apps.into_iter().map(String::from).collect(),
            ..Default::default()
        }
    }
}

/// Refuses an app name outside the rule, and apps out of strictly ascending order.
impl TryFrom<proto::DrainRecord> for DrainRecord {
    type Error = WireError;

    fn try_from(message: proto::DrainRecord) -> Result<Self, Self::Error> {
        let apps = message
            .apps
            .into_iter()
            .map(|app| app_name("DrainRecord.apps", app))
            .collect::<Result<Vec<_>, WireError>>()?;
        Ok(DrainRecord {
            first_move_id: message.first_move_id,
            apps: ascending_set("DrainRecord.apps", apps)?,
        })
    }
}
