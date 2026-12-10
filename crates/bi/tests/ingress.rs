//! Requests to apps end to end: three machines in this process, apps deployed with
//! [`Operator::deploy`], and plain HTTP/1.1 to the app's port. Every machine listens on every
//! app's port; the machine that has the unit answers, and the others pass the request to it.
//!
//! On Linux every `127.x.y.z` address is usable, so the machines get `127.0.0.1`, `127.0.0.2` and
//! `127.0.0.3` and each binds every app port; the tests compiled only for Linux use that to send
//! requests through a machine that does not have the unit. macOS has only `127.0.0.1`, where one
//! machine wins each port, so there a test cannot choose which machine a request enters through.

mod formation;

use std::collections::BTreeSet;
use std::error::Error;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bi::Operator;
use big_iron_identity::{Identity, SERVER_NAME, join_tls};
use big_iron_mainframe::Component;
use big_iron_mainframe::api::MainframeStatus;
use formation::{
    TestResult, build_component, form, form_on, free_port, hello_component, wait_status,
};
use http_body_util::{BodyExt, Empty};
use hyper::body::{Body, Bytes, Incoming};
use hyper::header::{HOST, RETRY_AFTER};
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use serde::Deserialize;
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;

/// How long an app may take to answer 200 after it is deployed or redeployed.
const ANSWERS_WITHIN: Duration = Duration::from_secs(60);
/// How long a deployed app may take to be placed.
const PLACED_WITHIN: Duration = Duration::from_secs(30);
/// The longest one request may take, from connecting to the end of the body.
const REQUEST_LIMIT: Duration = Duration::from_secs(40);
const POLL: Duration = Duration::from_millis(200);
const HELLO: &str = "hello from big iron\n";
const MISBEHAVE: &str = "misbehave\n";
/// The header that names the machine whose unit answered.
const MACHINE_HEADER: &str = "x-big-iron-machine";
/// The names `form_on` gives its machines, in the order of its addresses.
#[cfg(target_os = "linux")]
const MACHINES: [&str; 3] = ["first", "second", "third"];
/// A valid component with nothing in it: no HTTP handler, so it loads nowhere.
const EMPTY_COMPONENT: [u8; 8] = [0x00, 0x61, 0x73, 0x6d, 0x0d, 0x00, 0x01, 0x00];

/// The guest that misbehaves on purpose, from the units tests, built once per test run.
fn misbehave_component() -> TestResult<PathBuf> {
    static BUILT: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    Ok(BUILT
        .get_or_init(|| build_component("crates/units/tests/guests/misbehave", "misbehave"))
        .clone()?)
}

/// The addresses of the machines in the tests that run everywhere: three on Linux, and the one
/// loopback address elsewhere.
fn loopbacks() -> [Ipv4Addr; 3] {
    if cfg!(target_os = "linux") {
        [
            Ipv4Addr::new(127, 0, 0, 1),
            Ipv4Addr::new(127, 0, 0, 2),
            Ipv4Addr::new(127, 0, 0, 3),
        ]
    } else {
        [Ipv4Addr::LOCALHOST; 3]
    }
}

/// Every distinct address at which `port` is reached through the machines on `ips`.
fn entrances(ips: [Ipv4Addr; 3], port: u16) -> Vec<SocketAddr> {
    let distinct: BTreeSet<Ipv4Addr> = ips.into_iter().collect();
    distinct
        .into_iter()
        .map(|ip| SocketAddr::from((ip, port)))
        .collect()
}

/// An app's answer, read whole.
#[derive(Debug)]
struct Reply {
    status: StatusCode,
    /// The `x-big-iron-machine` header.
    machine: Option<String>,
    /// Whether it says `retry-after: 1`.
    retry_after: bool,
    body: String,
}

/// Sends `request` on a fresh HTTP/1.1 connection to `address` and returns the response once its
/// status and headers have arrived.
async fn send<B>(address: SocketAddr, request: Request<B>) -> TestResult<Response<Incoming>>
where
    B: Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let tcp = TcpStream::connect(address).await?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tcp)).await?;
    // Drives the connection until the answer is read and the sender is dropped.
    tokio::spawn(connection);
    Ok(tokio::time::timeout(REQUEST_LIMIT, sender.send_request(request)).await??)
}

/// Reads a whole response.
async fn read(response: Response<Incoming>) -> TestResult<Reply> {
    let status = response.status();
    let machine = match response.headers().get(MACHINE_HEADER) {
        Some(value) => Some(value.to_str()?.to_owned()),
        None => None,
    };
    let retry_after = response
        .headers()
        .get(RETRY_AFTER)
        .is_some_and(|value| value == "1");
    let body = tokio::time::timeout(REQUEST_LIMIT, response.into_body().collect())
        .await??
        .to_bytes();
    Ok(Reply {
        status,
        machine,
        retry_after,
        body: String::from_utf8(body.to_vec())?,
    })
}

/// `GET path` on the app port at `address`.
async fn get(address: SocketAddr, path: &str) -> TestResult<Reply> {
    let request = Request::get(path)
        .header(HOST, "app.test")
        .body(Empty::<Bytes>::new())?;
    read(send(address, request).await?).await
}

/// Asks `GET path` at `address` until the answer passes `check`, for at most a minute. Failed
/// requests count as answers that do not pass.
async fn wait_for(
    address: SocketAddr,
    path: &str,
    what: &str,
    check: impl Fn(&Reply) -> bool,
) -> TestResult<Reply> {
    let deadline = Instant::now() + ANSWERS_WITHIN;
    loop {
        let last = match get(address, path).await {
            Ok(reply) if check(&reply) => return Ok(reply),
            Ok(reply) => format!("{reply:?}"),
            Err(error) => error.to_string(),
        };
        if Instant::now() >= deadline {
            return Err(format!("{address}{path} did not answer {what}; last: {last}").into());
        }

        tokio::time::sleep(POLL).await;
    }
}

/// Asks `GET path` at `address` until the app answers 200: a unit that is still starting is not
/// a failure.
async fn wait_ok(address: SocketAddr, path: &str) -> TestResult<Reply> {
    wait_for(address, path, "200", |reply| reply.status == StatusCode::OK).await
}

/// The machine the status places `app` on.
fn placement(status: &MainframeStatus, app: &str) -> Option<String> {
    status
        .status
        .apps
        .iter()
        .find(|line| line.name.as_str() == app)
        .and_then(|line| line.placed_on.clone())
}

/// The part of the operator file these tests read.
#[derive(Deserialize)]
struct OperatorFile {
    identity: Identity,
}

/// One `GET` on the mainframe port at `address`, with the TLS settings `tls`; its status.
async fn mainframe_get(
    tls: Arc<ClientConfig>,
    address: SocketAddr,
    path: &str,
) -> TestResult<StatusCode> {
    let tcp = TcpStream::connect(address).await?;
    let tls = TlsConnector::from(tls)
        .connect(ServerName::try_from(SERVER_NAME)?, tcp)
        .await?;
    let (mut sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls)).await?;
    tokio::spawn(connection);
    let request =
        Request::get(format!("https://{SERVER_NAME}{path}")).body(Empty::<Bytes>::new())?;
    let response = tokio::time::timeout(REQUEST_LIMIT, sender.send_request(request)).await??;
    Ok(response.status())
}

/// An operator whose only endpoint is the machine named `name`.
fn operator_on(path: &Path, status: &MainframeStatus, name: &str) -> TestResult<Operator> {
    let address = status
        .status
        .machines
        .iter()
        .find(|line| line.name == name)
        .ok_or("the machine is listed")?
        .address;
    Ok(Operator::load(path)?.with_endpoints(vec![address]))
}

#[tokio::test(flavor = "multi_thread")]
async fn every_app_port_answers_with_its_unit_and_only_machines_reach_units() -> TestResult {
    let hello = std::fs::read(hello_component()?)?;
    let formation = form("ingress-ports").await?;
    let operator = &formation.operator;

    // The demo component under three names, one per machine.
    let mut apps = Vec::new();
    for name in ["alpha", "beta", "gamma"] {
        let port = free_port()?;
        operator.deploy(name, port, hello.clone()).await?;
        apps.push((name, port));
    }

    let status = wait_status(operator, PLACED_WITHIN, "three apps placed", |status| {
        apps.iter()
            .all(|(name, _)| placement(status, name).is_some())
    })
    .await?;
    let machines: BTreeSet<String> = apps
        .iter()
        .filter_map(|(name, _)| placement(&status, name))
        .collect();
    assert_eq!(machines.len(), 3, "{:?}", status.status.apps);

    // One machine wins each port here, perhaps the one with the unit, perhaps another that
    // passes the request on. Either way the unit's machine answers.
    for (name, port) in &apps {
        let placed = placement(&status, name).ok_or("placed")?;
        let reply = wait_ok(SocketAddr::from((Ipv4Addr::LOCALHOST, *port)), "/").await?;
        assert_eq!(reply.body, HELLO);
        assert_eq!(reply.machine.as_deref(), Some(placed.as_str()));
        println!(
            "port {port} ({name}): answered by {placed}; whether the machine holding the port \
             forwarded the request cannot be seen from here"
        );
    }

    // `/unit/` is for machines: an operator and an anonymous caller are both refused.
    let file: OperatorFile = toml::from_str(&std::fs::read_to_string(&formation.path)?)?;
    let authority = formation.machines[0].join_address().authority;
    for (caller, tls) in [
        ("an operator", file.identity.client_tls()?),
        ("an anonymous caller", join_tls(&authority)?),
    ] {
        for machine in &formation.machines {
            let status = mainframe_get(Arc::clone(&tls), machine.address(), "/unit/alpha/").await?;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{caller} at {}",
                machine.address()
            );
        }
    }

    for machine in formation.machines {
        machine.stop().await;
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_redeploy_never_answers_with_the_old_component_and_a_failed_load_says_why() -> TestResult
{
    let hello = std::fs::read(hello_component()?)?;
    let misbehave = std::fs::read(misbehave_component()?)?;
    let ips = loopbacks();
    let formation = form_on("ingress-redeploy", ips).await?;
    let operator = &formation.operator;
    let port = free_port()?;
    let entrances = entrances(ips, port);

    operator.deploy("demo", port, hello).await?;
    let reply = wait_ok(entrances[0], "/").await?;
    assert_eq!(reply.body, HELLO);

    // A machine never answers with a component other than the one its own copy of the state
    // names, so watch the state of the machine that runs the unit.
    let status = operator.status().await?;
    let unit = placement(&status, "demo").ok_or("demo is placed")?;
    let on_unit = operator_on(&formation.path, &status, &unit)?;
    let digest = Component::new(misbehave.clone()).digest_hex();
    operator.deploy("demo", port, misbehave).await?;
    wait_status(
        &on_unit,
        ANSWERS_WITHIN,
        "the unit's machine to name the new component",
        |status| {
            status
                .status
                .apps
                .iter()
                .any(|line| line.name.as_str() == "demo" && line.digest == digest)
        },
    )
    .await?;

    // From now on every answer, through any machine, is 503 or the new component, and soon the
    // new component everywhere.
    let deadline = Instant::now() + ANSWERS_WITHIN;
    let mut answered = BTreeSet::new();
    while answered.len() < entrances.len() {
        for entrance in &entrances {
            let reply = get(*entrance, "/").await?;
            match (reply.status, reply.body.as_str()) {
                (StatusCode::OK, MISBEHAVE) => {
                    answered.insert(*entrance);
                }

                (StatusCode::SERVICE_UNAVAILABLE, _) => {}
                _ => return Err(format!("{entrance} answered {reply:?} after the redeploy").into()),
            }
        }

        if Instant::now() >= deadline {
            return Err(format!("only {answered:?} answered {MISBEHAVE:?}").into());
        }

        tokio::time::sleep(POLL).await;
    }

    // A valid component that is not an HTTP app, under the same name: it loads nowhere, and
    // every machine says why.
    operator
        .deploy("demo", port, EMPTY_COMPONENT.to_vec())
        .await?;
    for entrance in &entrances {
        let reply = wait_for(*entrance, "/", "that the unit failed to load", |reply| {
            reply.status == StatusCode::SERVICE_UNAVAILABLE
                && reply.retry_after
                && reply.body.starts_with("unit failed to load:")
        })
        .await?;
        println!("{entrance}: {}", reply.body.trim_end());
    }

    let status = operator.status().await?;
    assert!(placement(&status, "demo").is_some(), "{:?}", status.status);

    for machine in formation.machines {
        machine.stop().await;
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_unit_does_not_stall_the_machine() -> TestResult {
    let hello = std::fs::read(hello_component()?)?;
    let misbehave = std::fs::read(misbehave_component()?)?;
    let ips = loopbacks();
    let formation = form_on("ingress-busy", ips).await?;
    let operator = &formation.operator;
    let port = free_port()?;
    let entrance = SocketAddr::from((ips[0], port));
    operator.deploy("spinner", port, misbehave).await?;
    assert_eq!(wait_ok(entrance, "/").await?.body, MISBEHAVE);

    // Four requests that compute until their deadline take every place the unit's machine has.
    let spinning: Vec<_> = (0..4)
        .map(|_| {
            tokio::spawn(async move {
                get(entrance, "/spin")
                    .await
                    .map(|reply| reply.status)
                    .map_err(|error| error.to_string())
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_secs(1)).await;

    let asked = Instant::now();
    tokio::time::timeout(Duration::from_secs(2), operator.status()).await??;
    println!("status answered in {:?}", asked.elapsed());
    let asked = Instant::now();
    tokio::time::timeout(
        Duration::from_secs(10),
        operator.deploy("other", free_port()?, hello),
    )
    .await??;
    println!("a deploy completed in {:?}", asked.elapsed());

    // The requests were still spinning the whole time.
    for spin in &spinning {
        assert!(!spin.is_finished(), "a spinning request ended early");
    }

    for spin in spinning {
        spin.abort();
    }

    for machine in formation.machines {
        machine.stop().await;
    }

    Ok(())
}

/// A request body of `left` parts of 64 KiB, sent without a length, so it travels chunked.
#[cfg(target_os = "linux")]
struct Chunks {
    left: usize,
}

#[cfg(target_os = "linux")]
impl Body for Chunks {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, Self::Error>>> {
        if self.left == 0 {
            return std::task::Poll::Ready(None);
        }

        self.left -= 1;
        std::task::Poll::Ready(Some(Ok(hyper::body::Frame::data(Bytes::from(vec![
            7_u8;
            64 * 1024
        ])))))
    }
}

/// The address of `port` on each machine, and which of them has the unit of `app`.
#[cfg(target_os = "linux")]
fn unit_and_others(
    status: &MainframeStatus,
    app: &str,
    port: u16,
) -> TestResult<(String, SocketAddr, Vec<SocketAddr>)> {
    let unit = placement(status, app).ok_or("the app is placed")?;
    let mut others = Vec::new();
    let mut at_unit = None;
    for (name, ip) in MACHINES.iter().zip(loopbacks()) {
        let address = SocketAddr::from((ip, port));
        if *name == unit {
            at_unit = Some(address);
        } else {
            others.push(address);
        }
    }

    Ok((unit, at_unit.ok_or("the unit's machine is known")?, others))
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn every_machine_answers_for_the_app_and_passes_requests_on_intact() -> TestResult {
    use hyper::header::CONNECTION;

    let hello = std::fs::read(hello_component()?)?;
    let misbehave = std::fs::read(misbehave_component()?)?;
    let formation = form_on("ingress-forward", loopbacks()).await?;
    let operator = &formation.operator;
    let on_first =
        Operator::load(&formation.path)?.with_endpoints(vec![formation.machines[0].address()]);

    // A request made as soon as the first machine sees the placement gets an answer, never a
    // connection error.
    let port = free_port()?;
    operator.deploy("hello", port, hello).await?;
    let status = wait_status(&on_first, PLACED_WITHIN, "hello placed", |status| {
        placement(status, "hello").is_some()
    })
    .await?;
    let reply = get(SocketAddr::from((loopbacks()[0], port)), "/").await?;
    assert!(
        reply.status == StatusCode::OK
            || (reply.status == StatusCode::SERVICE_UNAVAILABLE && reply.retry_after),
        "{reply:?}"
    );

    let (unit, at_unit, others) = unit_and_others(&status, "hello", port)?;
    let reply = wait_ok(at_unit, "/").await?;
    assert_eq!(reply.body, HELLO);
    assert_eq!(reply.machine.as_deref(), Some(unit.as_str()));
    for other in &others {
        let reply = wait_ok(*other, "/").await?;
        assert_eq!(reply.body, HELLO);
        assert_eq!(reply.machine.as_deref(), Some(unit.as_str()));

        let reply = get(*other, "/echo?abc").await?;
        assert_eq!((reply.status, reply.body.as_str()), (StatusCode::OK, "abc"));

        // Paths that look like the mainframe's are the app's own.
        for path in ["/api/status", "/unit/hello/"] {
            let reply = get(*other, path).await?;
            assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}: {reply:?}");
            assert_eq!(reply.machine.as_deref(), Some(unit.as_str()), "{path}");
        }
    }

    // The misbehaving guest as a second app, reached through a machine that does not have it.
    let port = free_port()?;
    operator.deploy("misbehave", port, misbehave).await?;
    let status = wait_status(operator, PLACED_WITHIN, "misbehave placed", |status| {
        placement(status, "misbehave").is_some()
    })
    .await?;
    let (_, _, others) = unit_and_others(&status, "misbehave", port)?;
    let through = others[0];
    assert_eq!(wait_ok(through, "/").await?.body, MISBEHAVE);

    let request = Request::post("/count")
        .header(HOST, "app.test")
        .body(Chunks { left: 48 })?;
    let reply = read(send(through, request).await?).await?;
    assert_eq!(
        (reply.status, reply.body.as_str()),
        (StatusCode::OK, "3145728")
    );

    let request = Request::get("/headers")
        .header(HOST, "app.test")
        .header(CONNECTION, "x-hop")
        .header("x-hop", "1")
        .header("x-ordinary", "yes")
        .body(Empty::<Bytes>::new())?;
    let reply = read(send(through, request).await?).await?;
    assert!(
        !reply.body.lines().any(|name| name == "x-hop"),
        "{}",
        reply.body
    );
    assert!(
        reply.body.lines().any(|name| name == "x-ordinary"),
        "{}",
        reply.body
    );

    let request = Request::get("/cut")
        .header(HOST, "app.test")
        .body(Empty::<Bytes>::new())?;
    let response = send(through, request).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let mut received = Vec::new();
    let ending = loop {
        match tokio::time::timeout(REQUEST_LIMIT, body.frame()).await? {
            Some(Ok(frame)) => received.extend_from_slice(&frame.into_data().unwrap_or_default()),
            Some(Err(error)) => break Some(error),
            None => break None,
        }
    };
    assert_eq!(received, b"partial\n");
    assert!(ending.is_some(), "the cut body ended cleanly");

    for machine in formation.machines {
        machine.stop().await;
    }

    Ok(())
}
