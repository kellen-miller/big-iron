//! Calls between apps, against three machines in this process: `front` calls `counter` on another
//! machine by name, a chain of calls between machines ends at the last allowed hop, the headers of
//! a request and of an answer are carried the same wherever the unit is, requests that call their
//! own app all get an answer when every turn is taken, calls outside the mainframe are refused,
//! and a call reaches its app while the app, or the caller, moves.

mod answered_by;
mod app_reply;
mod app_requests;
mod called_apps;
mod command_line;
mod entrances;
mod formation;
mod misbehave;

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use app_reply::Reply;
use app_requests::{REQUEST_LIMIT, get, send};
use called_apps::{Apps, MACHINES, Padded, front_and_counter, get_padded, two_fronts};
use entrances::entrances;
use formation::{TestResult, form, hello_component};
use http_body_util::Empty;
use hyper::body::Bytes;
use hyper::header::HOST;
use hyper::{Request, StatusCode};
use misbehave::{MISBEHAVE, misbehave_component};
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// How soon a request whose calls are refused, or find their app busy, is answered.
const PROMPT: Duration = Duration::from_secs(5);
/// As many requests as a stateful unit has turns.
const TURNS: usize = 16;
/// How many times a test sends requests that call their own app before it gives up on one of
/// them finding every turn taken.
const WAVES: usize = 5;
/// How many calls deep a call may be: `MAX_HOPS` in `crates/machine/src/ingress/calls.rs`. A
/// request from outside is 0 deep, and its call 1.
const LAST_HOP: usize = 8;
/// The size of the headers the tests send and read, which a guest may set and which HTTP/2 does
/// not carry by default: 20 KiB, and nearly the 32 KiB that is the most a guest may set.
const HEADER_SIZES: [usize; 2] = [20 * 1024, 32_000];
/// More than a guest may set in one header, and more than an app's port reads.
const GUEST_OVER: usize = 40_000;
const PORT_OVER: usize = 200 * 1024;
/// How long `counter` takes to answer the slow call, which a move waits for.
const SLOW_FOR: Duration = Duration::from_secs(3);
/// How long the slow call is let to get under way, and shown to be outstanding, before a move
/// begins.
const UNDER_WAY: Duration = Duration::from_millis(500);

/// The count in front's answer to `GET /`.
fn count(reply: &Reply) -> TestResult<u32> {
    counted(reply, "front saw counter=")
}

/// The count in `reply`, which begins `prefix` and then has it.
fn counted(reply: &Reply, prefix: &str) -> TestResult<u32> {
    let count = reply
        .body
        .strip_prefix(prefix)
        .and_then(|count| count.trim_end().parse().ok());
    match (reply.status, count) {
        (StatusCode::OK, Some(count)) => Ok(count),
        _ => Err(format!("the answer to a count was {reply:?}").into()),
    }
}

/// `GET path` at `entrance`, and how long it took.
async fn timed(entrance: SocketAddr, path: &str) -> TestResult<(Reply, Duration)> {
    let asked = Instant::now();
    let reply = get(entrance, path).await?;
    Ok((reply, asked.elapsed()))
}

/// The path of a request to `front` that calls `apps`, one after another, each from the one
/// before it, and that the last of them answers with `/seen`: `["back", "front"]` is
/// `/call/back/call/front/seen`.
fn chain(apps: &[&str]) -> String {
    let calls: String = apps.iter().map(|app| format!("/call/{app}")).collect();
    format!("{calls}/seen")
}

/// `calls` apps for [`chain`], alternating between `back` and `front`, from `front`.
fn alternating(calls: usize) -> Vec<&'static str> {
    ["back", "front"].into_iter().cycle().take(calls).collect()
}

/// Sends `count` requests for `path` to `entrance` at once and returns their answers, once all
/// have come.
async fn all_at_once(
    entrance: SocketAddr,
    path: &'static str,
    count: usize,
) -> TestResult<Vec<Reply>> {
    let requests: Vec<JoinHandle<TestResult<Reply>>> = (0..count)
        .map(|_| tokio::spawn(get(entrance, path)))
        .collect();
    let mut replies = Vec::new();
    for request in requests {
        replies.push(request.await??);
    }

    Ok(replies)
}

/// Sends twice as many requests for `path` to `entrance` as a stateful unit has turns, all at
/// once, each of which calls its own app, and again until one of them finds every turn taken: its
/// call is answered `busy`. Every request must be answered with 200 and `answered` or `busy`,
/// without being asked to retry, and every wave within [`PROMPT`].
///
/// How many requests overlap depends on how soon the machine reads them, so a wave on a late
/// machine may find a turn for every call; then another is sent, up to [`WAVES`].
async fn every_turn_taken(
    entrance: SocketAddr,
    path: &'static str,
    answered: &str,
    busy: &str,
) -> TestResult {
    let mut replies = Vec::new();
    for _ in 0..WAVES {
        let asked = Instant::now();
        replies = all_at_once(entrance, path, 2 * TURNS).await?;
        let took = asked.elapsed();
        assert!(took < PROMPT, "the requests were answered after {took:?}");
        let unexpected = replies.iter().find(|reply| {
            reply.status != StatusCode::OK
                || reply.retry_after
                || (reply.body != answered && reply.body != busy)
        });
        if let Some(reply) = unexpected {
            return Err(format!("{path} was answered with {reply:?}").into());
        }

        if replies.iter().any(|reply| reply.body == busy) {
            return Ok(());
        }
    }

    Err(format!("no call from {path} found every turn taken; the last wave: {replies:?}").into())
}

#[tokio::test(flavor = "multi_thread")]
async fn front_calls_counter_on_another_machine_by_name() -> TestResult {
    let (apps, third) = front_and_counter("calls-by-name").await?;
    // Wherever the request enters, front answers on its own machine, and its call reaches
    // counter on another.
    let front_on = apps.placed_on("front").await?;
    let mut next = 1;
    for entrance in entrances(apps.ips, apps.port("front")?) {
        let reply = get(entrance, "/").await?;
        assert_eq!(count(&reply)?, next, "through {entrance}");
        assert_eq!(
            reply.machine.as_deref(),
            Some(front_on.as_str()),
            "{reply:?}"
        );
        next += 1;
    }

    // Only apps of the mainframe are called.
    let entrance = apps.entrance("front", &third)?;
    let (outside, took) = timed(entrance, "/outside").await?;
    assert_eq!(outside.status, StatusCode::BAD_GATEWAY, "{outside:?}");
    assert!(outside.body.contains("HttpRequestDenied"), "{outside:?}");
    assert!(took < PROMPT, "/outside was answered after {took:?}");
    assert_eq!(count(&get(entrance, "/").await?)?, next);
    apps.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chain_of_calls_between_machines_is_allowed_to_the_last_hop_and_no_further() -> TestResult
{
    let apps = two_fronts("calls-hops").await?;
    // Each call crosses to the other machine, so each is passed on with how deep it is.
    apps.placed_at("front", MACHINES[0]).await?;
    apps.placed_at("back", MACHINES[1]).await?;
    let entrance = apps.entrance("front", MACHINES[2])?;

    // The last app answers how deep it was called: as many calls as there were before it, from
    // one to the last hop. A hop that is lost on the way, or not counted, shows in what it says.
    for calls in (1..=LAST_HOP).filter(|calls| [1, 2, 3, LAST_HOP - 1, LAST_HOP].contains(calls)) {
        let reached = get(entrance, &chain(&alternating(calls))).await?;
        assert_eq!(reached.status, StatusCode::OK, "{calls} calls: {reached:?}");
        assert_eq!(
            reached.body,
            format!("hops={calls} pad=0\n"),
            "{calls} calls"
        );
    }

    // One call more is denied where it is made, and the refusal comes back up the chain.
    let (denied, took) = timed(entrance, &chain(&alternating(LAST_HOP + 1))).await?;
    assert_eq!(denied.status, StatusCode::BAD_GATEWAY, "{denied:?}");
    assert!(denied.body.contains("HttpRequestDenied"), "{denied:?}");
    assert!(took < PROMPT, "the chain was answered after {took:?}");

    // How deep a request is, is the machine's to say, not a client's: one that says it is 8 deep
    // is still 0 deep, and its last allowed call is the 8th.
    let deep = Request::get(chain(&alternating(LAST_HOP)))
        .header(HOST, "app.test")
        .header("x-big-iron-hops", "8")
        .body(Empty::<Bytes>::new())?;
    let deep = Reply::read(send(entrance, deep).await?, REQUEST_LIMIT).await?;
    assert_eq!(deep.body, format!("hops={LAST_HOP} pad=0\n"), "{deep:?}");
    apps.stop().await;
    Ok(())
}

/// The two ways to ask `back` for something: at its port, and by a call of `front`, which is one
/// call deep at `back`.
struct AskBack {
    to_front: SocketAddr,
    to_back: SocketAddr,
}

impl AskBack {
    /// `GET path` of `back` with an `x-pad` header of `pad` bytes, by a call or at its port.
    async fn ask(&self, by_call: bool, path: &str, pad: usize) -> TestResult<Padded> {
        if by_call {
            get_padded(self.to_front, &format!("/call/back{path}"), pad).await
        } else {
            get_padded(self.to_back, path, pad).await
        }
    }

    /// Requires a header of each of [`HEADER_SIZES`] to be carried whole, to `back` in a request
    /// and from it in an answer, whichever way it is asked. `back`'s `/seen` says how many calls
    /// deep it was asked and how long the header was that it got.
    async fn carries_headers(&self, by_call: bool, on: &str) {
        let hops = usize::from(by_call);
        for pad in HEADER_SIZES {
            let what = format!("{on}, by a call: {by_call}, a header of {pad} bytes");
            let request = self.ask(by_call, "/seen", pad).await;
            carried(&request, &format!("hops={hops} pad={pad}\n"), 0, &what);
            let answer = self.ask(by_call, &format!("/seen?pad={pad}"), 0).await;
            carried(&answer, &format!("hops={hops} pad=0\n"), pad, &what);
        }
    }
}

/// Requires `answer` to be 200 with `body` and an `x-pad` header of `pad` bytes.
fn carried(answer: &TestResult<Padded>, body: &str, pad: usize, what: &str) {
    match answer {
        Ok(answer) => {
            assert_eq!(answer.reply.status, StatusCode::OK, "{what}: {answer:?}");
            assert_eq!(answer.reply.body, body, "{what}");
            assert_eq!(answer.pad, pad, "{what}");
        }

        Err(error) => panic!("{what}: {error}"),
    }
}

/// What a refused request came to, to compare across machines.
fn outcome(answer: &TestResult<Padded>) -> String {
    match answer {
        Ok(answer) => format!("{} with a header of {}", answer.reply.status, answer.pad),
        Err(error) => format!("an error: {error}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_headers_of_a_request_and_of_an_answer_are_carried_wherever_the_unit_is() -> TestResult
{
    let apps = two_fronts("calls-headers").await?;
    // `front` calls `back`, which is beside it once and on another machine twice. A request to
    // `back`'s port enters at the first machine, which has `back` once and not twice.
    apps.placed_at("front", MACHINES[0]).await?;
    let asks = AskBack {
        to_front: apps.entrance("front", MACHINES[2])?,
        to_back: apps.entrance("back", MACHINES[0])?,
    };
    // What is refused is refused as it is on each machine `back` is on: an answer header too
    // large for a guest to set, at the port and by a call, and a request header too large for
    // the port.
    let mut refused: [Vec<String>; 3] = Default::default();
    for machine in MACHINES {
        apps.placed_at("back", machine).await?;
        let on = format!("back on {machine}");
        asks.carries_headers(false, &on).await;
        asks.carries_headers(true, &on).await;

        let too_large = format!("/seen?pad={GUEST_OVER}");
        refused[0].push(outcome(&asks.ask(false, &too_large, 0).await));
        refused[1].push(outcome(&asks.ask(true, &too_large, 0).await));
        refused[2].push(outcome(&asks.ask(false, "/seen", PORT_OVER).await));
    }

    // The unit that cannot set the header answers 500, to the port and to a call; the port
    // refuses a request of its own with 431. Each the same on all three machines.
    for (outcomes, status) in refused.iter().zip(["500", "500", "431"]) {
        assert!(
            outcomes
                .iter()
                .all(|outcome| outcome.starts_with(status) && outcome == &outcomes[0]),
            "a header over the limit came to {outcomes:?}, not {status} each time"
        );
    }

    apps.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_that_call_their_own_app_are_all_answered_when_every_turn_is_taken() -> TestResult
{
    let (apps, third) = front_and_counter("calls-own-app").await?;
    let entrance = apps.entrance("front", &third)?;
    every_turn_taken(entrance, "/self", "status=200\n", "status=503\n").await?;
    assert_eq!(count(&get(entrance, "/").await?)?, 1);

    // Each request is as deep as its own calls make it: a chain of calls beside it does not make
    // an unrelated request too deep.
    let too_deep = chain(&["front"; LAST_HOP + 1]);
    let beside = tokio::spawn(async move { get(entrance, &too_deep).await });
    assert_eq!(count(&get(entrance, "/").await?)?, 2);
    let beside = beside.await??;
    assert!(beside.body.contains("HttpRequestDenied"), "{beside:?}");
    apps.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stateless_app_that_calls_itself_is_answered_when_every_place_is_taken() -> TestResult {
    let formation = form("calls-stateless").await?;
    let apps = [
        ("misbehave", misbehave_component()?, "/"),
        ("hello", hello_component()?, "/"),
    ];
    let apps = Apps::deploy(formation, [Ipv4Addr::LOCALHOST; 3], apps).await?;
    let entrance = apps.entrance("misbehave", MACHINES[0])?;
    every_turn_taken(
        entrance,
        "/call/misbehave.internal/slow",
        "status=200 slow\n",
        "status=503 app is busy\n",
    )
    .await?;
    assert_eq!(get(entrance, "/").await?.body, MISBEHAVE);

    // A stateless app is called like any other, and a name nothing is deployed as is refused.
    let hello = get(entrance, "/call/hello.internal/").await?;
    assert_eq!(hello.body, "status=200 hello from big iron\n", "{hello:?}");
    let nobody = get(entrance, "/call/nobody.internal/").await?;
    assert!(nobody.body.contains("HttpRequestDenied"), "{nobody:?}");
    apps.stop().await;
    Ok(())
}

/// Asks front for `GET /` at `entrance`, one request after another, until `done`, and returns
/// the counts it saw.
fn asking_until(entrance: SocketAddr, done: Arc<AtomicBool>) -> JoinHandle<TestResult<Vec<u32>>> {
    tokio::spawn(async move {
        let mut counts = Vec::new();
        while !done.load(Ordering::SeqCst) {
            counts.push(count(&get(entrance, "/").await?)?);
        }

        Ok(counts)
    })
}

/// Moves `app` to `machine` while a call of front to the counter is outstanding, which the
/// counter answers after [`SLOW_FOR`], and returns the count it was answered with. The call is
/// sent through `entrance`, and the move begins when it has had [`UNDER_WAY`] and has not been
/// answered, so it is outstanding when the move begins, wherever `app` is: the counter holds it,
/// or front holds the request that made it.
///
/// The move waits for it, as for any request in flight, and then is carried out: the call is
/// answered by the counter that began it, with its count, and before the move ends.
async fn moved_with_a_call_outstanding(
    apps: &Apps,
    entrance: SocketAddr,
    app: &str,
    machine: &str,
) -> TestResult<u32> {
    let sent = Instant::now();
    let slow_path = format!("/call/counter/slow?ms={}", SLOW_FOR.as_millis());
    let call: JoinHandle<TestResult<(Reply, Instant)>> = tokio::spawn(async move {
        let reply = get(entrance, &slow_path).await?;
        Ok((reply, Instant::now()))
    });
    tokio::time::sleep(UNDER_WAY).await;
    assert!(
        !call.is_finished(),
        "the call was answered before the move of {app} began"
    );

    apps.moved(app, machine).await?;
    let moved = Instant::now();
    let (reply, answered) = call.await??;
    assert!(
        answered >= sent + SLOW_FOR,
        "the call was answered after {:?}, not at the end of the slow route",
        answered - sent
    );
    assert!(
        answered <= moved,
        "the move of {app} ended before the call that was outstanding was answered"
    );
    counted(&reply, "counter=")
}

#[tokio::test(flavor = "multi_thread")]
async fn calls_reach_counter_while_it_moves_and_while_their_caller_moves() -> TestResult {
    let (apps, third) = front_and_counter("calls-moves").await?;
    let entrance = apps.entrance("front", &third)?;
    assert_eq!(count(&get(entrance, "/").await?)?, 1);

    // Requests keep coming, each with a call in flight, while the callee moves and then while
    // the caller does, and each move begins with a call outstanding. The callee's move waits for
    // the call, which the counter answers; the caller's, for the request that made it, which
    // is answered with the count of the call. Neither move is given up for them.
    let done = Arc::new(AtomicBool::new(false));
    let asking = asking_until(entrance, Arc::clone(&done));
    let counter_on = apps.placed_on("counter").await?;
    let callee = moved_with_a_call_outstanding(&apps, entrance, "counter", &third).await?;
    let caller = moved_with_a_call_outstanding(&apps, entrance, "front", &counter_on).await?;
    done.store(true, Ordering::SeqCst);

    // Every count the counter gave is one of these, once: the counts of the requests that kept
    // coming, of the two calls that were outstanding and of the first request.
    let mut counts = asking.await??;
    assert!(
        !counts.is_empty(),
        "no request was answered across the moves"
    );
    counts.extend([1, callee, caller]);
    counts.sort_unstable();
    let expected: Vec<u32> = (1..).take(counts.len()).collect();
    assert_eq!(counts, expected, "a count was lost or repeated");
    let next = u32::try_from(counts.len())? + 1;
    assert_eq!(count(&get(entrance, "/").await?)?, next);
    apps.stop().await;
    Ok(())
}
