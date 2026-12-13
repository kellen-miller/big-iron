//! Moves that something else cuts across: the app deployed again, the leader stopped, and the
//! leader cut off from hearing how a move ended. The last two need machines that reach each other
//! through a relay each, so that a test can cut the way to one of them.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::Duration;

use bi::Operator;
use big_iron::config::MachineConfig;
use big_iron::machine::Machine;
use big_iron_mainframe::{MoveEnd, MoveFailure};
use hyper::StatusCode;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::app_reply::Reply;
use crate::app_requests::{POLL, get, wait_for};
use crate::callers::{Callers, count_of, unbroken_but};
use crate::entrances::loopbacks;
use crate::formation::{
    Formation, OPERATOR, TestResult, all_up_and_voting, free_port, join_as, scratch, wait_status,
};
use crate::guests::guests;
use crate::held::Held;
use crate::moving::{self, Counting, counted_by};
use crate::relay::Relay;
use crate::{assert_aborted, completed, count_through, counted, counting};

/// How long three machines may take to be up and voting.
const FORMED_WITHIN: Duration = Duration::from_secs(60);
/// How long a source may take to send its unit and try to tell the leader: the target's 30 s to
/// prepare, the capture and the transfer's 20 s, and some slack.
const SENT_WITHIN: Duration = Duration::from_secs(60);
/// How long a move may take to end when only the leader's limit of 120 s can end it.
const LIMIT_WITHIN: Duration = Duration::from_secs(180);
/// A request not answered in this long is waiting for a turn.
const HELD_BACK_AFTER: Duration = Duration::from_secs(2);
/// How long a move may take to begin capturing: the target compiles the app before that.
const CAPTURING_WITHIN: Duration = Duration::from_secs(60);

/// The counter app on three machines, and the relay through which the others reach each.
async fn relayed(test: &str) -> TestResult<(Counting, BTreeMap<String, Relay>)> {
    let path = scratch(test)?.join("operator.toml");
    let grant = Operator::init(&path, OPERATOR)?;
    let ips = loopbacks();
    let mut relays = BTreeMap::new();
    let mut listens = Vec::new();
    let mut configs = Vec::new();
    for (name, ip) in moving::NAMES.into_iter().zip(ips) {
        let listen = SocketAddr::from((ip, free_port()?));
        let relay = Relay::to(listen).await?;
        configs.push(MachineConfig {
            name: name.to_owned(),
            listen,
            advertise: Some(relay.address),
            found: false,
            join: None,
            operator: None,
            interfaces: Vec::new(),
        });
        relays.insert(name.to_owned(), relay);
        listens.push(listen);
    }

    let mut configs = configs.into_iter();
    let founder = MachineConfig {
        found: true,
        operator: Some(grant),
        ..configs.next().ok_or("a founder")?
    };
    let founder = Machine::prepare(founder).await?.start().await?;
    let operator = Operator::connect(&path, &founder.join_address(), Vec::new()).await?;
    let mut machines = vec![founder];
    for config in configs {
        machines.push(join_as(&operator, config).await?);
    }

    wait_status(&operator, FORMED_WITHIN, "three up and voting", |status| {
        all_up_and_voting(status, 3)
    })
    .await?;
    // The operator asks the machines where they listen: cutting a relay does not cut it off.
    let formation = Formation {
        path,
        operator: operator.with_endpoints(listens),
        machines,
    };
    let component = &guests()?.counter;
    let counting = Counting::deploy(formation, ips, "counter", component, "/history").await?;
    Ok((counting, relays))
}

/// The machines that are the leader, the app's, and the other one: an app that is not on the
/// leader, moved there first when it was, and a target that is not the leader either.
async fn away_from_the_leader(counting: &Counting) -> TestResult<(String, String, String)> {
    let leader = counting
        .operator
        .status()
        .await?
        .leader
        .ok_or("a leader is known")?;
    let mut source = counting.placed_on().await?;
    if source == leader {
        let (elsewhere, _) = Counting::others(&source)?;
        completed(&counting.moved_to(&elsewhere).await?)?;
        source = elsewhere;
    }

    let target = moving::NAMES
        .into_iter()
        .find(|name| *name != leader && *name != source)
        .ok_or("a machine that is neither")?;
    Ok((leader, source, target.to_owned()))
}

/// Begins a move of the app to `target` while a request is held in its unit, cuts the way to the
/// leader, and lets the request end with the count `count`. Returns the move's id once a machine
/// tries to reach the leader again: the source, which has sent its unit to the target by then and
/// has the end of the move to propose. Nothing else here has anything to tell the leader.
async fn sent_unheard(
    counting: &Counting,
    target: &str,
    entrance: SocketAddr,
    leader: &Relay,
    count: u32,
) -> TestResult<u64> {
    let held = Held::start(entrance).await?;
    let id = counting.begin(target).await?;
    let mut refused = leader.cut();
    assert_eq!(held.release().await?.body, counted(count));
    tokio::time::timeout(SENT_WITHIN, refused.changed()).await??;
    Ok(id)
}

/// Stops `callers`, whose leader was stopped under them, and checks what they were told: the
/// counts from `first` on, from the machines of `served_by` in turn, or the 503 a wait ends in.
/// The next request through `entrance` gets the next count, from the last of those machines.
async fn assert_nothing_lost(
    callers: Callers,
    entrance: SocketAddr,
    first: u32,
    served_by: &[String],
) -> TestResult {
    // Where one address is every machine's, the stopped leader may have held the port: the
    // requests that entered through it are lost, and the unit may have counted them.
    let mut answered = Vec::new();
    let mut lost = 0;
    for answer in callers.finish_each().await? {
        match answer {
            Ok(reply) if reply.status == StatusCode::OK => answered.push(reply),
            Ok(reply) => assert!(
                reply.status == StatusCode::SERVICE_UNAVAILABLE && reply.retry_after,
                "{reply:?}"
            ),
            Err(error) if cfg!(target_os = "linux") => return Err(error),
            Err(_) => lost += 1,
        }
    }

    assert_eq!(unbroken_but(&answered, first, lost)?, served_by);
    let next = wait_for(entrance, "/", "an answer", |reply| {
        reply.status == StatusCode::OK
    })
    .await?;
    let least = usize::try_from(first)? + answered.len();
    let count = usize::try_from(count_of(&next)?)?;
    assert!(
        (least..=least + lost).contains(&count),
        "{next:?} after {} answers and {lost} lost",
        answered.len()
    );
    assert_eq!(next.machine.as_ref(), served_by.last(), "{next:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leader_that_stops_during_a_move_does_not_lose_the_count_or_a_request() -> TestResult {
    let mut counting = counting("moves-leader-stops").await?;
    let (leader, source, target) = away_from_the_leader(&counting).await?;
    let entrance = counting.entrance(&source)?;
    let callers = Callers::start(entrance, "/slow?ms=100", 4);
    tokio::time::sleep(Duration::from_secs(1)).await;

    // The unit is frozen and sent while there is no leader to hear how it ended.
    let id = counting.begin(&target).await?;
    counting.stop(&leader).await?;
    let last = counting.ended(id).await?;
    println!("with the leader {leader} stopped, the move ended {last:?}");
    tokio::time::sleep(Duration::from_secs(1)).await;

    let served_by = match last.end {
        MoveEnd::Completed { .. } => vec![source, target],
        MoveEnd::Aborted(_) => vec![source],
    };
    assert_nothing_lost(callers, entrance, 1, &served_by).await?;
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leader_that_stops_after_the_target_took_the_unit_loses_no_count() -> TestResult {
    let (mut counting, relays) = relayed("moves-leader-stops-late").await?;
    let (leader, source, target) = away_from_the_leader(&counting).await?;
    let entrance = counting.entrance(&source)?;
    count_through(entrance, 1..=3).await?;

    let relay = relays.get(&leader).ok_or("the leader has a relay")?;
    let id = sent_unheard(&counting, &target, entrance, relay, 4).await?;
    let callers = Callers::start(entrance, "/slow?ms=100", 4);
    tokio::time::sleep(Duration::from_secs(1)).await;
    counting.stop(&leader).await?;
    // It completed, so the target had acknowledged the unit.
    completed(&counting.ended(id).await?)?;
    tokio::time::sleep(Duration::from_secs(1)).await;

    assert_nothing_lost(callers, entrance, 5, &[target]).await?;
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_aborted_after_the_target_took_the_unit_leaves_the_source_serving() -> TestResult {
    let (counting, relays) = relayed("moves-aborted-late").await?;
    let (leader, source, target) = away_from_the_leader(&counting).await?;
    let entrance = counting.entrance(&source)?;
    count_through(entrance, 1..=3).await?;

    // The source cannot say that the target has the unit, so the leader's limit ends the move.
    let relay = relays.get(&leader).ok_or("the leader has a relay")?;
    let id = sent_unheard(&counting, &target, entrance, relay, 4).await?;
    wait_status(&counting.operator, LIMIT_WITHIN, "the limit", |status| {
        status.status.apps.iter().any(|line| {
            line.moving.is_none() && line.last_move.as_ref().is_some_and(|last| last.id == id)
        })
    })
    .await?;
    let last = counting.line().await?.last_move.ok_or("the move ended")?;
    assert_aborted(&last, MoveFailure::TimedOut);
    counted_by(entrance, 5, &source).await?;

    relay.mend();
    completed(&counting.moved_to(&target).await?)?;
    counted_by(entrance, 6, &target).await?;
    counting.stop_all().await;
    Ok(())
}

/// Sends `GET /` to the app until one is held back, as happens once a capture waits for the
/// requests in flight, and returns that one.
async fn held_back(entrance: SocketAddr) -> TestResult<JoinHandle<TestResult<Reply>>> {
    let deadline = Instant::now() + CAPTURING_WITHIN;
    while Instant::now() < deadline {
        let mut request = tokio::spawn(async move { get(entrance, "/").await });
        if tokio::time::timeout(HELD_BACK_AFTER, &mut request)
            .await
            .is_err()
        {
            return Ok(request);
        }

        tokio::time::sleep(POLL).await;
    }

    Err("no request was held back".into())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deploy_before_the_capture_ends_the_move_and_the_new_unit_starts_from_zero() -> TestResult
{
    let counting = counting("moves-redeployed").await?;
    let source = counting.placed_on().await?;
    let (target, third) = Counting::others(&source)?;
    let entrance = counting.entrance(&third)?;
    count_through(entrance, 1..=3).await?;

    // The capture waits for the held request, so the target has prepared and nothing is captured.
    let held = Held::start(entrance).await?;
    counting.begin(&target).await?;
    let waiting = held_back(entrance).await?;
    let component = std::fs::read(&guests()?.counter)?;
    counting
        .operator
        .deploy(counting.app, counting.port, component)
        .await?;

    let reply = waiting.await??;
    assert_eq!(reply.body, counted(1), "{reply:?}");
    assert_eq!(reply.machine.as_deref(), Some(source.as_str()));
    drop(held);
    let line = counting.line().await?;
    assert!(line.moving.is_none(), "{line:?}");
    assert!(line.last_move.is_none(), "{line:?}");
    counted_by(entrance, 2, &source).await?;

    completed(&counting.moved_to(&target).await?)?;
    counted_by(entrance, 3, &target).await?;
    counting.stop_all().await;
    Ok(())
}
