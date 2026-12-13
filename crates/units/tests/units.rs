//! Loading components and answering requests, including requests to guests that misbehave.

mod guests;

use std::sync::Arc;
use std::time::Duration;

use big_iron_units::{UnitError, UnitKind, Units};
use bytes::Bytes;
use http_body_util::channel::Channel;
use http_body_util::{BodyExt, Empty};
use hyper::StatusCode;
use sha2::{Digest, Sha256};
use tokio::time::Instant;

use guests::{component, get, install, send, text};

const HELLO: &str = "hello";
const MISBEHAVE: &str = "misbehave";

#[tokio::test]
async fn the_demo_app_answers() {
    let units = Units::start().unwrap();
    let unit = units.load(&component("hello")).await.unwrap();
    assert_eq!(unit.kind(), UnitKind::Stateless);
    // Nothing reaches a unit until it is installed.
    let answer = send(&units, HELLO, get("/")).await.map(|_| ());
    assert_eq!(answer, Err(UnitError::NotLoaded));
    units.install(HELLO, unit);

    let response = send(&units, HELLO, get("/")).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(text(response.into_body()).await, "hello from big iron\n");

    let response = send(&units, HELLO, get("/echo?abc")).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(text(response.into_body()).await, "abc");

    let response = send(&units, HELLO, get("/missing")).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread")]
async fn twenty_requests_in_parallel_all_succeed() {
    let units = Arc::new(Units::start().unwrap());
    install(&units, HELLO, &component("hello")).await.unwrap();

    let requests: Vec<_> = (0..20)
        .map(|_| {
            let units = Arc::clone(&units);
            tokio::spawn(async move {
                let response = send(&units, HELLO, get("/")).await?;
                Ok::<_, UnitError>(text(response.into_body()).await)
            })
        })
        .collect();
    for request in requests {
        assert_eq!(request.await.unwrap().unwrap(), "hello from big iron\n");
    }
}

#[tokio::test]
async fn unknown_apps_and_invalid_components_are_refused() {
    let units = Units::start().unwrap();

    let answer = send(&units, "nobody", get("/")).await.map(|_| ());
    assert_eq!(answer, Err(UnitError::NotLoaded));

    let loaded = units.load(b"not a component").await;
    assert!(
        matches!(loaded, Err(UnitError::InvalidComponent(_))),
        "{loaded:?}"
    );

    // A valid component that exports no handler is neither kind of unit.
    let empty = units.load(b"\0asm\x0d\0\x01\0").await;
    assert!(
        matches!(empty, Err(UnitError::InvalidComponent(_))),
        "{empty:?}"
    );
}

#[tokio::test]
async fn units_of_two_registries_have_different_ids() {
    let hello = component("hello");
    let (one, other) = (Units::start().unwrap(), Units::start().unwrap());

    let first = one.load(&hello).await.unwrap();
    let second = other.load(&hello).await.unwrap();

    assert_ne!(first.id(), second.id());
    // So a unit of one, installed in the other, is not taken for that one's own.
    let (first_id, second_id) = (first.id(), second.id());
    other.install("one", first);
    other.install("other", second);
    other.unload(second_id);
    assert!(other.loaded("one", &Sha256::digest(&hello).into()));
    other.unload(first_id);
    assert!(!other.loaded("one", &Sha256::digest(&hello).into()));
}

#[tokio::test]
async fn loaded_compares_digests() {
    let units = Units::start().unwrap();
    let first = install(&units, HELLO, &component("hello")).await.unwrap();
    let hello: [u8; 32] = Sha256::digest(component("hello")).into();
    let misbehave: [u8; 32] = Sha256::digest(component("misbehave")).into();

    assert!(units.loaded(HELLO, &hello));
    assert!(!units.loaded(HELLO, &misbehave));
    assert!(!units.loaded(MISBEHAVE, &hello));

    // Installing another unit under the same name replaces the first, and unloading the first
    // afterwards leaves the one that replaced it.
    let second = install(&units, HELLO, &component("misbehave"))
        .await
        .unwrap();
    assert_ne!(first, second);
    assert!(units.loaded(HELLO, &misbehave));
    assert!(!units.loaded(HELLO, &hello));
    units.unload(first);
    let response = send(&units, HELLO, get("/")).await.unwrap();
    assert_eq!(text(response.into_body()).await, "misbehave\n");

    units.unload(second);
    assert!(!units.loaded(HELLO, &misbehave));
    let answer = send(&units, HELLO, get("/")).await.map(|_| ());
    assert_eq!(answer, Err(UnitError::NotLoaded));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spinning_guest_misses_its_deadline_and_others_still_answer() {
    let units = Arc::new(Units::start().unwrap());
    install(&units, HELLO, &component("hello")).await.unwrap();
    install(&units, MISBEHAVE, &component("misbehave"))
        .await
        .unwrap();

    let started = Instant::now();
    let spinning = tokio::spawn({
        let units = Arc::clone(&units);
        async move { send(&units, MISBEHAVE, get("/spin")).await.map(|_| ()) }
    });
    tokio::time::sleep(Duration::from_secs(1)).await;

    let asked = Instant::now();
    let response = send(&units, HELLO, get("/")).await.unwrap();
    assert_eq!(text(response.into_body()).await, "hello from big iron\n");
    let answered = asked.elapsed();
    assert!(
        answered < Duration::from_secs(1),
        "answered in {answered:?}"
    );

    let spun = spinning.await.unwrap();
    let elapsed = started.elapsed();
    assert_eq!(spun, Err(UnitError::DeadlineExceeded));
    assert!(
        (25..=45).contains(&elapsed.as_secs()),
        "ended after {elapsed:?}"
    );
}

#[tokio::test]
async fn a_guest_that_grows_too_far_traps_and_the_next_request_succeeds() {
    let units = Units::start().unwrap();
    install(&units, MISBEHAVE, &component("misbehave"))
        .await
        .unwrap();

    let grown = send(&units, MISBEHAVE, get("/grow")).await.map(|_| ());
    assert!(matches!(grown, Err(UnitError::Trapped(_))), "{grown:?}");

    let response = send(&units, MISBEHAVE, get("/")).await.unwrap();
    assert_eq!(text(response.into_body()).await, "misbehave\n");
}

#[tokio::test]
async fn a_body_cut_off_by_a_crash_ends_with_an_error() {
    let units = Units::start().unwrap();
    install(&units, MISBEHAVE, &component("misbehave"))
        .await
        .unwrap();

    let response = send(&units, MISBEHAVE, get("/cut")).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let mut body = response.into_body();
    let mut received = Vec::new();
    let ending = loop {
        match body.frame().await {
            Some(Ok(frame)) => received.extend_from_slice(&frame.into_data().unwrap_or_default()),
            Some(Err(error)) => break Some(error),
            None => break None,
        }
    };
    assert_eq!(received, b"partial\n");
    assert!(matches!(ending, Some(UnitError::Trapped(_))), "{ending:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guest_reads_a_body_sent_in_chunks() {
    let units = Units::start().unwrap();
    install(&units, MISBEHAVE, &component("misbehave"))
        .await
        .unwrap();

    let (mut sender, body) = Channel::<Bytes>::new(4);
    let sending = tokio::spawn(async move {
        for _ in 0..48 {
            sender
                .send_data(Bytes::from(vec![7; 64 * 1024]))
                .await
                .unwrap();
        }
    });
    let request = hyper::Request::post("http://unit.test/count")
        .body(body)
        .unwrap();

    let response = send(&units, MISBEHAVE, request).await.unwrap();
    assert_eq!(text(response.into_body()).await, "3145728");
    sending.await.unwrap();
}

#[tokio::test]
async fn a_guest_sees_the_request_headers() {
    let units = Units::start().unwrap();
    install(&units, MISBEHAVE, &component("misbehave"))
        .await
        .unwrap();

    let request = hyper::Request::get("http://unit.test/headers")
        .header("x-carried", "yes")
        .body(Empty::<Bytes>::new())
        .unwrap();
    let response = send(&units, MISBEHAVE, request).await.unwrap();
    let names = text(response.into_body()).await;
    assert!(names.lines().any(|name| name == "x-carried"), "{names}");
}

#[tokio::test]
async fn a_unit_cannot_call_out() {
    let units = Units::start().unwrap();
    install(&units, MISBEHAVE, &component("misbehave"))
        .await
        .unwrap();

    let answer = tokio::time::timeout(Duration::from_secs(5), async {
        let response = send(&units, MISBEHAVE, get("/fetch")).await.unwrap();
        text(response.into_body()).await
    })
    .await
    .expect("an answer within five seconds");
    assert_eq!(answer, "refused\n");
}
