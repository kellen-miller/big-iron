//! The edges of a capture: a caller that gives up, captures that overlap, a unit that leaves or
//! is frozen already, and the memory a capture takes. Every test goes through `Units`.

mod guests;
mod moving;

use std::sync::Arc;
use std::time::Duration;

use big_iron_units::{CaptureError, Snapshot, UnitId, Units};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use guests::{component, install};
use moving::{BOUNDED, BOUNDED_PAGES, CAP_PAGES, PATIENCE, STATEFUL, ask, fill, pages, started};

/// A short patience, and how late a capture may still be answered for it to have kept it.
const SHORT: Duration = Duration::from_millis(300);
const SHORT_KEPT: Duration = Duration::from_millis(1000);
/// How soon a unit that nothing holds back answers.
const PROMPT: Duration = Duration::from_millis(500);

/// [`started`], shared between tasks.
async fn shared(app: &str) -> (Arc<Units>, UnitId) {
    let (units, unit) = started(app).await;
    (Arc::new(units), unit)
}

/// A unit of [`STATEFUL`] that has counted once and holds 56 MiB in 1.8 million small pieces,
/// so that capturing it takes seconds (2.4 s in a test build on an idle machine), longer than
/// the tests wait before they act on a capture that runs.
async fn slow_to_capture() -> (Arc<Units>, UnitId) {
    let (units, unit) = shared(STATEFUL).await;
    ask(&units, STATEFUL, "/").await;
    ask(&units, STATEFUL, "/grow?mib=56&every=32").await;
    (units, unit)
}

/// Starts a request for `path` and gives it time to get its turn.
async fn busy_with(units: &Arc<Units>, path: &'static str) -> JoinHandle<String> {
    let units = Arc::clone(units);
    let request = tokio::spawn(async move { ask(&units, STATEFUL, path).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    request
}

/// Starts a capture of `unit` and says how long it took to be answered.
fn capturing(
    units: &Arc<Units>,
    unit: UnitId,
    patience: Duration,
) -> JoinHandle<(Result<Snapshot, CaptureError>, Duration)> {
    let units = Arc::clone(units);
    tokio::spawn(async move {
        let started = Instant::now();
        let captured = units.capture(unit, patience).await;
        (captured, started.elapsed())
    })
}

/// Asks for the count and requires the answer to come at once.
async fn answers_at_once(units: &Units, path: &str) -> String {
    let asking = Instant::now();
    let answer = ask(units, STATEFUL, path).await;
    let waited = asking.elapsed();
    assert!(waited < PROMPT, "{path} was answered after {waited:?}");
    answer
}

#[tokio::test(flavor = "multi_thread")]
async fn a_capture_dropped_while_it_waits_for_a_busy_unit_gives_the_turns_back() {
    let (units, unit) = shared(STATEFUL).await;
    assert_eq!(ask(&units, STATEFUL, "/").await, "counter=1\n");
    let slow = busy_with(&units, "/late?ms=1500").await;

    let dropped = tokio::time::timeout(SHORT, units.capture(unit, PATIENCE)).await;
    assert!(dropped.is_err(), "captured a busy unit");

    assert_eq!(answers_at_once(&units, "/").await, "counter=2\n");
    assert_eq!(slow.await.unwrap(), "counter=3\n");
    units.capture(unit, PATIENCE).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_capture_dropped_while_the_store_is_not_idle_leaves_the_unit_serving() {
    let (units, unit) = shared(STATEFUL).await;
    assert_eq!(ask(&units, STATEFUL, "/after?ms=1500").await, "answered\n");

    // The work after the answer keeps the turn, so the capture waits for it.
    let dropped = tokio::time::timeout(SHORT, units.capture(unit, PATIENCE)).await;
    assert!(dropped.is_err(), "captured beside guest work");

    assert_eq!(answers_at_once(&units, "/peek").await, "counter=0\n");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(ask(&units, STATEFUL, "/peek").await, "counter=1\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_capture_dropped_while_the_driver_captures_runs_to_its_end_and_keeps_the_state() {
    let (units, unit) = slow_to_capture().await;
    let before = pages(&units, STATEFUL).await;

    // Nothing is in the way, so the driver takes the order at once, and a second later Wizer
    // still runs: the second separates the two.
    let capture = capturing(&units, unit, PATIENCE);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!capture.is_finished(), "captured within a second");
    capture.abort();
    assert!(capture.await.unwrap_err().is_cancelled());

    // Every capture of an instance that goes on serving leaves its memory two pages larger. A
    // capture given up before the driver took it is never run, so this one was under way, and
    // the unit answered nothing until it had ended: the question below waited for it.
    assert_eq!(pages(&units, STATEFUL).await, before + 2);
    assert_eq!(ask(&units, STATEFUL, "/").await, "counter=2\n");
    units.capture(unit, PATIENCE).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn one_unit_is_captured_at_a_time_and_the_wait_counts_against_patience() {
    let (units, unit) = slow_to_capture().await;
    let other = install(&units, "other", &component(STATEFUL))
        .await
        .unwrap();

    // While the first runs, a capture of another unit finds it in the way. Its patience is far
    // more than capturing the other unit's idle instance waits for when nothing is in the way,
    // and less than the first capture takes.
    let first = capturing(&units, unit, PATIENCE);
    let mut refused = 0;
    while !first.is_finished() {
        match units.capture(other, Duration::from_millis(500)).await {
            Ok(_) => units.resume(other).await.unwrap(),
            Err(error) => {
                assert_eq!(error, CaptureError::Busy);
                refused += 1;
            }
        }

        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(refused > 0, "the captures ran side by side");
    first.await.unwrap().0.unwrap();
    assert_eq!(ask(&units, "other", "/").await, "counter=1\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_captures_keep_their_patience_and_one_succeeds() {
    let (units, unit) = shared(STATEFUL).await;
    let slow = busy_with(&units, "/late?ms=1500").await;

    // Both give up while the request runs.
    let short = [
        capturing(&units, unit, SHORT),
        capturing(&units, unit, SHORT),
    ];
    for capture in short {
        let (captured, waited) = capture.await.unwrap();
        assert_eq!(captured.unwrap_err(), CaptureError::Busy);
        assert!(waited < SHORT_KEPT, "gave up after {waited:?}");
    }

    // One waits for the request, and another for it.
    let patient = capturing(&units, unit, PATIENCE);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (captured, waited) = capturing(&units, unit, SHORT).await.unwrap();
    assert_eq!(captured.unwrap_err(), CaptureError::Busy);
    assert!(waited < SHORT_KEPT, "gave up after {waited:?}");

    patient.await.unwrap().0.unwrap();
    slow.await.unwrap();
    units.resume(unit).await.unwrap();
    let both = [
        capturing(&units, unit, PATIENCE),
        capturing(&units, unit, PATIENCE),
    ];
    let mut refused = Vec::new();
    for capture in both {
        refused.extend(capture.await.unwrap().0.err());
    }

    assert_eq!(refused, [CaptureError::Frozen]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_frozen_unit_is_not_captured_again_until_it_is_resumed() {
    let (units, unit) = started(STATEFUL).await;
    assert_eq!(ask(&units, STATEFUL, "/").await, "counter=1\n");
    let snapshot = units.capture(unit, PATIENCE).await.unwrap();

    let again = units.capture(unit, PATIENCE).await;
    assert_eq!(again.unwrap_err(), CaptureError::Frozen);
    // It stays frozen as it was.
    let admitted = tokio::time::timeout(SHORT, units.admit(STATEFUL)).await;
    assert!(admitted.is_err(), "a frozen unit gave a turn");

    let restored = Units::start().unwrap();
    let copied = moving::restored(&restored, STATEFUL, &snapshot, &component(STATEFUL)).await;
    let early = restored.capture(copied, PATIENCE).await;
    assert_eq!(early.unwrap_err(), CaptureError::Frozen);

    for (frozen, unit) in [(&units, unit), (&restored, copied)] {
        frozen.resume(unit).await.unwrap();
        assert_eq!(ask(frozen, STATEFUL, "/").await, "counter=2\n");
        frozen.capture(unit, PATIENCE).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unload_ends_every_wait_of_a_capture() {
    let (busy, busy_unit) = shared(STATEFUL).await;
    let (working, working_unit) = shared(STATEFUL).await;
    // Waiting for the turns, and behind that capture for the unit's capture lock.
    let slow = busy_with(&busy, "/late?ms=1500").await;
    let for_turns = capturing(&busy, busy_unit, PATIENCE);
    let for_lock = capturing(&busy, busy_unit, PATIENCE);
    // Waiting for the store to be idle.
    ask(&working, STATEFUL, "/after?ms=1500").await;
    let for_idle = capturing(&working, working_unit, PATIENCE);

    tokio::time::sleep(SHORT).await;
    busy.unload(busy_unit);
    working.unload(working_unit);

    for capture in [for_turns, for_lock, for_idle] {
        let (captured, waited) = capture.await.unwrap();
        assert_eq!(captured.unwrap_err(), CaptureError::NotLoaded);
        assert!(waited < SHORT_KEPT, "ended after {waited:?}");
    }

    slow.await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_unit_that_was_replaced_is_not_captured_and_its_replacement_is_left_alone() {
    let (units, first) = started(STATEFUL).await;
    let second = install(&units, STATEFUL, &component(STATEFUL))
        .await
        .unwrap();

    let refused = units.capture(first, PATIENCE).await;
    assert_eq!(refused.unwrap_err(), CaptureError::NotLoaded);
    assert_eq!(
        units.resume(first).await,
        Err(big_iron_units::UnitError::NotLoaded)
    );
    assert_eq!(answers_at_once(&units, "/").await, "counter=1\n");
    units.capture(second, PATIENCE).await.unwrap();
}

#[tokio::test]
async fn a_capture_leaves_each_memory_two_pages_larger() {
    let (units, unit) = started(STATEFUL).await;
    ask(&units, STATEFUL, "/").await;
    let before = pages(&units, STATEFUL).await;

    units.capture(unit, PATIENCE).await.unwrap();
    units.resume(unit).await.unwrap();

    assert_eq!(pages(&units, STATEFUL).await, before + 2);
}

#[tokio::test]
async fn full_begins_where_two_more_pages_no_longer_fit() {
    for (app, limit) in [(BOUNDED, BOUNDED_PAGES), (STATEFUL, CAP_PAGES)] {
        let (fits, unit) = started(app).await;
        fill(&fits, app, limit - 2).await;
        let captured = fits.capture(unit, PATIENCE).await;
        assert!(captured.is_ok(), "{app}: {captured:?}");

        let (full, unit) = started(app).await;
        fill(&full, app, limit - 1).await;
        let refused = full.capture(unit, PATIENCE).await;
        assert_eq!(refused.unwrap_err(), CaptureError::Full, "{app}");
    }
}

#[tokio::test]
async fn a_unit_whose_memory_is_in_too_many_pieces_is_not_movable_and_keeps_working() {
    let (units, unit) = started(STATEFUL).await;
    assert_eq!(ask(&units, STATEFUL, "/").await, "counter=1\n");
    // A million small values: many pieces, and within what a capture takes on.
    ask(&units, STATEFUL, "/grow?mib=4&every=4").await;
    units.capture(unit, PATIENCE).await.unwrap();
    units.resume(unit).await.unwrap();

    // Twelve million more.
    ask(&units, STATEFUL, "/grow?mib=48&every=4").await;
    let refused = units.capture(unit, PATIENCE).await;
    assert!(
        matches!(refused, Err(CaptureError::NotMovable(_))),
        "{refused:?}"
    );

    assert_eq!(ask(&units, STATEFUL, "/").await, "counter=2\n");
}
