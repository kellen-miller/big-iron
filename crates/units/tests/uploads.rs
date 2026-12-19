//! A guest that sends a body with a call: it gets its answer whether the callee reads the body or
//! answers without reading it, and the request gives its turn back. Each guest posts 1 MiB, far
//! more than the host holds of a body nobody reads.

mod guests;

use std::sync::Arc;
use std::time::Duration;

use big_iron_units::{
    Caller, Outbound, OutboundRefusal, OutboundReply, Queue, STATEFUL_TURNS, UNIT_CONCURRENCY,
    UnitBody, Units,
};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::StatusCode;
use tokio::time::Instant;

use guests::{component, get, install, send, start_units, text};

/// The WASI 0.2 guest, which takes its answer only once it has sent its whole body.
const MISBEHAVE: &str = "misbehave";
/// The WASI 0.3 guest, which sends its body from a task of its own.
const STATEFUL: &str = "stateful";
/// How soon the guest reports its answer: well before its deadline.
const ANSWERED: Duration = Duration::from_secs(2);
/// How soon every turn is free once the guest has answered.
const GIVEN_BACK: Duration = Duration::from_secs(1);

/// The callee. Answers a call to `busy.internal` at once with 503, having dropped its body
/// unread, as a machine answers a call to an app that is busy; reads the whole body of a call to
/// `read.internal` first and answers with how many bytes it read.
struct Callee;

impl Outbound for Callee {
    fn call(&self, _from: &Caller, request: hyper::Request<UnitBody>) -> OutboundReply {
        let reads = request.uri().host() == Some("read.internal");
        let body = request.into_body();
        if !reads {
            drop(body);
            return Box::pin(async { Ok(answer(StatusCode::SERVICE_UNAVAILABLE, "busy\n")) });
        }

        Box::pin(async move {
            let read = body
                .collect()
                .await
                .map_err(|_| OutboundRefusal::Unreachable)?
                .to_bytes()
                .len();
            Ok(answer(StatusCode::OK, &format!("read={read}\n")))
        })
    }
}

fn answer(status: StatusCode, content: &str) -> hyper::Response<UnitBody> {
    let body = Full::new(Bytes::from(content.to_owned()))
        .map_err(|never| match never {})
        .boxed_unsync();
    let mut response = hyper::Response::new(body);
    *response.status_mut() = status;
    response
}

/// Units whose calls go to [`Callee`].
fn calling_callee() -> Units {
    Units::start(Arc::new(Callee)).unwrap_or_else(|error| panic!("starting units: {error}"))
}

/// Has `app` on `units`, with `turns` turns, upload to `host`, and requires its report to be
/// `expected` within [`ANSWERED`], and then every turn of `app` to be free within
/// [`GIVEN_BACK`].
async fn uploads(units: &Units, app: &str, turns: usize, host: &str, expected: &str) {
    install(units, app, &component(app))
        .await
        .unwrap_or_else(|error| panic!("loading {app}: {error}"));

    let path = format!("/upload/{host}/");
    let reported = tokio::time::timeout(ANSWERED, async {
        let answer = send(units, app, get(&path))
            .await
            .unwrap_or_else(|error| panic!("{app}: no answer: {error}"));
        text(answer.into_body()).await
    })
    .await;
    let reported = reported.unwrap_or_else(|_| panic!("{app}: no answer within {ANSWERED:?}"));
    assert_eq!(reported, expected, "{app}");

    // A turn is free once the guest's work on the request has ended, its upload with it.
    let deadline = Instant::now() + GIVEN_BACK;
    loop {
        let mut free = Vec::new();
        while let Ok(turn) = units.admit(app, Queue::OnlyWhileFrozen).await {
            free.push(turn);
        }

        if free.len() == turns {
            return;
        }

        assert!(
            Instant::now() < deadline,
            "{app}: {} of {turns} turns were free {GIVEN_BACK:?} after the answer",
            free.len()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wasi_0_2_guest_gets_an_answer_given_before_its_upload_was_read() {
    let units = calling_callee();
    let expected = "status=503 busy\n";
    uploads(
        &units,
        MISBEHAVE,
        UNIT_CONCURRENCY,
        "busy.internal",
        expected,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wasi_0_2_guest_gets_the_answer_of_a_callee_that_read_its_whole_upload() {
    let units = calling_callee();
    let expected = "status=200 read=1048576\n";
    uploads(
        &units,
        MISBEHAVE,
        UNIT_CONCURRENCY,
        "read.internal",
        expected,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wasi_0_3_guest_finishes_an_upload_answered_before_it_was_read() {
    let units = calling_callee();
    let expected = "status=503 busy\n";
    uploads(&units, STATEFUL, STATEFUL_TURNS, "busy.internal", expected).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wasi_0_3_guest_gets_the_answer_of_a_callee_that_read_its_whole_upload() {
    let units = calling_callee();
    let expected = "status=200 read=1048576\n";
    uploads(&units, STATEFUL, STATEFUL_TURNS, "read.internal", expected).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guest_whose_upload_is_refused_reports_the_refusal() {
    // The machine refuses the call without reading what the guest sends.
    let units = start_units();
    let expected = "error=ErrorCode::HttpRequestDenied\n";
    uploads(
        &units,
        MISBEHAVE,
        UNIT_CONCURRENCY,
        "nobody.internal",
        expected,
    )
    .await;
    uploads(
        &units,
        STATEFUL,
        STATEFUL_TURNS,
        "nobody.internal",
        expected,
    )
    .await;
}
