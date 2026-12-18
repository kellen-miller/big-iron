//! `bi machine decommission`: asks for the machine's drain, then follows the status until the
//! machine is down and says what became of each of its apps.

use std::error::Error;
use std::time::Duration;

use bi::Operator;
use big_iron_mainframe::{AppName, DrainRecord, MachineStatus, MoveEnd, Status};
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
/// the machine down.
///
/// An app moved with its state when its last move is from the machine, one of the drain's, and
/// completed. Otherwise it started fresh, on the machine it is placed on, for the reason the last
/// move was given up if that was a move of the drain from the machine, or because the machine
/// stopped before the app could be moved; or it is not placed.
///
/// The drain is the newest of the machines of that name, so a name that was decommissioned before
/// is said again as it was. A machine that never drained held nothing.
fn fates<'a>(status: &'a Status, name: &str) -> Vec<(&'a AppName, Fate)> {
    let drain: Option<&DrainRecord> = status
        .machines
        .iter()
        .filter(|line| line.name == name)
        .filter_map(|line| line.drain.as_ref())
        .max_by_key(|drain| drain.first_move_id);
    let first_move_id = drain.map_or(0, |drain| drain.first_move_id);
    status
        .apps
        .iter()
        .filter(|line| drain.is_some_and(|drain| drain.apps.contains(&line.name)))
        .map(|line| {
            let last = line
                .last_move
                .as_ref()
                .filter(|last| last.from == name && last.id >= first_move_id);
            let fate = match (last, &line.placed_on) {
                (Some(last), _) if matches!(last.end, MoveEnd::Completed { .. }) => Fate::Moved {
                    to: last.to.clone(),
                },

                (_, None) => Fate::Waiting,
                (last, Some(on)) => Fate::Fresh {
                    on: on.clone(),
                    why: match last.map(|last| last.end) {
                        Some(MoveEnd::Aborted(failure)) => plain(failure),
                        _ => "the machine stopped before it could be moved",
                    },
                },
            };
            (&line.name, fate)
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
