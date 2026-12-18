//! The drain policy: what the leader does about a machine that is draining. A pure function of the
//! state and of which drains have run out of time; the leader proposes what it returns.
//!
//! A drain moves the machine's units away one at a time, each to the machine [`placement`] would
//! choose, and then the machine itself finishes: it closes its app ports, waits for the requests
//! in flight through it and proposes `FinishDrain`. That last step is the machine's and never the
//! policy's, because a machine marked down stops at once, and the requests it had passed on to a
//! unit's new home would lose their answers.
//!
//! Units that cannot be moved are not waited for: when the only units left on the machine are
//! ones the drain was given up on, or when the drain has run out of time, or no machine is left
//! to take the units, the machine is marked down and the units start fresh elsewhere, as for a
//! machine that died.

use std::collections::BTreeSet;

use crate::app::AppName;
use crate::placement;
use crate::state::{
    AppFate, Command, DrainRecord, MachineCommand, MachineStatus, MoveCommand, MoveFailure, NodeId,
    State,
};

/// How long, in seconds, a unit whose move from the draining machine ended is left alone before
/// the drain tries it again.
const RETRY_AFTER: u64 = 2;

/// What the leader proposes for each draining machine, in node id order, at most one command
/// each. `overdue` holds the draining machines whose drain the leader first saw too long ago, and
/// `now` is the time, in seconds since the Unix epoch, a move that begins is given.
///
/// For a draining machine, the first rule that matches wins:
///
/// 1. The drain is overdue, or no machine is `Up` to take a unit: `MarkDown`.
/// 2. A unit is placed on it that the drain can still try: a `Begin` of the move of one such
///    unit to the machine [`placement`] chooses, with the next move id. The unit whose last
///    attempt in this drain is the oldest goes first, so a unit that is always busy does not
///    keep the others from being tried. The state's one move at a time may reject it; it is
///    proposed again on a later pass. A unit can be tried again unless the drain's record says
///    its last move away from this machine was given up as `HoldsHandles`, `Full` or
///    `NotMovable`: `Busy`, `TargetFailed` and `TimedOut` are tried again, once [`RETRY_AFTER`]
///    seconds have passed since that move ended. A move given up before the drain began is not
///    in the record and does not count. When every unit that can be tried is waiting for that,
///    nothing is proposed.
/// 3. Units are placed on it and none can be tried: `MarkDown`.
///
/// A draining machine with nothing placed on it gets nothing. It finishes the drain itself.
#[must_use]
pub fn decide(state: &State, overdue: &BTreeSet<NodeId>, now: u64) -> Vec<Command> {
    state
        .machines()
        .filter_map(|(node, record)| match (record.status, &record.drain) {
            (MachineStatus::Draining, Some(drain)) => {
                step(state, node, drain, overdue.contains(&node), now)
            }

            _ => None,
        })
        .collect()
}

/// A unit placed on the draining machine.
struct Unit<'a> {
    app: &'a AppName,
    /// The id of the unit's last move from the machine in this drain, 0 when it had none.
    attempt: u64,
    /// Whether the drain can still try to move it.
    triable: bool,
    /// Whether that attempt ended less than [`RETRY_AFTER`] ago.
    resting: bool,
}

/// The command for the drain of `node`, if any.
fn step(
    state: &State,
    node: NodeId,
    drain: &DrainRecord,
    overdue: bool,
    now: u64,
) -> Option<Command> {
    let mark_down = Command::Machine(MachineCommand::MarkDown { node });
    let Some(target) = placement::choose(state).filter(|_| !overdue) else {
        return Some(mark_down);
    };

    let units: Vec<Unit<'_>> = state
        .apps()
        .filter(|(app, _)| {
            state
                .placement(app)
                .is_some_and(|placed| placed.node == node)
        })
        .map(|(app, _)| {
            // The record says whether a move of the unit from the machine was given up in this
            // drain, and why; that move is then the unit's last, as nothing moves to a draining
            // machine and a deploy forgets it.
            let failure = match drain.apps.get(app) {
                Some(AppFate::Staying { given_up }) => *given_up,
                _ => None,
            };
            let attempt = failure.and_then(|_| state.last_move(app));
            let given_up = matches!(
                failure,
                Some(MoveFailure::HoldsHandles | MoveFailure::Full | MoveFailure::NotMovable)
            );
            Unit {
                app,
                attempt: attempt.map_or(0, |last| last.id),
                // A move in progress, begun by someone else, is a unit on its way.
                triable: state.moving(app).is_some() || !given_up,
                resting: attempt.is_some_and(|last| now.saturating_sub(last.at) < RETRY_AFTER),
            }
        })
        .collect();
    if units.is_empty() {
        return None;
    }

    let triable: Vec<&Unit<'_>> = units.iter().filter(|unit| unit.triable).collect();
    if triable.is_empty() {
        return Some(mark_down);
    }

    // A unit whose last attempt just failed waits a moment, or a target that cannot be reached
    // would be tried, and the move recorded, many times a second.
    let next = triable
        .into_iter()
        .filter(|unit| !unit.resting)
        .min_by_key(|unit| unit.attempt)?;
    Some(Command::Move(MoveCommand::Begin {
        id: state.next_move_id(),
        app: next.app.clone(),
        to: target,
        now,
    }))
}

#[cfg(test)]
mod tests;
