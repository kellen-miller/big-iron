//! A unit moves from one machine to another, end to end: three machines in this process, the
//! counting apps deployed with [`Operator::deploy`], a move asked for with [`Operator::move_app`]
//! and the time constants the machines really use. What a move must show is that exactly one
//! machine serves the app's state afterwards, and that no request fails while it moves.
//!
//! On Linux the machines get `127.0.0.1`, `127.0.0.2` and `127.0.0.3`, so requests can enter
//! through the machine that is neither the source nor the target of the move. macOS has only
//! `127.0.0.1`, where one machine wins each app port.

mod answered_by;
mod app_reply;
mod app_requests;
mod callers;
mod entrances;
mod formation;
mod guests;
mod machine_identity;
mod moving;

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use app_reply::Reply;
use app_requests::{get, wait_for};
use big_iron_identity::Dialer;
use big_iron_mainframe::{LastMoveStatus, MoveEnd, MoveFailure};
use big_iron_proto::connect::bigiron::v1::UnitServiceClient;
use big_iron_proto::generated::bigiron::v1 as proto;
use callers::{Callers, count_of, unbroken, unbroken_but};
use connectrpc::ErrorCode;
use connectrpc::client::CallOptions;
use formation::{TestResult, form, hello_component, wait_status};
use guests::guests;
use hyper::StatusCode;
use machine_identity::machine_tls;
use moving::{Counting, counted_by};
use tokio::task::JoinHandle;
use tokio_rustls::rustls::ClientConfig;

/// What the counting apps answer once they have counted to `count`.
fn counted(count: u32) -> String {
    format!("counter={count}\n")
}

/// A request that keeps its unit busy for 22 s, so that a move begun just after it gives up. The
/// capture starts only once the target has prepared, which takes seconds on a loaded machine, and
/// then waits its patience of 8 s: the request must outlast both. It stays under the 30 s a unit
/// may take to answer.
const BUSY: &str = "/slow?ms=22000";
/// A request that keeps a unit busy while a machine stops, and ends well inside a capture's
/// patience of 8 s.
const STOPS_WITHIN_BUSY: &str = "/slow?ms=4000";
/// How long a machine that stopped may take to show as down, with its apps placed elsewhere.
const RECOVERED_WITHIN: Duration = Duration::from_secs(120);
/// The node of the machine certificate the tests call `UnitService` with.
const CERTIFIED_NODE: u64 = 9_000_002;
/// The pages the cap of 64 MiB lets a stateful unit's memory grow to.
const CAP_PAGES: usize = 1024;
/// How many snapshots no move asked for are on their way at once, and how large each is.
const UNASKED: usize = 8;
const UNASKED_BYTES: usize = 8 * 1024 * 1024;

/// The counter app on three machines.
async fn counting(test: &str) -> TestResult<Counting> {
    Counting::start(test, "counter", &guests()?.counter, "/history").await
}

/// The time the unit was frozen, of a move that completed.
fn completed(last: &LastMoveStatus) -> TestResult<u32> {
    match last.end {
        MoveEnd::Completed { frozen_millis } => Ok(frozen_millis),
        MoveEnd::Aborted(reason) => Err(format!("the move was aborted: {reason:?}").into()),
    }
}

/// Checks that a move was aborted for `reason`.
fn assert_aborted(last: &LastMoveStatus, reason: MoveFailure) {
    assert_eq!(last.end, MoveEnd::Aborted(reason), "{last:?}");
}

/// `GET /` at `entrance` until the count passed is reached: one request each, in order.
async fn count_through(entrance: SocketAddr, counts: std::ops::RangeInclusive<u32>) -> TestResult {
    for count in counts {
        let reply = get(entrance, "/").await?;
        assert_eq!(reply.body, counted(count), "{reply:?}");
    }

    Ok(())
}

/// Moves the app to `target` while a request holds its unit for longer than a capture waits, so
/// that the move ends `Busy`. Returns the id of the move and the slow request, which is still in
/// flight when the move has ended.
async fn busy_move(
    counting: &Counting,
    target: &str,
    entrance: SocketAddr,
) -> TestResult<(u64, JoinHandle<TestResult<Reply>>)> {
    let slow = tokio::spawn(async move { get(entrance, BUSY).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let id = counting.begin(target).await?;
    assert_aborted(&counting.ended(id).await?, MoveFailure::Busy);
    Ok((id, slow))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_carries_the_count() -> TestResult {
    let counting = counting("moves-count").await?;
    let source = counting.placed_on().await?;
    let (target, third) = Counting::others(&source)?;
    count_through(counting.entrance(&third)?, 1..=3).await?;

    let last = counting.moved_to(&target).await?;
    let frozen_millis = completed(&last)?;
    assert!(frozen_millis < 20_000, "{last:?}");
    println!("frozen for {frozen_millis} ms");

    // The next answer, through any machine, is the next count, from the unit that moved.
    for (count, entrance) in (4..).zip(counting.entrances()) {
        counted_by(entrance, count, &target).await?;
    }

    let line = counting.line().await?;
    assert_eq!(line.placed_on.as_deref(), Some(target.as_str()));
    assert!(line.moving.is_none(), "{line:?}");
    let last = line.last_move.ok_or("the status has the last move")?;
    assert_eq!(
        (last.from.as_str(), last.to.as_str()),
        (source.as_str(), target.as_str())
    );
    completed(&last)?;

    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_unit_that_keeps_no_state_moves_too() -> TestResult {
    let ips = [Ipv4Addr::LOCALHOST; 3];
    let formation = form("moves-stateless").await?;
    let hello = hello_component()?;
    let counting = Counting::deploy(formation, ips, "hello", &hello, "/").await?;
    let source = counting.placed_on().await?;
    let (target, _) = Counting::others(&source)?;

    completed(&counting.moved_to(&target).await?)?;
    let reply = get(counting.entrance(&source)?, "/").await?;
    assert_eq!(reply.body, "hello from big iron\n", "{reply:?}");
    assert_eq!(reply.machine.as_deref(), Some(target.as_str()));
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn no_request_fails_while_the_unit_moves() -> TestResult {
    let counting = counting("moves-callers").await?;
    let source = counting.placed_on().await?;
    let (target, third) = Counting::others(&source)?;
    let callers = Callers::start(counting.entrance(&third)?, "/slow?ms=100", 4);

    tokio::time::sleep(Duration::from_secs(1)).await;
    completed(&counting.moved_to(&target).await?)?;
    tokio::time::sleep(Duration::from_secs(1)).await;

    let replies = callers.finish().await?;
    assert!(replies.len() > 8, "{} requests", replies.len());
    assert_eq!(unbroken(&replies, 1)?, [source, target]);
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_in_flight_when_the_move_begins_are_answered_and_counted() -> TestResult {
    let counting = counting("moves-in-flight").await?;
    let source = counting.placed_on().await?;
    let (target, third) = Counting::others(&source)?;
    let entrance = counting.entrance(&third)?;
    let in_flight: Vec<_> = (0..4)
        .map(|_| tokio::spawn(async move { get(entrance, "/slow?ms=1500").await }))
        .collect();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let id = counting.begin(&target).await?;

    let mut replies = Vec::new();
    for request in in_flight {
        replies.push(request.await??);
    }

    assert_eq!(unbroken(&replies, 1)?, [source]);
    completed(&counting.ended(id).await?)?;
    // Their counts are in the state that moved.
    counted_by(entrance, 5, &target).await?;
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn two_moves_in_quick_succession_lose_no_request() -> TestResult {
    let counting = counting("moves-succession").await?;
    let source = counting.placed_on().await?;
    let (second, third) = Counting::others(&source)?;
    let callers = Callers::start(counting.entrance(&third)?, "/slow?ms=100", 4);

    tokio::time::sleep(Duration::from_secs(1)).await;
    completed(&counting.moved_to(&second).await?)?;
    completed(&counting.moved_to(&third).await?)?;
    tokio::time::sleep(Duration::from_secs(1)).await;

    let replies = callers.finish().await?;
    assert_eq!(unbroken(&replies, 1)?, [source, second, third]);
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_unit_moves_there_and_back_with_its_count() -> TestResult {
    let counting = counting("moves-back").await?;
    let source = counting.placed_on().await?;
    let (target, third) = Counting::others(&source)?;
    let entrance = counting.entrance(&third)?;
    count_through(entrance, 1..=2).await?;

    completed(&counting.moved_to(&target).await?)?;
    count_through(entrance, 3..=4).await?;
    completed(&counting.moved_to(&source).await?)?;
    count_through(entrance, 5..=6).await?;

    let line = counting.line().await?;
    assert_eq!(line.placed_on.as_deref(), Some(source.as_str()));
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_unit_busy_longer_than_the_patience_stays_and_nothing_fails() -> TestResult {
    let counting = counting("moves-busy").await?;
    let source = counting.placed_on().await?;
    let (target, third) = Counting::others(&source)?;
    let entrance = counting.entrance(&third)?;
    let callers = Callers::start(entrance, "/slow?ms=100", 2);

    let (_, slow) = busy_move(&counting, &target, entrance).await?;
    let mut replies = callers.finish().await?;
    replies.push(slow.await??);
    assert_eq!(unbroken(&replies, 1)?, std::slice::from_ref(&source));
    assert_eq!(counting.placed_on().await?, source);
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_begun_as_soon_as_a_busy_one_ends_takes_its_own_capture() -> TestResult {
    let counting = counting("moves-busy-again").await?;
    let source = counting.placed_on().await?;
    let (target, third) = Counting::others(&source)?;
    let callers = Callers::start(counting.entrance(&third)?, "/slow?ms=100", 2);

    // The second move begins while the request that held up the first one's capture is still in
    // flight. It takes a capture of its own, and does not ride on a freeze left by the first.
    let (_, slow) = busy_move(&counting, &target, counting.entrance(&third)?).await?;
    let second = counting.moved_to(&target).await?;
    let served_by = match second.end {
        MoveEnd::Completed { .. } => vec![source, target],
        MoveEnd::Aborted(reason) => {
            assert_eq!(reason, MoveFailure::Busy, "{second:?}");
            vec![source]
        }
    };

    // Every count answered, before, during and after both moves, is in the state that serves.
    let mut answered = callers.finish().await?;
    answered.push(slow.await??);
    assert_eq!(unbroken(&answered, 1)?, served_by);
    let serving = served_by.last().ok_or("a machine served")?;
    let next = u32::try_from(answered.len() + 1)?;
    counted_by(counting.entrance(&third)?, next, serving).await?;
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_aborted_move_leaves_nothing_held_and_the_next_one_carries_the_current_count()
-> TestResult {
    let counting = counting("moves-aborted").await?;
    let source = counting.placed_on().await?;
    let (target, third) = Counting::others(&source)?;
    let entrance = counting.entrance(&third)?;
    count_through(entrance, 1..=2).await?;

    let (_, slow) = busy_move(&counting, &target, entrance).await?;
    assert_eq!(slow.await??.body, counted(3));
    count_through(entrance, 4..=4).await?;

    completed(&counting.moved_to(&target).await?)?;
    counted_by(entrance, 5, &target).await?;
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_unit_that_holds_a_handle_is_not_moved_and_the_handle_still_works() -> TestResult {
    let counting =
        Counting::start("moves-handles", "stateful", &guests()?.stateful, "/peek").await?;
    let source = counting.placed_on().await?;
    let (target, third) = Counting::others(&source)?;
    let entrance = counting.entrance(&third)?;
    assert_eq!(get(entrance, "/pin").await?.body, "pinned\n");
    count_through(entrance, 1..=1).await?;

    assert_aborted(
        &counting.moved_to(&target).await?,
        MoveFailure::HoldsHandles,
    );
    assert_eq!(get(entrance, "/usepin").await?.body, "pinned, 1 value\n");
    count_through(entrance, 2..=2).await?;
    assert_eq!(counting.placed_on().await?, source);
    counting.stop_all().await;
    Ok(())
}

/// Grows the stateful guest's memory, through `entrance`, until at most one page of
/// [`CAP_PAGES`] is left.
async fn fill(entrance: SocketAddr) -> TestResult {
    loop {
        let answer = get(entrance, "/pages").await?.body;
        let pages: usize = answer
            .trim()
            .strip_prefix("pages=")
            .and_then(|pages| pages.parse().ok())
            .ok_or_else(|| format!("/pages answered {answer:?}"))?;
        let room = CAP_PAGES.saturating_sub(pages);
        if room <= 1 {
            return Ok(());
        }

        // Far from the cap, take most of the room; near it, a little at a time, so that growth
        // never overshoots.
        let kib = if room > 4 { (room - 3) * 64 - 16 } else { 16 };
        get(entrance, &format!("/grow?kib={kib}")).await?;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_unit_grown_to_its_cap_is_not_moved_and_keeps_its_count() -> TestResult {
    let counting = Counting::start("moves-full", "stateful", &guests()?.stateful, "/peek").await?;
    let source = counting.placed_on().await?;
    let (target, third) = Counting::others(&source)?;
    let entrance = counting.entrance(&third)?;
    count_through(entrance, 1..=1).await?;
    fill(entrance).await?;

    assert_aborted(&counting.moved_to(&target).await?, MoveFailure::Full);
    assert_eq!(get(entrance, "/peek").await?.body, counted(1));
    count_through(entrance, 2..=2).await?;
    assert_eq!(counting.placed_on().await?, source);
    counting.stop_all().await;
    Ok(())
}

/// A machine the mainframe admitted that is not the app's, calling `UnitService/Receive` on the
/// machine at `at`.
struct Impostor {
    tls: Arc<ClientConfig>,
    at: SocketAddr,
    app: &'static str,
}

impl Impostor {
    /// An impostor that calls the machine `name` of `counting` about its app.
    async fn against(counting: &Counting, name: &str) -> TestResult<Impostor> {
        let at = counting
            .machines
            .get(name)
            .ok_or("the target runs")?
            .address();
        let authority = counting.operator.status().await?.authority;
        Ok(Impostor {
            tls: machine_tls(&counting.operator, &authority, at, CERTIFIED_NODE).await?,
            at,
            app: counting.app,
        })
    }

    /// Sends the snapshot of move `move_id`, which is not even a snapshot, and checks that the
    /// target refuses it with `expected`. A target refuses a move its state does not show before
    /// it reads the snapshot.
    async fn is_refused(&self, move_id: u64, expected: ErrorCode) -> TestResult {
        self.is_refused_sending(move_id, expected, b"not a snapshot".to_vec())
            .await
    }

    /// [`Impostor::is_refused`] with `snapshot` as what is sent.
    async fn is_refused_sending(
        &self,
        move_id: u64,
        expected: ErrorCode,
        snapshot: Vec<u8>,
    ) -> TestResult {
        let tls = Arc::clone(&self.tls);
        let clients = Dialer::new(tls)?.clients([self.at], UnitServiceClient::new);
        let (_, client) = clients.first().ok_or("one client for one endpoint")?;
        let request = proto::ReceiveRequest {
            app: self.app.to_owned(),
            move_id,
            snapshot,
            ..Default::default()
        };
        let options = CallOptions::default().with_timeout(Duration::from_secs(15));
        let refused = client.receive_with_options(request, options).await.err();
        assert_eq!(
            refused.map(|error| error.code),
            Some(expected),
            "move {move_id}"
        );
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_snapshot_is_refused_and_the_target_serves_the_later_moves_state() -> TestResult {
    let counting = counting("moves-late").await?;
    let source = counting.placed_on().await?;
    let (target, third) = Counting::others(&source)?;
    let entrance = counting.entrance(&third)?;
    let impostor = Impostor::against(&counting, &target).await?;
    count_through(entrance, 1..=2).await?;

    // Move one is in progress, towards the target, while the unit is busy. A machine that is not
    // the app's cannot hand over a unit for it.
    let slow = tokio::spawn(async move { get(entrance, BUSY).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let first = counting.begin(&target).await?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    impostor
        .is_refused(first, ErrorCode::PermissionDenied)
        .await?;
    assert_aborted(&counting.ended(first).await?, MoveFailure::Busy);
    assert_eq!(slow.await??.body, counted(3));

    // It is over: a snapshot for it is refused, while the next move to the same target is in
    // progress and after it completed.
    impostor
        .is_refused(first, ErrorCode::FailedPrecondition)
        .await?;
    let second = counting.begin(&target).await?;
    impostor
        .is_refused(first, ErrorCode::FailedPrecondition)
        .await?;
    completed(&counting.ended(second).await?)?;
    impostor
        .is_refused(first, ErrorCode::FailedPrecondition)
        .await?;

    counted_by(entrance, 4, &target).await?;
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn snapshots_for_a_move_that_is_not_in_progress_hold_up_no_restore() -> TestResult {
    let counting = counting("moves-unasked").await?;
    let source = counting.placed_on().await?;
    let (target, third) = Counting::others(&source)?;
    let entrance = counting.entrance(&third)?;
    let impostor = Arc::new(Impostor::against(&counting, &target).await?);
    count_through(entrance, 1..=2).await?;

    // Large snapshots for a move no state has begun: each is refused once the target has waited
    // its 2 s for the state to show the move. Were they to wait with the restore lock, the real
    // snapshot would queue behind all of them.
    let stop = Arc::new(AtomicBool::new(false));
    let unasked: Vec<JoinHandle<TestResult>> = (0..UNASKED)
        .map(|_| {
            let (impostor, stop) = (Arc::clone(&impostor), Arc::clone(&stop));
            tokio::spawn(async move {
                while !stop.load(Ordering::SeqCst) {
                    let snapshot = vec![0; UNASKED_BYTES];
                    impostor
                        .is_refused_sending(u64::MAX, ErrorCode::FailedPrecondition, snapshot)
                        .await?;
                }

                Ok(())
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_secs(1)).await;

    let last = counting.moved_to(&target).await?;
    stop.store(true, Ordering::SeqCst);
    let frozen_millis = completed(&last)?;
    assert!(frozen_millis < 10_000, "{last:?}");
    for calls in unasked {
        calls.await??;
    }

    counted_by(entrance, 3, &target).await?;
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_target_that_stops_as_the_move_begins_ends_it_and_the_unit_serves_on() -> TestResult {
    let mut counting = counting("moves-target-stops").await?;
    let source = counting.placed_on().await?;
    let (target, third) = Counting::others(&source)?;
    let entrance = counting.entrance(&third)?;
    count_through(entrance, 1..=3).await?;

    // A request keeps the unit busy for longer than the target takes to stop, however loaded the
    // machine is, and for less than a capture's patience: the move cannot finish before the
    // target is gone, and the capture still succeeds, so the unit is frozen when the move ends.
    let slow = tokio::spawn(async move { get(entrance, STOPS_WITHIN_BUSY).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let id = counting.begin(&target).await?;
    counting.stop(&target).await?;
    assert_aborted(&counting.ended(id).await?, MoveFailure::TargetFailed);
    let cut = match slow.await? {
        Ok(held) => {
            assert_eq!(held.body, counted(4), "{held:?}");
            false
        }

        // Off Linux every machine has the same address, so the request may have entered through
        // the target and ended with it. The unit counts it all the same, now or in a moment.
        Err(error) if cfg!(target_os = "linux") => return Err(error),
        Err(_) => true,
    };

    let reply = wait_for(entrance, "/", "an answer", |reply| {
        reply.status == StatusCode::OK
    })
    .await?;
    assert!(
        reply.body == counted(5) || (cut && reply.body == counted(4)),
        "{reply:?}"
    );
    assert_eq!(reply.machine.as_deref(), Some(source.as_str()));
    assert_eq!(counting.placed_on().await?, source);
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_source_that_stops_mid_move_leaves_the_app_served_again_by_one_machine() -> TestResult {
    let mut counting = counting("moves-source-stops").await?;
    let source = counting.placed_on().await?;
    let (target, third) = Counting::others(&source)?;
    let entrance = counting.entrance(&third)?;
    count_through(entrance, 1..=3).await?;

    // A busy unit holds the move in its capture, for longer than the source takes to stop.
    let slow = tokio::spawn(async move { get(entrance, BUSY).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let id = counting.begin(&target).await?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    counting.stop(&source).await?;
    drop(slow);

    let status = wait_status(
        &counting.operator,
        RECOVERED_WITHIN,
        "the source down and the app placed elsewhere",
        |status| {
            status.status.apps.iter().any(|line| {
                line.moving.is_none()
                    && line.last_move.as_ref().is_some_and(|last| last.id == id)
                    && line
                        .placed_on
                        .as_ref()
                        .is_some_and(|machine| *machine != source)
            })
        },
    )
    .await?;
    let line = status.status.apps.first().ok_or("the app has a line")?;
    let last = line.last_move.as_ref().ok_or("the move ended")?;
    assert_aborted(last, MoveFailure::Superseded);

    // From a fresh unit, and from one machine only.
    let serving = line.placed_on.clone().ok_or("the app is placed")?;
    let survivors: Vec<String> = counting.machines.keys().cloned().collect();
    let first = wait_for(
        counting.entrance(&survivors[0])?,
        "/",
        "an answer",
        |reply| reply.status == StatusCode::OK,
    )
    .await?;
    assert_eq!(first.body, counted(1), "{first:?}");
    assert_eq!(first.machine.as_deref(), Some(serving.as_str()));
    for (count, name) in (2..).zip(survivors.iter().cycle().take(4)) {
        let reply = get(counting.entrance(name)?, "/").await?;
        assert_eq!(reply.body, counted(count), "through {name}: {reply:?}");
        assert_eq!(reply.machine.as_deref(), Some(serving.as_str()));
    }

    counting.stop_all().await;
    Ok(())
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

#[tokio::test(flavor = "multi_thread")]
async fn a_leader_that_stops_during_a_move_does_not_lose_the_count_or_a_request() -> TestResult {
    let mut counting = counting("moves-leader-stops").await?;
    let (leader, source, target) = away_from_the_leader(&counting).await?;
    let callers = Callers::start(counting.entrance(&source)?, "/slow?ms=100", 4);
    tokio::time::sleep(Duration::from_secs(1)).await;

    // The unit is frozen and sent while there is no leader to hear how it ended.
    let id = counting.begin(&target).await?;
    counting.stop(&leader).await?;
    let last = counting.ended(id).await?;
    println!("with the leader {leader} stopped, the move ended {last:?}");
    tokio::time::sleep(Duration::from_secs(1)).await;

    // A request that waited is answered, or fails with the 503 its wait limit ends in. Where one
    // address is every machine's, the stopped leader may have held the port: the requests that
    // entered through it are lost, and the unit may have counted them.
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

    let served_by = match last.end {
        MoveEnd::Completed { .. } => vec![source.clone(), target.clone()],
        MoveEnd::Aborted(_) => vec![source.clone()],
    };
    assert_eq!(
        unbroken_but(&answered, 1, lost)?,
        served_by,
        "the move ended {last:?}"
    );
    let next = wait_for(counting.entrance(&source)?, "/", "an answer", |reply| {
        reply.status == StatusCode::OK
    })
    .await?;
    let counted = usize::try_from(count_of(&next)?)?;
    assert!(
        (answered.len() + 1..=answered.len() + lost + 1).contains(&counted),
        "{next:?} after {} answers and {lost} lost",
        answered.len()
    );
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_operator_cannot_move_an_app_to_a_machine_that_is_not_there() -> TestResult {
    let counting = counting("moves-refused").await?;
    let source = counting.placed_on().await?;

    let Err(error) = counting.operator.move_app(counting.app, "nowhere").await else {
        return Err("a machine no one has was accepted".into());
    };
    assert!(error.to_string().contains("nowhere"), "{error}");
    let Err(error) = counting.operator.move_app(counting.app, &source).await else {
        return Err("a move to the machine the app is on was accepted".into());
    };
    assert!(error.to_string().contains("already placed"), "{error}");
    let Err(error) = counting.operator.move_app("no-such-app", "second").await else {
        return Err("a move of an app no one deployed was accepted".into());
    };
    assert!(error.to_string().contains("no such app"), "{error}");
    counting.stop_all().await;
    Ok(())
}
