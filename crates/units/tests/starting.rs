//! Guests whose start code never returns, which is code instantiating them runs. These tests wait
//! for real: the limit they exercise is one a paused test clock would fake.

mod appended;
mod guests;

use std::sync::Arc;
use std::time::Duration;

use big_iron_units::{
    CaptureError, RestartReason, START_LIMIT, Snapshot, UNIT_DEADLINE, UnitError, UnitId, UnitKind,
    Units,
};
use sha2::{Digest, Sha256};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use appended::with_modules;
use guests::{component, get, install, send, text};

const APP: &str = "app";
/// A core module whose start function is a loop without an end: one type, `() -> ()`; one
/// function of it; the start section naming it; and its body, `loop br 0 end`.
const ENDLESS: &[u8] = b"\0asm\x01\0\0\0\
    \x01\x04\x01\x60\0\0\
    \x03\x02\x01\0\
    \x08\x01\0\
    \x0a\x09\x01\x07\0\x03\x40\x0c\0\x0b\x0b";
/// How late after [`START_LIMIT`] something that waits for it may end, compiling included.
const SLACK: Duration = Duration::from_secs(15);

/// The guest called `name`, with start code that never returns.
fn endless(name: &str) -> Vec<u8> {
    with_modules(&component(name), ENDLESS, 1)
}

/// Sends a `GET` for `/` to [`APP`] and reads the answer, or says why there is none.
fn asking(units: &Arc<Units>) -> JoinHandle<Result<String, UnitError>> {
    let units = Arc::clone(units);
    tokio::spawn(async move {
        let response = send(&units, APP, get("/")).await?;
        Ok(text(response.into_body()).await)
    })
}

/// A stateful unit that has trapped and whose new instance is starting, which it never will.
///
/// A unit runs the same code when it restarts as when it was loaded, unless it was restored: then
/// it runs the snapshot's code first and the deployed component's when it restarts. So this
/// restores a snapshot of the good guest, relabelled as one of the guest that never starts. Says
/// which unit it is.
async fn restarting_forever() -> (Arc<Units>, UnitId) {
    let source = Units::start().unwrap_or_else(|error| panic!("starting units: {error}"));
    let good = install(&source, APP, &component("stateful"))
        .await
        .unwrap_or_else(|error| panic!("loading the stateful guest: {error}"));
    let mut bytes = source
        .capture(good, Duration::from_secs(10))
        .await
        .unwrap_or_else(|error| panic!("capturing the stateful guest: {error}"))
        .to_bytes();
    let deployed = endless("stateful");
    // The digest of the deployed component follows the magic and the format version.
    bytes[12..44].copy_from_slice(&Sha256::digest(&deployed));

    let units = Units::start().unwrap_or_else(|error| panic!("starting units: {error}"));
    let snapshot = Snapshot::from_bytes(&bytes)
        .unwrap_or_else(|error| panic!("reading the snapshot: {error}"));
    let restored = units
        .restore(&snapshot, &deployed)
        .await
        .unwrap_or_else(|error| panic!("restoring the snapshot: {error}"));
    let unit = restored.id();
    units.install(APP, restored);
    units
        .resume(unit)
        .await
        .unwrap_or_else(|error| panic!("resuming: {error}"));
    let mut restarts = units.restarts();
    let trapped = send(&units, APP, get("/trap")).await.map(|_| ());
    assert!(matches!(trapped, Err(UnitError::Trapped(_))), "{trapped:?}");
    let restart = restarts.recv().await.map(|(_, restart)| restart.reason);
    assert_eq!(restart, Some(RestartReason::Trapped));

    (Arc::new(units), unit)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stateful_unit_that_does_not_start_is_not_loaded() {
    let units = Units::start().unwrap();

    let started = Instant::now();
    let loaded = units.load(&endless("stateful")).await;
    let elapsed = started.elapsed();

    assert!(
        matches!(&loaded, Err(UnitError::InvalidComponent(why)) if why.contains("did not start")),
        "{loaded:?}"
    );
    assert!(
        elapsed >= START_LIMIT && elapsed < START_LIMIT + SLACK,
        "refused after {elapsed:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_to_a_stateless_unit_that_does_not_start_misses_its_deadline() {
    let units = Arc::new(Units::start().unwrap());
    let unit = units.load(&endless("hello")).await.unwrap();
    assert_eq!(unit.kind(), UnitKind::Stateless);
    units.install(APP, unit);

    let started = Instant::now();
    let ended = asking(&units).await.unwrap();
    let elapsed = started.elapsed();

    assert_eq!(ended, Err(UnitError::DeadlineExceeded));
    assert!(elapsed < START_LIMIT + SLACK, "ended after {elapsed:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_admitted_while_the_unit_restarts_fails_at_its_deadline() {
    let (units, _) = restarting_forever().await;

    let started = Instant::now();
    let ended = asking(&units).await.unwrap();
    let elapsed = started.elapsed();

    // The restart compiles the deployed component, which takes seconds, and then waits
    // START_LIMIT, as long as the deadline, for it to start: it outlasts the deadline of a request
    // admitted once it has begun. A request waiting for the restart's end would fail later, as
    // `InvalidComponent`; five seconds is far more than the supervisor takes to act.
    assert_eq!(ended, Err(UnitError::DeadlineExceeded));
    assert!(
        elapsed >= UNIT_DEADLINE && elapsed < UNIT_DEADLINE + Duration::from_secs(5),
        "ended after {elapsed:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_capture_of_a_unit_that_restarts_gives_up_in_time_and_lets_another_run() {
    let (units, restarting) = restarting_forever().await;
    let healthy = install(&units, "healthy", &component("stateful"))
        .await
        .unwrap_or_else(|error| panic!("loading the stateful guest: {error}"));

    // Nobody takes the order while the unit restarts, which lasts a compile and START_LIMIT. The
    // capture gives up at its patience; three seconds is far more than it takes to.
    let patience = Duration::from_secs(2);
    let started = Instant::now();
    let refused = units.capture(restarting, patience).await;
    let waited = started.elapsed();
    assert_eq!(refused.unwrap_err(), CaptureError::Busy);
    assert!(
        waited >= patience && waited < patience + Duration::from_secs(3),
        "gave up after {waited:?}"
    );

    // The machine's one capture is free from then, not from the end of the restart, which is
    // still more than ten seconds away.
    units
        .capture(healthy, Duration::from_secs(10))
        .await
        .unwrap_or_else(|error| panic!("capturing the healthy unit: {error}"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unload_ends_a_restart_that_is_starting() {
    let (units, unit) = restarting_forever().await;
    let waiting = asking(&units);
    // Long enough to compile the deployed component, so that the new instance is starting.
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert!(!waiting.is_finished(), "answered before the unload");

    let unloading = Instant::now();
    units.unload(unit);
    let ended = waiting.await.unwrap();
    let waited = unloading.elapsed();

    assert_eq!(ended, Err(UnitError::Gone));
    assert!(waited < Duration::from_secs(1), "ended after {waited:?}");
}
