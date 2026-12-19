//! A stateful unit with a request that waits forever, or computes forever, cannot cancel it, nor
//! work its guest goes on with after answering. The caller is failed at the deadline, and the
//! unit is restarted a grace period later. A response body nobody reads is not such a request:
//! the unit ends it itself at the deadline. Nor is a turn that was never used. These tests
//! wait for real: the timers they exercise are the ones a paused test clock would fake.

mod guests;

use std::sync::Arc;
use std::time::Duration;

use big_iron_units::{
    Queue, RestartReason, STATEFUL_TURNS, STUCK_GRACE, UNIT_DEADLINE, UnitError, Units,
};
use bytes::Bytes;
use http_body_util::BodyExt;
use tokio::time::Instant;

use guests::{component, get, install, send, start_units, text};

const HANGS: &str = "hangs";
const SPINS: &str = "spins";
const BIG: &str = "big";
const LINGERS: &str = "lingers";
const LATE: &str = "late";
const IDLE: &str = "idle";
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
    let units = Arc::new(start_units());
    let hangs = install(&units, HANGS, &component("stateful"))
        .await
        .unwrap();
    let spins = install(&units, SPINS, &component("stateful"))
        .await
        .unwrap();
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
        let (unit, restart) = restarts.recv().await.unwrap();
        assert_eq!(restart.reason, RestartReason::Stuck, "{unit}: {restart:?}");
        stuck.push(unit);
    }

    let elapsed = started.elapsed();
    assert!(
        (59..=75).contains(&elapsed.as_secs()),
        "the units were restarted after {elapsed:?}"
    );
    stuck.sort();
    let mut expected = [hangs, spins];
    expected.sort();
    assert_eq!(stuck, expected);

    // The new instances count from the start.
    assert_eq!(ask(&units, HANGS).await, "counter=1\n");
    assert_eq!(ask(&units, SPINS).await, "counter=1\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_guest_that_answers_and_never_finishes_holds_its_turns_until_it_is_restarted() {
    let units = start_units();
    let lingers = install(&units, LINGERS, &component("stateful"))
        .await
        .unwrap();
    let mut restarts = units.restarts();

    // Every turn goes to a request that is answered, with its whole body, and goes on forever.
    let started = Instant::now();
    for _ in 0..STATEFUL_TURNS {
        let response = send(&units, LINGERS, get("/linger")).await.unwrap();
        assert_eq!(text(response.into_body()).await, "answered\n");
    }

    let next = tokio::time::timeout(
        Duration::from_millis(500),
        units.admit(LINGERS, Queue::Wait),
    )
    .await;
    assert!(next.is_err(), "a request got a turn beside the work");

    let (unit, restart) = restarts.recv().await.unwrap();
    assert_eq!((unit, restart.reason), (lingers, RestartReason::Stuck));
    let elapsed = started.elapsed();
    assert!(
        (59..=75).contains(&elapsed.as_secs()),
        "the unit was restarted after {elapsed:?}"
    );
    assert_eq!(ask(&units, LINGERS).await, "counter=1\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_guest_that_answers_or_fails_after_the_deadline_is_not_heard() {
    let units = start_units();
    let late_unit = install(&units, LATE, &component("stateful")).await.unwrap();
    let after = (UNIT_DEADLINE + Duration::from_secs(1)).as_millis();

    // Each request reaches the guest, and then its caller looks away until the guest has
    // answered, after the deadline: with a response, or with an error.
    let mut handling = Vec::new();
    for path in [format!("/late?ms={after}"), format!("/fail?ms={after}")] {
        let mut handled = Box::pin(
            units
                .admit(LATE, Queue::Wait)
                .await
                .unwrap()
                .handle(get(&path)),
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut handled)
                .await
                .is_err()
        );
        handling.push(handled);
    }

    tokio::time::sleep(UNIT_DEADLINE + Duration::from_secs(3)).await;

    // While the callers still look away, no body keeps a request in flight: every turn is free
    // well before the grace period ends.
    units
        .capture(late_unit, Duration::from_secs(1))
        .await
        .unwrap();
    units.resume(late_unit).await.unwrap();
    // Both the deadline and the guest's answer have come by now, and the deadline came first.
    for handled in handling {
        assert_eq!(handled.await.map(|_| ()), Err(UnitError::DeadlineExceeded));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turns_never_used_are_failed_at_their_deadline_and_restart_nothing() {
    let units = start_units();
    install(&units, IDLE, &component("stateful")).await.unwrap();
    let mut restarts = units.restarts();
    assert_eq!(ask(&units, IDLE).await, "counter=1\n");

    // Every turn is given and none is used, so the driver has no job of any.
    let started = Instant::now();
    let mut unused = Vec::new();
    for _ in 0..STATEFUL_TURNS {
        unused.push(units.admit(IDLE, Queue::Wait).await.unwrap());
    }

    // A request that waits for a turn from 20 s on gets one at the deadline of the unused turns,
    // 30 s; turns kept past it would leave it waiting until its admission limit, at 45 s.
    tokio::time::sleep(UNIT_DEADLINE - Duration::from_secs(10)).await;
    let turn = units.admit(IDLE, Queue::Wait).await.unwrap();
    let freed = started.elapsed();
    assert!(
        (30..=35).contains(&freed.as_secs()),
        "a turn came after {freed:?}"
    );
    let response = turn.handle(get("/")).await.unwrap();
    assert_eq!(text(response.into_body()).await, "counter=2\n");

    // Ten seconds past the grace period, at which a request in the guest would have had the
    // unit restarted, nothing has; a turn used after its deadline fails.
    tokio::time::sleep_until(started + UNIT_DEADLINE + STUCK_GRACE + Duration::from_secs(10)).await;
    assert!(
        restarts.try_recv().is_err(),
        "the unit was restarted for turns it never had work of"
    );
    let late = unused.pop().unwrap().handle(get("/")).await.map(|_| ());
    assert_eq!(late, Err(UnitError::DeadlineExceeded));
    assert_eq!(ask(&units, IDLE).await, "counter=3\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_caller_that_stops_reading_a_big_body_cannot_get_its_unit_restarted() {
    let units = start_units();
    install(&units, BIG, &component("stateful")).await.unwrap();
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
