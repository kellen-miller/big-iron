//! The edges of a capture: a caller that gives up, captures that overlap, a unit that leaves or
//! is frozen already, and the memory a capture takes. Every test goes through `Units`.

mod guests;
mod moving;

use std::error::Error;
use std::io;
use std::sync::Arc;
use std::time::Duration;
use std::vec::IntoIter;

use big_iron_units::{CaptureError, Queue, Snapshot, UnitError, UnitId, Units};
use bytes::Bytes;
use futures::stream::Iter;
use http_body::{Body, Frame};
use http_body_util::channel::Channel;
use http_body_util::{BodyExt, StreamBody};
use hyper::HeaderMap;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;

use guests::{component, get, install, send, start_units, text};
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
    let admitted = tokio::time::timeout(SHORT, units.admit(STATEFUL, Queue::Wait)).await;
    assert!(admitted.is_err(), "a frozen unit gave a turn");

    let restored = start_units();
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

/// A request body that comes in pieces.
type Pieces = StreamBody<Iter<IntoIter<io::Result<Frame<Bytes>>>>>;

/// A `POST` for `path` with `body`.
fn post<B>(path: &str, body: B) -> hyper::Request<B> {
    hyper::Request::post(format!("http://unit.test{path}"))
        .body(body)
        .unwrap_or_else(|error| panic!("a request for {path}: {error}"))
}

/// `count` pieces of 8 KiB, then `end`.
fn pieces(count: usize, end: io::Result<Frame<Bytes>>) -> Pieces {
    let piece = || Ok(Frame::data(Bytes::from_static(&[b'x'; 8 * 1024])));
    let mut frames: Vec<_> = std::iter::repeat_with(piece).take(count).collect();
    frames.push(end);
    StreamBody::new(futures::stream::iter(frames))
}

/// A `POST` for `path` whose body comes in pieces and ends with trailers.
fn upload(path: &str) -> hyper::Request<Pieces> {
    post(path, pieces(8, Ok(Frame::trailers(HeaderMap::new()))))
}

/// A `POST` for `path` whose body fails after a few pieces.
fn broken_upload(path: &str) -> hyper::Request<Pieces> {
    post(path, pieces(3, Err(io::Error::other("the caller is gone"))))
}

/// Sends `request` to the unit of [`STATEFUL`] and reads the answer as far as it comes.
async fn exchange<B>(units: Arc<Units>, request: hyper::Request<B>)
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    if let Ok(response) = send(&units, STATEFUL, request).await {
        drop(response.into_body().collect().await);
    }
}

/// Captures `unit`, which succeeds only if the host's tables hold what they held when its
/// instance started, and lets it serve again.
async fn captured_and_resumed(units: &Units, unit: UnitId) {
    let captured = units.capture(unit, PATIENCE).await;
    assert!(captured.is_ok(), "{captured:?}");
    units
        .resume(unit)
        .await
        .unwrap_or_else(|error| panic!("resuming: {error}"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_unit_is_captured_after_many_ordinary_requests() {
    let (units, unit) = shared(STATEFUL).await;
    for _ in 0..4 {
        let mut requests = JoinSet::new();
        for path in ["/", "/peek", "/after?ms=20", "/late?ms=5"].repeat(20) {
            requests.spawn(exchange(Arc::clone(&units), get(path)));
        }

        // The capture comes on the heels of the requests, and waits for them.
        tokio::time::sleep(Duration::from_millis(5)).await;
        captured_and_resumed(&units, unit).await;
        requests.join_all().await;
    }

    assert_eq!(ask(&units, STATEFUL, "/peek").await, "counter=240\n");
    captured_and_resumed(&units, unit).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_unit_is_captured_after_streamed_request_and_response_bodies() {
    let (units, unit) = shared(STATEFUL).await;
    let echoed = send(&units, STATEFUL, upload("/echo")).await.unwrap();
    let echoed = echoed.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(echoed.len(), 8 * 8 * 1024);

    for _ in 0..4 {
        let mut requests = JoinSet::new();
        for _ in 0..3 {
            // Bodies read whole, in part and not at all, and echoed.
            for path in ["/echo", "/read", "/first", "/"] {
                requests.spawn(exchange(Arc::clone(&units), upload(path)));
            }

            // A long answer read whole, and answers whose readers leave at once.
            requests.spawn(exchange(Arc::clone(&units), get("/big?mib=1")));
            drop(send(&units, STATEFUL, get("/big?mib=4")).await.unwrap());
            drop(send(&units, STATEFUL, upload("/echo")).await.unwrap());
        }

        requests.join_all().await;
        captured_and_resumed(&units, unit).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_unit_is_captured_after_requests_that_failed_or_were_given_up() {
    let (units, unit) = shared(STATEFUL).await;
    for _ in 0..4 {
        let mut requests = JoinSet::new();
        for _ in 0..3 {
            requests.spawn(exchange(Arc::clone(&units), get("/fail?ms=5")));
            for path in ["/echo", "/read", "/first", "/"] {
                requests.spawn(exchange(Arc::clone(&units), broken_upload(path)));
            }

            // Callers that give up before the answer.
            for path in ["/late?ms=300", "/fail?ms=300"] {
                let given_up = exchange(Arc::clone(&units), upload(path));
                drop(tokio::time::timeout(Duration::from_millis(50), given_up).await);
            }
        }

        requests.join_all().await;
        captured_and_resumed(&units, unit).await;
    }

    // And so is the instance that replaces one that crashed.
    exchange(Arc::clone(&units), get("/trap?ms=5")).await;
    exchange(Arc::clone(&units), upload("/read")).await;
    captured_and_resumed(&units, unit).await;
}

/// Waits for the deadline of 30 s, so takes that long.
#[tokio::test(flavor = "multi_thread")]
async fn a_unit_is_captured_after_requests_cut_off_at_their_deadline() {
    let (units, unit) = shared(STATEFUL).await;
    // An answer nobody reads in time.
    let unread = send(&units, STATEFUL, get("/big?mib=8")).await.unwrap();
    // Bodies their callers do not end in time, one echoed back and one read.
    let (mut echo_sender, echo_body) = Channel::<Bytes>::new(1);
    echo_sender.send_data(Bytes::from("one")).await.unwrap();
    let echoed = send(&units, STATEFUL, post("/echo", echo_body))
        .await
        .unwrap();
    let (mut read_sender, read_body) = Channel::<Bytes>::new(1);
    read_sender.send_data(Bytes::from("one")).await.unwrap();
    let read = send(&units, STATEFUL, post("/read", read_body));
    // And a guest that answers too late.
    let late = send(&units, STATEFUL, get("/late?ms=31000"));

    let (read, late) = tokio::join!(read, late);
    assert_eq!(read.map(|_| ()), Err(UnitError::DeadlineExceeded));
    assert_eq!(late.map(|_| ()), Err(UnitError::DeadlineExceeded));
    drop((echo_sender, read_sender));
    for cut in [unread, echoed] {
        assert!(cut.into_body().collect().await.is_err(), "not cut off");
    }

    captured_and_resumed(&units, unit).await;
    assert_eq!(ask(&units, STATEFUL, "/").await, "counter=2\n");
}

#[tokio::test]
async fn a_guest_that_keeps_streams_or_bodies_is_refused_and_keeps_working() {
    for (keeping, answer) in [("/streams?n=1000", "opened\n"), ("/keep", "first=true\n")] {
        let (units, unit) = started(STATEFUL).await;
        assert_eq!(ask(&units, STATEFUL, "/").await, "counter=1\n");
        captured_and_resumed(&units, unit).await;

        let kept = send(&units, STATEFUL, upload(keeping)).await.unwrap();
        assert_eq!(text(kept.into_body()).await, answer);
        let refused = units.capture(unit, PATIENCE).await;
        assert_eq!(refused.unwrap_err(), CaptureError::HoldsHandles);

        assert_eq!(ask(&units, STATEFUL, "/").await, "counter=2\n");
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
