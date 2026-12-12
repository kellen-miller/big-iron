//! Stateful units: one instance that lives across requests, serves several at once and is replaced
//! when it crashes or runs out of memory.

mod guests;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use big_iron_units::{RestartReason, STATEFUL_TURNS, UnitError, UnitId, UnitKind, Units};
use bytes::Bytes;
use http_body_util::Empty;
use hyper::header::HOST;
use tokio::time::Instant;

use guests::{component, get, install, send, text};

const HELLO: &str = "hello";
const COUNTER: &str = "counter";
const STATEFUL: &str = "stateful";

/// Sends a `GET` for `path` to `app` and reads the answer.
async fn ask(units: &Units, app: &str, path: &str) -> String {
    let response = send(units, app, get(path))
        .await
        .unwrap_or_else(|error| panic!("{path} was not answered: {error}"));
    text(response.into_body()).await
}

/// Starts a unit of the stateful guest under `STATEFUL`, and says which unit it is.
async fn stateful_units() -> (Units, UnitId) {
    let units = Units::start().unwrap_or_else(|error| panic!("starting units: {error}"));
    let unit = units
        .load(&component("stateful"))
        .await
        .unwrap_or_else(|error| panic!("loading the stateful guest: {error}"));
    assert_eq!(unit.kind(), UnitKind::Stateful);
    let id = unit.id();
    units.install(STATEFUL, unit);
    (units, id)
}

#[tokio::test]
async fn a_stateful_unit_counts_across_requests_and_a_stateless_one_does_not() {
    let units = Units::start().unwrap();
    let hello = units.load(&component("hello")).await.unwrap();
    assert_eq!(hello.kind(), UnitKind::Stateless);
    units.install(HELLO, hello);
    let counter = units.load(&component("counter")).await.unwrap();
    assert_eq!(counter.kind(), UnitKind::Stateful);
    units.install(COUNTER, counter);

    for count in 1..=3 {
        assert_eq!(
            ask(&units, COUNTER, "/").await,
            format!("counter={count}\n")
        );
        assert_eq!(ask(&units, HELLO, "/").await, "hello from big iron\n");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_requests_share_one_instance() {
    let units = Arc::new(Units::start().unwrap());
    install(&units, COUNTER, &component("counter"))
        .await
        .unwrap();

    let started = Instant::now();
    let requests: Vec<_> = (0..8)
        .map(|_| {
            let units = Arc::clone(&units);
            tokio::spawn(async move { ask(&units, COUNTER, "/slow?ms=300").await })
        })
        .collect();
    let mut counts = Vec::new();
    for request in requests {
        counts.push(request.await.unwrap());
    }

    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(1200),
        "eight requests of 300 ms took {elapsed:?}"
    );
    counts.sort();
    let expected: Vec<String> = (1..=8).map(|count| format!("counter={count}\n")).collect();
    assert_eq!(counts, expected);
    assert_eq!(ask(&units, COUNTER, "/").await, "counter=9\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_trap_fails_the_requests_in_flight_and_the_next_request_finds_a_fresh_unit() {
    let (units, unit) = stateful_units().await;
    let units = Arc::new(units);
    let mut restarts = units.restarts();
    assert_eq!(ask(&units, STATEFUL, "/").await, "counter=1\n");
    assert_eq!(ask(&units, STATEFUL, "/").await, "counter=2\n");

    let waiting: Vec<_> = (0..3)
        .map(|_| {
            let units = Arc::clone(&units);
            tokio::spawn(async move {
                send(&units, STATEFUL, get("/late?ms=3000"))
                    .await
                    .map(|_| ())
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let trapped = send(&units, STATEFUL, get("/trap?ms=100"))
        .await
        .map(|_| ());
    assert!(matches!(trapped, Err(UnitError::Trapped(_))), "{trapped:?}");
    for request in waiting {
        let failed = request.await.unwrap();
        assert!(matches!(failed, Err(UnitError::Trapped(_))), "{failed:?}");
    }

    let asked = SystemTime::now();
    let (restarted, restart) = restarts.recv().await.unwrap();
    assert_eq!(restarted, unit);
    assert_eq!(restart.reason, RestartReason::Trapped);
    assert!(restart.at <= asked, "{restart:?}");
    assert_eq!(ask(&units, STATEFUL, "/").await, "counter=1\n");
}

#[tokio::test]
async fn growing_past_the_memory_limit_restarts_the_unit() {
    let (units, unit) = stateful_units().await;
    let mut restarts = units.restarts();
    assert_eq!(ask(&units, STATEFUL, "/").await, "counter=1\n");

    // Just under the 64 MiB the unit may hold, then past it.
    assert_eq!(ask(&units, STATEFUL, "/grow?mib=56").await, "held=56\n");
    let past = send(&units, STATEFUL, get("/grow?mib=16"))
        .await
        .map(|_| ());
    assert!(matches!(past, Err(UnitError::Trapped(_))), "{past:?}");

    let (restarted, restart) = restarts.recv().await.unwrap();
    assert_eq!(restarted, unit);
    assert_eq!(restart.reason, RestartReason::OutOfMemory);
    assert_eq!(ask(&units, STATEFUL, "/").await, "counter=1\n");
}

#[tokio::test]
async fn a_handle_held_in_a_static_still_works_on_a_later_request() {
    let (units, _) = stateful_units().await;

    assert_eq!(ask(&units, STATEFUL, "/pin").await, "pinned\n");
    assert_eq!(ask(&units, STATEFUL, "/usepin").await, "pinned, 1 value\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn work_that_outlives_its_caller_keeps_its_turn_and_changes_the_count() {
    let units = Arc::new(stateful_units().await.0);

    // Every turn goes to a caller that gives up after 100 ms, while the guest takes 500 ms.
    let callers: Vec<_> = (0..STATEFUL_TURNS)
        .map(|_| {
            let units = Arc::clone(&units);
            tokio::spawn(async move {
                let call = send(&units, STATEFUL, get("/late?ms=500"));
                tokio::time::timeout(Duration::from_millis(100), call)
                    .await
                    .is_err()
            })
        })
        .collect();
    for caller in callers {
        assert!(caller.await.unwrap(), "a caller got an answer");
    }

    // The turns are still taken, for the guest's work is: the next request gets one only when the
    // work ends.
    let waiting = Instant::now();
    assert!(units.admit(STATEFUL).await.is_ok());
    let waited = waiting.elapsed();
    assert!(
        waited > Duration::from_millis(250),
        "a turn came after {waited:?}, while the guest's work was running"
    );

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        ask(&units, STATEFUL, "/peek").await,
        format!("counter={STATEFUL_TURNS}\n")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invalid_request_gets_its_own_error_every_time() {
    let (units, _) = stateful_units().await;
    for attempt in 0..200 {
        // Two `Host` headers: the request is refused before it reaches the guest.
        let request = hyper::Request::get("http://unit.test/")
            .header(HOST, "unit.test")
            .header(HOST, "other.test")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let refused = send(&units, STATEFUL, request).await.map(|_| ());
        assert!(
            matches!(refused, Err(UnitError::InvalidRequest(_))),
            "attempt {attempt}: {refused:?}"
        );
    }

    assert_eq!(ask(&units, STATEFUL, "/").await, "counter=1\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn admit_for_a_unit_unloaded_while_waiting_is_gone() {
    let units = Arc::new(Units::start().unwrap());
    let counter = install(&units, COUNTER, &component("counter"))
        .await
        .unwrap();
    let slow = hold_every_turn(&units, "/slow?ms=1500");
    tokio::time::sleep(Duration::from_millis(200)).await;

    let waiting = tokio::spawn({
        let units = Arc::clone(&units);
        async move { units.admit(COUNTER).await.map(|_| ()) }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    units.unload(counter);

    assert_eq!(waiting.await.unwrap(), Err(UnitError::Gone));
    // Requests in flight finish.
    for request in slow {
        assert!(request.await.unwrap().starts_with("counter="));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn admit_behind_a_full_unit_gets_its_turn_when_one_request_ends() {
    let units = Arc::new(Units::start().unwrap());
    install(&units, COUNTER, &component("counter"))
        .await
        .unwrap();
    let slow = hold_every_turn(&units, "/slow?ms=500");
    tokio::time::sleep(Duration::from_millis(100)).await;

    let waiting = Instant::now();
    let turn = units.admit(COUNTER).await.unwrap();
    let waited = waiting.elapsed();
    assert!(
        waited > Duration::from_millis(200) && waited < Duration::from_secs(3),
        "the turn came after {waited:?}"
    );

    let response = turn.handle(get("/")).await.unwrap();
    assert!(text(response.into_body()).await.starts_with("counter="));
    for request in slow {
        request.await.unwrap();
    }
}

/// Starts [`STATEFUL_TURNS`] requests for `path` at the counter, which together take every turn.
fn hold_every_turn(units: &Arc<Units>, path: &'static str) -> Vec<tokio::task::JoinHandle<String>> {
    (0..STATEFUL_TURNS)
        .map(|_| {
            let units = Arc::clone(units);
            tokio::spawn(async move { ask(&units, COUNTER, path).await })
        })
        .collect()
}
