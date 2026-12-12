//! Moving units: capturing a unit as a snapshot, which is bytes, and restoring it in another
//! `Units`, as a process on another machine would.

mod guests;

use std::sync::Arc;
use std::time::Duration;

use big_iron_units::{
    CaptureError, RestoreError, Snapshot, SnapshotError, UnitError, UnitKind, Units,
};
use sha2::{Digest, Sha256};
use tokio::time::Instant;

use guests::{component, get, send, text};

const HELLO: &str = "hello";
const COUNTER: &str = "counter";
const STATEFUL: &str = "stateful";
/// A guest like [`STATEFUL`] whose memory declares a 16 MiB maximum.
const BOUNDED: &str = "bounded";
/// How long the tests let a capture wait for requests to end.
const PATIENCE: Duration = Duration::from_secs(10);
/// Pages the cap of 64 MiB lets a stateful unit's memory grow to.
const CAP_PAGES: usize = 1024;
/// Pages the memory of [`BOUNDED`] declares as its largest size.
const BOUNDED_PAGES: usize = 256;

/// Sends a `GET` for `path` to `app` and reads the answer.
async fn ask(units: &Units, app: &str, path: &str) -> String {
    let response = send(units, app, get(path))
        .await
        .unwrap_or_else(|error| panic!("{path} was not answered: {error}"));
    text(response.into_body()).await
}

/// Starts units with the guest `app` loaded under its own name.
async fn started(app: &str) -> Units {
    let units = Units::start().unwrap_or_else(|error| panic!("starting units: {error}"));
    units
        .load(app, &component(app))
        .await
        .unwrap_or_else(|error| panic!("loading {app}: {error}"));
    units
}

/// Captures `app`, passes the snapshot through its bytes, and restores it into new units, which
/// serve at once.
async fn moved(from: &Units, app: &str) -> Units {
    let snapshot = from
        .capture(app, PATIENCE)
        .await
        .unwrap_or_else(|error| panic!("capturing {app}: {error}"));
    let snapshot = Snapshot::from_bytes(&snapshot.to_bytes())
        .unwrap_or_else(|error| panic!("reading the snapshot of {app}: {error}"));
    let to = Units::start().unwrap_or_else(|error| panic!("starting units: {error}"));
    to.restore(app, &snapshot, &component(app))
        .await
        .unwrap_or_else(|error| panic!("restoring {app}: {error}"));
    to.resume(app)
        .await
        .unwrap_or_else(|error| panic!("resuming {app}: {error}"));
    to
}

/// The size of the memory of the guest of `app`, in pages.
async fn pages(units: &Units, app: &str) -> usize {
    let answer = ask(units, app, "/pages").await;
    answer
        .trim()
        .strip_prefix("pages=")
        .and_then(|pages| pages.parse().ok())
        .unwrap_or_else(|| panic!("/pages answered {answer:?}"))
}

/// Grows the memory of the guest of `app` until at most one page of the `limit` pages is left.
async fn fill(units: &Units, app: &str, limit: usize) {
    loop {
        let room = limit - pages(units, app).await;
        if room <= 1 {
            return;
        }

        // Far from the limit, take most of the room; near it, a little at a time, so that a
        // growth never overshoots.
        let kib = if room > 4 { (room - 3) * 64 - 16 } else { 16 };
        ask(units, app, &format!("/grow?kib={kib}")).await;
    }
}

#[tokio::test]
async fn a_restored_unit_continues_the_count_and_the_history() {
    let source = started(COUNTER).await;
    for count in 1..=3 {
        assert_eq!(
            ask(&source, COUNTER, "/").await,
            format!("counter={count}\n")
        );
    }

    let history = ask(&source, COUNTER, "/history").await;
    let snapshot = source.capture(COUNTER, PATIENCE).await.unwrap();
    assert_eq!(snapshot.kind(), UnitKind::Stateful);
    assert_eq!(
        snapshot.digest(),
        &<[u8; 32]>::from(Sha256::digest(component(COUNTER)))
    );

    let bytes = snapshot.to_bytes();
    let destination = Units::start().unwrap();
    let kind = destination
        .restore(
            COUNTER,
            &Snapshot::from_bytes(&bytes).unwrap(),
            &component(COUNTER),
        )
        .await
        .unwrap();
    assert_eq!(kind, UnitKind::Stateful);
    destination.resume(COUNTER).await.unwrap();

    assert_eq!(ask(&destination, COUNTER, "/").await, "counter=4\n");
    // The history of the source, then the request for the history that asked, and the count.
    assert_eq!(
        ask(&destination, COUNTER, "/history").await,
        format!("{history}/\n/history\n")
    );
}

#[tokio::test]
async fn a_restored_unit_can_be_captured_and_restored_again_twice() {
    let first = started(COUNTER).await;
    ask(&first, COUNTER, "/").await;
    ask(&first, COUNTER, "/").await;

    let second = moved(&first, COUNTER).await;
    assert_eq!(ask(&second, COUNTER, "/").await, "counter=3\n");

    // A restored unit captured before it has served, still frozen, holds the same state.
    let snapshot = second.capture(COUNTER, PATIENCE).await.unwrap();
    let third = Units::start().unwrap();
    third
        .restore(COUNTER, &snapshot, &component(COUNTER))
        .await
        .unwrap();
    third.resume(COUNTER).await.unwrap();
    assert_eq!(ask(&third, COUNTER, "/").await, "counter=4\n");

    let fourth = moved(&third, COUNTER).await;
    assert_eq!(ask(&fourth, COUNTER, "/").await, "counter=5\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn capture_waits_for_a_request_in_flight_and_the_freeze_holds_requests_until_resume() {
    let units = Arc::new(started(COUNTER).await);
    let slow = tokio::spawn({
        let units = Arc::clone(&units);
        async move { ask(&units, COUNTER, "/slow?ms=600").await }
    });
    tokio::time::sleep(Duration::from_millis(150)).await;

    let capturing = Instant::now();
    let capture = tokio::spawn({
        let units = Arc::clone(&units);
        async move { units.capture(COUNTER, PATIENCE).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let waiting = tokio::spawn({
        let units = Arc::clone(&units);
        async move { ask(&units, COUNTER, "/").await }
    });

    assert_eq!(slow.await.unwrap(), "counter=1\n");
    let snapshot = capture.await.unwrap().unwrap();
    let waited = capturing.elapsed();
    assert!(
        waited > Duration::from_millis(300),
        "captured after {waited:?}"
    );

    // The request that came during the freeze waits for the resume, and the same unit answers it.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished());
    units.resume(COUNTER).await.unwrap();
    assert_eq!(waiting.await.unwrap(), "counter=2\n");

    // The snapshot was taken after the slow request counted and before the other one did.
    let copy = Units::start().unwrap();
    copy.restore(COUNTER, &snapshot, &component(COUNTER))
        .await
        .unwrap();
    copy.resume(COUNTER).await.unwrap();
    assert_eq!(ask(&copy, COUNTER, "/").await, "counter=2\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn unloading_a_frozen_unit_fails_the_requests_waiting_for_it() {
    let units = Arc::new(started(COUNTER).await);
    units.capture(COUNTER, PATIENCE).await.unwrap();
    let waiting = tokio::spawn({
        let units = Arc::clone(&units);
        async move { units.admit(COUNTER).await.map(|_| ()) }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!waiting.is_finished());

    units.unload(COUNTER);

    assert_eq!(waiting.await.unwrap(), Err(UnitError::Gone));
}

#[tokio::test(flavor = "multi_thread")]
async fn capture_waits_for_work_that_outlives_its_caller_or_its_answer() {
    let units = started(STATEFUL).await;
    // The caller gives up after 100 ms, while the guest takes 600 ms to count.
    let call = send(&units, STATEFUL, get("/late?ms=600"));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), call)
            .await
            .is_err()
    );
    // The answer and its body come at once; the count changes 600 ms later.
    assert_eq!(ask(&units, STATEFUL, "/after?ms=600").await, "answered\n");

    let capturing = Instant::now();
    let copy = moved(&units, STATEFUL).await;
    let waited = capturing.elapsed();
    assert!(
        waited > Duration::from_millis(300),
        "captured after {waited:?}"
    );
    assert_eq!(ask(&copy, STATEFUL, "/peek").await, "counter=2\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn work_after_an_answer_that_outlasts_the_patience_makes_the_capture_busy() {
    let units = started(STATEFUL).await;
    assert_eq!(ask(&units, STATEFUL, "/after?ms=1000").await, "answered\n");

    let refused = units.capture(STATEFUL, Duration::from_millis(200)).await;
    assert_eq!(refused.unwrap_err(), CaptureError::Busy);

    // The unit serves on, and the work finishes with the state it had.
    assert_eq!(ask(&units, STATEFUL, "/peek").await, "counter=0\n");
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(ask(&units, STATEFUL, "/peek").await, "counter=1\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_unit_that_cannot_start_again_fails_a_capture_waiting_for_it_and_later_ones() {
    // A snapshot of the stateful guest whose header names the stateless demo app as the deployed
    // component. It restores and serves, but cannot restart: the deployed component is not
    // stateful.
    let source = started(STATEFUL).await;
    let mut bytes = source.capture(STATEFUL, PATIENCE).await.unwrap().to_bytes();
    let hello: [u8; 32] = Sha256::digest(component(HELLO)).into();
    bytes[12..44].copy_from_slice(&hello);
    let snapshot = Snapshot::from_bytes(&bytes).unwrap();
    let units = Arc::new(Units::start().unwrap());
    units
        .restore(STATEFUL, &snapshot, &component(HELLO))
        .await
        .unwrap();
    units.resume(STATEFUL).await.unwrap();

    // The capture waits for the request, which traps the instance; the restart then fails.
    let trapping = tokio::spawn({
        let units = Arc::clone(&units);
        async move {
            send(&units, STATEFUL, get("/trap?ms=300"))
                .await
                .map(|_| ())
        }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let waiting = units.capture(STATEFUL, PATIENCE).await;
    assert!(matches!(waiting, Err(CaptureError::Host(_))), "{waiting:?}");
    assert!(matches!(
        trapping.await.unwrap(),
        Err(UnitError::Trapped(_))
    ));

    let later = units.capture(STATEFUL, PATIENCE).await;
    assert!(matches!(later, Err(CaptureError::Host(_))), "{later:?}");
    let resumed = tokio::time::timeout(Duration::from_secs(1), units.resume(STATEFUL)).await;
    assert_eq!(resumed.unwrap(), Ok(()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_outlasts_the_patience_makes_the_capture_busy_and_the_unit_serves_again() {
    let units = Arc::new(started(COUNTER).await);
    let slow = tokio::spawn({
        let units = Arc::clone(&units);
        async move { ask(&units, COUNTER, "/slow?ms=1500").await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    let refused = units.capture(COUNTER, Duration::from_millis(200)).await;
    assert_eq!(refused.unwrap_err(), CaptureError::Busy);

    let answering = Instant::now();
    assert_eq!(ask(&units, COUNTER, "/").await, "counter=1\n");
    let answered = answering.elapsed();
    assert!(
        answered < Duration::from_millis(500),
        "answered after {answered:?}"
    );
    assert_eq!(slow.await.unwrap(), "counter=2\n");
}

#[tokio::test]
async fn a_guest_that_holds_a_handle_is_refused_and_keeps_working() {
    let units = started(STATEFUL).await;
    assert_eq!(ask(&units, STATEFUL, "/").await, "counter=1\n");
    // Before it holds a handle, the guest is captured, and let go again.
    units.capture(STATEFUL, PATIENCE).await.unwrap();
    units.resume(STATEFUL).await.unwrap();

    assert_eq!(ask(&units, STATEFUL, "/pin").await, "pinned\n");
    let refused = units.capture(STATEFUL, PATIENCE).await;
    assert_eq!(refused.unwrap_err(), CaptureError::HoldsHandles);

    assert_eq!(ask(&units, STATEFUL, "/usepin").await, "pinned, 1 value\n");
    assert_eq!(ask(&units, STATEFUL, "/").await, "counter=2\n");
}

#[tokio::test]
async fn a_guest_with_no_room_to_grow_is_refused_and_keeps_its_count() {
    let units = started(STATEFUL).await;
    assert_eq!(ask(&units, STATEFUL, "/").await, "counter=1\n");
    fill(&units, STATEFUL, CAP_PAGES).await;

    let refused = units.capture(STATEFUL, PATIENCE).await;
    assert_eq!(refused.unwrap_err(), CaptureError::Full);

    assert_eq!(ask(&units, STATEFUL, "/peek").await, "counter=1\n");
    assert_eq!(ask(&units, STATEFUL, "/").await, "counter=2\n");
}

#[tokio::test]
async fn a_guest_whose_memory_is_at_its_declared_maximum_is_refused_and_keeps_its_count() {
    let units = started(BOUNDED).await;
    assert_eq!(ask(&units, BOUNDED, "/").await, "counter=1\n");
    // With room under its maximum it is captured.
    units.capture(BOUNDED, PATIENCE).await.unwrap();
    units.resume(BOUNDED).await.unwrap();

    fill(&units, BOUNDED, BOUNDED_PAGES).await;
    let refused = units.capture(BOUNDED, PATIENCE).await;
    assert_eq!(refused.unwrap_err(), CaptureError::Full);

    assert_eq!(ask(&units, BOUNDED, "/peek").await, "counter=1\n");
    assert_eq!(ask(&units, BOUNDED, "/").await, "counter=2\n");
}

#[tokio::test]
async fn a_snapshot_is_refused_for_another_component_another_wasmtime_or_a_taken_name() {
    let source = started(COUNTER).await;
    let snapshot = source.capture(COUNTER, PATIENCE).await.unwrap();
    let destination = Units::start().unwrap();

    let other = destination
        .restore(COUNTER, &snapshot, &component(STATEFUL))
        .await;
    assert_eq!(other.unwrap_err(), RestoreError::WrongComponent);

    let mut bytes = snapshot.to_bytes();
    // Another Wasmtime's snapshot: the version in the header has its first digit changed.
    let version = snapshot.wasmtime().as_bytes();
    let at = bytes
        .windows(version.len())
        .position(|window| window == version)
        .unwrap();
    bytes[at] = b'9';
    let other = Snapshot::from_bytes(&bytes).unwrap();
    assert_ne!(other.wasmtime(), snapshot.wasmtime());
    let wrong = destination
        .restore(COUNTER, &other, &component(COUNTER))
        .await;
    assert_eq!(
        wrong.unwrap_err(),
        RestoreError::WrongWasmtime {
            captured: other.wasmtime().to_owned()
        }
    );

    // Nothing of that was left behind, so the name is free until a restore takes it.
    destination
        .restore(COUNTER, &snapshot, &component(COUNTER))
        .await
        .unwrap();
    let taken = destination
        .restore(COUNTER, &snapshot, &component(COUNTER))
        .await;
    assert_eq!(taken.unwrap_err(), RestoreError::Occupied);
}

#[tokio::test]
async fn damaged_snapshot_bytes_are_refused() {
    let source = started(COUNTER).await;
    let bytes = source.capture(COUNTER, PATIENCE).await.unwrap().to_bytes();

    for length in [0, 7, 30, 60, bytes.len() - 1] {
        let truncated = Snapshot::from_bytes(&bytes[..length]);
        assert_eq!(truncated.unwrap_err(), SnapshotError::Truncated, "{length}");
    }

    let mut wrong_magic = bytes.clone();
    wrong_magic[0] ^= 0xff;
    assert_eq!(
        Snapshot::from_bytes(&wrong_magic).unwrap_err(),
        SnapshotError::BadMagic
    );

    let mut wrong_format = bytes.clone();
    wrong_format[8..12].copy_from_slice(&9_u32.to_be_bytes());
    assert_eq!(
        Snapshot::from_bytes(&wrong_format).unwrap_err(),
        SnapshotError::BadFormat { found: 9 }
    );

    let mut trailing = bytes;
    trailing.push(0);
    assert_eq!(
        Snapshot::from_bytes(&trailing).unwrap_err(),
        SnapshotError::Trailing
    );
}

#[tokio::test]
async fn a_stateless_unit_is_captured_as_a_header_and_restored_frozen() {
    let units = started(HELLO).await;
    let snapshot = units.capture(HELLO, PATIENCE).await.unwrap();
    assert_eq!(snapshot.kind(), UnitKind::Stateless);
    let bytes = snapshot.to_bytes();
    assert!(bytes.len() < 128, "{} bytes", bytes.len());

    let destination = Units::start().unwrap();
    let kind = destination
        .restore(
            HELLO,
            &Snapshot::from_bytes(&bytes).unwrap(),
            &component(HELLO),
        )
        .await
        .unwrap();
    assert_eq!(kind, UnitKind::Stateless);
    let frozen = tokio::time::timeout(Duration::from_millis(300), destination.admit(HELLO)).await;
    assert!(
        frozen.is_err(),
        "a restored unit served before it was resumed"
    );

    destination.resume(HELLO).await.unwrap();
    assert_eq!(ask(&destination, HELLO, "/").await, "hello from big iron\n");

    // The source was frozen by the capture and serves again once resumed.
    units.resume(HELLO).await.unwrap();
    assert_eq!(ask(&units, HELLO, "/").await, "hello from big iron\n");
}

#[tokio::test]
async fn nothing_loaded_means_nothing_to_capture_or_resume() {
    let units = Units::start().unwrap();
    let captured = units.capture("nothing", PATIENCE).await;
    assert_eq!(captured.unwrap_err(), CaptureError::NotLoaded);
    assert_eq!(units.resume("nothing").await, Err(UnitError::NotLoaded));
}
