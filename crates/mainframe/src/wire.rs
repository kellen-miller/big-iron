//! The mainframe's types to and from the messages of `proto/bigiron/v1/state.proto`,
//! `join.proto` and `operator.proto`. `From` builds a message; `TryFrom` reads one back. The
//! openraft messages of `consensus.proto` convert through [`crate::RaftMessage`].
//! `big_iron_identity` converts the identity types, and nothing here reads their bytes.
//!
//! `Command`, `Outcome`, `State` and everything inside them are replicated: a follower must read
//! back whatever a leader appended. So reading one checks only that each value can be the type: a
//! present required message, a known enum value, a port that fits in 16 bits, an address of 4 or
//! 16 bytes, an app name, identity types that `big_iron_identity` converts, and map and set
//! entries in strictly ascending order, which is how they are written, so equal states encode to
//! equal bytes. No rule of [`State::apply`] is applied: a command it would reject converts both
//! ways unchanged. The status and the requests and answers of [`crate::api`] are in `api`.
//!
//! The generated messages print their bytes in full with `{:?}`, and the `Found` command and the
//! state hold the authority's private key, so nothing here formats a message, and [`WireError`]
//! names a field without holding any of its bytes.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};

use big_iron_identity::{Authority, FieldError};
use big_iron_proto::generated::bigiron::v1 as proto;
use buffa::EnumValue;
use proto::__buffa::oneof::{claim, command, outcome};

use crate::app::{AppName, Component};
use crate::state::{
    AppRecord, Claim, Command, MachineInfo, MachineRecord, MachineStatus, NodeId, OperatorGrant,
    Outcome, Placement, State, UnitRestart,
};

mod api;
mod moves;
mod restart;

use moves::{last_move_entries, move_entries, move_failure, read_last_moves, read_moves};
use restart::restart_reason;

/// A message that does not convert to the type it stands for, or the rare value that has no
/// message: which field, and why.
pub type WireError = FieldError<WireFault>;

/// Why a field does not convert. It never holds the field's bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum WireFault {
    #[error("is missing")]
    Missing,
    #[error("is not a known value")]
    UnknownValue,
    #[error("is the unspecified value")]
    Unspecified,
    #[error("does not fit in 16 bits")]
    TooLarge,
    #[error("is {actual} bytes, not 4 or 16")]
    AddressLength { actual: usize },
    #[error("is set on an IPv4 address")]
    NotIpv6,
    #[error("is {actual} bytes, not {expected}")]
    Length { expected: usize, actual: usize },
    #[error("is not 64 lowercase hex digits")]
    NotHex,
    #[error("is not an app name")]
    NotAppName,
    #[error("is not in strictly ascending order")]
    NotAscending,
    /// A membership's configuration names a node its node list does not hold.
    #[error("names node {node}, which is not among the membership's nodes")]
    NodeNotFound { node: NodeId },
    #[error("does not convert: {0}")]
    Identity(big_iron_identity::WireError),
}

/// The state as encoded protobuf. Equal states encode to equal bytes, so comparing the bytes
/// compares the states, which have no `PartialEq` because they hold the authority's private key.
#[cfg(test)]
pub(crate) fn encode_state(state: &State) -> Vec<u8> {
    use buffa::Message as _;

    proto::State::from(state.clone()).encode_to_vec()
}

/// A message field that must be set.
pub(crate) fn present<M>(field: &'static str, message: Option<M>) -> Result<M, WireError> {
    message.ok_or(WireError {
        field,
        fault: WireFault::Missing,
    })
}

/// A message field that must be set and that `big_iron_identity` converts.
fn identity<M, T>(field: &'static str, message: Option<M>) -> Result<T, WireError>
where
    T: TryFrom<M, Error = big_iron_identity::WireError>,
{
    T::try_from(present(field, message)?).map_err(|error| WireError {
        field,
        fault: WireFault::Identity(error),
    })
}

fn port(field: &'static str, value: u32) -> Result<u16, WireError> {
    u16::try_from(value).map_err(|_| WireError {
        field,
        fault: WireFault::TooLarge,
    })
}

/// The one way an `AppName` is built, with its rule: every `AppName` the leader held follows the
/// rule, so this refuses only a name no leader could have written.
fn app_name(field: &'static str, name: String) -> Result<AppName, WireError> {
    AppName::try_from(name).map_err(|_| WireError {
        field,
        fault: WireFault::NotAppName,
    })
}

/// A map written as entries in strictly ascending key order, as `From<State>` writes it. Any
/// other order or a repeated key is refused, so a state reads back to exactly what was encoded.
pub(crate) fn ascending<K: Ord, V>(
    field: &'static str,
    entries: Vec<(K, V)>,
) -> Result<BTreeMap<K, V>, WireError> {
    if !entries.is_sorted_by(|before, after| before.0 < after.0) {
        return Err(WireError {
            field,
            fault: WireFault::NotAscending,
        });
    }

    Ok(entries.into_iter().collect())
}

/// A set of node ids written in strictly ascending order.
pub(crate) fn node_set(
    field: &'static str,
    nodes: Vec<NodeId>,
) -> Result<BTreeSet<NodeId>, WireError> {
    if !nodes.is_sorted_by(|before, after| before < after) {
        return Err(WireError {
            field,
            fault: WireFault::NotAscending,
        });
    }

    Ok(nodes.into_iter().collect())
}

/// The IP bytes, the port, and for IPv6 the flow information and scope id: all a `SocketAddr`
/// holds.
fn address_message(address: SocketAddr) -> proto::SocketAddress {
    match address {
        SocketAddr::V4(address) => proto::SocketAddress {
            ip: address.ip().octets().to_vec(),
            port: address.port().into(),
            ..Default::default()
        },

        SocketAddr::V6(address) => proto::SocketAddress {
            ip: address.ip().octets().to_vec(),
            port: address.port().into(),
            flow_info: address.flowinfo(),
            scope_id: address.scope_id(),
            ..Default::default()
        },
    }
}

fn address(message: &proto::SocketAddress) -> Result<SocketAddr, WireError> {
    let port = port("SocketAddress.port", message.port)?;
    if let Ok(octets) = <[u8; 16]>::try_from(message.ip.as_slice()) {
        return Ok(SocketAddr::V6(SocketAddrV6::new(
            Ipv6Addr::from(octets),
            port,
            message.flow_info,
            message.scope_id,
        )));
    }

    let Ok(octets) = <[u8; 4]>::try_from(message.ip.as_slice()) else {
        return Err(WireError {
            field: "SocketAddress.ip",
            fault: WireFault::AddressLength {
                actual: message.ip.len(),
            },
        });
    };
    let ipv6_only = [
        ("SocketAddress.flow_info", message.flow_info),
        ("SocketAddress.scope_id", message.scope_id),
    ];
    if let Some((field, _)) = ipv6_only.into_iter().find(|(_, value)| *value != 0) {
        return Err(WireError {
            field,
            fault: WireFault::NotIpv6,
        });
    }

    Ok(SocketAddr::V4(SocketAddrV4::new(
        Ipv4Addr::from(octets),
        port,
    )))
}

impl From<MachineStatus> for proto::MachineStatus {
    fn from(status: MachineStatus) -> Self {
        match status {
            MachineStatus::Joining => proto::MachineStatus::MACHINE_STATUS_JOINING,
            MachineStatus::Up => proto::MachineStatus::MACHINE_STATUS_UP,
            MachineStatus::Down => proto::MachineStatus::MACHINE_STATUS_DOWN,
        }
    }
}

/// Refuses the zero value and any value this build does not know.
fn machine_status(
    field: &'static str,
    status: EnumValue<proto::MachineStatus>,
) -> Result<MachineStatus, WireError> {
    let fault = match status {
        EnumValue::Known(proto::MachineStatus::MACHINE_STATUS_JOINING) => {
            return Ok(MachineStatus::Joining);
        }

        EnumValue::Known(proto::MachineStatus::MACHINE_STATUS_UP) => return Ok(MachineStatus::Up),
        EnumValue::Known(proto::MachineStatus::MACHINE_STATUS_DOWN) => {
            return Ok(MachineStatus::Down);
        }

        EnumValue::Known(proto::MachineStatus::MACHINE_STATUS_UNSPECIFIED) => {
            WireFault::Unspecified
        }

        EnumValue::Unknown(_) => WireFault::UnknownValue,
    };
    Err(WireError { field, fault })
}

impl From<MachineInfo> for proto::MachineInfo {
    fn from(info: MachineInfo) -> Self {
        proto::MachineInfo {
            name: info.name,
            address: address_message(info.address).into(),
            arch: info.arch,
            ..Default::default()
        }
    }
}

/// The name and CPU type as they are: `MachineInfo::validate` is for `State::apply` and the
/// handlers, not for this conversion.
impl TryFrom<proto::MachineInfo> for MachineInfo {
    type Error = WireError;

    fn try_from(message: proto::MachineInfo) -> Result<Self, Self::Error> {
        let at = present("MachineInfo.address", message.address.into_option())?;
        Ok(MachineInfo {
            name: message.name,
            address: address(&at)?,
            arch: message.arch,
        })
    }
}

impl From<MachineRecord> for proto::MachineRecord {
    fn from(record: MachineRecord) -> Self {
        proto::MachineRecord {
            info: proto::MachineInfo::from(record.info).into(),
            status: proto::MachineStatus::from(record.status).into(),
            ..Default::default()
        }
    }
}

impl TryFrom<proto::MachineRecord> for MachineRecord {
    type Error = WireError;

    fn try_from(message: proto::MachineRecord) -> Result<Self, Self::Error> {
        Ok(MachineRecord {
            info: present("MachineRecord.info", message.info.into_option())?.try_into()?,
            status: machine_status("MachineRecord.status", message.status)?,
        })
    }
}

impl From<Claim> for proto::Claim {
    fn from(claim: Claim) -> Self {
        let kind = match claim {
            Claim::Machine { node, info } => claim::Kind::from(proto::MachineClaim {
                node,
                info: proto::MachineInfo::from(info).into(),
                ..Default::default()
            }),

            Claim::Operator { name } => claim::Kind::from(proto::OperatorClaim {
                name,
                ..Default::default()
            }),
        };
        proto::Claim {
            kind: Some(kind),
            ..Default::default()
        }
    }
}

impl TryFrom<proto::Claim> for Claim {
    type Error = WireError;

    fn try_from(message: proto::Claim) -> Result<Self, Self::Error> {
        match present("Claim.kind", message.kind)? {
            claim::Kind::Machine(machine) => Ok(Claim::Machine {
                node: machine.node,
                info: present("MachineClaim.info", machine.info.into_option())?.try_into()?,
            }),

            claim::Kind::Operator(operator) => Ok(Claim::Operator {
                name: operator.name,
            }),
        }
    }
}

impl From<OperatorGrant> for proto::OperatorGrant {
    fn from(grant: OperatorGrant) -> Self {
        proto::OperatorGrant {
            name: grant.name,
            key: proto::KeyDigest::from(grant.key).into(),
            ..Default::default()
        }
    }
}

impl TryFrom<proto::OperatorGrant> for OperatorGrant {
    type Error = WireError;

    fn try_from(message: proto::OperatorGrant) -> Result<Self, Self::Error> {
        Ok(OperatorGrant {
            name: message.name,
            key: identity("OperatorGrant.key", message.key.into_option())?,
        })
    }
}

impl From<AppRecord> for proto::AppRecord {
    fn from(record: AppRecord) -> Self {
        proto::AppRecord {
            port: record.port.into(),
            component: record.component.bytes().to_vec(),
            ..Default::default()
        }
    }
}

/// The component is rebuilt with [`Component::new`], which takes any bytes and computes their
/// digest again.
impl TryFrom<proto::AppRecord> for AppRecord {
    type Error = WireError;

    fn try_from(message: proto::AppRecord) -> Result<Self, Self::Error> {
        Ok(AppRecord {
            port: port("AppRecord.port", message.port)?,
            component: Component::new(message.component),
        })
    }
}

impl From<Command> for proto::Command {
    fn from(command: Command) -> Self {
        let kind = match command {
            Command::Found {
                authority,
                founder,
                info,
                operator,
            } => command::Kind::from(proto::FoundCommand {
                authority: proto::Authority::from(authority).into(),
                founder,
                info: proto::MachineInfo::from(info).into(),
                operator: proto::OperatorGrant::from(operator).into(),
                ..Default::default()
            }),

            Command::Commission {
                code,
                issued_at,
                expires_at,
            } => command::Kind::from(proto::CommissionCommand {
                code: proto::JoinCode::from(code).into(),
                issued_at,
                expires_at,
                ..Default::default()
            }),

            Command::AdmitMachine {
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

            Command::MarkMachineDown { node } => {
                command::Kind::from(proto::MarkMachineDownCommand {
                    node,
                    ..Default::default()
                })
            }

            Command::DeployApp {
                name,
                port,
                component,
            } => command::Kind::from(proto::DeployAppCommand {
                name: name.into(),
                port: port.into(),
                component: component.bytes().to_vec(),
                ..Default::default()
            }),

            Command::PlaceUnit { app, node } => command::Kind::from(proto::PlaceUnitCommand {
                app: app.into(),
                node,
                ..Default::default()
            }),

            Command::NoteUnitRestart {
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

            Command::BeginMove { id, app, to, now } => {
                command::Kind::from(proto::BeginMoveCommand {
                    app: app.into(),
                    id,
                    to,
                    now,
                    ..Default::default()
                })
            }

            Command::CompleteMove {
                app,
                id,
                frozen_millis,
                now,
            } => command::Kind::from(proto::CompleteMoveCommand {
                app: app.into(),
                id,
                frozen_millis,
                now,
                ..Default::default()
            }),

            Command::AbortMove {
                app,
                id,
                reason,
                now,
            } => command::Kind::from(proto::AbortMoveCommand {
                app: app.into(),
                id,
                reason: proto::MoveFailure::from(reason).into(),
                now,
                ..Default::default()
            }),
        };
        proto::Command {
            kind: Some(kind),
            ..Default::default()
        }
    }
}

impl TryFrom<proto::Command> for Command {
    type Error = WireError;

    fn try_from(message: proto::Command) -> Result<Self, Self::Error> {
        let command = match present("Command.kind", message.kind)? {
            command::Kind::Found(found) => Command::Found {
                authority: identity("FoundCommand.authority", found.authority.into_option())?,
                founder: found.founder,
                info: present("FoundCommand.info", found.info.into_option())?.try_into()?,
                operator: present("FoundCommand.operator", found.operator.into_option())?
                    .try_into()?,
            },

            command::Kind::Commission(commission) => Command::Commission {
                code: identity("CommissionCommand.code", commission.code.into_option())?,
                issued_at: commission.issued_at,
                expires_at: commission.expires_at,
            },

            command::Kind::AdmitMachine(admit) => Command::AdmitMachine {
                key: identity("AdmitMachineCommand.key", admit.key.into_option())?,
                node: admit.node,
                info: present("AdmitMachineCommand.info", admit.info.into_option())?.try_into()?,
                now: admit.now,
            },

            command::Kind::MarkMachineDown(down) => Command::MarkMachineDown { node: down.node },
            command::Kind::DeployApp(deploy) => Command::DeployApp {
                name: app_name("DeployAppCommand.name", deploy.name)?,
                port: port("DeployAppCommand.port", deploy.port)?,
                component: Component::new(deploy.component),
            },

            command::Kind::PlaceUnit(place) => Command::PlaceUnit {
                app: app_name("PlaceUnitCommand.app", place.app)?,
                node: place.node,
            },

            command::Kind::NoteUnitRestart(note) => Command::NoteUnitRestart {
                app: app_name("NoteUnitRestartCommand.app", note.app)?,
                incarnation: note.incarnation,
                reason: restart_reason("NoteUnitRestartCommand.reason", note.reason)?,
                at: note.at,
            },

            command::Kind::BeginMove(begin) => Command::BeginMove {
                id: begin.id,
                app: app_name("BeginMoveCommand.app", begin.app)?,
                to: begin.to,
                now: begin.now,
            },

            command::Kind::CompleteMove(complete) => Command::CompleteMove {
                app: app_name("CompleteMoveCommand.app", complete.app)?,
                id: complete.id,
                frozen_millis: complete.frozen_millis,
                now: complete.now,
            },

            command::Kind::AbortMove(abort) => Command::AbortMove {
                app: app_name("AbortMoveCommand.app", abort.app)?,
                id: abort.id,
                reason: move_failure("AbortMoveCommand.reason", abort.reason)?,
                now: abort.now,
            },
        };
        Ok(command)
    }
}

impl From<Outcome> for proto::Outcome {
    fn from(result: Outcome) -> Self {
        let kind = match result {
            Outcome::Applied => outcome::Kind::from(proto::Applied::default()),
            Outcome::Rejected { reason } => outcome::Kind::from(proto::Rejected {
                reason,
                ..Default::default()
            }),
        };
        proto::Outcome {
            kind: Some(kind),
            ..Default::default()
        }
    }
}

impl TryFrom<proto::Outcome> for Outcome {
    type Error = WireError;

    fn try_from(message: proto::Outcome) -> Result<Self, Self::Error> {
        match present("Outcome.kind", message.kind)? {
            outcome::Kind::Applied(_) => Ok(Outcome::Applied),
            outcome::Kind::Rejected(rejected) => Ok(Outcome::Rejected {
                reason: rejected.reason,
            }),
        }
    }
}

/// Every field, each map and set in ascending key order.
impl From<State> for proto::State {
    fn from(state: State) -> Self {
        let nodes = |nodes: BTreeSet<NodeId>| nodes.into_iter().collect::<Vec<_>>();
        proto::State {
            authority: state.authority.map(proto::Authority::from).into(),
            commissions: state
                .commissions
                .into_iter()
                .map(|(code, expires_at)| proto::CommissionEntry {
                    code: proto::JoinCode::from(code).into(),
                    expires_at,
                    ..Default::default()
                })
                .collect(),
            admissions: state
                .admissions
                .into_iter()
                .map(|(key, claim)| proto::AdmissionEntry {
                    key: proto::KeyDigest::from(key).into(),
                    claim: proto::Claim::from(claim).into(),
                    ..Default::default()
                })
                .collect(),
            machines: state
                .machines
                .into_iter()
                .map(|(node, record)| proto::MachineEntry {
                    node,
                    record: proto::MachineRecord::from(record).into(),
                    ..Default::default()
                })
                .collect(),
            voters: nodes(state.voters),
            replaced_voters: state
                .replaced_voters
                .map(|voters| proto::NodeSet {
                    nodes: nodes(voters),
                    ..Default::default()
                })
                .into(),
            learners: nodes(state.learners),
            apps: state
                .apps
                .into_iter()
                .map(|(name, record)| proto::AppEntry {
                    name: name.into(),
                    record: proto::AppRecord::from(record).into(),
                    ..Default::default()
                })
                .collect(),
            placements: state
                .placements
                .into_iter()
                .map(|(app, placement)| proto::PlacementEntry {
                    app: app.into(),
                    node: placement.node,
                    incarnation: placement.incarnation,
                    carried: placement.carried,
                    ..Default::default()
                })
                .collect(),
            last_incarnation: state.last_incarnation,
            restarts: state
                .restarts
                .into_iter()
                .map(|(app, restart)| proto::RestartEntry {
                    app: app.into(),
                    restart: proto::UnitRestart::from(restart).into(),
                    ..Default::default()
                })
                .collect(),
            moves: move_entries(state.moves),
            last_moves: last_move_entries(state.last_moves),
            last_move_id: state.last_move_id,
            ..Default::default()
        }
    }
}

/// Rebuilds exactly the state that was written: an absent `replaced_voters` is `None`, a present
/// one is `Some`, even when it is empty.
impl TryFrom<proto::State> for State {
    type Error = WireError;

    fn try_from(message: proto::State) -> Result<Self, Self::Error> {
        let authority = message
            .authority
            .into_option()
            .map(Authority::try_from)
            .transpose()
            .map_err(|error| WireError {
                field: "State.authority",
                fault: WireFault::Identity(error),
            })?;
        let commissions = message
            .commissions
            .into_iter()
            .map(|entry| {
                let code = identity("CommissionEntry.code", entry.code.into_option())?;
                Ok((code, entry.expires_at))
            })
            .collect::<Result<_, WireError>>()?;
        let admissions = message
            .admissions
            .into_iter()
            .map(|entry| {
                let key = identity("AdmissionEntry.key", entry.key.into_option())?;
                let claim = present("AdmissionEntry.claim", entry.claim.into_option())?;
                Ok((key, Claim::try_from(claim)?))
            })
            .collect::<Result<_, WireError>>()?;
        let machines = message
            .machines
            .into_iter()
            .map(|entry| {
                let record = present("MachineEntry.record", entry.record.into_option())?;
                Ok((entry.node, MachineRecord::try_from(record)?))
            })
            .collect::<Result<_, WireError>>()?;
        let apps = message
            .apps
            .into_iter()
            .map(|entry| {
                let record = present("AppEntry.record", entry.record.into_option())?;
                Ok((
                    app_name("AppEntry.name", entry.name)?,
                    AppRecord::try_from(record)?,
                ))
            })
            .collect::<Result<_, WireError>>()?;
        let placements = message
            .placements
            .into_iter()
            .map(|entry| {
                Ok((
                    app_name("PlacementEntry.app", entry.app)?,
                    Placement {
                        node: entry.node,
                        incarnation: entry.incarnation,
                        carried: entry.carried,
                    },
                ))
            })
            .collect::<Result<_, WireError>>()?;
        let restarts = message
            .restarts
            .into_iter()
            .map(|entry| {
                let restart = present("RestartEntry.restart", entry.restart.into_option())?;
                Ok((
                    app_name("RestartEntry.app", entry.app)?,
                    UnitRestart::try_from(restart)?,
                ))
            })
            .collect::<Result<_, WireError>>()?;
        let replaced_voters = message
            .replaced_voters
            .into_option()
            .map(|voters| node_set("State.replaced_voters", voters.nodes))
            .transpose()?;

        Ok(State {
            authority,
            commissions: ascending("State.commissions", commissions)?,
            admissions: ascending("State.admissions", admissions)?,
            machines: ascending("State.machines", machines)?,
            voters: node_set("State.voters", message.voters)?,
            replaced_voters,
            learners: node_set("State.learners", message.learners)?,
            apps: ascending("State.apps", apps)?,
            placements: ascending("State.placements", placements)?,
            last_incarnation: message.last_incarnation,
            restarts: ascending("State.restarts", restarts)?,
            moves: ascending("State.moves", read_moves(message.moves)?)?,
            last_moves: ascending("State.last_moves", read_last_moves(message.last_moves)?)?,
            last_move_id: message.last_move_id,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests;
