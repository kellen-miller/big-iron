//! A stateful unit with a request that waits forever, or computes forever, cannot cancel it. The
//! caller is failed at the deadline, and the unit is restarted a grace period later. These tests
//! wait for real: the timers they exercise are the ones a paused test clock would fake.

mod guests;

use std::sync::Arc;
use std::time::Duration;

use big_iron_units::{RestartReason, UnitError, Units};
use tokio::time::Instant;

use guests::{component, get, send, text};

const HANGS: &str = "hangs";
const SPINS: &str = "spins";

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
