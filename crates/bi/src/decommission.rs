//! `bi machine decommission`: asks for the machine's drain, then follows the node the mainframe
//! acted on until it is down and says what became of each of its apps.

use std::error::Error;
use std::time::Duration;

use bi::Operator;
use big_iron_mainframe::{AppFate, AppName, MachineStatus, NodeId, Status};
use tokio::time::{Instant, sleep_until, timeout_at};

use crate::app_move::plain;

/// How long the status is read, every 250 ms, for the machine to be down. It bounds the whole
/// follow, the reads of the status included. A drain that has not ended by itself is ended by the
/// leader after 120 seconds, and this leaves room for the machine to stop and for a status to be
/// read from a machine that is still up.
const FOLLOW_FOR: Duration = Duration::from_secs(200);
/// How long after the machine is seen down the status is read again for an app that is not
/// placed yet. The leader places the units of a machine marked down on its next pass, and when the
/// machine marked down was the leader, that pass is the next leader's: the others take two to
/// four seconds to elect one before any unit is placed. Ten seconds covers an election. The wait
/// ends as soon as every app is placed and never outlasts [`FOLLOW_FOR`].
const PLACED_WITHIN: Duration = Duration::from_secs(10);

/// What became of one app of the machine that drained.
#[derive(Debug, PartialEq, Eq)]
enum Fate {
    /// Its unit moved to this machine with its state.
    Moved { to: String },
    /// It started fresh on this machine, for this reason.
    Fresh { on: String, why: &'static str },
    /// It is not placed.
    Waiting,
}

/// What the follow knows of the node, as the reads of the status come in.
struct Follow<'a> {
    name: &'a str,
    node: NodeId,
    deadline: Instant,
    /// When the last status that could be read was asked for, and what it showed of the node.
    last: Option<(Instant, String)>,
    /// When to stop waiting for the apps of the node to be placed, once it is seen down.
    placed_by: Option<Instant>,
}

/// Drains the machine `name` and prints that the machine of that name the mainframe acted on is
/// down, and for each app it held, whether the app moved with its state or started fresh
/// elsewhere and why. When every machine of that name was down already, there is nothing to
/// follow, and it says so.
///
/// Only that node is followed: a machine of the same name that joins during the drain, as a
/// machine started again does, does not keep the command waiting. The machine asked may be the
/// one that stops, so a read that fails is tried again at the next endpoint, and the message of a
/// drain not seen to end says so when no machine has answered for a while.
///
/// # Errors
///
/// A refused or lost request, or the node not seen down within [`FOLLOW_FOR`]. The message is
/// for the person, and says what the last status showed, and whether any machine answered since.
pub(crate) async fn decommission(operator: &Operator, name: &str) -> Result<(), Box<dyn Error>> {
    let Some(node) = operator.decommission(name).await? else {
        println!("{name} is down already");
        return Ok(());
    };
    println!("decommissioning {name}, node {node:016x}");

    let deadline = Instant::now() + FOLLOW_FOR;
    let mut follow = Follow {
        name,
        node,
        deadline,
        last: None,
        placed_by: None,
    };
    loop {
        // A read the deadline cuts off says nothing, and leaves what the one before showed. A
        // machine that cannot answer, such as the one that stopped, is skipped for the next.
        let attempted = Instant::now();
        if let Ok(Ok(read)) = timeout_at(deadline, operator.status()).await
            && let Some(lines) = follow.read(&read.status, attempted)
        {
            println!("{}", lines.join("\n"));
            return Ok(());
        }

        if Instant::now() >= deadline {
            // A last attempt that is newer than the last status read did not get an answer.
            let silent_for = follow
                .last
                .as_ref()
                .filter(|(read_at, _)| *read_at < attempted)
                .map(|(read_at, _)| attempted.duration_since(*read_at));
            let last = follow.last.as_ref().map(|(_, shown)| shown.as_str());
            return Err(out_of_time(name, last, silent_for).into());
        }

        sleep_until(deadline.min(Instant::now() + Duration::from_millis(250))).await;
    }
}

impl Follow<'_> {
    /// Takes in a status read at `attempted`. Returns the lines to print once the node is down
    /// and the apps it held are placed, or the time to wait for that is up.
    fn read(&mut self, status: &Status, attempted: Instant) -> Option<Vec<String>> {
        self.last = Some((attempted, shown(status, self.name, self.node)));
        let line = status.machines.iter().find(|line| line.node == self.node);
        if line.is_none_or(|line| line.status != MachineStatus::Down) {
            return None;
        }

        let placed_by = *self
            .placed_by
            .get_or_insert_with(|| self.deadline.min(Instant::now() + PLACED_WITHIN));
        let fates = fates(status, self.node);
        let waiting = fates.iter().any(|(_, fate)| *fate == Fate::Waiting);
        if waiting && Instant::now() < placed_by {
            return None;
        }

        Some(report(status, &fates, self.name, self.node))
    }
}

/// What became of each app the drain of `node` recorded, in name order, from a status that shows
/// the node down, read from the drain's record alone: the mainframe writes there what became of
/// each app as it happens.
///
/// An app moved with its state when the record says so, to the machine it names. Otherwise the
/// machine went down with it: it started fresh on the machine it is placed on now, for the reason
/// its last move away was given up, or because the machine stopped before it could be moved; or
/// it is not placed yet. A machine that never drained held nothing.
fn fates(status: &Status, node: NodeId) -> Vec<(&AppName, Fate)> {
    let Some(drain) = status
        .machines
        .iter()
        .find(|line| line.node == node)
        .and_then(|line| line.drain.as_ref())
    else {
        return Vec::new();
    };

    let machine_name = |node: NodeId| {
        status
            .machines
            .iter()
            .find(|line| line.node == node)
            .map_or_else(|| format!("{node:016x}"), |line| line.name.clone())
    };
    let placed_on = |app: &AppName| {
        status
            .apps
            .iter()
            .find(|line| line.name == *app)
            .and_then(|line| line.placed_on.clone())
    };
    drain
        .apps
        .iter()
        .map(|(app, fate)| {
            let fate = match (*fate, placed_on(app)) {
                (AppFate::Moved { to }, _) => Fate::Moved {
                    to: machine_name(to),
                },

                (_, None) => Fate::Waiting,
                (AppFate::Staying { given_up } | AppFate::Left { given_up }, Some(on)) => {
                    Fate::Fresh {
                        on,
                        why: given_up.map_or("the machine stopped before it could be moved", plain),
                    }
                }
            };
            (app, fate)
        })
        .collect()
}

/// The lines to print once `node`, named `name`, is down: one for each app in `fates`, that the
/// machine is down, and, when another machine of the name is not down, that the command can be
/// run again for it. That is not a failure: a machine started again joins under the same name.
fn report(status: &Status, fates: &[(&AppName, Fate)], name: &str, node: NodeId) -> Vec<String> {
    let mut lines: Vec<String> = fates
        .iter()
        .map(|(app, fate)| match fate {
            Fate::Moved { to } => format!("{app} moved to {to} with its state"),
            Fate::Fresh { on, why } => format!("{app} restarted fresh on {on}: {why}"),
            Fate::Waiting => format!("{app} is waiting for a machine"),
        })
        .collect();
    lines.push(format!("{name} is down"));

    let another = status
        .machines
        .iter()
        .find(|line| line.name == name && line.node != node && line.status != MachineStatus::Down);
    if let Some(another) = another {
        lines.push(format!(
            "another machine named {name} is not down (node {:016x}): run bi machine decommission {name} again to retire it",
            another.node
        ));
    }

    lines
}

/// What a status shows of the node `node`, named `name`, for the message of a drain that did not
/// end: its state, and the apps still placed on a machine of that name.
fn shown(status: &Status, name: &str, node: NodeId) -> String {
    let state = status
        .machines
        .iter()
        .find(|line| line.node == node)
        .map_or("not listed", |line| match line.status {
            MachineStatus::Draining => "draining",
            MachineStatus::Joining => "still joining",
            MachineStatus::Up => "up",
            MachineStatus::Down => "down",
        });
    let held: Vec<&str> = status
        .apps
        .iter()
        .filter(|line| line.placed_on.as_deref() == Some(name))
        .map(|line| line.name.as_str())
        .collect();
    if held.is_empty() {
        format!("{name} was {state} and held no apps")
    } else {
        format!("{name} was {state} and still held {}", held.join(", "))
    }
}

/// What to say when [`FOLLOW_FOR`] is up. `last` is what the last status that could be read
/// showed, if any could be. `silent_for` is how long no machine has answered, when the last
/// attempt to read the status failed: then the drain is not said to be under way, which is not
/// known, and the last status is only what was last seen.
fn out_of_time(name: &str, last: Option<&str>, silent_for: Option<Duration>) -> String {
    let seconds = FOLLOW_FOR.as_secs();
    match (last, silent_for) {
        (Some(shown), Some(silent)) => format!(
            "{name} was not seen down within {seconds} seconds: no machine has answered for {} seconds, so it is not known whether the drain is over; what was last seen: {shown}; see bi mainframe status when a machine answers",
            silent.as_secs()
        ),
        (Some(shown), None) => format!(
            "{name} is not down after {seconds} seconds; the last status showed that {shown}; the drain is still under way: see bi mainframe status"
        ),
        (None, _) => format!(
            "could not read the status within {seconds} seconds; the drain of {name} may still be under way: see bi mainframe status"
        ),
    }
}

#[cfg(test)]
mod tests;
