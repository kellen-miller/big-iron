//! How a request finds its unit, end to end: three machines in this process and apps deployed
//! with [`Operator::deploy`]. A request waits for a unit that is still loading instead of being
//! refused, a client cannot send the headers machines use between themselves, a machine passes a
//! request from another machine on and stops after four passes, and a redeploy loses none of the
//! requests that arrive while the new unit loads.
//!
//! On Linux the machines get `127.0.0.1`, `127.0.0.2` and `127.0.0.3`, so a request can enter
//! through a chosen machine. macOS has only `127.0.0.1`, where one machine wins each app port.

mod answered_by;
mod app_reply;
mod app_requests;
mod entrances;
mod formation;
mod machine_identity;
mod misbehave;
mod next_machine;
mod unit_route;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use app_reply::Reply;
use app_requests::{ANSWERS_WITHIN, POLL, REQUEST_LIMIT, get, send, wait_ok};
use bi::Operator;
use big_iron_mainframe::api::MainframeStatus;
use entrances::{entrances, loopbacks};
use formation::{Formation, TestResult, form, form_on, free_port, hello_component, wait_status};
use http_body_util::Empty;
use hyper::body::Bytes;
use hyper::header::HOST;
use hyper::{Request, StatusCode};
use machine_identity::machine_tls;
use misbehave::{MISBEHAVE, misbehave_component};
use next_machine::NextMachine;
use tokio::task::JoinHandle;
use tokio::time::Instant;

const HELLO: &str = "hello from big iron\n";
/// How long a deployed app may take to be placed.
const PLACED_WITHIN: Duration = Duration::from_secs(30);
/// The names `form_on` gives its machines, in the order of its addresses.
const NAMES: [&str; 3] = ["first", "second", "third"];
/// The node of the machine certificate the tests call `/unit/` with.
const CERTIFIED_NODE: u64 = 9_000_001;

/// The machine the status places `app` on.
fn placement(status: &MainframeStatus, app: &str) -> Option<String> {
    status
        .status
        .apps
        .iter()
        .find(|line| line.name.as_str() == app)
        .and_then(|line| line.placed_on.clone())
}

/// Waits until the status of every machine of `formation` passes `check`, so that a request
/// through any of them is routed by a state that does. Returns the last status.
async fn wait_everywhere(
    formation: &Formation,
    what: &str,
    check: impl Fn(&MainframeStatus) -> bool,
) -> TestResult<MainframeStatus> {
    let mut last = None;
    for machine in &formation.machines {
        let on_machine = Operator::load(&formation.path)?.with_endpoints(vec![machine.address()]);
        last = Some(wait_status(&on_machine, PLACED_WITHIN, what, &check).await?);
    }

    last.ok_or_else(|| "a formation has machines".into())
}

/// Waits until every machine of `formation` has seen `app` placed.
async fn placed_everywhere(formation: &Formation, app: &str) -> TestResult {
    wait_everywhere(formation, "the app placed", |status| {
        placement(status, app).is_some()
    })
    .await?;
    Ok(())
}

/// `GET /` on `entrance` with `headers`, read whole.
async fn get_with(entrance: SocketAddr, headers: &[(&str, &str)]) -> TestResult<Reply> {
    let mut request = Request::get("/").header(HOST, "app.test");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }

    let request = request.body(Empty::<Bytes>::new())?;
    Reply::read(send(entrance, request).await?, REQUEST_LIMIT).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_arrives_while_the_unit_loads_is_answered() -> TestResult {
    let hello = std::fs::read(hello_component()?)?;
    let ips = loopbacks();
    let formation = form_on("routing-loading", ips).await?;
    let port = free_port()?;
    formation.operator.deploy("demo", port, hello).await?;

    // The machines have seen the placement and the unit may still be compiling: the first
    // request through each machine waits for it rather than being told to come back.
    placed_everywhere(&formation, "demo").await?;
    for entrance in entrances(ips, port) {
        let reply = get(entrance, "/").await?;
        assert_eq!(
            (reply.status, reply.body.as_str()),
            (StatusCode::OK, HELLO),
            "{entrance}: {reply:?}"
        );
    }

    for machine in formation.machines {
        machine.stop().await;
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_cannot_send_the_headers_machines_use_between_themselves() -> TestResult {
    let hello = std::fs::read(hello_component()?)?;
    let ips = loopbacks();
    let formation = form_on("routing-forged", ips).await?;
    let port = free_port()?;
    formation.operator.deploy("demo", port, hello).await?;
    let entrances = entrances(ips, port);
    for entrance in &entrances {
        assert_eq!(wait_ok(*entrance, "/").await?.body, HELLO);
    }

    // An incarnation no state has reached would make a machine wait, four passes would make it
    // refuse, and no time to wait would make it give up: none of them reaches the routing.
    let forged = [
        ("x-big-iron-incarnation", "999999"),
        ("x-big-iron-forwards", "4"),
        ("x-big-iron-wait-ms", "0"),
    ];
    for entrance in &entrances {
        let reply = get_with(*entrance, &forged).await?;
        assert_eq!(
            (reply.status, reply.body.as_str()),
            (StatusCode::OK, HELLO),
            "{entrance}: {reply:?}"
        );
    }

    for machine in formation.machines {
        machine.stop().await;
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_passes_a_request_for_another_machines_unit_on_but_not_forever() -> TestResult {
    let hello = std::fs::read(hello_component()?)?;
    let formation = form("routing-passed-on").await?;
    let operator = &formation.operator;
    operator.deploy("demo", free_port()?, hello).await?;
    let status = wait_status(operator, PLACED_WITHIN, "the app placed", |status| {
        placement(status, "demo").is_some()
    })
    .await?;
    placed_everywhere(&formation, "demo").await?;
    let unit = NAMES
        .iter()
        .position(|name| placement(&status, "demo").as_deref() == Some(*name))
        .ok_or("the unit's machine is one of the three")?;
    let at_unit = formation.machines[unit].address();
    let elsewhere = formation.machines[(unit + 1) % NAMES.len()].address();

    // The route is for machines: this is a certificate of the mainframe's authority for a machine.
    let authority = formation.machines[0].join_address().authority;
    let machine = machine_tls(operator, &authority, elsewhere, CERTIFIED_NODE).await?;
    let ask = |at: SocketAddr, headers: Vec<(&'static str, &'static str)>| {
        let machine = Arc::clone(&machine);
        async move {
            let response = unit_route::get(machine, at, "/unit/demo/", &headers).await?;
            Reply::read(response, REQUEST_LIMIT).await
        }
    };

    // Nothing says where the request has been: this machine does not have the unit, passes the
    // request on, and the unit's machine answers.
    let reply = ask(elsewhere, Vec::new()).await?;
    assert_eq!((reply.status, reply.body.as_str()), (StatusCode::OK, HELLO));
    assert_eq!(reply.machine.as_deref(), Some(NAMES[unit]));

    // Passed on three times it may be passed on a fourth, and passed on four times it is not.
    let reply = ask(elsewhere, vec![("x-big-iron-forwards", "3")]).await?;
    assert_eq!((reply.status, reply.body.as_str()), (StatusCode::OK, HELLO));
    let reply = ask(elsewhere, vec![("x-big-iron-forwards", "4")]).await?;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE, "{reply:?}");
    assert!(reply.retry_after, "{reply:?}");

    // The count only limits passing on: the machine that has the unit answers at four.
    let reply = ask(at_unit, vec![("x-big-iron-forwards", "4")]).await?;
    assert_eq!((reply.status, reply.body.as_str()), (StatusCode::OK, HELLO));

    // A request that names an incarnation this machine's state has not reached waits for it, for
    // as long as the request has left to wait, and then says so.
    let asked = Instant::now();
    let headers = vec![
        ("x-big-iron-incarnation", "999999"),
        ("x-big-iron-wait-ms", "500"),
    ];
    let reply = ask(elsewhere, headers).await?;
    let waited = asked.elapsed();
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE, "{reply:?}");
    assert!(
        waited >= Duration::from_millis(450) && waited < Duration::from_secs(10),
        "waited {waited:?}"
    );

    for machine in formation.machines {
        machine.stop().await;
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_cannot_have_the_headers_a_machine_adds_removed() -> TestResult {
    let hello = std::fs::read(hello_component()?)?;
    let ips = loopbacks();
    let formation = form_on("routing-named", ips).await?;
    let operator = &formation.operator;
    let port = free_port()?;
    operator.deploy("demo", port, hello).await?;
    let entrances = entrances(ips, port);
    for entrance in &entrances {
        assert_eq!(wait_ok(*entrance, "/").await?.body, HELLO);
    }

    // The unit moves to a machine that keeps the headers of what the others pass on to it.
    let authority = formation.machines[0].join_address().authority;
    let at = formation.machines[0].address();
    let mut next = NextMachine::join(operator, &authority, at).await?;
    placed_everywhere(&formation, "demo").await?;
    wait_everywhere(&formation, "the next machine up", |status| {
        status
            .status
            .machines
            .iter()
            .any(|line| line.name == next_machine::NAME)
    })
    .await?;
    operator.move_app("demo", next_machine::NAME).await?;
    let moved = wait_everywhere(&formation, "the app on the next machine", |status| {
        placement(status, "demo").as_deref() == Some(next_machine::NAME)
    })
    .await?;
    let incarnation = moved
        .status
        .apps
        .first()
        .and_then(|line| line.incarnation)
        .ok_or("the app is placed")?;

    // The client names the machines' headers as ones of its connection, which a machine removes.
    let named = [
        (
            "connection",
            "x-hop, x-big-iron-wait-ms, x-big-iron-incarnation, x-big-iron-forwards",
        ),
        ("x-hop", "1"),
        ("x-big-iron-forwards", "4"),
    ];
    for entrance in &entrances {
        let reply = get_with(*entrance, &named).await?;
        assert_eq!(
            (reply.status, reply.body.as_str()),
            (StatusCode::OK, next_machine::ANSWER),
            "{entrance}: {reply:?}"
        );
        let headers = next.passed_on.recv().await.ok_or("a request was passed")?;
        let number = |name: &str| -> TestResult<u64> {
            Ok(headers.get(name).ok_or("the header")?.to_str()?.parse()?)
        };
        assert_eq!(number("x-big-iron-incarnation")?, incarnation);
        assert_eq!(number("x-big-iron-forwards")?, 1);
        let wait = number("x-big-iron-wait-ms")?;
        assert!((10_000..=25_000).contains(&wait), "{wait} ms left");
        assert!(!headers.contains_key("x-hop"), "{headers:?}");
    }

    next.listener.stop().await;
    for machine in formation.machines {
        machine.stop().await;
    }

    Ok(())
}

/// How one client's requests were answered.
#[derive(Default)]
struct Answers {
    old_unit: usize,
    new_unit: usize,
    /// Every reply that was not 200 from one of the two units, and every failure to get one.
    refused: Vec<String>,
}

/// Asks `GET /` at `entrance` one request after another until `stop`, and tallies the answers.
fn keep_asking(entrance: SocketAddr, stop: &Arc<AtomicBool>) -> JoinHandle<Answers> {
    let stop = Arc::clone(stop);
    tokio::spawn(async move {
        let mut answers = Answers::default();
        while !stop.load(Ordering::Relaxed) {
            match get(entrance, "/").await {
                Ok(reply) if reply.status == StatusCode::OK && reply.body == HELLO => {
                    answers.old_unit += 1;
                }

                Ok(reply) if reply.status == StatusCode::OK && reply.body == MISBEHAVE => {
                    answers.new_unit += 1;
                }

                Ok(reply) => answers.refused.push(format!("{reply:?}")),
                Err(error) => answers.refused.push(error.to_string()),
            }
        }

        answers
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_redeploy_while_requests_wait_loses_none_of_them() -> TestResult {
    let hello = std::fs::read(hello_component()?)?;
    let misbehave = std::fs::read(misbehave_component()?)?;
    let ips = loopbacks();
    let formation = form_on("routing-redeploy", ips).await?;
    let operator = &formation.operator;
    let port = free_port()?;
    let entrances = entrances(ips, port);
    operator.deploy("demo", port, hello).await?;
    for entrance in &entrances {
        assert_eq!(wait_ok(*entrance, "/").await?.body, HELLO);
    }

    // Requests come in through every machine without a pause, before, during and after the
    // new component is loaded.
    let stop = Arc::new(AtomicBool::new(false));
    let clients: Vec<JoinHandle<Answers>> = entrances
        .iter()
        .flat_map(|entrance| [keep_asking(*entrance, &stop), keep_asking(*entrance, &stop)])
        .collect();
    tokio::time::sleep(Duration::from_millis(500)).await;
    operator.deploy("demo", port, misbehave).await?;

    // The new component answers through every machine, and every answer on the way is a 200.
    let deadline = Instant::now() + ANSWERS_WITHIN;
    for entrance in &entrances {
        loop {
            let reply = get(*entrance, "/").await?;
            if reply.status == StatusCode::OK && reply.body == MISBEHAVE {
                break;
            }

            assert!(
                reply.status == StatusCode::OK && reply.body == HELLO,
                "{entrance} answered {reply:?} during the redeploy"
            );
            assert!(
                Instant::now() < deadline,
                "{entrance} never answered {MISBEHAVE:?}"
            );
            tokio::time::sleep(POLL).await;
        }
    }

    tokio::time::sleep(Duration::from_millis(500)).await;
    stop.store(true, Ordering::Relaxed);
    let mut total = Answers::default();
    for client in clients {
        let answers = client.await?;
        total.old_unit += answers.old_unit;
        total.new_unit += answers.new_unit;
        total.refused.extend(answers.refused);
    }

    assert!(total.refused.is_empty(), "{:?}", total.refused);
    assert!(
        total.old_unit > 0,
        "no request was answered by the old unit"
    );
    assert!(
        total.new_unit > 0,
        "no request was answered by the new unit"
    );

    for machine in formation.machines {
        machine.stop().await;
    }

    Ok(())
}
