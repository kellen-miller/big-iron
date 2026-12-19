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
mod held;
mod kept_busy;
mod late_answers;
mod moving;

use std::net::{Ipv4Addr, SocketAddr};
use std::process::Output;
use std::time::Duration;

use app_requests::get;
use bi::Operator;
use big_iron::config::MachineConfig;
use big_iron::machine::Machine;
use command_line::bi;
use formation::{
    Formation, OPERATOR, TestResult, all_up_and_voting, form, free_port, hello_component, join,
    scratch, wait_status,
};
use guests::guests;
use held::Held;
use kept_busy::KeptBusy;
use late_answers::LateAnswers;
use moving::{Counting, counted_by};
use tokio::task::JoinHandle;

/// How long the second app may take to be placed.
const PLACED_WITHIN: Duration = Duration::from_secs(30);
/// How long a move may take to end.
const ENDED_WITHIN: Duration = Duration::from_secs(90);
/// How late the relay of a lost reply delivers what a machine answers. The command asks one
/// machine for the status before it sends the move, and gives each call 15 s.
const ANSWERS_LATE_BY: Duration = Duration::from_secs(3);
/// How long three machines may take to be up and voting.
const FORMED_WITHIN: Duration = Duration::from_secs(120);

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

/// Three machines whose founder, which leads, the others reach through a relay that delivers its
/// answers late.
struct LateLeader {
    /// The counter app on them. The operator asks `second`.
    counting: Counting,
    late: LateAnswers,
    /// Where the founder listens, for an operator that asks it without the relay.
    listen: SocketAddr,
}

async fn counting_with_a_late_leader(test: &str) -> TestResult<LateLeader> {
    let path = scratch(test)?.join("operator.toml");
    let grant = Operator::init(&path, OPERATOR)?;
    let listen = SocketAddr::from((Ipv4Addr::LOCALHOST, free_port()?));
    let late = LateAnswers::to(listen, ANSWERS_LATE_BY).await?;
    let founder = MachineConfig {
        name: "first".to_owned(),
        listen,
        advertise: Some(late.address),
        found: true,
        join: None,
        operator: Some(grant),
        interfaces: Vec::new(),
    };
    let founder = Machine::prepare(founder).await?.start().await?;
    let operator = Operator::connect(&path, &founder.join_address(), Vec::new()).await?;
    let second = join(&operator, "second", Ipv4Addr::LOCALHOST).await?;
    let third = join(&operator, "third", Ipv4Addr::LOCALHOST).await?;
    let operator = operator.with_endpoints(vec![second.address()]);
    wait_status(&operator, FORMED_WITHIN, "three up and voting", |status| {
        all_up_and_voting(status, 3)
    })
    .await?;
    let formation = Formation {
        path,
        operator,
        machines: vec![founder, second, third],
    };
    let ips = [Ipv4Addr::LOCALHOST; 3];
    let component = &guests()?.counter;
    let counting = Counting::deploy(formation, ips, "counter", component, "/history").await?;
    Ok(LateLeader {
        counting,
        late,
        listen,
    })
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
    // A freeze under a second is said in milliseconds, and one from a second on in seconds.
    let said = stdout.trim_end().strip_prefix(&format!(
        "moved counter to {target} with its state (frozen "
    ));
    let frozen = said.and_then(|said| said.strip_suffix(')'));
    let (number, unit) = frozen.and_then(|frozen| frozen.split_once(' ')).unzip();
    assert!(
        matches!(unit, Some("ms" | "s"))
            && number.is_some_and(|number| number.parse::<f64>().is_ok()),
        "{stdout:?}"
    );

    // Through every entrance the next answers are the next counts, from the machine it moved to.
    for (count, entrance) in (3..).zip(counting.entrances()) {
        let reply = counted_by(entrance, count, &target).await?;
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

    let held = Held::start(entrance).await?;
    // The first move of a new mainframe is move 1.
    let (output, kept) = tokio::join!(
        move_command(&counting, counting.app, &target),
        KeptBusy::through(&counting, entrance, 1, held),
    );
    let output = output?;
    let (_, kept) = kept?;
    let (stdout, stderr) = printed(&output);
    assert!(!output.status.success(), "{stdout}{stderr}");
    assert!(stdout.is_empty(), "{stdout:?}");
    assert!(
        stderr.contains("counter was not moved: it did not become idle in time"),
        "{stderr:?}"
    );

    kept.release().await?;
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

    // A held request keeps the move from finishing until the target has stopped.
    let held = Held::start(entrance).await?;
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
    // Whether the held request is answered depends on which machine it entered through.
    drop(held);

    let (stdout, stderr) = printed(&command.await??);
    assert!(
        stderr.contains("counter was not moved: the target machine failed"),
        "{stdout:?} {stderr:?}"
    );
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_asked_through_a_follower_reports_how_it_ended() -> TestResult {
    let counting = counting("app-move-follower").await?;
    let source = counting.placed_on().await?;
    let (target, _) = Counting::others(&source)?;
    let status = counting.operator.status().await?;
    let leader = status.leader.ok_or("a leader is known")?;
    let (name, follower) = counting
        .machines
        .iter()
        .find(|(name, _)| **name != leader)
        .ok_or("a follower")?;
    let follower = follower.address();
    let through_follower = Operator::load(&counting.path)?.with_endpoints(vec![follower]);

    // The command reads the status from the follower as soon as the move has begun.
    let endpoint = follower.to_string();
    let args = [
        "--endpoint",
        &endpoint,
        "app",
        "move",
        counting.app,
        &target,
    ];
    let output = bi(&counting.path, args).await?;
    let (stdout, stderr) = printed(&output);
    assert!(output.status.success(), "through {name}: {stdout}{stderr}");
    assert!(
        stdout.starts_with(&format!("moved counter to {target} with its state")),
        "{stdout:?} {stderr:?}"
    );

    // And a status read from the follower at once shows the begin it answered.
    let id = through_follower.move_app(counting.app, &source).await?;
    let shown = through_follower.status().await?.status.last_move_id;
    assert!(shown >= id, "move {id}, and the follower shows {shown}");
    counting.ended(id).await?;
    counting.stop_all().await;
    Ok(())
}

/// Runs `bi app move` for the app through `second`, to the machine that is neither the leader nor
/// the app's, and returns once `second` shows the move begun. The leader applied the begin; its
/// answer to `second` is still on the way.
async fn asked_through_second(
    counting: &Counting,
) -> TestResult<(&'static str, JoinHandle<TestResult<Output>>)> {
    let source = counting.placed_on().await?;
    let target = moving::NAMES
        .into_iter()
        .find(|name| *name != "first" && *name != source)
        .ok_or("a machine that is neither")?;
    let follower = counting.machines.get("second").ok_or("second runs")?;
    let endpoint = follower.address().to_string();

    let path = counting.path.clone();
    let app = counting.app;
    let command = tokio::spawn(async move {
        let args = ["--endpoint", &endpoint, "app", "move", app, target];
        bi(&path, args).await
    });
    wait_status(
        &counting.operator,
        ENDED_WITHIN,
        "the move begun",
        |status| status.status.last_move_id == 1,
    )
    .await?;
    Ok((target, command))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_begin_the_follower_had_to_ask_the_leader_for_twice_is_the_commands_own() -> TestResult {
    let LateLeader { counting, late, .. } =
        counting_with_a_late_leader("app-move-asked-twice").await?;
    let (target, command) = asked_through_second(&counting).await?;

    // Cut, the follower asks again and is told that the id is used.
    late.cut();

    let output = command.await??;
    let (stdout, stderr) = printed(&output);
    assert!(output.status.success(), "{stdout}{stderr}");
    assert!(
        stdout.starts_with(&format!("moved counter to {target} with its state")),
        "{stdout:?} {stderr:?}"
    );
    assert!(!stderr.contains("in progress"), "{stderr:?}");
    assert_eq!(counting.operator.status().await?.status.last_move_id, 1);
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_begin_whose_answer_is_lost_and_whose_record_a_deploy_cleared_is_not_made_again()
-> TestResult {
    let LateLeader {
        counting,
        late,
        listen,
    } = counting_with_a_late_leader("app-move-redeployed").await?;
    let (_, command) = asked_through_second(&counting).await?;

    // Deployed again, asking the leader itself: nothing is left of the move, and `second` shows
    // that before it asks again.
    let component = std::fs::read(&guests()?.counter)?;
    Operator::load(&counting.path)?
        .with_endpoints(vec![listen])
        .deploy(counting.app, counting.port, component)
        .await?;
    wait_status(
        &counting.operator,
        ENDED_WITHIN,
        "no record of the move",
        |status| {
            status
                .status
                .apps
                .iter()
                .all(|line| line.moving.is_none() && line.last_move.is_none())
        },
    )
    .await?;
    late.cut();

    let output = command.await??;
    let (stdout, stderr) = printed(&output);
    assert!(!output.status.success(), "{stdout}{stderr}");
    assert!(stderr.contains("the state keeps no record"), "{stderr:?}");
    assert!(
        stderr.contains("the move of counter may have begun: see bi mainframe status"),
        "{stderr:?}"
    );
    // The one begin that committed is the first.
    assert_eq!(counting.operator.status().await?.status.last_move_id, 1);
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_whose_answer_is_lost_is_not_begun_again_and_is_not_called_failed() -> TestResult {
    let counting = counting("app-move-lost").await?;
    let source = counting.placed_on().await?;
    let (target, third) = Counting::others(&source)?;
    let entrance = counting.entrance(&third)?;
    let machines: Vec<_> = counting.machines.values().collect();
    let late = LateAnswers::to(machines[0].address(), ANSWERS_LATE_BY).await?;
    let endpoints = [late.address.to_string(), machines[1].address().to_string()];

    let path = counting.path.clone();
    let (app, machine) = (counting.app, target.clone());
    let command = tokio::spawn(async move {
        let [first, second] = &endpoints;
        let args = [
            "--endpoint",
            first,
            "--endpoint",
            second,
            "app",
            "move",
            app,
            &machine,
        ];
        bi(&path, args).await
    });

    // The move has begun, so the machine was sent the command; its answer is still on the way.
    wait_status(
        &counting.operator,
        ENDED_WITHIN,
        "the move begun",
        |status| status.status.last_move_id == 1,
    )
    .await?;
    late.cut();

    let output = command.await??;
    let (stdout, stderr) = printed(&output);
    assert!(!output.status.success(), "{stdout}{stderr}");
    assert!(
        stderr.contains("the move of counter may have begun: see bi mainframe status"),
        "{stderr:?}"
    );
    assert!(!stderr.contains("was not moved"), "{stderr:?}");

    // It is the one move, and it goes on to complete.
    counting.ended(1).await?;
    assert_eq!(counting.operator.status().await?.status.last_move_id, 1);
    counted_by(entrance, 1, &target).await?;
    counting.stop_all().await;
    Ok(())
}
