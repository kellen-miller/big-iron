//! The drain policy: what the leader does about a machine that is draining. A pure function of the
//! state and of what the leader counted on its own clock; the leader proposes what it returns.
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
//! machine that died. Never, though, when that would leave the voters without a majority.

use std::collections::BTreeSet;

use crate::app::AppName;
use crate::placement;
use crate::state::{
    AppFate, Command, DrainRecord, MOVES_AT_ONCE, MachineCommand, MachineStatus, MoveCommand,
    MoveFailure, NodeId, State,
};

/// What the leader proposes for each draining machine, in node id order, at most one command
/// each. The leader counts two things on its own monotonic clock, which the state does not
/// record: `overdue` holds the draining machines whose drain it first saw too long ago, and
/// `resting` the apps whose last move away from a draining machine it first saw ended too short a
/// time ago to try again. `now` is the time, in seconds since the Unix epoch, a move that begins
/// is given; no rule here compares it with anything.
///
/// For a draining machine, the first rule that matches wins:
///
/// 1. The drain is overdue, or no machine is `Up` to take a unit: `MarkDown`.
/// 2. Units are placed on it and the drain can try none of them: `MarkDown`. A unit can be tried
///    unless the drain's record says its last move away from this machine was given up as
///    `HoldsHandles`, `Full` or `NotMovable`; a unit that is moving can. A move given up before
///    the drain began is not in the record and does not count.
/// 3. A move is in progress anywhere in the mainframe: nothing. The state allows
///    [`MOVES_AT_ONCE`]; a `Begin` it rejects would only wake the leader to propose it again.
/// 4. A unit can be tried and is not resting: a `Begin` of the move of one such unit to the
///    machine [`placement`] chooses, with the next move id. The unit whose last attempt in this
///    drain is the oldest goes first, so a unit that is always busy does not keep the others from
///    being tried. `Busy`, `TargetFailed` and `TimedOut` are tried again once the unit is no
///    longer resting. When every unit that can be tried is resting, nothing.
///
/// The `MarkDown` of rules 1 and 2 is proposed only if the voters keep a majority without the
/// machine, counting the members not down ([`State::can_stop_voting`], the rule `FinishDrain` is
/// held to); otherwise nothing is, and the drain stays under way. The leader asks this here, of
/// the state it applied, and the state does not ask it again when `MarkDown` is applied: the
/// failure detector proposes the same command and must still be able to mark a dead voter down.
///
/// A draining machine with nothing placed on it gets nothing but rule 1. It finishes the drain
/// itself.
#[must_use]
pub fn decide(
    state: &State,
    overdue: &BTreeSet<NodeId>,
    resting: &BTreeSet<AppName>,
    now: u64,
) -> Vec<Command> {
    state
        .machines()
        .filter_map(|(node, record)| match (record.status, &record.drain) {
            (MachineStatus::Draining, Some(drain)) => {
                step(state, node, drain, overdue.contains(&node), resting, now)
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
}

/// The command for the drain of `node`, if any.
fn step(
    state: &State,
    node: NodeId,
    drain: &DrainRecord,
    overdue: bool,
    resting: &BTreeSet<AppName>,
    now: u64,
) -> Option<Command> {
    let mark_down = state
        .can_stop_voting(node, |status| status != MachineStatus::Down)
        .then_some(Command::Machine(MachineCommand::MarkDown { node }));
    let Some(target) = placement::choose(state).filter(|_| !overdue) else {
        return mark_down;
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
            let given_up = matches!(
                failure,
                Some(MoveFailure::HoldsHandles | MoveFailure::Full | MoveFailure::NotMovable)
            );
            Unit {
                app,
                attempt: failure
                    .and_then(|_| state.last_move(app))
                    .map_or(0, |last| last.id),
                // A move in progress, begun by someone else, is a unit on its way.
                triable: state.moving(app).is_some() || !given_up,
            }
        })
        .collect();
    if units.is_empty() {
        return None;
    }

    let triable: Vec<&Unit<'_>> = units.iter().filter(|unit| unit.triable).collect();
    if triable.is_empty() {
        return mark_down;
    }

    if state.moves_in_progress() >= MOVES_AT_ONCE {
        return None;
    }

    // A unit whose last attempt just failed waits a moment, or a target that cannot be reached
    // would be tried, and the move recorded, many times a second.
    let next = triable
        .into_iter()
        .filter(|unit| !resting.contains(unit.app))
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
