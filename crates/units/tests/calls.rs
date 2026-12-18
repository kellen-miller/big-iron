//! Calls units make: who the machine is told makes each, what a guest may not set on one, what a
//! guest sees when one is refused, how a call waits for a turn, and that a call goes with the
//! request that made it. Every test goes through `Units`, with an `Outbound` that records calls.

mod guests;

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use big_iron_units::{
    Caller, CaptureError, Outbound, OutboundRefusal, OutboundReply, Queue, STATEFUL_TURNS,
    UNIT_CONCURRENCY, UNIT_DEADLINE, UnitBody, UnitError, UnitId, Units,
};
use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Full};
use tokio::sync::{Barrier, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use guests::{component, get, install, send, start_units, text};

/// The WASI 0.3 guest, whose store serves every request at once.
const STATEFUL: &str = "stateful";
/// The WASI 0.2 guest, whose store serves one request.
const MISBEHAVE: &str = "misbehave";
/// How long the tests let a capture wait, or a request reach its call.
const PATIENCE: Duration = Duration::from_secs(10);
/// How soon a request that has ended, or whose caller has dropped it, gives back its turn and
/// gives up its calls. Neither happens at once: the guest's task lets go of them, just after.
const GIVEN_BACK: Duration = Duration::from_secs(1);
/// Every header the machine keeps to itself begins with this.
const INTERNAL_PREFIX: &str = "x-big-iron-";

/// A call as the outbound was handed it.
#[derive(Debug, Clone)]
struct Made {
    target: String,
    from: Caller,
    /// The headers it carried that begin `x-big-iron-`.
    internal: Vec<String>,
}

/// Records every call. Answers a call to `peer.internal` with `hops=<n>`, the hops its caller
/// was given, once `together` calls are waiting for their answers; never answers a call to
/// `hold.internal`, and tells `dropped` when it gives that up; and refuses every other call.
struct Record {
    made: watch::Sender<Vec<Made>>,
    together: Arc<Barrier>,
    dropped: Mutex<Option<oneshot::Sender<()>>>,
}

/// Tells its sender when it is dropped, with the call holding it.
struct Held(Option<oneshot::Sender<()>>);

impl Drop for Held {
    fn drop(&mut self) {
        if let Some(dropped) = self.0.take() {
            // Nobody may be listening any more, which is fine.
            let _told = dropped.send(());
        }
    }
}

impl Record {
    fn new(together: usize) -> Arc<Record> {
        Arc::new(Record {
            made: watch::Sender::new(Vec::new()),
            together: Arc::new(Barrier::new(together)),
            dropped: Mutex::new(None),
        })
    }

    fn made(&self) -> Vec<Made> {
        self.made.borrow().clone()
    }

    /// Waits until `count` calls have been made, at most [`PATIENCE`].
    async fn made_at_least(&self, count: usize) {
        let mut calls = self.made.subscribe();
        let enough = calls.wait_for(|made| made.len() >= count);
        let waited = tokio::time::timeout(PATIENCE, enough)
            .await
            .is_ok_and(|seen| seen.is_ok());
        assert!(
            waited,
            "{} of {count} calls were made: {:?}",
            self.made().len(),
            self.made()
        );
    }

    /// Hears when the next call to `hold.internal` is given up.
    fn when_dropped(&self) -> oneshot::Receiver<()> {
        let (sender, receiver) = oneshot::channel();
        *self.dropped.lock().unwrap_or_else(PoisonError::into_inner) = Some(sender);
        receiver
    }
}

impl Outbound for Record {
    fn call(&self, from: &Caller, request: hyper::Request<UnitBody>) -> OutboundReply {
        let internal = request
            .headers()
            .keys()
            .map(|name| name.as_str().to_owned())
            .filter(|name| name.starts_with(INTERNAL_PREFIX))
            .collect();
        self.made.send_modify(|made| {
            made.push(Made {
                target: request.uri().to_string(),
                from: from.clone(),
                internal,
            });
        });
        let host = request.uri().host().unwrap_or_default().to_owned();
        let together = Arc::clone(&self.together);
        let held = Held(
            self.dropped
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
        let hops = from.hops;
        Box::pin(async move {
            match host.as_str() {
                "peer.internal" => {
                    together.wait().await;
                    let body = Full::new(Bytes::from(format!("hops={hops}\n")))
                        .map_err(|never| match never {})
                        .boxed_unsync();
                    Ok(hyper::Response::new(body))
                }

                "hold.internal" => {
                    let _held = held;
                    std::future::pending().await
                }

                _ => Err(OutboundRefusal::Denied),
            }
        })
    }
}

/// Units whose calls go to `record`, with `app` installed under its own name, and its unit.
async fn recording(app: &str, record: &Arc<Record>) -> (Arc<Units>, UnitId) {
    let units = Units::start(Arc::clone(record) as Arc<dyn Outbound>)
        .unwrap_or_else(|error| panic!("starting units: {error}"));
    let unit = install(&units, app, &component(app))
        .await
        .unwrap_or_else(|error| panic!("loading {app}: {error}"));
    (Arc::new(units), unit)
}

/// Sends `path` to `app` as a request `hops` calls deep, and reads the answer.
fn asking(units: &Arc<Units>, app: &'static str, path: &str, hops: u32) -> JoinHandle<String> {
    let units = Arc::clone(units);
    let request = hyper::Request::get(format!("http://unit.test{path}"))
        .header("x-big-iron-hops", hops.to_string())
        .body(Empty::<Bytes>::new())
        .unwrap_or_else(|error| panic!("a request for {path}: {error}"));
    tokio::spawn(async move {
        let response = send(&units, app, request)
            .await
            .unwrap_or_else(|error| panic!("the call was not answered: {error}"));
        text(response.into_body()).await
    })
}

/// Requires `made` to come from `app`, one hop deeper than `hops`, with a deadline that is its
/// request's, which began between `before` and `after`, and without a header of the machine's.
fn made_by(made: &Made, app: &str, hops: u32, before: Instant, after: Instant) {
    assert_eq!(made.target, "http://peer.internal/x");
    assert_eq!(made.from.app, app);
    assert_eq!(made.from.hops, hops + 1);
    assert!(made.from.deadline >= before + UNIT_DEADLINE, "{made:?}");
    assert!(made.from.deadline <= after + UNIT_DEADLINE, "{made:?}");
    assert!(
        made.internal.is_empty(),
        "the guest set {:?}",
        made.internal
    );
}

/// Requires each of the `count` turns of `app` to come back within [`GIVEN_BACK`] of the requests
/// that held them having ended, waiting for them as a request from outside does, and then gives
/// them back.
async fn every_turn_given_back(units: &Units, app: &str, count: usize) {
    let deadline = Instant::now() + GIVEN_BACK;
    let mut turns = Vec::new();
    while turns.len() < count {
        let Ok(turn) = tokio::time::timeout_at(deadline, units.admit(app, Queue::Wait)).await
        else {
            panic!(
                "{app}: {} of {count} turns came back within {GIVEN_BACK:?}",
                turns.len()
            );
        };
        turns.push(turn.unwrap_or_else(|error| panic!("{app}: no turn: {error}")));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_requests_of_a_stateful_unit_each_make_their_own_calls() {
    // Neither call is answered until both wait, so both requests are in the store at once.
    let record = Record::new(2);
    let (units, _) = recording(STATEFUL, &record).await;

    let before = Instant::now();
    let shallow = asking(&units, STATEFUL, "/call/peer.internal/x", 3);
    let deep = asking(&units, STATEFUL, "/call/peer.internal/x", 5);
    assert_eq!(shallow.await.unwrap(), "status=200 hops=4\n");
    assert_eq!(deep.await.unwrap(), "status=200 hops=6\n");
    let after = Instant::now();

    let mut made = record.made();
    made.sort_by_key(|made| made.from.hops);
    assert_eq!(made.len(), 2);
    made_by(&made[0], STATEFUL, 3, before, after);
    made_by(&made[1], STATEFUL, 5, before, after);
}

#[tokio::test]
async fn a_stateless_unit_calls_as_the_request_it_serves() {
    let record = Record::new(1);
    let (units, _) = recording(MISBEHAVE, &record).await;

    let before = Instant::now();
    let answer = asking(&units, MISBEHAVE, "/call/peer.internal/x", 2);
    assert_eq!(answer.await.unwrap(), "status=200 hops=3\n");
    let after = Instant::now();

    let made = record.made();
    assert_eq!(made.len(), 1);
    made_by(&made[0], MISBEHAVE, 2, before, after);
}

#[tokio::test]
async fn a_refused_call_reaches_the_guest_as_an_error_it_reports() {
    for app in [STATEFUL, MISBEHAVE] {
        let (units, _) = recording(app, &Record::new(1)).await;
        let answer = asking(&units, app, "/call/nobody.internal/", 0);
        let answer = answer.await.unwrap();
        assert!(answer.contains("HttpRequestDenied"), "{app}: {answer}");
    }
}

#[tokio::test]
async fn a_request_without_hops_is_none_deep_and_one_with_bad_hops_is_refused() {
    let (units, _) = recording(STATEFUL, &Record::new(1)).await;
    let answer = send(&units, STATEFUL, get("/call/peer.internal/x"))
        .await
        .unwrap();
    assert_eq!(text(answer.into_body()).await, "status=200 hops=1\n");

    let units = start_units();
    install(&units, MISBEHAVE, &component(MISBEHAVE))
        .await
        .unwrap();
    let bad = hyper::Request::get("http://unit.test/")
        .header("x-big-iron-hops", "many")
        .body(Empty::<Bytes>::new())
        .unwrap();
    let refused = send(&units, MISBEHAVE, bad).await.map(|_| ());
    assert!(
        matches!(refused, Err(UnitError::InvalidRequest(_))),
        "{refused:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_queued_only_while_frozen_waits_out_the_freeze() {
    let (units, unit) = recording(STATEFUL, &Record::new(1)).await;
    assert_eq!(
        asking(&units, STATEFUL, "/", 0).await.unwrap(),
        "counter=1\n"
    );
    units.capture(unit, PATIENCE).await.unwrap();

    let waiting = {
        let units = Arc::clone(&units);
        tokio::spawn(async move {
            let turn = units.admit(STATEFUL, Queue::OnlyWhileFrozen).await?;
            turn.handle(get("/")).await
        })
    };
    // Nothing shows that the call waits rather than being on its way. The pause is time in which
    // a turn the frozen unit gave would have been used: a late machine can make the check below
    // miss such a turn, never fail when there was none.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished(), "a frozen unit gave a turn");

    units.resume(unit).await.unwrap();
    let answer = waiting.await.unwrap().unwrap();
    assert_eq!(text(answer.into_body()).await, "counter=2\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_queued_only_while_frozen_is_refused_when_every_turn_is_taken() {
    // No call is answered until every request has made one and the test lets them go.
    let record = Record::new(STATEFUL_TURNS + 1);
    let (units, _) = recording(STATEFUL, &record).await;
    let busy: Vec<_> = (0..STATEFUL_TURNS)
        .map(|_| asking(&units, STATEFUL, "/call/peer.internal/x", 0))
        .collect();
    // A request holds its turn while its call waits for an answer.
    record.made_at_least(STATEFUL_TURNS).await;

    let refused = units.admit(STATEFUL, Queue::OnlyWhileFrozen).await;
    assert_eq!(refused.err(), Some(UnitError::Full));

    record.together.wait().await;
    for request in busy {
        assert_eq!(request.await.unwrap(), "status=200 hops=1\n");
    }

    // A request keeps its turn until the guest's task for it has exited, after its answer.
    every_turn_given_back(&units, STATEFUL, STATEFUL_TURNS).await;
    let admitted = units.admit(STATEFUL, Queue::OnlyWhileFrozen).await;
    assert!(admitted.is_ok(), "no turn once they were free");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_queued_only_while_frozen_is_refused_when_a_stateless_unit_is_full() {
    let record = Record::new(1);
    let (units, _) = recording(MISBEHAVE, &record).await;
    // Each holds its turn while it waits for a call that is never answered.
    let busy: Vec<_> = (0..UNIT_CONCURRENCY)
        .map(|_| asking(&units, MISBEHAVE, "/call/hold.internal/", 0))
        .collect();
    record.made_at_least(UNIT_CONCURRENCY).await;

    let refused = units.admit(MISBEHAVE, Queue::OnlyWhileFrozen).await;
    assert_eq!(refused.err(), Some(UnitError::Full));

    for request in busy {
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
    }

    // Dropping a request only tells the task that runs its guest to stop; its turn comes back once
    // that task has.
    every_turn_given_back(&units, MISBEHAVE, UNIT_CONCURRENCY).await;
    let admitted = units.admit(MISBEHAVE, Queue::OnlyWhileFrozen).await;
    assert!(admitted.is_ok(), "no turn once the requests were gone");
}

/// Starts a call from `app` that is never answered, and ends it with `ending`, which must give
/// the call up within [`GIVEN_BACK`].
async fn given_up(app: &'static str, ending: impl AsyncFnOnce(&Arc<Units>, JoinHandle<String>)) {
    let record = Record::new(1);
    let (units, _) = recording(app, &record).await;
    let dropped = record.when_dropped();

    let request = asking(&units, app, "/call/hold.internal/", 0);
    record.made_at_least(1).await;
    assert_eq!(record.made().len(), 1, "{app}");
    ending(&units, request).await;

    let given_up = tokio::time::timeout(GIVEN_BACK, dropped).await;
    assert!(
        matches!(given_up, Ok(Ok(()))),
        "{app}: the call outlived its request"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stateless_call_is_given_up_with_its_request() {
    given_up(MISBEHAVE, async |_, request| {
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stateful_call_is_given_up_when_its_unit_restarts() {
    // A stateful request whose caller leaves goes on until its guest finishes or its deadline;
    // a crash of the instance ends it at once.
    given_up(STATEFUL, async |units, request| {
        let crash = send(units, STATEFUL, get("/trap?ms=1")).await.map(|_| ());
        assert!(matches!(crash, Err(UnitError::Trapped(_))), "{crash:?}");
        request.abort();
        drop(request.await);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guest_that_keeps_a_call_open_is_refused_a_capture_and_keeps_working() {
    let (units, unit) = recording(STATEFUL, &Record::new(1)).await;
    let kept = asking(&units, STATEFUL, "/keep-call/peer.internal/x", 0);
    assert_eq!(kept.await.unwrap(), "kept\n");

    let refused = units.capture(unit, PATIENCE).await;
    assert_eq!(refused.unwrap_err(), CaptureError::HoldsHandles);
    assert_eq!(
        asking(&units, STATEFUL, "/", 0).await.unwrap(),
        "counter=1\n"
    );
}
