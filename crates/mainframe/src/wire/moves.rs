//! Moves to and from the messages of `proto/bigiron/v1/state.proto` and `operator.proto`: the
//! commands, how a move ended, the moves a state holds and the move lines of the status.

use std::collections::BTreeMap;

use big_iron_proto::generated::bigiron::v1 as proto;
use buffa::EnumValue;
use proto::__buffa::oneof::{command, move_end};

use super::{WireError, WireFault, app_name, present};
use crate::app::AppName;
use crate::state::{LastMove, LastMoveStatus, Move, MoveCommand, MoveEnd, MoveFailure, MoveStatus};

impl From<MoveCommand> for command::Kind {
    fn from(command: MoveCommand) -> Self {
        match command {
            MoveCommand::Begin { id, app, to, now } => {
                command::Kind::from(proto::BeginMoveCommand {
                    app: app.into(),
                    id,
                    to,
                    now,
                    ..Default::default()
                })
            }

            MoveCommand::Complete {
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

            MoveCommand::Abort {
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
        }
    }
}

/// Refuses a kind that is not about moves.
impl TryFrom<command::Kind> for MoveCommand {
    type Error = WireError;

    fn try_from(kind: command::Kind) -> Result<Self, Self::Error> {
        match kind {
            command::Kind::BeginMove(begin) => Ok(MoveCommand::Begin {
                id: begin.id,
                app: app_name("BeginMoveCommand.app", begin.app)?,
                to: begin.to,
                now: begin.now,
            }),

            command::Kind::CompleteMove(complete) => Ok(MoveCommand::Complete {
                app: app_name("CompleteMoveCommand.app", complete.app)?,
                id: complete.id,
                frozen_millis: complete.frozen_millis,
                now: complete.now,
            }),

            command::Kind::AbortMove(abort) => Ok(MoveCommand::Abort {
                app: app_name("AbortMoveCommand.app", abort.app)?,
                id: abort.id,
                reason: move_failure("AbortMoveCommand.reason", abort.reason)?,
                now: abort.now,
            }),

            _ => Err(WireError {
                field: "Command.kind",
                fault: WireFault::UnknownValue,
            }),
        }
    }
}

impl From<MoveFailure> for proto::MoveFailure {
    fn from(failure: MoveFailure) -> Self {
        match failure {
            MoveFailure::Busy => proto::MoveFailure::MOVE_FAILURE_BUSY,
            MoveFailure::HoldsHandles => proto::MoveFailure::MOVE_FAILURE_HOLDS_HANDLES,
            MoveFailure::Full => proto::MoveFailure::MOVE_FAILURE_FULL,
            MoveFailure::NotMovable => proto::MoveFailure::MOVE_FAILURE_NOT_MOVABLE,
            MoveFailure::TargetFailed => proto::MoveFailure::MOVE_FAILURE_TARGET_FAILED,
            MoveFailure::TimedOut => proto::MoveFailure::MOVE_FAILURE_TIMED_OUT,
            MoveFailure::Superseded => proto::MoveFailure::MOVE_FAILURE_SUPERSEDED,
        }
    }
}

/// Refuses the zero value and any value this build does not know.
pub(super) fn move_failure(
    field: &'static str,
    failure: EnumValue<proto::MoveFailure>,
) -> Result<MoveFailure, WireError> {
    let fault = match failure {
        EnumValue::Known(proto::MoveFailure::MOVE_FAILURE_BUSY) => return Ok(MoveFailure::Busy),
        EnumValue::Known(proto::MoveFailure::MOVE_FAILURE_HOLDS_HANDLES) => {
            return Ok(MoveFailure::HoldsHandles);
        }

        EnumValue::Known(proto::MoveFailure::MOVE_FAILURE_FULL) => return Ok(MoveFailure::Full),
        EnumValue::Known(proto::MoveFailure::MOVE_FAILURE_NOT_MOVABLE) => {
            return Ok(MoveFailure::NotMovable);
        }

        EnumValue::Known(proto::MoveFailure::MOVE_FAILURE_TARGET_FAILED) => {
            return Ok(MoveFailure::TargetFailed);
        }

        EnumValue::Known(proto::MoveFailure::MOVE_FAILURE_TIMED_OUT) => {
            return Ok(MoveFailure::TimedOut);
        }

        EnumValue::Known(proto::MoveFailure::MOVE_FAILURE_SUPERSEDED) => {
            return Ok(MoveFailure::Superseded);
        }

        EnumValue::Known(proto::MoveFailure::MOVE_FAILURE_UNSPECIFIED) => WireFault::Unspecified,
        EnumValue::Unknown(_) => WireFault::UnknownValue,
    };
    Err(WireError { field, fault })
}

impl From<MoveEnd> for proto::MoveEnd {
    fn from(end: MoveEnd) -> Self {
        let kind = match end {
            MoveEnd::Completed { frozen_millis } => move_end::Kind::from(proto::MoveCompleted {
                frozen_millis,
                ..Default::default()
            }),

            MoveEnd::Aborted(failure) => move_end::Kind::from(proto::MoveAborted {
                failure: proto::MoveFailure::from(failure).into(),
                ..Default::default()
            }),
        };
        proto::MoveEnd {
            kind: Some(kind),
            ..Default::default()
        }
    }
}

impl TryFrom<proto::MoveEnd> for MoveEnd {
    type Error = WireError;

    fn try_from(message: proto::MoveEnd) -> Result<Self, Self::Error> {
        match present("MoveEnd.kind", message.kind)? {
            move_end::Kind::Completed(done) => Ok(MoveEnd::Completed {
                frozen_millis: done.frozen_millis,
            }),

            move_end::Kind::Aborted(aborted) => Ok(MoveEnd::Aborted(move_failure(
                "MoveAborted.failure",
                aborted.failure,
            )?)),
        }
    }
}

/// The moves in progress as entries, in the order of the map.
pub(super) fn move_entries(moves: BTreeMap<AppName, Move>) -> Vec<proto::MoveEntry> {
    moves
        .into_iter()
        .map(|(app, moving)| proto::MoveEntry {
            app: app.into(),
            id: moving.id,
            to: moving.to,
            started_at: moving.started_at,
            ..Default::default()
        })
        .collect()
}

pub(super) fn read_moves(
    entries: Vec<proto::MoveEntry>,
) -> Result<Vec<(AppName, Move)>, WireError> {
    entries
        .into_iter()
        .map(|entry| {
            let moving = Move {
                id: entry.id,
                to: entry.to,
                started_at: entry.started_at,
            };
            Ok((app_name("MoveEntry.app", entry.app)?, moving))
        })
        .collect()
}

/// The last moves as entries, in the order of the map.
pub(super) fn last_move_entries(moves: BTreeMap<AppName, LastMove>) -> Vec<proto::LastMoveEntry> {
    moves
        .into_iter()
        .map(|(app, last)| proto::LastMoveEntry {
            app: app.into(),
            id: last.id,
            from: last.from,
            to: last.to,
            started_at: last.started_at,
            at: last.at,
            end: proto::MoveEnd::from(last.end).into(),
            ..Default::default()
        })
        .collect()
}

pub(super) fn read_last_moves(
    entries: Vec<proto::LastMoveEntry>,
) -> Result<Vec<(AppName, LastMove)>, WireError> {
    entries
        .into_iter()
        .map(|entry| {
            let end = present("LastMoveEntry.end", entry.end.into_option())?;
            let last = LastMove {
                id: entry.id,
                from: entry.from,
                to: entry.to,
                started_at: entry.started_at,
                at: entry.at,
                end: MoveEnd::try_from(end)?,
            };
            Ok((app_name("LastMoveEntry.app", entry.app)?, last))
        })
        .collect()
}

impl From<MoveStatus> for proto::MoveStatus {
    fn from(moving: MoveStatus) -> Self {
        proto::MoveStatus {
            id: moving.id,
            to: moving.to,
            ..Default::default()
        }
    }
}

impl From<proto::MoveStatus> for MoveStatus {
    fn from(message: proto::MoveStatus) -> Self {
        MoveStatus {
            id: message.id,
            to: message.to,
        }
    }
}

impl From<LastMoveStatus> for proto::LastMoveStatus {
    fn from(last: LastMoveStatus) -> Self {
        proto::LastMoveStatus {
            id: last.id,
            from: last.from,
            to: last.to,
            started_at: last.started_at,
            at: last.at,
            end: proto::MoveEnd::from(last.end).into(),
            ..Default::default()
        }
    }
}

impl TryFrom<proto::LastMoveStatus> for LastMoveStatus {
    type Error = WireError;

    fn try_from(message: proto::LastMoveStatus) -> Result<Self, Self::Error> {
        Ok(LastMoveStatus {
            id: message.id,
            from: message.from,
            to: message.to,
            started_at: message.started_at,
            at: message.at,
            end: present("LastMoveStatus.end", message.end.into_option())?.try_into()?,
        })
    }
}
