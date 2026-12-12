//! `bi app move`, run as a person runs it, against three machines in this process: what it prints
//! and how it exits when a move completes, is refused, is given up, waits for another move, or is
//! followed by a move of the same app.

mod answered_by;
mod app_reply;
mod app_requests;
mod command_line;
mod entrances;
mod formation;
mod guests;
mod moving;

use std::net::Ipv4Addr;
use std::process::Output;
use std::time::Duration;

use app_requests::get;
use command_line::bi;
use formation::{TestResult, form, free_port, hello_component, wait_status};
use guests::guests;
use moving::Counting;

/// A request that keeps the unit busy for longer than a capture waits.
const BUSY: &str = "/slow?ms=22000";
/// How long the second app may take to be placed.
const PLACED_WITHIN: Duration = Duration::from_secs(30);
/// How long a move may take to end.
const ENDED_WITHIN: Duration = Duration::from_secs(90);

/// The counter app on three machines.
async fn counting(test: &str) -> TestResult<Counting> {
    Counting::start(test, "counter", &guests()?.counter, "/history").await
}

/// What a command printed on standard output and on standard error.
fn printed(output: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Runs `bi app move <app> <machine>` for the app of `counting`.
async fn move_command(counting: &Counting, app: &str, machine: &str) -> TestResult<Output> {
    bi(&counting.path, ["app", "move", app, machine]).await
}

#[tokio::test(flavor = "multi_thread")]
async fn the_command_moves_the_counter_and_says_so() -> TestResult {
    let counting = counting("app-move-counter").await?;
    let source = counting.placed_on().await?;
    let (target, third) = Counting::others(&source)?;
    let entrance = counting.entrance(&third)?;
    for count in 1..=2 {
        assert_eq!(get(entrance, "/").await?.body, format!("counter={count}\n"));
    }

    let output = move_command(&counting, counting.app, &target).await?;
    let (stdout, stderr) = printed(&output);
    assert!(output.status.success(), "{stdout}{stderr}");
    assert!(
        stdout.starts_with(&format!(
            "moved counter to {target} with its state (frozen "
        )) && stdout.trim_end().ends_with(" s)"),
        "{stdout:?}"
    );

    // Through every entrance the next answers are the next counts, from the machine it moved to.
    for (count, entrance) in (3..).zip(counting.entrances()) {
        let reply = get(entrance, "/").await?;
        assert_eq!(reply.body, format!("counter={count}\n"), "{reply:?}");
        assert_eq!(reply.machine.as_deref(), Some(target.as_str()));
        assert!(!reply.retry_after, "{reply:?}");
    }

    counting.moved_to(&source).await?;
    assert_eq!(counting.placed_on().await?, source);
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_that_cannot_begin_prints_the_reason_and_fails() -> TestResult {
    let counting = counting("app-move-refused").await?;
    let source = counting.placed_on().await?;

    for (app, machine, reason) in [
        (counting.app, source.as_str(), "already placed"),
        (counting.app, "nowhere", "nowhere"),
        ("no-such-app", "second", "no such app"),
    ] {
        let output = move_command(&counting, app, machine).await?;
        let (stdout, stderr) = printed(&output);
        assert!(!output.status.success(), "{app} to {machine}: {stdout}");
        assert!(stdout.is_empty(), "{stdout:?}");
        assert!(stderr.contains(reason), "{app} to {machine}: {stderr:?}");
    }

    assert_eq!(counting.placed_on().await?, source);
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_given_up_for_a_busy_unit_says_why_and_fails() -> TestResult {
    let counting = counting("app-move-busy").await?;
    let source = counting.placed_on().await?;
    let (target, third) = Counting::others(&source)?;
    let entrance = counting.entrance(&third)?;

    let slow = tokio::spawn(async move { get(entrance, BUSY).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let output = move_command(&counting, counting.app, &target).await?;
    let (stdout, stderr) = printed(&output);
    assert!(!output.status.success(), "{stdout}{stderr}");
    assert!(stdout.is_empty(), "{stdout:?}");
    assert!(
        stderr.contains("counter was not moved: it did not become idle in time"),
        "{stderr:?}"
    );

    slow.await??;
    assert_eq!(counting.placed_on().await?, source);
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn two_commands_for_different_apps_both_succeed_one_after_the_other() -> TestResult {
    let counting = Counting::deploy(
        form("app-move-two-apps").await?,
        [Ipv4Addr::LOCALHOST; 3],
        "hello",
        &hello_component()?,
        "/",
    )
    .await?;
    counting
        .operator
        .deploy("counter", free_port()?, std::fs::read(&guests()?.counter)?)
        .await?;
    let status = wait_status(
        &counting.operator,
        PLACED_WITHIN,
        "both apps placed",
        |status| {
            status.status.apps.len() == 2
                && status
                    .status
                    .apps
                    .iter()
                    .all(|line| line.placed_on.is_some())
        },
    )
    .await?;
    let mut targets = Vec::new();
    for line in &status.status.apps {
        let placed = line.placed_on.as_deref().ok_or("the app is placed")?;
        targets.push((line.name.to_string(), Counting::others(placed)?.0));
    }

    let (first, second) = tokio::join!(
        move_command(&counting, &targets[0].0, &targets[0].1),
        move_command(&counting, &targets[1].0, &targets[1].1),
    );
    let mut waited = 0;
    for ((app, target), output) in targets.iter().zip([first?, second?]) {
        let (stdout, stderr) = printed(&output);
        assert!(output.status.success(), "{app}: {stdout}{stderr}");
        assert!(
            stdout.starts_with(&format!("moved {app} to {target} with its state")),
            "{stdout:?}"
        );
        waited += stderr.matches("in progress").count();
    }

    // One of them was told another move was in progress, once, and tried again.
    assert_eq!(waited, 1);
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_outcome_reported_is_the_commands_own_when_another_move_follows() -> TestResult {
    let counting = counting("app-move-follows").await?;
    let source = counting.placed_on().await?;
    let (first, second) = Counting::others(&source)?;

    // As soon as the first move has completed, another of the same app begins, and runs on.
    let follower = async {
        wait_status(
            &counting.operator,
            ENDED_WITHIN,
            "the first move completed",
            |status| {
                status.status.apps.iter().any(|line| {
                    line.moving.is_none()
                        && line.last_move.as_ref().is_some_and(|last| last.to == first)
                })
            },
        )
        .await?;
        counting.begin(&second).await
    };
    let (output, later) = tokio::join!(move_command(&counting, counting.app, &first), follower);
    let later = later?;
    let (stdout, stderr) = printed(&output?);
    assert!(
        stdout.starts_with(&format!("moved counter to {first} with its state (frozen ")),
        "{stdout:?} {stderr:?}"
    );

    counting.ended(later).await?;
    assert_eq!(counting.placed_on().await?, second);
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_unit_that_holds_a_handle_is_not_moved_and_the_command_says_so() -> TestResult {
    let counting =
        Counting::start("app-move-handles", "stateful", &guests()?.stateful, "/peek").await?;
    let source = counting.placed_on().await?;
    let (target, third) = Counting::others(&source)?;
    assert_eq!(
        get(counting.entrance(&third)?, "/pin").await?.body,
        "pinned\n"
    );

    let output = move_command(&counting, counting.app, &target).await?;
    let (stdout, stderr) = printed(&output);
    assert!(!output.status.success(), "{stdout}{stderr}");
    assert!(
        stderr.contains("stateful was not moved: it holds resources that cannot be carried"),
        "{stderr:?}"
    );
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_target_that_stops_mid_move_ends_the_command_with_the_reason() -> TestResult {
    let mut counting = counting("app-move-target-stops").await?;
    let source = counting.placed_on().await?;
    // The operator file knows only `first`, so `first` is the one machine that must not stop.
    let (target, third) = match Counting::others(&source)? {
        (other, third) if other == "first" => (third, other),
        others => others,
    };
    let entrance = counting.entrance(&third)?;

    // A busy unit holds the move for longer than the target takes to stop, and for less than a
    // capture's patience.
    let slow = tokio::spawn(async move { get(entrance, "/slow?ms=4000").await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let path = counting.path.clone();
    let (app, machine) = (counting.app, target.clone());
    let command = tokio::spawn(async move { bi(&path, ["app", "move", app, &machine]).await });
    wait_status(
        &counting.operator,
        ENDED_WITHIN,
        "the move begun",
        |status| status.status.apps.iter().any(|line| line.moving.is_some()),
    )
    .await?;
    counting.stop(&target).await?;

    let (stdout, stderr) = printed(&command.await??);
    assert!(
        stderr.contains("counter was not moved: the target machine failed"),
        "{stdout:?} {stderr:?}"
    );

    // Whether the slow request survives depends on which machine it entered through.
    drop(slow);
    counting.stop_all().await;
    Ok(())
}
