//! A machine stops, end to end: machines on loopback, stopped with [`Machine::stop`], and the
//! real time constants, so each test waits out the failure grace period. The leader marks the
//! silent machine down, places its units on other machines, and gives its vote to a machine that
//! is still there when there is one.
//!
//! Every machine listens on `127.0.0.1`, where one machine wins each app port; when it stops,
//! another binds the port at the next change of the state. A request to the port therefore
//! reaches some machine, and the answer names the machine whose unit answered.

mod formation;

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use bi::Operator;
use big_iron::config::MachineConfig;
use big_iron::machine::Machine;
use big_iron_mainframe::api::MainframeStatus;
use big_iron_mainframe::{MachineStatus, NodeId};
use formation::{TestResult, form, free_port, hello_component, join, scratch, wait_status};
use http_body_util::Empty;
use hyper::body::Bytes;
use hyper::header::HOST;
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio::time::Instant;

/// How long a stopped machine may take to show as down, with its units placed and answering
/// elsewhere, or with its vote given to a non-voting member.
const RECOVERED_WITHIN: Duration = Duration::from_secs(90);
/// How long a new machine may take to replace a voter that is down, once it is up.
const REPLACED_WITHIN: Duration = Duration::from_secs(60);
/// How long deployed apps may take to be placed, and a fourth machine to become a member.
const PLACED_WITHIN: Duration = Duration::from_secs(30);
/// The longest one request to an app may take.
const REQUEST_LIMIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(200);
/// The header that names the machine whose unit answered.
const MACHINE_HEADER: &str = "x-big-iron-machine";

/// Three machines, `first`, `second` and `third`, and the apps they run.
struct Running {
    /// The operator file.
    path: PathBuf,
    /// The operator, reaching the mainframe through every machine that was started.
    operator: Operator,
    /// The machines still running, by name.
    machines: BTreeMap<String, Machine>,
    /// Each app and its port.
    apps: Vec<(String, u16)>,
}

impl Running {
    /// Stops the machine `name`.
    async fn stop(&mut self, name: &str) -> TestResult {
        self.machines
            .remove(name)
            .ok_or_else(|| format!("{name} is not running"))?
            .stop()
            .await;
        Ok(())
    }

    /// Stops every machine still running.
    async fn stop_all(self) {
        for machine in self.machines.into_values() {
            machine.stop().await;
        }
    }
}

/// Forms a mainframe of three machines on loopback and deploys the demo app as each of `apps`,
/// one after another. The scheduler places each on a machine with the fewest units, so up to
/// three apps land on three different machines. Returns once every app is placed.
async fn three_running(test: &str, apps: &[&str]) -> TestResult<Running> {
    let formation = form(test).await?;
    let hello = std::fs::read(hello_component()?)?;
    let mut deployed = Vec::new();
    for app in apps {
        let port = free_port()?;
        formation.operator.deploy(app, port, hello.clone()).await?;
        deployed.push(((*app).to_owned(), port));
    }

    wait_status(
        &formation.operator,
        PLACED_WITHIN,
        "every app placed",
        |status| apps.iter().all(|app| placement(status, app).is_some()),
    )
    .await?;

    let machines: BTreeMap<String, Machine> = ["first", "second", "third"]
        .into_iter()
        .map(str::to_owned)
        .zip(formation.machines)
        .collect();
    let endpoints = machines.values().map(Machine::address).collect();
    Ok(Running {
        operator: Operator::load(&formation.path)?.with_endpoints(endpoints),
        path: formation.path,
        machines,
        apps: deployed,
    })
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

/// The node id of the machine `name`.
fn node_of(status: &MainframeStatus, name: &str) -> TestResult<NodeId> {
    status
        .status
        .machines
        .iter()
        .find(|line| line.name == name)
        .map(|line| line.node)
        .ok_or_else(|| format!("{name} is not listed").into())
}

/// The voters, as a set.
fn voters(status: &MainframeStatus) -> BTreeSet<NodeId> {
    status.status.voters.iter().copied().collect()
}

/// The leader's name.
fn leader(status: &MainframeStatus) -> TestResult<String> {
    status
        .leader
        .clone()
        .ok_or_else(|| "no leader is known".into())
}

/// An app chosen by the machine that runs it.
struct Chosen {
    /// The status it was chosen from.
    status: MainframeStatus,
    app: String,
    port: u16,
    /// The machine that runs it.
    machine: String,
}

/// The first app whose machine is the leader when `on_leader`, else the first whose machine is
/// not.
async fn app_on(running: &Running, on_leader: bool) -> TestResult<Chosen> {
    let status = running.operator.status().await?;
    let leader = leader(&status)?;
    for (app, port) in &running.apps {
        let machine = placement(&status, app).ok_or("every app is placed")?;
        if (machine == leader) == on_leader {
            return Ok(Chosen {
                status,
                app: app.clone(),
                port: *port,
                machine,
            });
        }
    }

    Err(format!("no app runs on a machine that is the leader: {on_leader}").into())
}

/// One `GET /` on the app port `port` of loopback: the status and the machine the answer names.
async fn ask(port: u16) -> TestResult<(StatusCode, Option<String>)> {
    let tcp = TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tcp)).await?;
    // Drives the connection until the answer is read and the sender is dropped.
    tokio::spawn(connection);
    let request = Request::get("/")
        .header(HOST, "app.test")
        .body(Empty::<Bytes>::new())?;
    let response = tokio::time::timeout(REQUEST_LIMIT, sender.send_request(request)).await??;
    let machine = match response.headers().get(MACHINE_HEADER) {
        Some(value) => Some(value.to_str()?.to_owned()),
        None => None,
    };
    Ok((response.status(), machine))
}

/// Asks the app on `port` until the unit on `machine` answers 200, until `deadline`.
async fn wait_answer(port: u16, machine: &str, deadline: Instant) -> TestResult {
    loop {
        let last = match ask(port).await {
            Ok((StatusCode::OK, Some(named))) if named == machine => return Ok(()),
            Ok(answer) => format!("{answer:?}"),
            Err(error) => error.to_string(),
        };
        if Instant::now() >= deadline {
            return Err(format!("port {port} never answered from {machine}; last: {last}").into());
        }

        tokio::time::sleep(POLL).await;
    }
}

/// Stops the machine that runs an app, the leader or a follower, and waits until it is down,
/// the app is placed on another machine, that machine's unit answers on the app's port, and, as
/// there was no machine to replace it with, the voters are the same three.
async fn the_app_survives_its_machine(test: &str, on_leader: bool) -> TestResult {
    // Three apps, one on each machine, so the leader runs one and so does a follower.
    let mut running = three_running(test, &["alpha", "beta", "gamma"]).await?;
    let Chosen {
        status: before,
        app,
        port,
        machine: stopped,
    } = app_on(&running, on_leader).await?;
    let deadline = Instant::now() + RECOVERED_WITHIN;
    running.stop(&stopped).await?;

    let status = wait_status(
        &running.operator,
        RECOVERED_WITHIN,
        "the stopped machine down and its app placed elsewhere",
        |status| {
            status_of(status, &stopped) == Some(MachineStatus::Down)
                && placement(status, &app).is_some_and(|machine| machine != stopped)
                && status.leader.as_ref().is_some_and(|name| *name != stopped)
        },
    )
    .await?;
    let moved = placement(&status, &app).ok_or("the app is placed")?;
    wait_answer(port, &moved, deadline).await?;
    println!(
        "{app} moved from {stopped} to {moved}; leader {:?}",
        status.leader
    );

    let status = running.operator.status().await?;
    assert_eq!(voters(&status), voters(&before));
    assert_eq!(status.status.voters.len(), 3);
    running.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_follower_that_runs_the_app_stops_and_another_machine_answers() -> TestResult {
    the_app_survives_its_machine("failure-follower", false).await
}

#[tokio::test(flavor = "multi_thread")]
async fn the_leader_that_runs_the_app_stops_and_another_machine_answers() -> TestResult {
    the_app_survives_its_machine("failure-leader", true).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_without_the_app_goes_down_and_the_app_stays() -> TestResult {
    let mut running = three_running("failure-idle", &["alpha"]).await?;
    let status = running.operator.status().await?;
    let placed = placement(&status, "alpha").ok_or("alpha is placed")?;
    let stopped = ["first", "second", "third"]
        .into_iter()
        .find(|name| *name != placed)
        .ok_or("a machine without the app")?;
    running.stop(stopped).await?;

    let status = wait_status(
        &running.operator,
        RECOVERED_WITHIN,
        "the stopped machine down",
        |status| status_of(status, stopped) == Some(MachineStatus::Down),
    )
    .await?;
    assert_eq!(placement(&status, "alpha"), Some(placed));
    running.stop_all().await;
    Ok(())
}

/// Runs the built `bi` with `--config <config>`, an `--endpoint` for each of `endpoints`, and
/// `mainframe status`; its standard output.
async fn status_table(config: &Path, endpoints: &[SocketAddr]) -> TestResult<String> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_bi"));
    command.arg("--config").arg(config);
    for endpoint in endpoints {
        command.arg("--endpoint").arg(endpoint.to_string());
    }

    command.args(["mainframe", "status"]);
    let output = tokio::task::spawn_blocking(move || command.output()).await??;
    if !output.status.success() {
        return Err(format!(
            "bi mainframe status failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }

    Ok(String::from_utf8(output.stdout)?)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_machine_takes_the_vote_of_a_machine_that_went_down() -> TestResult {
    let mut running = three_running("failure-replace", &[]).await?;
    let status = running.operator.status().await?;
    let leader = leader(&status)?;
    let stopped = ["second", "third"]
        .into_iter()
        .find(|name| *name != leader)
        .ok_or("a follower")?;
    let survivors: Vec<NodeId> = ["first", "second", "third"]
        .into_iter()
        .filter(|name| *name != stopped)
        .map(|name| node_of(&status, name))
        .collect::<TestResult<_>>()?;
    running.stop(stopped).await?;
    wait_status(
        &running.operator,
        RECOVERED_WITHIN,
        "the stopped machine down",
        |status| status_of(status, stopped) == Some(MachineStatus::Down),
    )
    .await?;

    let fourth = join(&running.operator, "fourth", Ipv4Addr::LOCALHOST).await?;
    let expected: BTreeSet<NodeId> = survivors.into_iter().chain([fourth.node()]).collect();
    running.machines.insert("fourth".to_owned(), fourth);
    wait_status(
        &running.operator,
        REPLACED_WITHIN,
        "the new machine up and voting in place of the stopped one",
        |status| {
            status_of(status, "fourth") == Some(MachineStatus::Up) && voters(status) == expected
        },
    )
    .await?;

    let endpoints: Vec<SocketAddr> = running.machines.values().map(Machine::address).collect();
    let table = status_table(&running.path, &endpoints).await?;
    assert!(
        table.starts_with("MAINFRAME  3 machines up, 1 down, 3 voters, leader "),
        "{table}"
    );
    running.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_non_voting_member_takes_the_vote_of_a_voter_that_stops() -> TestResult {
    let mut running = three_running("failure-spare", &[]).await?;
    let fourth = join(&running.operator, "fourth", Ipv4Addr::LOCALHOST).await?;
    let spare = fourth.node();
    running.machines.insert("fourth".to_owned(), fourth);
    let endpoints = running.machines.values().map(Machine::address).collect();
    running.operator = Operator::load(&running.path)?.with_endpoints(endpoints);
    let status = wait_status(
        &running.operator,
        PLACED_WITHIN,
        "the fourth machine up and not voting",
        |status| {
            status_of(status, "fourth") == Some(MachineStatus::Up)
                && status.status.voters.len() == 3
                && !status.status.voters.contains(&spare)
        },
    )
    .await?;

    let leader = leader(&status)?;
    let stopped = ["second", "third"]
        .into_iter()
        .find(|name| *name != leader)
        .ok_or("a follower")?;
    let gone = node_of(&status, stopped)?;
    let expected: BTreeSet<NodeId> = voters(&status)
        .into_iter()
        .filter(|node| *node != gone)
        .chain([spare])
        .collect();
    running.stop(stopped).await?;
    wait_status(
        &running.operator,
        RECOVERED_WITHIN,
        "the non-voting member voting in place of the stopped voter",
        |status| voters(status) == expected,
    )
    .await?;
    running.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_founder_started_again_on_its_address_founds_a_separate_mainframe() -> TestResult {
    let mut running = three_running("failure-founder", &[]).await?;
    let address = running.machines.get("first").ok_or("first")?.address();
    running.stop("first").await?;

    // A new machine, told to found, on the old founder's exact address, with another operator.
    let other_path = scratch("failure-founder-other")?.join("operator.toml");
    let other = Operator::init(&other_path, "bob")?;
    let config = MachineConfig {
        name: "again".to_owned(),
        listen: address,
        advertise: None,
        found: true,
        join: None,
        operator: Some(other),
        interfaces: Vec::new(),
    };
    let again = Machine::prepare(config).await?.start().await?;

    // The two original machines mark the old founder down and still take a deploy.
    let survivors = Operator::load(&running.path)?
        .with_endpoints(running.machines.values().map(Machine::address).collect());
    wait_status(
        &survivors,
        RECOVERED_WITHIN,
        "the old founder down",
        |status| status_of(status, "first") == Some(MachineStatus::Down),
    )
    .await?;
    let hello = std::fs::read(hello_component()?)?;
    survivors.deploy("after", free_port()?, hello).await?;

    // The new machine is a mainframe of its own, which the original operator cannot reach.
    let bob = Operator::connect(&other_path, &again.join_address(), Vec::new()).await?;
    let status = bob.status().await?;
    assert_eq!(status.status.machines.len(), 1, "{:?}", status.status);
    let original = Operator::load(&running.path)?.with_endpoints(vec![again.address()]);
    assert!(original.status().await.is_err());

    again.stop().await;
    running.stop_all().await;
    Ok(())
}
