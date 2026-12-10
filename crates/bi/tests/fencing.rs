//! A machine that no longer belongs stops serving, end to end, with the real time constants. One
//! that cannot hear the mainframe answers app requests with 503 once its serving lease has run
//! out; one that can hear it and sees itself marked down stops. An operator retires a machine
//! with `decommission`, which is also the only way a test can mark a live machine down.
//!
//! On Linux the machines get `127.0.0.1`, `127.0.0.2` and `127.0.0.3`, so a request can enter
//! through a chosen machine. macOS has only `127.0.0.1`, where one machine wins each app port and
//! another binds it within a second of that machine stopping.

mod formation;

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::time::Duration;

use bi::{Operator, OperatorError};
use big_iron::machine::{Machine, MachineError};
use big_iron::transport::{
    Access, BoundListener, DEFAULT_MESSAGE_LIMIT, GrpcMethod, Listener, RouteTable, Services,
};
use big_iron_identity::{Authority, JoinAddress, PendingIdentity, Role};
use big_iron_mainframe::api::{JoinRequest, JoinResponse, Joined, MainframeStatus};
use big_iron_mainframe::{Claim, MachineStatus, NodeId, State};
use big_iron_proto::connect::bigiron::v1::{
    JOIN_SERVICE_JOIN_SPEC, JoinService, OPERATOR_SERVICE_GET_STATUS_SPEC, OperatorService,
};
use big_iron_proto::generated::bigiron::v1 as proto;
use connectrpc::{
    ConnectError, Encodable, ErrorCode, RequestContext, Response, ServiceRequest, ServiceResult,
};
use formation::{
    Formation, OPERATOR, TestResult, form, form_on, free_port, hello_component, join, scratch,
    wait_status,
};
use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use hyper::header::{HOST, RETRY_AFTER};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio::time::Instant;

/// What a machine out of contact with the mainframe answers every app request with.
const DISCONNECTED: &str = "machine is disconnected from the mainframe\n";
/// The names `form_on` gives its machines, in the order of its addresses.
const NAMES: [&str; 3] = ["first", "second", "third"];
/// How long a machine cut off from the mainframe may take to say so: the 10-second serving lease
/// and some room.
const DISCONNECTED_WITHIN: Duration = Duration::from_secs(25);
/// How long a decommissioned machine may take to learn that it was marked down.
const MARKED_DOWN_WITHIN: Duration = Duration::from_secs(30);
/// How long deployed apps may take to be placed, a fourth machine to become a member, and an app
/// to answer from its new machine.
const SETTLED_WITHIN: Duration = Duration::from_secs(60);
/// How long the app port is watched across an election.
const ELECTION_WATCH: Duration = Duration::from_secs(20);
/// The longest one request may take, from connecting to the end of the body.
const REQUEST_LIMIT: Duration = Duration::from_secs(10);
/// What a stand-in answers a method it does not list, which the gate never lets through.
const NOT_LISTED: &str = "the stand-in serves only GetStatus";
const POLL: Duration = Duration::from_millis(200);
/// The header that names the machine whose unit answered.
const MACHINE_HEADER: &str = "x-big-iron-machine";

/// The addresses of the machines: three on Linux, and the one loopback address elsewhere.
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

/// The position of the machine `name` in [`NAMES`], and so in a formation and in [`loopbacks`].
fn position(name: &str) -> TestResult<usize> {
    NAMES
        .iter()
        .position(|known| *known == name)
        .ok_or_else(|| format!("{name} is not one of the three machines").into())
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

impl Reply {
    fn disconnected(&self) -> bool {
        self.status == StatusCode::SERVICE_UNAVAILABLE
            && self.retry_after
            && self.body == DISCONNECTED
    }
}

/// `GET /` on the app port at `address`, on a fresh HTTP/1.1 connection.
async fn get(address: SocketAddr) -> TestResult<Reply> {
    let tcp = TcpStream::connect(address).await?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tcp)).await?;
    // Drives the connection until the answer is read and the sender is dropped.
    tokio::spawn(connection);
    let request = Request::get("/")
        .header(HOST, "app.test")
        .body(Empty::<Bytes>::new())?;
    let response = tokio::time::timeout(REQUEST_LIMIT, sender.send_request(request)).await??;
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

/// Asks `GET /` at `address` until the answer passes `check`, for at most `limit`. Failed
/// requests count as answers that do not pass.
async fn wait_reply(
    address: SocketAddr,
    limit: Duration,
    what: &str,
    check: impl Fn(&Reply) -> bool,
) -> TestResult<Reply> {
    let deadline = Instant::now() + limit;
    loop {
        let last = match get(address).await {
            Ok(reply) if check(&reply) => return Ok(reply),
            Ok(reply) => format!("{reply:?}"),
            Err(error) => error.to_string(),
        };
        if Instant::now() >= deadline {
            return Err(format!("{address} did not answer {what}; last: {last}").into());
        }

        tokio::time::sleep(POLL).await;
    }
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

/// The status of the machine `name`.
fn status_of(status: &MainframeStatus, name: &str) -> Option<MachineStatus> {
    status
        .status
        .machines
        .iter()
        .find(|line| line.name == name)
        .map(|line| line.status)
}

/// The voters, as a set.
fn voters(status: &MainframeStatus) -> BTreeSet<NodeId> {
    status.status.voters.iter().copied().collect()
}

/// Runs the built `bi` with `--config <config>` and `arguments`, off the async workers.
async fn bi(config: &Path, arguments: Vec<String>) -> TestResult<Output> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_bi"));
    command.arg("--config").arg(config).args(arguments);
    Ok(tokio::task::spawn_blocking(move || command.output()).await??)
}

/// Three machines on [`loopbacks`] with the demo app deployed as each of `apps`, every app placed.
struct Deployed {
    /// The operator file.
    path: PathBuf,
    /// The operator, reaching the mainframe through every machine.
    operator: Operator,
    /// `first`, `second` and `third`, in that order.
    machines: Vec<Machine>,
    /// Each app's port.
    ports: Vec<u16>,
}

/// Forms a mainframe of three machines for `test` and deploys the demo app as each of `apps`.
/// Returns once every app is placed.
async fn deployed(test: &str, apps: &[&str]) -> TestResult<Deployed> {
    let formation = form_on(test, loopbacks()).await?;
    let hello = std::fs::read(hello_component()?)?;
    let mut ports = Vec::new();
    for app in apps {
        let port = free_port()?;
        formation.operator.deploy(app, port, hello.clone()).await?;
        ports.push(port);
    }

    let endpoints = formation.machines.iter().map(Machine::address).collect();
    let operator = Operator::load(&formation.path)?.with_endpoints(endpoints);
    wait_status(&operator, SETTLED_WITHIN, "every app placed", |status| {
        apps.iter().all(|app| placement(status, app).is_some())
    })
    .await?;
    Ok(Deployed {
        path: formation.path,
        operator,
        machines: formation.machines,
        ports,
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_cut_off_from_the_mainframe_stops_serving_apps() -> TestResult {
    let Deployed {
        path,
        machines,
        ports,
        ..
    } = deployed("fencing-cut-off", &["hello"]).await?;
    let port = *ports.first().ok_or("one app")?;
    let ips = loopbacks();
    let entrance = SocketAddr::from((ips[0], port));
    let before = wait_reply(entrance, SETTLED_WITHIN, "200", |reply| {
        reply.status == StatusCode::OK
    })
    .await?;
    assert_eq!(before.status, StatusCode::OK);

    // `first` survives; the other two stop, so it can no longer hear a majority.
    let mut machines = machines.into_iter();
    let survivor = machines.next().ok_or("first")?;
    for machine in machines {
        machine.stop().await;
    }

    let on_survivor = Operator::load(&path)?.with_endpoints(vec![survivor.address()]);
    let status = wait_status(
        &on_survivor,
        DISCONNECTED_WITHIN,
        "the survivor disconnected",
        |status| !status.connected,
    )
    .await?;
    assert!(!status.connected);

    // The survivor may first need a moment to bind a port a stopped machine held.
    let reply = wait_reply(
        entrance,
        Duration::from_secs(5),
        "disconnected",
        Reply::disconnected,
    )
    .await?;
    assert_eq!(reply.machine, None);

    survivor.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_election_is_not_a_disconnection() -> TestResult {
    // Three apps, one on each machine, so one runs on a follower.
    let apps = ["alpha", "beta", "gamma"];
    let Deployed {
        operator,
        machines,
        ports,
        ..
    } = deployed("fencing-election", &apps).await?;
    let status = operator.status().await?;
    let leader = status.leader.clone().ok_or("a leader")?;
    let (app, port) = apps
        .iter()
        .zip(&ports)
        .find(|(app, _)| placement(&status, app).is_some_and(|machine| machine != leader))
        .ok_or("an app on a follower")?;
    let runs_it = placement(&status, app).ok_or("the app is placed")?;
    let entrance = SocketAddr::from((loopbacks()[position(&runs_it)?], *port));
    wait_reply(entrance, SETTLED_WITHIN, "200", |reply| {
        reply.status == StatusCode::OK
    })
    .await?;

    let mut machines: Vec<Option<Machine>> = machines.into_iter().map(Some).collect();
    machines
        .get_mut(position(&leader)?)
        .and_then(Option::take)
        .ok_or("the leader")?
        .stop()
        .await;

    let deadline = Instant::now() + ELECTION_WATCH;
    let mut answered = 0;
    while Instant::now() < deadline {
        // A refused connection, while another machine binds a port the leader held, is not an
        // answer.
        if let Ok(reply) = get(entrance).await {
            assert!(!reply.disconnected(), "{app} on {runs_it}: {reply:?}");
            if reply.status == StatusCode::OK {
                answered += 1;
            }
        }

        tokio::time::sleep(POLL).await;
    }

    assert!(answered > 0, "{app} on {runs_it} never answered 200");
    for machine in machines.into_iter().flatten() {
        machine.stop().await;
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_decommissioned_machine_stops_and_its_app_answers_from_another() -> TestResult {
    let Deployed {
        path,
        operator,
        machines,
        ports,
    } = deployed("fencing-retire", &["hello"]).await?;
    let port = *ports.first().ok_or("one app")?;
    let status = operator.status().await?;
    let retired = placement(&status, "hello").ok_or("hello is placed")?;
    let endpoints: Vec<String> = machines
        .iter()
        .map(|machine| machine.address().to_string())
        .collect();
    let mut machines: Vec<Option<Machine>> = machines.into_iter().map(Some).collect();
    let mut machine = machines
        .get_mut(position(&retired)?)
        .and_then(Option::take)
        .ok_or("the machine that runs hello")?;

    // Through the binary, as a person would.
    let mut arguments: Vec<String> = endpoints
        .iter()
        .flat_map(|endpoint| ["--endpoint".to_owned(), endpoint.clone()])
        .collect();
    arguments.extend(["machine", "decommission", &retired].map(str::to_owned));
    let output = bi(&path, arguments).await?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout)?,
        format!("decommissioned {retired}\n")
    );

    let stopped = tokio::time::timeout(MARKED_DOWN_WITHIN, machine.stopped()).await?;
    assert!(
        matches!(stopped, Err(MachineError::MarkedDown)),
        "{stopped:?}"
    );
    machine.stop().await;

    let others: Vec<&Machine> = machines.iter().flatten().collect();
    let on_others = Operator::load(&path)?
        .with_endpoints(others.iter().map(|machine| machine.address()).collect());
    let status = wait_status(
        &on_others,
        SETTLED_WITHIN,
        "the machine down and hello placed elsewhere",
        |status| {
            status_of(status, &retired) == Some(MachineStatus::Down)
                && placement(status, "hello").is_some_and(|machine| machine != retired)
        },
    )
    .await?;
    let moved = placement(&status, "hello").ok_or("hello is placed")?;
    let entrance = SocketAddr::from((loopbacks()[position(&moved)?], port));
    wait_reply(
        entrance,
        SETTLED_WITHIN,
        "200 from the new machine",
        |reply| reply.status == StatusCode::OK && reply.machine.as_deref() == Some(moved.as_str()),
    )
    .await?;

    // Twice, and a name no machine has: each refused with a sentence that says why. The first is
    // the mainframe's rejection, the second a name it does not know.
    let again = on_others
        .decommission(&retired)
        .await
        .err()
        .ok_or("a second decommission is refused")?;
    assert!(again.to_string().contains("is already down"), "{again}");
    assert!(matches!(again, OperatorError::Rejected(_)), "{again:?}");
    let unknown = on_others
        .decommission("nobody")
        .await
        .err()
        .ok_or("an unknown name is refused")?;
    assert!(
        unknown
            .to_string()
            .contains("there is no machine named nobody"),
        "{unknown}"
    );
    assert!(
        matches!(
            unknown,
            OperatorError::Refused {
                code: ErrorCode::NotFound,
                ..
            }
        ),
        "{unknown:?}"
    );

    for machine in machines.into_iter().flatten() {
        machine.stop().await;
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_decommissioned_non_voting_member_learns_it_and_stops() -> TestResult {
    let Formation {
        path,
        operator,
        machines,
    } = form("fencing-retire-spare").await?;
    let mut fourth = join(&operator, "fourth", Ipv4Addr::LOCALHOST).await?;
    let spare = fourth.node();
    let endpoints = machines.iter().map(Machine::address).collect();
    let on_three = Operator::load(&path)?.with_endpoints(endpoints);
    let before = wait_status(
        &on_three,
        SETTLED_WITHIN,
        "the fourth machine up and not voting",
        |status| {
            status_of(status, "fourth") == Some(MachineStatus::Up)
                && status.status.voters.len() == 3
                && !status.status.voters.contains(&spare)
        },
    )
    .await?;

    on_three.decommission("fourth").await?;
    let stopped = tokio::time::timeout(MARKED_DOWN_WITHIN, fourth.stopped()).await?;
    assert!(
        matches!(stopped, Err(MachineError::MarkedDown)),
        "{stopped:?}"
    );
    fourth.stop().await;

    let status = wait_status(
        &on_three,
        SETTLED_WITHIN,
        "the fourth machine down",
        |status| status_of(status, "fourth") == Some(MachineStatus::Down),
    )
    .await?;
    assert_eq!(voters(&status), voters(&before));

    for machine in machines {
        machine.stop().await;
    }

    Ok(())
}

/// The stand-in's `JoinService`: it gives every operator key its certificate.
struct StandInJoin {
    authority: Arc<Authority>,
}

impl JoinService for StandInJoin {
    async fn join<'a>(
        &'a self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, proto::JoinRequest>,
    ) -> ServiceResult<impl Encodable<proto::JoinResponse> + Send + use<'a>> {
        let JoinRequest { key, claim } = JoinRequest::try_from(request.to_owned_message())
            .map_err(|error| ConnectError::invalid_argument(error.to_string()))?;
        let Claim::Operator { name } = claim else {
            return Err(ConnectError::invalid_argument("only operators"));
        };
        let certificate = self
            .authority
            .issue(&key, &Role::Operator { name })
            .map_err(|error| ConnectError::internal(error.to_string()))?;
        let joined = Joined {
            certificate,
            authority: self.authority.certificate().clone(),
        };
        Response::ok(proto::JoinResponse::from(JoinResponse::Joined(joined)))
    }
}

/// The stand-in's `OperatorService`: `GetStatus` answers with `answer`. It is the only method
/// listed, so the gate never lets the others through.
struct StandInStatus {
    answer: proto::GetStatusResponse,
}

impl OperatorService for StandInStatus {
    async fn get_status<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, proto::GetStatusRequest>,
    ) -> ServiceResult<impl Encodable<proto::GetStatusResponse> + Send + use<'a>> {
        Response::ok(self.answer.clone())
    }

    async fn commission<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, proto::CommissionRequest>,
    ) -> ServiceResult<impl Encodable<proto::CommissionResponse> + Send + use<'a>> {
        Err::<Response<proto::CommissionResponse>, _>(ConnectError::unimplemented(NOT_LISTED))
    }

    async fn deploy<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, proto::DeployRequest>,
    ) -> ServiceResult<impl Encodable<proto::DeployResponse> + Send + use<'a>> {
        Err::<Response<proto::DeployResponse>, _>(ConnectError::unimplemented(NOT_LISTED))
    }

    async fn decommission<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, proto::DecommissionRequest>,
    ) -> ServiceResult<impl Encodable<proto::DecommissionResponse> + Send + use<'a>> {
        Err::<Response<proto::DecommissionResponse>, _>(ConnectError::unimplemented(NOT_LISTED))
    }
}

/// A stand-in for a machine of the mainframe of `authority`, on loopback: it gives an operator
/// key its certificate on `JoinService/Join` and answers `OperatorService/GetStatus` with an
/// empty status that names `leader` and says `connected`. It runs no consensus, so a test can
/// choose what it says.
async fn stand_in(
    authority: &Arc<Authority>,
    node: NodeId,
    leader: &str,
    connected: bool,
) -> TestResult<Listener> {
    let key = PendingIdentity::generate()?;
    let certificate = authority.issue(&key.public_key(), &Role::Machine { node })?;
    let identity = key.complete(
        certificate,
        authority.certificate().clone(),
        &authority.certificate().fingerprint(),
    )?;

    let join = Arc::new(StandInJoin {
        authority: Arc::clone(authority),
    });
    let answer = MainframeStatus {
        status: State::default().status(),
        leader: Some(leader.to_owned()),
        authority: authority.certificate().fingerprint(),
        connected,
    };
    let status = Arc::new(StandInStatus {
        answer: proto::GetStatusResponse::try_from(answer)?,
    });
    let services = Services::new()
        .add(
            join,
            &[GrpcMethod::new(
                JOIN_SERVICE_JOIN_SPEC.procedure,
                Access::Anyone,
                DEFAULT_MESSAGE_LIMIT,
            )],
        )
        .add(
            status,
            &[GrpcMethod::new(
                OPERATOR_SERVICE_GET_STATUS_SPEC.procedure,
                Access::OperatorOnly,
                DEFAULT_MESSAGE_LIMIT,
            )],
        );

    let bound = BoundListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
    let table = RouteTable {
        routes: Vec::new(),
        services,
    };
    Ok(bound.serve(&identity, table)?)
}

#[tokio::test(flavor = "multi_thread")]
async fn status_comes_from_a_connected_machine_whichever_order_the_endpoints_are_in() -> TestResult
{
    let authority = Arc::new(Authority::create()?);
    let connected = stand_in(&authority, 1, "connected", true).await?;
    let disconnected = stand_in(&authority, 2, "disconnected", false).await?;
    let (good, stale) = (connected.address(), disconnected.address());

    let path = scratch("fencing-status")?.join("operator.toml");
    Operator::init(&path, OPERATOR)?;
    let address = JoinAddress {
        authority: authority.certificate().fingerprint(),
        endpoints: vec![good],
    };
    Operator::connect(&path, &address, Vec::new()).await?;

    for endpoints in [vec![stale, good], vec![good, stale]] {
        let operator = Operator::load(&path)?.with_endpoints(endpoints.clone());
        let status = operator.status().await?;
        assert_eq!(status.leader.as_deref(), Some("connected"), "{endpoints:?}");
        assert!(status.connected);
        assert_eq!(operator.status_from().await?.0, good);
    }

    // With only disconnected machines answering, the first answer, with a warning from the
    // binary. A machine that does not answer at all is skipped.
    let nothing = SocketAddr::from((Ipv4Addr::LOCALHOST, free_port()?));
    let operator = Operator::load(&path)?.with_endpoints(vec![nothing, stale]);
    let (endpoint, status) = operator.status_from().await?;
    assert_eq!(endpoint, stale);
    assert!(!status.connected);

    let mut arguments: Vec<String> = [nothing, stale]
        .iter()
        .flat_map(|endpoint| ["--endpoint".to_owned(), endpoint.to_string()])
        .collect();
    arguments.extend(["mainframe", "status"].map(str::to_owned));
    let output = bi(&path, arguments.clone()).await?;
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stderr)?,
        format!("warning: {stale} is disconnected from the mainframe; this may be out of date\n")
    );
    assert!(String::from_utf8(output.stdout)?.starts_with("MAINFRAME  "));

    // With a connected machine among them, no warning.
    let mut with_good = vec!["--endpoint".to_owned(), good.to_string()];
    with_good.extend(arguments);
    let output = bi(&path, with_good).await?;
    assert!(output.status.success());
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    connected.stop().await;
    disconnected.stop().await;
    Ok(())
}
