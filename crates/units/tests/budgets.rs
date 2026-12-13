//! What one unit may take of the machine: memory, resources of the host and places. Every test
//! goes through `Units`.

mod guests;

use std::sync::Arc;
use std::time::Duration;

use big_iron_units::{
    Restart, RestartReason, STATEFUL_TURNS, Turn, UNIT_CONCURRENCY, UnitError, UnitId, Units,
};
use bytes::Bytes;
use http_body_util::Full;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::task::{JoinHandle, JoinSet};

use guests::{component, get, install, send, text};

const APP: &str = "app";
const HELLO: &str = "hello";
const MISBEHAVE: &str = "misbehave";

/// Units with each guest of `apps` installed, given as the app's name and the guest's, and the
/// ids of their units, in the same order.
async fn units_with(apps: &[(&str, &str)]) -> (Units, Vec<UnitId>) {
    let units = Units::start().unwrap_or_else(|error| panic!("starting units: {error}"));
    let mut ids = Vec::new();
    for (app, guest) in apps {
        let id = install(&units, app, &component(guest))
            .await
            .unwrap_or_else(|error| panic!("loading {guest}: {error}"));
        ids.push(id);
    }

    (units, ids)
}

/// A unit of the guest called `name` under [`APP`], and its restarts.
async fn unit_of(name: &str) -> (Units, UnboundedReceiver<(UnitId, Restart)>) {
    let (units, _) = units_with(&[(APP, name)]).await;
    let restarts = units.restarts();
    (units, restarts)
}

/// Sends a `GET` for `path` to [`APP`] and reads the answer, or says why there is none.
async fn ask(units: &Units, path: &str) -> Result<String, UnitError> {
    let response = send(units, APP, get(path)).await?;
    Ok(text(response.into_body()).await)
}

/// Requires that `ended` was a trap, and that the unit restarted for `reason`.
async fn assert_restarted(
    ended: Result<String, UnitError>,
    restarts: &mut UnboundedReceiver<(UnitId, Restart)>,
    reason: RestartReason,
) -> String {
    assert!(matches!(ended, Err(UnitError::Trapped(_))), "{ended:?}");
    let (_, restart) = restarts
        .recv()
        .await
        .unwrap_or_else(|| panic!("no restart was reported"));
    assert_eq!(restart.reason, reason, "{restart:?}");
    restart.detail
}

#[tokio::test]
async fn a_unit_that_keeps_creating_header_maps_is_restarted_without_them() {
    let (units, mut restarts) = unit_of("stateful").await;
    assert_eq!(ask(&units, "/").await.unwrap(), "counter=1\n");
    assert_eq!(
        ask(&units, "/hoard?fields=100").await.unwrap(),
        "held=100\n"
    );
    assert_eq!(
        ask(&units, "/hoard?fields=100").await.unwrap(),
        "held=200\n"
    );

    let refused = ask(&units, "/hoard?fields=100").await;
    assert_restarted(refused, &mut restarts, RestartReason::Trapped).await;

    assert_eq!(
        ask(&units, "/hoard?fields=100").await.unwrap(),
        "held=100\n"
    );
    assert_eq!(ask(&units, "/").await.unwrap(), "counter=1\n");
}

#[tokio::test]
async fn a_unit_that_leaves_no_room_for_a_request_is_restarted_by_the_next_one() {
    let (units, mut restarts) = unit_of("stateful").await;
    // Exactly as many as the host holds, taken after the answer, so that no guest code runs into
    // the limit: the next request is what does not fit.
    let answered = ask(&units, "/hoard?fields=256&later=100").await;
    assert_eq!(answered.unwrap(), "hoarding\n");
    tokio::time::sleep(Duration::from_millis(500)).await;

    let refused = ask(&units, "/").await;
    let detail = assert_restarted(refused, &mut restarts, RestartReason::Trapped).await;
    assert!(detail.contains("host resources"), "{detail}");

    assert_eq!(ask(&units, "/").await.unwrap(), "counter=1\n");
}

#[tokio::test]
async fn a_full_header_map_refuses_more_and_the_unit_keeps_its_state() {
    let (units, mut restarts) = unit_of("stateful").await;
    assert_eq!(ask(&units, "/").await.unwrap(), "counter=1\n");
    assert_eq!(ask(&units, "/pin").await.unwrap(), "pinned\n");

    let mut padded = 0;
    let refused = loop {
        let answer = ask(&units, "/pad?kib=8").await.unwrap();
        if answer != "padded\n" {
            break answer;
        }

        padded += 1;
        assert!(padded < 16, "the map took {padded} times 8 KiB");
    };
    assert!(refused.starts_with("refused:"), "{refused}");
    // Three times 8 KiB, with the names and what each value costs, fit in 32 KiB.
    assert_eq!(padded, 3);
    assert_eq!(ask(&units, "/pad?kib=8").await.unwrap(), refused);
    assert_eq!(ask(&units, "/").await.unwrap(), "counter=2\n");
    assert!(restarts.try_recv().is_err(), "the unit restarted");

    // More in one call than a guest may hand the host.
    let passed = ask(&units, "/pad?kib=200").await;
    assert_restarted(passed, &mut restarts, RestartReason::Trapped).await;
}

#[tokio::test]
async fn a_unit_that_keeps_creating_streams_is_restarted_without_them() {
    let (units, mut restarts) = unit_of("stateful").await;
    assert_eq!(ask(&units, "/streams?n=1000").await.unwrap(), "opened\n");

    let refused = ask(&units, "/streams?n=20000").await;
    assert_restarted(refused, &mut restarts, RestartReason::Trapped).await;

    assert_eq!(ask(&units, "/streams?n=1000").await.unwrap(), "opened\n");
}

/// A `POST` for `path` to [`APP`] with a body of 64 KiB.
async fn upload(units: &Units, path: &str) -> Result<String, UnitError> {
    let body = Full::new(Bytes::from(vec![b'x'; 64 * 1024]));
    let request = hyper::Request::post(format!("http://unit.test{path}"))
        .body(body)
        .unwrap_or_else(|error| panic!("a request for {path}: {error}"));
    let response = send(units, APP, request).await?;
    Ok(text(response.into_body()).await)
}

/// Bodies of requests a unit may have alive at once: four for each turn.
const BODIES: usize = 4 * STATEFUL_TURNS;

#[tokio::test]
async fn a_unit_that_keeps_the_bodies_of_its_requests_is_restarted() {
    let (units, mut restarts) = unit_of("stateful").await;
    assert_eq!(ask(&units, "/").await.unwrap(), "counter=1\n");

    // The request for `/` has dropped its body, so there is room for all of these.
    for kept in 0..BODIES {
        let answer = upload(&units, "/keep").await;
        assert_eq!(answer.as_deref(), Ok("first=true\n"), "after {kept}");
    }

    let refused = upload(&units, "/keep").await;
    let detail = assert_restarted(refused, &mut restarts, RestartReason::Trapped).await;
    assert!(detail.contains("bodies"), "{detail}");

    assert_eq!(ask(&units, "/").await.unwrap(), "counter=1\n");
    assert_eq!(upload(&units, "/keep").await.unwrap(), "first=true\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_unit_with_many_concurrent_requests_with_bodies_is_not_restarted() {
    let (units, mut restarts) = unit_of("stateful").await;
    let units = Arc::new(units);
    let mut requests = JoinSet::new();
    for _ in 0..2 * BODIES {
        // Read whole, read in part and echoed, each many times over the turns.
        for path in ["/read", "/first", "/echo"] {
            let units = Arc::clone(&units);
            requests.spawn(async move { upload(&units, path).await.map(drop) });
        }
    }

    for answer in requests.join_all().await {
        assert_eq!(answer, Ok(()));
    }

    assert!(restarts.try_recv().is_err(), "the unit restarted");
}

#[tokio::test]
async fn a_growth_over_the_cap_ends_a_guest_that_would_have_carried_on() {
    let (units, mut restarts) = unit_of("stateful").await;
    assert_eq!(ask(&units, "/").await.unwrap(), "counter=1\n");

    // More than the 1,024 pages of the cap.
    let grown = ask(&units, "/try-grow?pages=1100").await;
    assert_restarted(grown, &mut restarts, RestartReason::OutOfMemory).await;

    assert_eq!(ask(&units, "/").await.unwrap(), "counter=1\n");
}

#[tokio::test]
async fn a_trap_after_memory_pressure_is_a_trap() {
    // The memory of this guest declares a 16 MiB maximum, past which the guest is refused and
    // carries on.
    let (units, mut restarts) = unit_of("bounded").await;
    assert_eq!(
        ask(&units, "/try-grow?pages=512").await.unwrap(),
        "refused\n"
    );
    assert_eq!(ask(&units, "/grow?mib=8").await.unwrap(), "held=8\n");

    let trapped = ask(&units, "/trap").await;
    assert_restarted(trapped, &mut restarts, RestartReason::Trapped).await;

    // Nearly full under the cap of 64 MiB, then a crash of its own.
    let (units, mut restarts) = unit_of("stateful").await;
    assert_eq!(ask(&units, "/grow?mib=56").await.unwrap(), "held=56\n");
    let trapped = ask(&units, "/trap").await;
    assert_restarted(trapped, &mut restarts, RestartReason::Trapped).await;
}

/// The demo app and the misbehaving guest, each a stateless unit under its own name.
const STATELESS: [(&str, &str); 2] = [(HELLO, "hello"), (MISBEHAVE, "misbehave")];

/// Units of [`STATELESS`], the id of the demo app's, and every place taken by turns at the
/// misbehaving one.
async fn every_place_taken() -> (Arc<Units>, UnitId, Vec<Turn>) {
    let (units, ids) = units_with(&STATELESS).await;
    let units = Arc::new(units);
    let mut places = Vec::new();
    for _ in 0..UNIT_CONCURRENCY {
        let turn = units.admit(MISBEHAVE).await;
        places.push(turn.unwrap_or_else(|error| panic!("taking a place: {error}")));
    }

    (units, ids[0], places)
}

/// Sends `/` to `app` and reads the answer, after giving the request time to wait for what it
/// needs.
async fn waiting_at(units: &Arc<Units>, app: &'static str) -> JoinHandle<String> {
    let units = Arc::clone(units);
    let request = tokio::spawn(async move {
        let response = send(&units, app, get("/"))
            .await
            .unwrap_or_else(|error| panic!("{app} did not answer: {error}"));
        text(response.into_body()).await
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!request.is_finished(), "{app} answered at once");
    request
}

#[tokio::test(flavor = "multi_thread")]
async fn a_unit_whose_request_waits_for_a_place_is_captured() {
    let (units, hello, places) = every_place_taken().await;
    let waiting = waiting_at(&units, HELLO).await;

    let captured = units.capture(hello, Duration::from_secs(2)).await;
    assert!(captured.is_ok(), "{captured:?}");

    // The places come free, and the request waits for the frozen unit.
    drop(places);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiting.is_finished(), "a frozen unit answered");
    units.resume(hello).await.unwrap();
    assert_eq!(waiting.await.unwrap(), "hello from big iron\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_frozen_unit_with_requests_waiting_holds_no_place() {
    let (units, ids) = units_with(&STATELESS).await;
    let (units, hello) = (Arc::new(units), ids[0]);
    units.capture(hello, Duration::from_secs(2)).await.unwrap();
    // More requests than there are places.
    let mut waiting = Vec::new();
    for _ in 0..=UNIT_CONCURRENCY {
        waiting.push(waiting_at(&units, HELLO).await);
    }

    let asked = send(&units, MISBEHAVE, get("/"));
    let answered = tokio::time::timeout(Duration::from_secs(2), asked)
        .await
        .expect("an answer while another unit is frozen");
    assert_eq!(text(answered.unwrap().into_body()).await, "misbehave\n");

    units.resume(hello).await.unwrap();
    for request in waiting {
        assert_eq!(request.await.unwrap(), "hello from big iron\n");
    }
}
