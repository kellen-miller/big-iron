//! The replicated rule for moving the unit of an app from one machine to another: how a move
//! begins, how it ends and what the state keeps of it. Nothing here carries a move out; a machine
//! proposes the commands, and the state decides whether each applies.

use std::fmt;

use serde::Serialize;

use super::apps::NO_INCARNATION_LEFT;
use super::{MachineStatus, NodeId, Outcome, Placement, State};
use crate::app::AppName;

/// One move at a time in the whole mainframe.
pub const MOVES_AT_ONCE: usize = 1;

/// How the reason of a [`MoveCommand::Begin`] begins when its id is not [`State::next_move_id`]:
/// the machine that proposed it read an older state, and should read the state again and try
/// again.
pub const STALE_MOVE_ID: &str = "the move id is not the next one";

/// A change to the move of a unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MoveCommand {
    /// Starts move number `id` of the unit of `app` to `to`. Applied only when `id` is the next
    /// one, so a proposer that read an older state is rejected and tries again.
    Begin {
        id: u64,
        app: AppName,
        to: NodeId,
        now: u64,
    },
    /// Ends move `id` of `app`: the unit is placed on the move's target, under a new
    /// incarnation. From the start of its capture to the target's acknowledgement of its
    /// snapshot took `frozen_millis`.
    Complete {
        app: AppName,
        id: u64,
        frozen_millis: u32,
        now: u64,
    },
    /// Ends move `id` of `app` for `reason` and leaves the placement as it was.
    Abort {
        app: AppName,
        id: u64,
        reason: MoveFailure,
        now: u64,
    },
}

impl fmt::Display for MoveCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MoveCommand::Begin { id, app, to, .. } => {
                write!(f, "begin move {id} of app {app} to node {to}")
            }

            MoveCommand::Complete { app, id, .. } => write!(f, "complete move {id} of app {app}"),
            MoveCommand::Abort { app, id, .. } => write!(f, "abort move {id} of app {app}"),
        }
    }
}

/// A move in progress: the unit of an app is on its way to `to`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Move {
    /// Higher than the id of every move begun before.
    pub id: u64,
    pub to: NodeId,
    /// Seconds since the Unix epoch, read by the machine that proposed the move.
    pub started_at: u64,
}

/// Why a move did not happen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum MoveFailure {
    /// The unit was serving requests that could not wait.
    Busy,
    /// The unit held handles that cannot be carried over.
    HoldsHandles,
    /// The target had no room for the unit.
    Full,
    /// The unit cannot be moved at all.
    NotMovable,
    /// The target machine was marked down, could not be reached, failed or refused the move, as
    /// one that cannot run the component does.
    TargetFailed,
    /// The move took too long.
    TimedOut,
    /// The unit's placement changed under the move: its machine was marked down, or the app was
    /// deployed again. Or the target began to drain.
    Superseded,
}

/// How a move ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum MoveEnd {
    /// The unit runs on the target. `frozen_millis` went by from the start of its capture to the
    /// target's acknowledgement of its snapshot.
    Completed {
        frozen_millis: u32,
    },
    Aborted(MoveFailure),
}

/// The last move of an app, kept for people to read and for an endpoint to recognize a move it
/// began. No rule of the state depends on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LastMove {
    pub id: u64,
    pub from: NodeId,
    pub to: NodeId,
    /// [`Move::started_at`] of the move that ended.
    pub started_at: u64,
    /// Seconds since the Unix epoch, read by the machine that proposed the end of the move, or
    /// the start of the move when the state ended it by itself.
    pub at: u64,
    pub end: MoveEnd,
}

/// The move in progress of an app in [`crate::Status`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MoveStatus {
    pub id: u64,
    /// The name of the machine the unit is moving to.
    pub to: String,
}

/// The last move of an app in [`crate::Status`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LastMoveStatus {
    pub id: u64,
    /// The names of the machines the unit moved from and to.
    pub from: String,
    pub to: String,
    /// [`LastMove::started_at`] and [`LastMove::at`].
    pub started_at: u64,
    pub at: u64,
    pub end: MoveEnd,
}

impl State {
    pub(super) fn apply_move(&mut self, command: &MoveCommand) -> Outcome {
        match command {
            MoveCommand::Begin { id, app, to, now } => self.begin_move(*id, app, *to, *now),
            MoveCommand::Complete {
                app,
                id,
                frozen_millis,
                now,
            } => self.end_move(
                app,
                *id,
                MoveEnd::Completed {
                    frozen_millis: *frozen_millis,
                },
                *now,
            ),

            MoveCommand::Abort {
                app,
                id,
                reason,
                now,
            } => self.end_move(app, *id, MoveEnd::Aborted(*reason), *now),
        }
    }

    /// Starts the move `id` of `app` to `to`. An id must be left, and `id` must be the next one,
    /// so a machine that read an older state is told to read again; the app must be placed on
    /// another machine, `to` must be `Up`, and no move may be in progress for the app or, within
    /// [`MOVES_AT_ONCE`], anywhere.
    fn begin_move(&mut self, id: u64, app: &AppName, to: NodeId, now: u64) -> Outcome {
        let Some(next) = self.last_move_id.checked_add(1) else {
            return Outcome::rejected("no move id is left");
        };
        if id != next {
            return Outcome::rejected(STALE_MOVE_ID);
        }

        if !self.apps.contains_key(app) {
            return Outcome::rejected("no such app");
        }

        let Some(placement) = self.placements.get(app) else {
            return Outcome::rejected("the app is not placed");
        };
        if placement.node == to {
            return Outcome::rejected("the app is already placed on this machine");
        }

        // A draining machine is not `Up`: nothing moves to it.
        if self.machines.get(&to).map(|record| record.status) != Some(MachineStatus::Up) {
            return Outcome::rejected("the machine is not up");
        }

        if self.moves.contains_key(app) {
            return Outcome::rejected("the app already has a move in progress");
        }

        if self.moves_in_progress() >= MOVES_AT_ONCE {
            return Outcome::rejected("another move is in progress");
        }

        self.last_move_id = id;
        self.moves.insert(
            app.clone(),
            Move {
                id,
                to,
                started_at: now,
            },
        );
        Outcome::Applied
    }

    /// Ends the move `id` of `app`, which must be in progress. A move that completed puts the
    /// unit on its target under a new incarnation that carries the move's id; one that aborted
    /// leaves the placement as it was. A draining source records how it ended.
    fn end_move(&mut self, app: &AppName, id: u64, end: MoveEnd, now: u64) -> Outcome {
        let (Some(moving), Some(placement)) = (
            self.moves.get(app).filter(|moving| moving.id == id),
            self.placements.get_mut(app),
        ) else {
            return Outcome::rejected("the app has no move in progress with this id");
        };

        let last = LastMove {
            id,
            from: placement.node,
            to: moving.to,
            started_at: moving.started_at,
            at: now,
            end,
        };
        if matches!(end, MoveEnd::Completed { .. }) {
            let Some(incarnation) = self.last_incarnation.checked_add(1) else {
                return Outcome::rejected(NO_INCARNATION_LEFT);
            };
            self.last_incarnation = incarnation;
            *placement = Placement {
                node: moving.to,
                incarnation,
                carried: Some(id),
            };
            self.restarts.remove(app);
        }

        self.moves.remove(app);
        self.last_moves.insert(app.clone(), last);
        self.note_drained_move(app, last.from, last.to, end);
        Outcome::Applied
    }

    /// Ends every move for which `failure` names a reason, given the unit's placement and the
    /// move: a machine going down or starting to drain ends the moves it breaks. The state is not
    /// given a time, so each move ends at its start. Called before any placement changes. A
    /// draining source records how each ended.
    pub(super) fn end_moves(&mut self, failure: impl Fn(&Placement, &Move) -> Option<MoveFailure>) {
        let broken: Vec<(AppName, Placement, Move, MoveFailure)> = self
            .placements
            .iter()
            .filter_map(|(app, placement)| {
                let moving = self.moves.get(app)?;
                let failure = failure(placement, moving)?;
                Some((app.clone(), *placement, *moving, failure))
            })
            .collect();

        for (app, placement, moving, failure) in broken {
            self.moves.remove(&app);
            self.note_drained_move(&app, placement.node, moving.to, MoveEnd::Aborted(failure));
            self.last_moves.insert(
                app,
                LastMove {
                    id: moving.id,
                    from: placement.node,
                    to: moving.to,
                    started_at: moving.started_at,
                    at: moving.started_at,
                    end: MoveEnd::Aborted(failure),
                },
            );
        }
    }

    /// The id the next [`MoveCommand::Begin`] must carry: one more than the last begun, so the
    /// first is 1. Once the largest id has been begun none is left: this stays at it, and every
    /// `Begin` is rejected.
    #[must_use]
    pub fn next_move_id(&self) -> u64 {
        self.last_move_id.saturating_add(1)
    }

    /// The id of the last move begun; zero before the first. A state where this is at least a
    /// move's id has applied that move's begin.
    #[must_use]
    pub fn last_move_id(&self) -> u64 {
        self.last_move_id
    }

    /// The move in progress of `app`.
    #[must_use]
    pub fn moving(&self, app: &AppName) -> Option<&Move> {
        self.moves.get(app)
    }

    /// The last move of `app` that ended: no rule of the state depends on it. A deploy of the app
    /// clears it.
    #[must_use]
    pub fn last_move(&self, app: &AppName) -> Option<&LastMove> {
        self.last_moves.get(app)
    }

    /// How many moves are in progress, in the whole mainframe.
    #[must_use]
    pub fn moves_in_progress(&self) -> usize {
        self.moves.len()
    }

    /// The move in progress and the last move of `app` as [`crate::Status`] shows them, with the
    /// names of the machines.
    pub(super) fn move_lines(&self, app: &AppName) -> (Option<MoveStatus>, Option<LastMoveStatus>) {
        let name = |node: NodeId| {
            self.machine(node)
                .map_or_else(|| format!("{node:016x}"), |record| record.info.name.clone())
        };
        let moving = self.moving(app).map(|moving| MoveStatus {
            id: moving.id,
            to: name(moving.to),
        });
        let last = self.last_move(app).map(|last| LastMoveStatus {
            id: last.id,
            from: name(last.from),
            to: name(last.to),
            started_at: last.started_at,
            at: last.at,
            end: last.end,
        });
        (moving, last)
    }
}
