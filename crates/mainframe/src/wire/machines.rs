//! The commands about machines to and from the messages of `proto/bigiron/v1/state.proto`.

use big_iron_proto::generated::bigiron::v1 as proto;
use proto::__buffa::oneof::command;

use super::{WireError, WireFault, identity, present};
use crate::state::MachineCommand;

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

            _ => Err(WireError {
                field: "Command.kind",
                fault: WireFault::UnknownValue,
            }),
        }
    }
}
