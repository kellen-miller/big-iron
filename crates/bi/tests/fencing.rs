//! A machine that no longer belongs stops serving, end to end, with the real time constants. One
//! that cannot hear the mainframe answers app requests with 503 once its serving lease has run
//! out; one that can hear it and sees itself marked down stops. An operator retires a machine
//! with `decommission`, which is also the only way a test can mark a live machine down.
//!
//! On Linux the machines get `127.0.0.1`, `127.0.0.2` and `127.0.0.3`, so a request can enter
//! through a chosen machine. macOS has only `127.0.0.1`, where one machine wins each app port and
//! another binds it within a second of that machine stopping.

mod answered_by;
mod app_reply;
mod command_line;
mod deployed_apps;
mod formation;
mod machine_identity;
mod relay;
mod stand_in;
mod unit_route;

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use app_reply::Reply;
use bi::{Operator, OperatorError};
use big_iron::config::MachineConfig;
use big_iron::machine::{Machine, MachineError};
use big_iron_identity::{Authority, JoinAddress};
use big_iron_mainframe::{MachineStatus, State};
use command_line::bi;
use connectrpc::ErrorCode;
use deployed_apps::{REQUEST_LIMIT, deploy_hello, get_response, placement, status_of, voters};
use formation::{
    Formation, OPERATOR, TestResult, build_component, form, form_on, free_port, join, join_as,
    scratch, wait_status,
};
use hyper::StatusCode;
use machine_identity::machine_tls;
use relay::Relay;
use stand_in::stand_in;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_rustls::rustls::ClientConfig;

/// The node of the machine certificate the tests call `/unit/` with.
const CERTIFIED_NODE: u64 = 9_000_004;
/// How many requests a stateful unit serves at once.
const TURNS: usize = 16;
/// The longest a request that keeps a unit busy may take to be answered.
const BUSY_LIMIT: Duration = Duration::from_secs(40);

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
const POLL: Duration = Duration::from_millis(200);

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

impl Reply {
    fn disconnected(&self) -> bool {
        self.status == StatusCode::SERVICE_UNAVAILABLE
            && self.retry_after
            && self.body == DISCONNECTED
    }
}

/// `GET /` on the app port at `address`, on a fresh HTTP/1.1 connection.
async fn get(address: SocketAddr) -> TestResult<Reply> {
    Reply::read(get_response(address).await?, REQUEST_LIMIT).await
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
    let ports = deploy_hello(&formation.operator, SETTLED_WITHIN, apps).await?;
    let endpoints = formation.machines.iter().map(Machine::address).collect();
    let operator = Operator::load(&formation.path)?.with_endpoints(endpoints);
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
    // What the command says of each app of the machine, and that the machine is down: the command
    // went on asking the other machines once the retired one stopped answering. It names the
    // machine and its node first.
    let printed = String::from_utf8(output.stdout)?;
    let mut lines: Vec<&str> = printed.lines().collect();
    let announced = lines.remove(0);
    assert!(
        announced.starts_with(&format!("decommissioning {retired}, node ")),
        "{printed}"
    );
    let (report, last) = lines.split_at(lines.len().saturating_sub(1));
    assert_eq!(last, [format!("{retired} is down")], "{printed}");
    assert!(
        matches!(report, [line] if line.starts_with("hello moved to ")
            || line.starts_with("hello restarted fresh on ")),
        "{printed}"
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

    // A second decommission succeeds, because the machine is down already. A name no machine has
    // is refused with a sentence that says why.
    // The command then has no node to follow, and says that the machine is down already.
    assert_eq!(on_others.decommission(&retired).await?, None);
    let mut again: Vec<String> = others
        .iter()
        .flat_map(|machine| ["--endpoint".to_owned(), machine.address().to_string()])
        .collect();
    again.extend(["machine", "decommission", &retired].map(str::to_owned));
    let output = bi(&path, again).await?;
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout)?,
        format!("{retired} is down already\n")
    );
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

    assert_eq!(on_three.decommission("fourth").await?, Some(spare));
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

/// The counter's unit on the machine at `at`, called on its `/unit/` route, which needs no app
/// port and reaches no other machine first.
struct UnitCalls {
    tls: Arc<ClientConfig>,
    at: SocketAddr,
}

/// Requests in flight.
type InFlight = JoinHandle<TestResult<Reply>>;

impl UnitCalls {
    /// Calls on the machine at `at`, with a certificate the mainframe of `operator` admits.
    async fn on(operator: &Operator, at: SocketAddr) -> TestResult<UnitCalls> {
        let authority = operator.status().await?.authority;
        let tls = machine_tls(operator, &authority, at, CERTIFIED_NODE).await?;
        Ok(UnitCalls { tls, at })
    }

    /// Sends `GET path` to the unit.
    fn send(&self, path: &str) -> InFlight {
        let (tls, at, path) = (
            Arc::clone(&self.tls),
            self.at,
            format!("/unit/counter{path}"),
        );
        tokio::spawn(async move {
            let response = unit_route::get(tls, at, &path, &[]).await?;
            Reply::read(response, BUSY_LIMIT).await
        })
    }

    /// Takes every turn of the unit with requests that keep it for `millis`, then sends one more,
    /// which waits for a turn. Returns the first ones and the one that waits.
    async fn busy(&self, millis: u32) -> TestResult<(Vec<InFlight>, InFlight)> {
        // The unit runs: the requests that follow get their turns at once.
        self.send("/history").await??;
        let path = format!("/slow?ms={millis}");
        let holding = (0..TURNS).map(|_| self.send(&path)).collect();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let waiting = self.send("/");
        tokio::time::sleep(Duration::from_millis(500)).await;
        Ok((holding, waiting))
    }
}

/// The counter app's component.
fn counter_component() -> TestResult<Vec<u8>> {
    let built = build_component("apps/counter", "counter", "wasm32-wasip3")?;
    Ok(std::fs::read(built)?)
}

/// Waits for every request of `holding` to be answered with a count.
async fn all_counted(holding: Vec<InFlight>) -> TestResult {
    for request in holding {
        let reply = request.await??;
        assert_eq!(reply.status, StatusCode::OK, "{reply:?}");
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_gets_its_turn_after_contact_is_lost_does_not_reach_the_unit() -> TestResult
{
    let Formation {
        path,
        operator,
        machines,
    } = form("fencing-late-turn").await?;
    // Placed before the fourth machine is there, so that it is moved there.
    operator
        .deploy("counter", free_port()?, counter_component()?)
        .await?;
    wait_status(&operator, SETTLED_WITHIN, "the app placed", |status| {
        placement(status, "counter").is_some()
    })
    .await?;

    // A fourth machine, which no one dials but through the relay, and which is never the leader.
    let listen = SocketAddr::from((Ipv4Addr::LOCALHOST, free_port()?));
    let relay = Relay::to(listen).await?;
    let config = MachineConfig {
        name: "fourth".to_owned(),
        listen,
        advertise: Some(relay.address),
        found: false,
        join: None,
        operator: None,
        interfaces: Vec::new(),
    };
    let fourth = join_as(&operator, config).await?;
    let on_fourth = Operator::load(&path)?.with_endpoints(vec![listen]);
    wait_status(&on_fourth, SETTLED_WITHIN, "the fourth up", |status| {
        status_of(status, "fourth") == Some(MachineStatus::Up)
    })
    .await?;
    operator.move_app("counter", "fourth").await?;
    wait_status(&on_fourth, SETTLED_WITHIN, "the app moved", |status| {
        placement(status, "counter").as_deref() == Some("fourth")
    })
    .await?;

    // The turns free up 11 s or more after the cut: past the 10 s serving lease, and before the
    // 15 s of silence after which the machine is marked down.
    let calls = UnitCalls::on(&operator, listen).await?;
    let (holding, waiting) = calls.busy(12_500).await?;
    relay.cut();
    let reply = waiting.await??;
    relay.mend();
    assert!(reply.disconnected(), "{reply:?}");
    all_counted(holding).await?;

    wait_status(&on_fourth, SETTLED_WITHIN, "contact again", |status| {
        status.connected
    })
    .await?;
    let next = calls.send("/").await??;
    assert_eq!(next.body, format!("counter={}\n", TURNS + 1), "{next:?}");

    fourth.stop().await;
    for machine in machines {
        machine.stop().await;
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_waiting_for_a_turn_across_a_redeploy_is_answered_by_the_new_unit() -> TestResult
{
    let Formation {
        operator, machines, ..
    } = form("fencing-late-redeploy").await?;
    let port = free_port()?;
    operator
        .deploy("counter", port, counter_component()?)
        .await?;
    let status = wait_status(&operator, SETTLED_WITHIN, "the app placed", |status| {
        placement(status, "counter").is_some()
    })
    .await?;
    let runs_it = placement(&status, "counter").ok_or("counter is placed")?;
    let at = machines
        .get(position(&runs_it)?)
        .ok_or("the machine runs")?
        .address();

    let calls = UnitCalls::on(&operator, at).await?;
    let (holding, waiting) = calls.busy(8_000).await?;
    operator
        .deploy("counter", port, counter_component()?)
        .await?;
    // The new unit starts empty.
    let reply = waiting.await??;
    assert_eq!(reply.body, "counter=1\n", "{reply:?}");
    all_counted(holding).await?;

    for machine in machines {
        machine.stop().await;
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn status_comes_from_a_connected_machine_whichever_order_the_endpoints_are_in() -> TestResult
{
    let authority = Arc::new(Authority::create()?);
    let connected = stand_in(&authority, 1, "connected", true, State::default().status()).await?;
    let disconnected = stand_in(
        &authority,
        2,
        "disconnected",
        false,
        State::default().status(),
    )
    .await?;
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
