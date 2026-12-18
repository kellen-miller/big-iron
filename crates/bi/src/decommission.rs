//! `bi machine decommission`: asks for the machine's drain, then follows the status until the
//! machine is down and says what became of each of its apps.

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
/// placed yet. The leader places the units of a machine marked down on its next pass, a moment
/// after it marks the machine down, so an app that waits is usually placed by the next read.
const PLACED_WITHIN: Duration = Duration::from_secs(2);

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

/// Drains the machine `name` and prints, for each app it held, whether the app moved with its
/// state or started fresh elsewhere and why, and then that the machine is down.
///
/// # Errors
///
/// A refused or lost request, or a machine not down within [`FOLLOW_FOR`]. The message is for the
/// person, and says what the last status showed.
pub(crate) async fn decommission(operator: &Operator, name: &str) -> Result<(), Box<dyn Error>> {
    operator.decommission(name).await?;
    let deadline = Instant::now() + FOLLOW_FOR;
    // What the last status that could be read showed of the machine, and when one first showed
    // it down.
    let mut last = None;
    let mut down_since: Option<Instant> = None;
    loop {
        // A read the deadline cuts off says nothing, and leaves what the one before showed. A
        // machine that cannot answer, such as the one that stopped, is skipped for the next.
        if let Ok(Ok(read)) = timeout_at(deadline, operator.status()).await {
            let status = &read.status;
            let named = || status.machines.iter().filter(|line| line.name == name);
            if named().next().is_some() && named().all(|line| line.status == MachineStatus::Down) {
                let seen = *down_since.get_or_insert_with(Instant::now);
                let fates = fates(status, name);
                let waiting = fates.iter().any(|(_, fate)| *fate == Fate::Waiting);
                if !waiting || seen.elapsed() >= PLACED_WITHIN {
                    println!("{}", report(&fates, name).join("\n"));
                    return Ok(());
                }
            } else {
                last = Some(shown(status, name));
            }
        }

        if Instant::now() >= deadline {
            return Err(out_of_time(name, last.as_deref()).into());
        }

        sleep_until(deadline.min(Instant::now() + Duration::from_millis(250))).await;
    }
}

/// What became of each app the drain of `name` recorded, in name order, from a status that shows
/// the machine down, read from the drain's record alone: the mainframe writes there what became
/// of each app as it happens.
///
/// An app moved with its state when the record says so, to the machine it names. Otherwise the
/// machine went down with it: it started fresh on the machine it is placed on now, for the reason
/// its last move away was given up, or because the machine stopped before it could be moved; or
/// it is not placed yet.
///
/// When several machines of the name drained, the record of the one listed last is said. A
/// machine that never drained held nothing.
fn fates<'a>(status: &'a Status, name: &str) -> Vec<(&'a AppName, Fate)> {
    let Some(drain) = status
        .machines
        .iter()
        .filter(|line| line.name == name)
        .filter_map(|line| line.drain.as_ref())
        .next_back()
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

/// The lines to print once `name` is down: one for each app in `fates`, and that the machine is
/// down.
fn report(fates: &[(&AppName, Fate)], name: &str) -> Vec<String> {
    let mut lines: Vec<String> = fates
        .iter()
        .map(|(app, fate)| match fate {
            Fate::Moved { to } => format!("{app} moved to {to} with its state"),
            Fate::Fresh { on, why } => format!("{app} restarted fresh on {on}: {why}"),
            Fate::Waiting => format!("{app} is waiting for a machine"),
        })
        .collect();
    lines.push(format!("{name} is down"));
    lines
}

/// What a status shows of the machine `name`, for the message of a drain that did not end: its
/// state, and the apps still placed on it.
fn shown(status: &Status, name: &str) -> String {
    let state = status
        .machines
        .iter()
        .find(|line| line.name == name && line.status != MachineStatus::Down)
        .map_or("not up", |line| match line.status {
            MachineStatus::Draining => "draining",
            MachineStatus::Joining => "still joining",
            _ => "up",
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

/// What to say when [`FOLLOW_FOR`] is up: what the last status showed, if any could be read, and
/// that the drain is under way.
fn out_of_time(name: &str, last: Option<&str>) -> String {
    let seconds = FOLLOW_FOR.as_secs();
    match last {
        Some(shown) => format!(
            "{name} is not down after {seconds} seconds; the last status showed that {shown}; the drain is still under way: see bi mainframe status"
        ),
        None => format!(
            "could not read the status within {seconds} seconds; the drain of {name} may still be under way: see bi mainframe status"
        ),
    }
}

#[cfg(test)]
mod tests;
