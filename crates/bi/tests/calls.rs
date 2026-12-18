//! Calls between apps, against three machines in this process: `front` calls `counter` on another
//! machine by name, calls that loop end in an error, requests that call their own app all get an
//! answer when every turn is taken, calls outside the mainframe are refused, and a call reaches its
//! app while the app, or the caller, moves.

mod answered_by;
mod app_reply;
mod app_requests;
mod command_line;
mod entrances;
mod formation;
mod misbehave;

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use app_reply::Reply;
use app_requests::{REQUEST_LIMIT, get, send, wait_ok};
use bi::Operator;
use big_iron::machine::Machine;
use command_line::bi;
use entrances::{entrances, loopbacks};
use formation::{
    Formation, TestResult, build_component, form, form_on, free_port, hello_component, wait_status,
};
use http_body_util::Empty;
use hyper::body::Bytes;
use hyper::header::HOST;
use hyper::{Request, StatusCode};
use misbehave::{MISBEHAVE, misbehave_component};
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// The names `form_on` gives its machines, in the order of its addresses.
const MACHINES: [&str; 3] = ["first", "second", "third"];
/// How long an app may take to be placed, or a move to end.
const SETTLES_WITHIN: Duration = Duration::from_secs(90);
/// How soon a request whose calls are refused, or find their app busy, is answered.
const PROMPT: Duration = Duration::from_secs(5);
/// As many requests as a stateful unit has turns.
const TURNS: usize = 16;
/// How many times a test sends requests that call their own app before it gives up on one of
/// them finding every turn taken.
const WAVES: usize = 5;

/// Three machines and apps deployed on them, each on a port of its own.
struct Apps {
    /// The operator file, and the operator it describes.
    path: PathBuf,
    operator: Operator,
    machines: Vec<Machine>,
    ips: [Ipv4Addr; 3],
    ports: BTreeMap<&'static str, u16>,
}

impl Apps {
    /// Deploys each of `apps`, as `(name, component, path)`, on the machines of `formation`,
    /// which listen on `ips`, and waits until it is placed and answers `GET path` with 200.
    async fn deploy(
        formation: Formation,
        ips: [Ipv4Addr; 3],
        apps: [(&'static str, PathBuf, &str); 2],
    ) -> TestResult<Apps> {
        let mut deployed = Apps {
            path: formation.path,
            operator: formation.operator,
            machines: formation.machines,
            ips,
            ports: BTreeMap::new(),
        };
        for (app, component, _) in &apps {
            let port = free_port()?;
            let bytes = std::fs::read(component)?;
            deployed.operator.deploy(app, port, bytes).await?;
            deployed.ports.insert(app, port);
        }

        for (app, _, ready) in &apps {
            let machine = deployed.placed_on(app).await?;
            wait_ok(deployed.entrance(app, &machine)?, ready).await?;
        }

        Ok(deployed)
    }

    /// The port of `app`.
    fn port(&self, app: &str) -> TestResult<u16> {
        let port = self
            .ports
            .get(app)
            .ok_or_else(|| format!("{app} is not deployed"))?;
        Ok(*port)
    }

    /// Where `app` is reached through the machine `name`. On macOS every machine has the same
    /// address, and whichever machine won the port answers.
    fn entrance(&self, app: &str, name: &str) -> TestResult<SocketAddr> {
        let at = MACHINES
            .iter()
            .position(|known| *known == name)
            .ok_or_else(|| format!("{name} is not a machine of the test"))?;
        Ok(SocketAddr::from((self.ips[at], self.port(app)?)))
    }

    /// The machine `app` is placed on, once it is placed and not moving.
    async fn placed_on(&self, app: &str) -> TestResult<String> {
        let status = wait_status(
            &self.operator,
            SETTLES_WITHIN,
            &format!("{app} placed"),
            |status| {
                status.status.apps.iter().any(|line| {
                    line.name.as_str() == app && line.placed_on.is_some() && line.moving.is_none()
                })
            },
        )
        .await?;
        status
            .status
            .apps
            .into_iter()
            .find(|line| line.name.as_str() == app)
            .and_then(|line| line.placed_on)
            .ok_or_else(|| format!("{app} is placed").into())
    }

    /// Moves `app` to `machine` with `bi app move`, as a person does, and requires the move to
    /// complete.
    async fn moved(&self, app: &str, machine: &str) -> TestResult {
        let output = bi(&self.path, ["app", "move", app, machine]).await?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        if output.status.success() && stdout.starts_with(&format!("moved {app} to {machine}")) {
            return Ok(());
        }

        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!("{app} was not moved to {machine}: {stdout}{stderr}").into())
    }

    async fn stop(self) {
        for machine in self.machines {
            machine.stop().await;
        }
    }
}

/// `front` and `counter` on three machines, on different machines, and the machine that has
/// neither.
async fn front_and_counter(test: &str) -> TestResult<(Apps, String)> {
    let ips = loopbacks();
    let formation = form_on(test, ips).await?;
    let front = build_component("apps/front", "front", "wasm32-wasip3")?;
    let counter = build_component("apps/counter", "counter", "wasm32-wasip3")?;
    let apps = [("counter", counter, "/history"), ("front", front, "/slow")];
    let apps = Apps::deploy(formation, ips, apps).await?;

    let counter_on = apps.placed_on("counter").await?;
    let others: Vec<_> = MACHINES
        .into_iter()
        .filter(|name| *name != counter_on)
        .collect();
    if apps.placed_on("front").await? == counter_on {
        apps.moved("front", others[0]).await?;
    }

    let front_on = apps.placed_on("front").await?;
    let third = others
        .into_iter()
        .find(|name| *name != front_on)
        .ok_or("a machine with neither app")?;
    Ok((apps, third.to_owned()))
}

/// The count in front's answer to `GET /`.
fn count(reply: &Reply) -> TestResult<u32> {
    let count = reply
        .body
        .strip_prefix("front saw counter=")
        .and_then(|count| count.trim_end().parse().ok());
    match (reply.status, count) {
        (StatusCode::OK, Some(count)) => Ok(count),
        _ => Err(format!("front answered / with {reply:?}").into()),
    }
}

/// `GET path` at `entrance`, and how long it took.
async fn timed(entrance: SocketAddr, path: &str) -> TestResult<(Reply, Duration)> {
    let asked = Instant::now();
    let reply = get(entrance, path).await?;
    Ok((reply, asked.elapsed()))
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

    // A call that calls itself again and again is refused once it is too deep, at once, and the
    // refusal comes back up the chain.
    let entrance = apps.entrance("front", &third)?;
    let (looped, took) = timed(entrance, "/loop").await?;
    assert_eq!(looped.status, StatusCode::BAD_GATEWAY, "{looped:?}");
    assert!(looped.body.contains("HttpRequestDenied"), "{looped:?}");
    assert!(took < PROMPT, "/loop was answered after {took:?}");
    assert_eq!(count(&get(entrance, "/").await?)?, next);

    // Only apps of the mainframe are called.
    let (outside, took) = timed(entrance, "/outside").await?;
    assert_eq!(outside.status, StatusCode::BAD_GATEWAY, "{outside:?}");
    assert!(outside.body.contains("HttpRequestDenied"), "{outside:?}");
    assert!(took < PROMPT, "/outside was answered after {took:?}");

    // How deep a request is, is the machine's to say, not a client's.
    let deep = Request::get("/")
        .header(HOST, "app.test")
        .header("x-big-iron-hops", "8")
        .body(Empty::<Bytes>::new())?;
    let deep = Reply::read(send(entrance, deep).await?, REQUEST_LIMIT).await?;
    assert_eq!(count(&deep)?, next + 1);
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
    let chain = tokio::spawn(get(entrance, "/loop"));
    assert_eq!(count(&get(entrance, "/").await?)?, 2);
    let chain = chain.await??;
    assert!(chain.body.contains("HttpRequestDenied"), "{chain:?}");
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

#[tokio::test(flavor = "multi_thread")]
async fn calls_reach_counter_while_it_moves_and_while_their_caller_moves() -> TestResult {
    let (apps, third) = front_and_counter("calls-moves").await?;
    let entrance = apps.entrance("front", &third)?;
    assert_eq!(count(&get(entrance, "/").await?)?, 1);

    // Requests keep coming, each with a call in flight, while the callee moves and then while
    // the caller does. A move of the caller waits, as for any request, until the calls in
    // flight have been answered; neither move is given up for them.
    let done = Arc::new(AtomicBool::new(false));
    let asking = asking_until(entrance, Arc::clone(&done));
    let counter_on = apps.placed_on("counter").await?;
    apps.moved("counter", &third).await?;
    apps.moved("front", &counter_on).await?;
    done.store(true, Ordering::SeqCst);

    let counts = asking.await??;
    let expected: Vec<u32> = (2..).take(counts.len()).collect();
    assert_eq!(counts, expected, "a count was lost or repeated");
    let next = u32::try_from(counts.len())? + 2;
    let entrance = apps.entrance("front", &third)?;
    assert_eq!(count(&get(entrance, "/").await?)?, next);
    apps.stop().await;
    Ok(())
}
