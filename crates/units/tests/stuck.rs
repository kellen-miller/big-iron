//! A stateful unit with a request that waits forever, or computes forever, cannot cancel it. The
//! caller is failed at the deadline, and the unit is restarted a grace period later. A response
//! body nobody reads is not such a request: the unit ends it itself at the deadline. These tests
//! wait for real: the timers they exercise are the ones a paused test clock would fake.

mod guests;

use std::sync::Arc;
use std::time::Duration;

use big_iron_units::{RestartReason, STUCK_GRACE, UNIT_DEADLINE, UnitError, Units};
use bytes::Bytes;
use http_body_util::BodyExt;
use tokio::time::Instant;

use guests::{component, get, send, text};

const HANGS: &str = "hangs";
const SPINS: &str = "spins";
const BIG: &str = "big";
const MIB: usize = 1024 * 1024;

/// Sends `path` to `app`, which never answers, and returns how it ended and when.
async fn stuck_request(units: &Units, app: &str, path: &str) -> (Result<(), UnitError>, Duration) {
    let started = Instant::now();
    let ended = send(units, app, get(path)).await.map(|_| ());
    (ended, started.elapsed())
}

/// Sends `/` to `app` and reads the answer.
async fn ask(units: &Units, app: &str) -> String {
    let response = send(units, app, get("/"))
        .await
        .unwrap_or_else(|error| panic!("{app} did not answer: {error}"));
    text(response.into_body()).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_that_wait_forever_or_compute_forever_get_their_unit_restarted() {
    let units = Arc::new(Units::start().unwrap());
    units.load(HANGS, &component("stateful")).await.unwrap();
    units.load(SPINS, &component("stateful")).await.unwrap();
    let mut restarts = units.restarts();
    assert_eq!(ask(&units, HANGS).await, "counter=1\n");
    assert_eq!(ask(&units, SPINS).await, "counter=1\n");

    // Both cases at once, so the suite waits for the minute only once.
    let started = Instant::now();
    let ((hung, hung_after), (spun, spun_after)) = tokio::join!(
        stuck_request(&units, HANGS, "/hang"),
        stuck_request(&units, SPINS, "/spin"),
    );
    for (app, ended, after) in [(HANGS, hung, hung_after), (SPINS, spun, spun_after)] {
        assert_eq!(
            ended,
            Err(UnitError::DeadlineExceeded),
            "{app} after {after:?}"
        );
        assert!(
            (29..=35).contains(&after.as_secs()),
            "the deadline came after {after:?}"
        );
    }

    // Thirty seconds later, with the requests still running, each unit is replaced.
    let mut stuck = Vec::new();
    for _ in 0..2 {
        let (app, restart) = restarts.recv().await.unwrap();
        assert_eq!(restart.reason, RestartReason::Stuck, "{app}: {restart:?}");
        stuck.push(app);
    }

    let elapsed = started.elapsed();
    assert!(
        (59..=75).contains(&elapsed.as_secs()),
        "the units were restarted after {elapsed:?}"
    );
    stuck.sort();
    assert_eq!(stuck, [HANGS, SPINS]);

    // The new instances count from the start.
    assert_eq!(ask(&units, HANGS).await, "counter=1\n");
    assert_eq!(ask(&units, SPINS).await, "counter=1\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_caller_that_stops_reading_a_big_body_cannot_get_its_unit_restarted() {
    let units = Units::start().unwrap();
    units.load(BIG, &component("stateful")).await.unwrap();
    let mut restarts = units.restarts();
    assert_eq!(ask(&units, BIG).await, "counter=1\n");

    // The head comes at once. The body is larger than the buffers between guest and caller, and
    // the caller never reads it.
    let response = send(&units, BIG, get("/big?mib=4")).await.unwrap();
    let mut body = response.into_body();

    // Past the deadline and the grace period, the unit has ended the guest's write instead of
    // waiting for it.
    tokio::time::sleep(UNIT_DEADLINE + STUCK_GRACE + Duration::from_secs(10)).await;
    assert!(
        restarts.try_recv().is_err(),
        "the unit was restarted for a body nobody read"
    );
    assert_eq!(ask(&units, BIG).await, "counter=2\n");

    // Reading on finds the deadline, not the rest of the body.
    let mut read = 0;
    let ended = loop {
        match body.frame().await {
            Some(Ok(frame)) => read += frame.data_ref().map_or(0, Bytes::len),
            Some(Err(error)) => break Ok(error),
            None => break Err(read),
        }
    };
    assert_eq!(ended, Ok(UnitError::DeadlineExceeded));
    assert!(read < 4 * MIB, "the whole body was read");
}
