//! Calls units make: who the machine is told makes each, what a guest may not set on one, what a
//! guest sees when one is refused, how a call waits for a turn, and that a call, and everything
//! it holds, goes with the request that made it or with its answer, whichever goes first. Every
//! test goes through `Units`, with an `Outbound` that records calls or one that hands them to
//! units on the same `Units`, as the machine does.

mod guests;

use std::pin::Pin;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use big_iron_units::{
    Caller, CaptureError, Outbound, OutboundRefusal, OutboundReply, Queue, STATEFUL_TURNS, Turn,
    UNIT_CONCURRENCY, UNIT_DEADLINE, UnitBody, UnitError, UnitId, Units,
};
use bytes::Bytes;
use http_body::{Body, Frame};
use http_body_util::{BodyExt, Empty, Full};
use hyper::header::HeaderValue;
use tokio::sync::{Barrier, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use guests::{component, get, install, send, start_units, text};

/// The WASI 0.3 guest, whose store serves every request at once.
const STATEFUL: &str = "stateful";
/// The WASI 0.2 guest, whose store serves one request.
const MISBEHAVE: &str = "misbehave";
/// How long the tests let a capture wait, a request reach its call, or a request be answered.
/// Each of those ends by itself, at once on an idle machine, so this only tells a wait for good
/// from a slow machine, which loads the units of many tests at once, and is as long as [`HUNG`].
const PATIENCE: Duration = HUNG;
/// How soon a request that has ended, or whose caller has dropped it, gives back its turn and
/// gives up its calls. Neither happens at once: the guest's task lets go of them, just after.
const GIVEN_BACK: Duration = Duration::from_secs(1);
/// How long past what it should take [`within`] lets a test run before it calls the test hung.
/// It tells a thread blocked for good from a slow machine, which loads the units of many tests
/// at once, so it is a minute and not a few seconds.
const HUNG: Duration = Duration::from_secs(60);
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
/// `hold.internal`, and answers one to `body.internal` with a body that never ends, and tells
/// `dropped` when the call or its body is given up; and refuses every other call.
struct Record {
    made: watch::Sender<Vec<Made>>,
    together: Arc<Barrier>,
    dropped: Mutex<Option<oneshot::Sender<()>>>,
}

/// Tells its sender when it is dropped, with the call holding it.
struct Held(Option<oneshot::Sender<()>>);

/// An answer's body that never ends, which holds a [`Held`].
struct Endless {
    _held: Held,
}

impl Body for Endless {
    type Data = Bytes;
    type Error = UnitError;

    fn poll_frame(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, UnitError>>> {
        Poll::Pending
    }
}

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

                "body.internal" => {
                    let body = Endless { _held: held };
                    Ok(hyper::Response::new(body.boxed_unsync()))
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

/// Hands a call to `http://<app>.internal/...` to the unit installed under `<app>` on the same
/// units, as the machine does: one hop deeper than its caller, with a turn only while the callee
/// is frozen.
struct Route(OnceLock<Weak<Units>>);

impl Outbound for Route {
    fn call(&self, from: &Caller, mut request: hyper::Request<UnitBody>) -> OutboundReply {
        let units = self.0.get().and_then(Weak::upgrade);
        let app = request
            .uri()
            .host()
            .and_then(|host| host.strip_suffix(".internal"))
            .map(str::to_owned);
        request
            .headers_mut()
            .insert("x-big-iron-hops", HeaderValue::from(from.hops));
        Box::pin(async move {
            let (Some(units), Some(app)) = (units, app) else {
                return Err(OutboundRefusal::Denied);
            };
            let turn = units
                .admit(&app, Queue::OnlyWhileFrozen)
                .await
                .map_err(|_| OutboundRefusal::Unreachable)?;
            turn.handle(request)
                .await
                .map_err(|_| OutboundRefusal::Unreachable)
        })
    }
}

/// Units whose calls go to the units on them, with the stateful guest installed under each of
/// `apps`.
async fn routing(apps: &[&str]) -> Arc<Units> {
    let route = Arc::new(Route(OnceLock::new()));
    let units = Units::start(Arc::clone(&route) as Arc<dyn Outbound>)
        .unwrap_or_else(|error| panic!("starting units: {error}"));
    let units = Arc::new(units);
    route
        .0
        .set(Arc::downgrade(&units))
        .unwrap_or_else(|_| panic!("the route was set twice"));
    for app in apps {
        install(&units, app, &component(STATEFUL))
            .await
            .unwrap_or_else(|error| panic!("loading {app}: {error}"));
    }

    units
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

/// Requires each of the `count` turns of `app` to come back `within` from now, waiting for them as
/// a request from outside does, and asking again when that wait gives up first, and then gives
/// them back.
async fn every_turn_given_back(units: &Units, app: &str, count: usize, within: Duration) {
    let deadline = Instant::now() + within;
    let mut turns = Vec::new();
    while turns.len() < count {
        let Ok(turn) = tokio::time::timeout_at(deadline, units.admit(app, Queue::Wait)).await
        else {
            panic!(
                "{app}: {} of {count} turns came back within {within:?}",
                turns.len()
            );
        };
        match turn {
            Ok(turn) => turns.push(turn),
            Err(UnitError::Busy) => {}
            Err(error) => panic!("{app}: no turn: {error}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_requests_of_a_stateful_unit_both_call_one_hop_deeper_than_the_deeper() {
    // Neither call is answered until both wait, so both requests are in the store at once. The
    // deeper is in flight before the shallower calls, so both calls are one hop deeper than the
    // deeper request: a call is as deep as the deepest request its store has in flight. Each call
    // still has the deadline of its own request.
    let record = Record::new(2);
    let (units, _) = recording(STATEFUL, &record).await;

    let before = Instant::now();
    let deep = asking(&units, STATEFUL, "/call/peer.internal/x", 5);
    record.made_at_least(1).await;
    let shallow = asking(&units, STATEFUL, "/call/peer.internal/x", 3);
    assert_eq!(shallow.await.unwrap(), "status=200 hops=6\n");
    assert_eq!(deep.await.unwrap(), "status=200 hops=6\n");
    let after = Instant::now();

    let made = record.made();
    assert_eq!(made.len(), 2);
    for made in &made {
        made_by(made, STATEFUL, 5, before, after);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_a_deep_request_leaves_to_a_shallow_one_is_as_deep_as_the_deepest_in_flight() {
    let record = Record::new(1);
    let (units, _) = recording(STATEFUL, &record).await;
    // It waits, in flight, for another request to make its call, in that request's task.
    let deep = asking(&units, STATEFUL, "/leave-call/peer.internal/x", 7);
    let deadline = Instant::now() + PATIENCE;
    let shallow = loop {
        let before = Instant::now();
        let made = asking(&units, STATEFUL, "/take-call?ms=200", 0)
            .await
            .unwrap();
        if made == "made\n" {
            break before;
        }

        assert!(Instant::now() < deadline, "no call was left");
    };
    answered(deep, "status=200 hops=8\n").await;

    let made = record.made();
    assert_eq!(made.len(), 1);
    assert_eq!(made[0].from.hops, 8, "{made:?}");
    // The call is the shallow request's, whose task made it: it has that request's deadline.
    assert!(made[0].from.deadline >= shallow + UNIT_DEADLINE, "{made:?}");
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

/// Waits for a turn at `app` as a request from outside does, and keeps it.
fn queued(units: &Arc<Units>, app: &'static str) -> JoinHandle<Result<Turn, UnitError>> {
    let units = Arc::clone(units);
    tokio::spawn(async move { units.admit(app, Queue::Wait).await })
}

// One thread runs the test: the tasks it starts run, in order, up to their first wait, when it
// first waits itself.
#[tokio::test]
async fn a_call_that_waited_out_a_freeze_is_refused_at_once_when_requests_queued_take_every_turn() {
    let (units, unit) = recording(STATEFUL, &Record::new(1)).await;
    units.capture(unit, PATIENCE).await.unwrap();

    let outside: Vec<_> = (0..STATEFUL_TURNS)
        .map(|_| queued(&units, STATEFUL))
        .collect();
    let call = {
        let units = Arc::clone(&units);
        tokio::spawn(async move {
            let turn = units.admit(STATEFUL, Queue::OnlyWhileFrozen).await;
            turn.map(drop)
        })
    };
    // Every request from outside waits for a turn before the call waits for the thaw.
    tokio::task::yield_now().await;
    units.resume(unit).await.unwrap();

    let refused = tokio::time::timeout(GIVEN_BACK, call).await;
    assert!(
        matches!(refused, Ok(Ok(Err(UnitError::Full)))),
        "{refused:?}"
    );
    for turn in outside {
        assert!(turn.await.unwrap().is_ok(), "a request had no turn");
    }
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
    every_turn_given_back(&units, STATEFUL, STATEFUL_TURNS, GIVEN_BACK).await;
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
    every_turn_given_back(&units, MISBEHAVE, UNIT_CONCURRENCY, GIVEN_BACK).await;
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

/// Requires `request` to be answered with `expected` within [`PATIENCE`].
async fn answered(request: JoinHandle<String>, expected: &str) {
    let answer = tokio::time::timeout(PATIENCE, request).await;
    let answer = answer.unwrap_or_else(|_| panic!("no answer within {PATIENCE:?}"));
    let answer = answer.unwrap_or_else(|error| panic!("the request failed: {error}"));
    assert_eq!(answer, expected);
}

/// Sends `path` to `app`, and tells how its request ended, without its answer.
fn trying(units: &Arc<Units>, app: &'static str, path: &str) -> JoinHandle<Result<(), UnitError>> {
    let units = Arc::clone(units);
    let request = get(path);
    tokio::spawn(async move { send(&units, app, request).await.map(|_| ()) })
}

/// Runs `test` on a thread and a runtime of its own, and fails unless it finishes within `limit`.
/// A unit that blocks a thread for good, at no await, stops every await on that thread and the
/// shutdown of its runtime: such a thread is left behind, and the run goes on. The limit only
/// turns such a thread into a failed test, and covers loading the units too, so it is what the
/// test should take and [`HUNG`] more; what the test requires to be prompt, it checks itself.
fn within<F: Future<Output = ()>>(limit: Duration, test: impl FnOnce() -> F + Send + 'static) {
    let (finished, done) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap_or_else(|error| panic!("a runtime: {error}"));
        runtime.block_on(test());
        drop(runtime);
        // Nobody listens once the limit has passed.
        let _told = finished.send(());
    });
    match done.recv_timeout(limit) {
        Ok(()) => {}
        Err(RecvTimeoutError::Timeout) => panic!("the test did not finish within {limit:?}"),
        Err(RecvTimeoutError::Disconnected) => panic!("the test failed"),
    }
}

#[test]
fn a_unit_that_drops_its_own_answer_unread_gives_every_turn_back() {
    within(HUNG, || async {
        let units = routing(&[STATEFUL]).await;
        let request = asking(&units, STATEFUL, "/drop-call/stateful.internal/", 0);
        answered(request, "status=200\n").await;
        every_turn_given_back(&units, STATEFUL, STATEFUL_TURNS, GIVEN_BACK).await;
    });
}

#[test]
fn a_unit_that_keeps_its_own_answer_past_the_deadline_gives_every_turn_back() {
    within(UNIT_DEADLINE + HUNG, || async {
        // The guest keeps the answer past its request's deadline, so the supervisor ends the
        // call, and answers 2 s after the deadline, too late for its caller.
        let units = routing(&[STATEFUL]).await;
        let past = Duration::from_secs(2);
        let path = format!(
            "/hold-call/stateful.internal/?ms={}",
            (UNIT_DEADLINE + past).as_millis()
        );
        let late = trying(&units, STATEFUL, &path).await.unwrap();
        assert_eq!(late, Err(UnitError::DeadlineExceeded));
        every_turn_given_back(&units, STATEFUL, STATEFUL_TURNS, past + GIVEN_BACK).await;
    });
}

#[test]
fn units_that_call_each_other_and_drop_the_answers_unread_give_every_turn_back() {
    within(HUNG, || async {
        // Each call is answered by a request that calls back and drops that answer unread, so
        // the request that ends first holds an answer of the other unit's, both ways at once.
        let units = routing(&["ping", "pong"]).await;
        let ping = asking(
            &units,
            "ping",
            "/drop-call/pong.internal/drop-call/ping.internal/",
            0,
        );
        let pong = asking(
            &units,
            "pong",
            "/drop-call/ping.internal/drop-call/pong.internal/",
            0,
        );
        answered(ping, "status=200\n").await;
        answered(pong, "status=200\n").await;
        every_turn_given_back(&units, "ping", STATEFUL_TURNS, GIVEN_BACK).await;
        every_turn_given_back(&units, "pong", STATEFUL_TURNS, GIVEN_BACK).await;
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_dropped_unread_lets_go_of_the_call_while_the_guest_works_on() {
    let record = Record::new(1);
    let (units, _) = recording(STATEFUL, &record).await;
    let dropped = record.when_dropped();
    let request = asking(&units, STATEFUL, "/drop-call/body.internal/?ms=3000", 0);
    record.made_at_least(1).await;

    let given_up = tokio::time::timeout(GIVEN_BACK, dropped).await;
    assert!(
        matches!(given_up, Ok(Ok(()))),
        "the callee's body outlived its answer"
    );
    // As many calls open at once as the store may have, while the first guest still works.
    let calls = 2 * STATEFUL_TURNS;
    let every_place = asking(
        &units,
        STATEFUL,
        &format!("/hold-call/peer.internal/x?times={calls}"),
        0,
    );
    answered(every_place, "status=200\n").await;
    assert!(!request.is_finished(), "the guest finished first");
    answered(request, "status=200\n").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn answers_kept_after_their_requests_leave_room_for_later_calls() {
    let (units, _) = recording(STATEFUL, &Record::new(1)).await;
    // As many as a store may have open at once, each kept by the guest after its request.
    for _ in 0..2 * STATEFUL_TURNS {
        answered(
            asking(&units, STATEFUL, "/keep-call/peer.internal/x", 0),
            "kept\n",
        )
        .await;
    }

    // Every turn is back once each of those requests has left flight, which ended its call.
    every_turn_given_back(&units, STATEFUL, STATEFUL_TURNS, GIVEN_BACK).await;
    let later = asking(&units, STATEFUL, "/call/peer.internal/x", 0);
    answered(later, "status=200 hops=1\n").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stateless_call_ends_at_the_deadline_though_nobody_reads_the_answer() {
    let record = Record::new(1);
    let (units, _) = recording(MISBEHAVE, &record).await;
    let dropped = record.when_dropped();

    let before = Instant::now();
    let unread = send(&units, MISBEHAVE, get("/held-call/body.internal/"))
        .await
        .unwrap_or_else(|error| panic!("no answer: {error}"));
    let given_up = tokio::time::timeout_at(before + UNIT_DEADLINE + GIVEN_BACK, dropped).await;
    assert!(
        matches!(given_up, Ok(Ok(()))),
        "the call outlived the deadline"
    );
    assert!(before.elapsed() >= UNIT_DEADLINE, "the call ended early");
    drop(unread);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stateful_call_cut_off_by_the_deadline_times_out() {
    let record = Record::new(1);
    let (units, _) = recording(STATEFUL, &record).await;
    let dropped = record.when_dropped();

    let cut_off = trying(&units, STATEFUL, "/call/hold.internal/");
    record.made_at_least(1).await;
    // A guest that computes across the deadline keeps the store from looking at the call until
    // after the deadline has ended its request, so that is what ends the call.
    let computing = (UNIT_DEADLINE + Duration::from_millis(500)).as_millis();
    let busy = trying(&units, STATEFUL, &format!("/compute?ms={computing}"));
    assert_eq!(cut_off.await.unwrap(), Err(UnitError::DeadlineExceeded));
    assert_eq!(busy.await.unwrap(), Err(UnitError::DeadlineExceeded));
    let given_up = tokio::time::timeout(GIVEN_BACK, dropped).await;
    assert!(
        matches!(given_up, Ok(Ok(()))),
        "the call outlived its request"
    );

    // The guest reports what its call got once it has it, just after the call is given up.
    let deadline = Instant::now() + GIVEN_BACK;
    let last = loop {
        let last = asking(&units, STATEFUL, "/last-call", 0).await.unwrap();
        if !last.is_empty() || Instant::now() >= deadline {
            break last;
        }
    };
    assert!(last.contains("HttpResponseTimeout"), "{last}");
}
