//! `bi app move`: asks for a move, then follows that move, and no other, in the status until it
//! ends.

use std::error::Error;
use std::time::Duration;

use bi::{Operator, OperatorError};
use big_iron_mainframe::{MoveEnd, MoveFailure};
use tokio::time::{Instant, sleep, sleep_until, timeout_at};

/// How long a move refused for another in progress is asked for again, every second.
const WAIT_FOR_OTHER_MOVE: Duration = Duration::from_secs(30);
/// How long the status is read, every 250 ms, for the end of the move. It bounds the whole
/// follow, the reads of the status included.
const FOLLOW_FOR: Duration = Duration::from_secs(150);

/// Moves `app` to `machine` and prints how that move ended.
///
/// # Errors
///
/// A rejected or lost request, a move given up, a move whose record was replaced, one that did
/// not end in time, or one whose outcome could not be read in time. The message is for the person.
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
    let deadline = Instant::now() + FOLLOW_FOR;
    // Whether the last read of the status showed the move in progress.
    let mut moving = false;
    loop {
        // A read the deadline cuts off says nothing, and leaves what the one before showed.
        if let Ok(read) = timeout_at(deadline, operator.status()).await {
            // A status that cannot be read now, or that was read before the move's begin was
            // applied, says nothing about it: it is read again, until the time is up.
            let shown = read.ok().filter(|status| status.status.last_move_id >= id);
            if let Some(status) = &shown {
                let line = status
                    .status
                    .apps
                    .iter()
                    .find(|line| line.name.as_str() == app);
                let in_progress = line
                    .and_then(|line| line.moving.as_ref())
                    .is_some_and(|moving| moving.id == id);
                if !in_progress {
                    let end = line
                        .and_then(|line| line.last_move.as_ref())
                        .filter(|last| last.id == id)
                        .map(|last| last.end);
                    return report(app, machine, id, end);
                }
            }

            moving = shown.is_some();
        }

        if Instant::now() >= deadline {
            return Err(out_of_time(app, id, moving).into());
        }

        sleep_until(deadline.min(Instant::now() + Duration::from_millis(250))).await;
    }
}

/// Says how the move `id` of `app`, which is over, ended: `end` is what the status keeps of it.
fn report(app: &str, machine: &str, id: u64, end: Option<MoveEnd>) -> Result<(), Box<dyn Error>> {
    match end {
        Some(MoveEnd::Completed { frozen_millis }) => {
            println!(
                "moved {app} to {machine} with its state (frozen {})",
                frozen_time(frozen_millis)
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
    }
}

/// How long a unit was frozen, as `bi` says it: whole milliseconds below a second, such as
/// `42 ms`, so that a real freeze is not rounded to nothing, and seconds with a decimal from a
/// second on, such as `1.4 s`.
pub(crate) fn frozen_time(millis: u32) -> String {
    if millis < 1000 {
        format!("{millis} ms")
    } else {
        format!("{:.1} s", f64::from(millis) / 1000.0)
    }
}

/// What to say when the time to follow move `id` of `app` is up. Only a status that showed it in
/// progress, `moving`, lets it say that the move has not ended.
fn out_of_time(app: &str, id: u64, moving: bool) -> String {
    let seconds = FOLLOW_FOR.as_secs();
    if moving {
        format!("move {id} of {app} has not ended after {seconds} seconds; see bi mainframe status")
    } else {
        format!(
            "could not confirm the outcome of move {id} of {app} within {seconds} seconds; see bi mainframe status"
        )
    }
}

/// Why a move was given up, in plain words.
pub(crate) fn plain(failure: MoveFailure) -> &'static str {
    match failure {
        MoveFailure::Busy => "it did not become idle in time",
        MoveFailure::HoldsHandles => "it holds resources that cannot be carried",
        MoveFailure::Full => "its memory is at its limit",
        MoveFailure::NotMovable => "it cannot be captured, or the target cannot run it",
        MoveFailure::TargetFailed => "the target machine failed",
        MoveFailure::TimedOut => "the move took too long",
        MoveFailure::Superseded => "the app was deployed again or a machine went down",
    }
}

#[cfg(test)]
mod tests {
    use super::{frozen_time, out_of_time};

    #[test]
    fn a_freeze_below_a_second_is_said_in_milliseconds() {
        assert_eq!(frozen_time(0), "0 ms");
        assert_eq!(frozen_time(42), "42 ms");
        assert_eq!(frozen_time(999), "999 ms");
        assert_eq!(frozen_time(1000), "1.0 s");
        assert_eq!(frozen_time(1449), "1.4 s");
        assert_eq!(frozen_time(20_000), "20.0 s");
    }

    #[test]
    fn only_a_move_seen_in_progress_is_said_not_to_have_ended() {
        let unknown = out_of_time("counter", 3, false);
        assert!(
            unknown.starts_with("could not confirm the outcome of move 3 of counter"),
            "{unknown}"
        );
        assert!(!unknown.contains("has not ended"), "{unknown}");
        assert!(unknown.ends_with("see bi mainframe status"), "{unknown}");

        let seen = out_of_time("counter", 3, true);
        assert!(
            seen.starts_with("move 3 of counter has not ended"),
            "{seen}"
        );
    }
}
