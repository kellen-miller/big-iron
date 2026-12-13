//! `bi app move`: asks for a move, then follows that move, and no other, in the status until it
//! ends.

use std::error::Error;
use std::time::Duration;

use bi::{Operator, OperatorError};
use big_iron_mainframe::{MoveEnd, MoveFailure};
use tokio::time::{Instant, sleep};

/// How long a move refused for another in progress is asked for again, every second.
const WAIT_FOR_OTHER_MOVE: Duration = Duration::from_secs(30);
/// How long the status is read, every 250 ms, for the end of the move.
const FOLLOW_FOR: Duration = Duration::from_secs(150);

/// Moves `app` to `machine` and prints how that move ended.
///
/// # Errors
///
/// A rejected or lost request, a move given up, a move whose record was replaced, or one that did
/// not end in time. The message is for the person.
pub(crate) async fn move_app(
    operator: &Operator,
    app: &str,
    machine: &str,
) -> Result<(), Box<dyn Error>> {
    let id = ask(operator, app, machine).await?;
    follow(operator, app, machine, id).await
}

/// Asks for the move and returns its id.
async fn ask(operator: &Operator, app: &str, machine: &str) -> Result<u64, Box<dyn Error>> {
    let asked = Instant::now();
    let mut waiting = false;
    loop {
        match operator.move_app(app, machine).await {
            Ok(id) => return Ok(id),
            Err(OperatorError::Rejected(reason))
                if reason.ends_with("in progress") && asked.elapsed() < WAIT_FOR_OTHER_MOVE =>
            {
                if !waiting {
                    eprintln!("{reason}; trying again every second for up to 30 seconds");
                    waiting = true;
                }

                sleep(Duration::from_secs(1)).await;
            }

            // The request may have reached a machine, so the move may have begun: its id is not
            // known and is not guessed.
            Err(OperatorError::Unconfirmed(error)) => {
                return Err(format!(
                    "{error}; the move of {app} may have begun: see bi mainframe status"
                )
                .into());
            }

            Err(error) => return Err(error.into()),
        }
    }
}

/// Reads the status until the move `id` of `app` has ended, and says how.
async fn follow(
    operator: &Operator,
    app: &str,
    machine: &str,
    id: u64,
) -> Result<(), Box<dyn Error>> {
    let followed = Instant::now();
    loop {
        // A status that cannot be read now, or that was read before the move's begin was
        // applied, says nothing about it: it is read again, until the time is up.
        if let Ok(status) = operator.status().await
            && status.status.last_move_id >= id
        {
            let line = status
                .status
                .apps
                .iter()
                .find(|line| line.name.as_str() == app);
            let in_progress = line
                .and_then(|line| line.moving.as_ref())
                .is_some_and(|moving| moving.id == id);
            if !in_progress {
                let last = line
                    .and_then(|line| line.last_move.as_ref())
                    .filter(|last| last.id == id);
                return match last.map(|last| last.end) {
                    Some(MoveEnd::Completed { frozen_millis }) => {
                        println!(
                            "moved {app} to {machine} with its state (frozen {:.1} s)",
                            f64::from(frozen_millis) / 1000.0
                        );
                        Ok(())
                    }

                    Some(MoveEnd::Aborted(failure)) => {
                        Err(format!("{app} was not moved: {}", plain(failure)).into())
                    }

                    None => Err(format!(
                        "move {id} of {app} ended, but its result was replaced by a later change; see bi mainframe status"
                    )
                    .into()),
                };
            }
        }

        if followed.elapsed() >= FOLLOW_FOR {
            return Err(format!(
                "move {id} of {app} has not ended after {} seconds; see bi mainframe status",
                FOLLOW_FOR.as_secs()
            )
            .into());
        }

        sleep(Duration::from_millis(250)).await;
    }
}

/// Why a move was given up, in plain words.
fn plain(failure: MoveFailure) -> &'static str {
    match failure {
        MoveFailure::Busy => "it did not become idle in time",
        MoveFailure::HoldsHandles => "it holds resources that cannot be carried",
        MoveFailure::Full => "its memory is at its limit",
        MoveFailure::NotMovable => "its code cannot be captured",
        MoveFailure::TargetFailed => "the target machine failed",
        MoveFailure::TimedOut => "the move took too long",
        MoveFailure::Superseded => "the app was deployed again or a machine went down",
    }
}
