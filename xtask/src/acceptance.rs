//! The acceptance scenario, `cargo xtask acceptance`: three machines of two CPU types, attached to
//! one hub, form one mainframe; an app is deployed and answers through every machine; the machine
//! running it is killed, and the app answers again from another machine. The rig plays the
//! operator: it runs the `bi` binary the way a person would and reads each new machine's join
//! code off that machine's console. No secret is passed to any machine.

mod bi;
mod http;

use std::env;
use std::fs;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::Path;
use std::process::{self, Command};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use self::bi::Bi;
use crate::hub::Hub;
use crate::image::{self, Arch};
use crate::vm::{HostForward, PeerNetwork, Vm, VmSpec};
use crate::{app, toolchain};

/// How long a machine may take from starting to its waiting line, or the founder to its ready
/// line, when any machine is emulated.
const BOOT_LIMIT: Duration = Duration::from_secs(120);
/// How long a commissioned machine may take to join and be `up`, and the voters to reach three.
const JOIN_LIMIT: Duration = Duration::from_secs(120);
/// How long the first joiner is left uncommissioned to show that it stays out.
const UNCOMMISSIONED_WAIT: Duration = Duration::from_secs(10);
/// How long each machine may take to answer for a newly placed app, which includes compiling its
/// unit: when any machine is emulated, and when none is.
const ANSWER_LIMIT_EMULATED: Duration = Duration::from_secs(120);
const ANSWER_LIMIT: Duration = Duration::from_secs(60);
/// How long after the kill the killed machine may take to be `down`, the app to be placed
/// elsewhere and to answer through every surviving machine: when any machine is emulated, and
/// when none is.
const RECOVERY_LIMIT_EMULATED: Duration = Duration::from_secs(180);
const RECOVERY_LIMIT: Duration = Duration::from_secs(90);
/// How often the rig asks an app again while it waits for an answer.
const ANSWER_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// The lines the program prints, which the rig reads (see `crates/machine/src/main.rs`).
const READY_LINE: &str = "big-iron: ready";
const FOUNDED_LINE: &str = "big-iron: founded a new mainframe";
const WAITING_LINE: &str = "big-iron: waiting to be commissioned";

/// The guest side of QEMU's built-in user network, the same for every machine.
const USER_NET_PREFIX: &str = "10.0.2.15/24";
const USER_NET_GATEWAY: &str = "10.0.2.2";

/// The port the program listens on inside a machine (`big_iron::config::MACHINE_PORT`).
const MACHINE_PORT: u16 = 7443;
/// The port the demo app answers on inside every machine.
const UNIT_PORT: u16 = 8080;
/// The name the demo app is deployed as.
const APP_NAME: &str = "hello";
/// What the demo app answers on `/`.
const APP_GREETING: &str = "hello from big iron\n";
/// The response header naming the machine whose unit answered.
const MACHINE_HEADER: &str = "x-big-iron-machine";

/// How many machines form the mainframe.
const MACHINES: usize = 3;
/// The symbols in a join code, without its dashes.
const JOIN_CODE_SYMBOLS: usize = 20;

/// A machine's name and the host endpoint forwarded to its [`UNIT_PORT`].
struct AppEndpoint {
    machine: String,
    endpoint: SocketAddr,
}

/// The rig once the mainframe is formed. `machines[i]`, `endpoints[i]` (forwarded to its
/// [`MACHINE_PORT`]) and `app_endpoints[i]` are the same machine. Dropping it kills the machines'
/// QEMU processes, then stops the hub and removes its socket.
struct Formed {
    bi: Bi,
    machines: Vec<Vm>,
    hub: Hub,
    endpoints: Vec<SocketAddr>,
    app_endpoints: Vec<AppEndpoint>,
    /// The voters once the mainframe is formed, sorted.
    voters: Vec<u64>,
    /// Whether any machine is emulated, which makes every step slower.
    emulated: bool,
}

/// The step the scenario is in, which a failure names.
struct Progress {
    current: String,
}

/// Runs the scenario in a fresh `target/acceptance/<UTC timestamp>/` directory and names the
/// failed step and that directory when it fails. With `keep`, the surviving machines and the hub
/// stay after a pass until SIGINT or SIGTERM arrives.
///
/// # Errors
///
/// Fails when an image or `bi` does not build, a machine does not start or join in time, the
/// mainframe does not end with three machines up, three voters and both CPU types, the demo app
/// is not placed or does not answer through every machine, or it does not answer again through
/// both survivors after the machine running it is killed.
pub(crate) fn run(root: &Path, keep: bool) -> Result<()> {
    // A fresh run directory. `logs/` is uploaded by CI on failure: never write secrets there.
    // The operator's key lives in `private/`.
    let run_dir = root
        .join("target/acceptance")
        .join(utc_timestamp(SystemTime::now())?);
    for dir in [run_dir.join("logs"), run_dir.join("private")] {
        fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }

    println!("acceptance: run directory {}", run_dir.display());
    let mut progress = Progress {
        current: "preparing".to_owned(),
    };
    let result = scenario(root, &run_dir, keep, &mut progress);
    result.with_context(|| {
        format!(
            "acceptance failed at step {}; see {}",
            progress.current,
            run_dir.display()
        )
    })
}

/// The scenario from start to finish. Any machine still running when it returns, by success or
/// failure, is killed as its [`Vm`] is dropped.
fn scenario(root: &Path, run_dir: &Path, keep: bool, progress: &mut Progress) -> Result<()> {
    let mut formed = form_mainframe(root, run_dir, progress)?;
    deploy_app(root, &formed, progress)?;
    let killed = fail_over(&mut formed, progress)?;

    // 11. Done. Dropping the machines kills their QEMU processes; dropping the hub removes its
    //     socket. With `keep`, the pass is reported first and both stay until a signal.
    if keep {
        println!("acceptance: passed");
        keep_until_signalled(&formed, killed)?;
    }

    // Not printed, so `acceptance: passed` follows the recovery time directly.
    "11. stop the machines and the hub".clone_into(&mut progress.current);
    drop(formed.machines);
    let socket = formed.hub.socket().to_owned();
    drop(formed.hub);
    if socket.exists() {
        bail!("the hub socket {} outlived the hub", socket.display());
    }

    if !keep {
        println!("acceptance: passed");
    }

    Ok(())
}

/// Steps 1 to 7: builds everything, starts the machines, forms the mainframe and checks it.
fn form_mainframe(root: &Path, run_dir: &Path, progress: &mut Progress) -> Result<Formed> {
    let logs = run_dir.join("logs");

    // 1. Images for both CPU types, and `bi` for the host.
    progress.step("1. build the images and bi");
    let host_arch = match env::consts::ARCH {
        "aarch64" => Arch::Aarch64,
        "x86_64" => Arch::X86_64,
        other => bail!("no image is built for this host's CPU type {other}"),
    };
    let other_arch = match host_arch {
        Arch::Aarch64 => Arch::X86_64,
        Arch::X86_64 => Arch::Aarch64,
    };
    let tools = toolchain::install(root)?;
    let host_image = image::build(root, &tools, host_arch)?;
    let other_image = image::build(root, &tools, other_arch)?;
    crate::run(
        Command::new("cargo")
            .args(["build", "--locked", "--package", "bi"])
            .current_dir(root),
    )?;
    let bi = Bi {
        program: root.join("target/debug/bi"),
        config: run_dir.join("private/operator.toml"),
        log: logs.join("bi.log"),
    };

    // 2. The operator's key, and the setting that names it to the founder.
    progress.step("2. bi init");
    let operator_setting = bi.run(&["init", "--name", "acceptance"])?;
    if operator_setting.lines().count() != 1
        || !operator_setting.starts_with("bi.operator=acceptance:")
    {
        bail!("bi init printed {operator_setting:?}, not one bi.operator=acceptance:<key> line");
    }

    // 3. A hub for the segment the machines share, and the machines: two of the host's CPU type,
    //    which are accelerated, and one of the other. Unix socket paths are limited to about 100
    //    bytes, too short for a path under target/, so the socket lives in the temp directory.
    //    Every listener is held until all ports are chosen, so no port is chosen twice.
    progress.step("3. start the hub and choose the machines");
    let hub = Hub::start(&env::temp_dir().join(format!("big-iron-hub-{}.sock", process::id())))?;
    println!("acceptance: hub listening on {}", hub.socket().display());
    let listeners = (0..MACHINES * 2)
        .map(|_| TcpListener::bind((Ipv4Addr::LOCALHOST, 0)))
        .collect::<io::Result<Vec<_>>>()
        .context("cannot find free local ports")?;
    let ports = listeners
        .iter()
        .map(|listener| listener.local_addr().map(|address| address.port()))
        .collect::<io::Result<Vec<_>>>()
        .context("cannot read a local port")?;
    drop(listeners);

    // Each machine's spec, with the host endpoint forwarded to its machine port, and the host
    // endpoint forwarded to its unit port.
    let mut specs: Vec<(VmSpec, SocketAddr)> = Vec::new();
    let mut app_endpoints: Vec<AppEndpoint> = Vec::new();
    for (index, (arch, image)) in [
        (host_arch, &host_image),
        (host_arch, &host_image),
        (other_arch, &other_image),
    ]
    .into_iter()
    .enumerate()
    {
        let number = index + 1;
        let name = format!("machine-{number}");
        let mac = format!("52:54:00:00:01:{number:02x}");
        app_endpoints.push(AppEndpoint {
            machine: name.clone(),
            endpoint: SocketAddr::from((Ipv4Addr::LOCALHOST, ports[2 * index + 1])),
        });
        let spec = VmSpec {
            kernel_arguments: vec![
                format!("bi.name={name}"),
                format!("bi.net={mac},{USER_NET_PREFIX},{USER_NET_GATEWAY}"),
            ],
            host_forwards: vec![
                HostForward {
                    host_port: ports[2 * index],
                    guest_port: MACHINE_PORT,
                },
                HostForward {
                    host_port: ports[2 * index + 1],
                    guest_port: UNIT_PORT,
                },
            ],
            peer_network: Some(PeerNetwork {
                hub_socket: hub.socket().to_owned(),
                index: u8::try_from(number).context("too many machines for the peer network")?,
            }),
            log: logs.join(format!("{name}.log")),
            name,
            arch,
            image: image.clone(),
            mac,
        };
        specs.push((
            spec,
            SocketAddr::from((Ipv4Addr::LOCALHOST, ports[2 * index])),
        ));
    }

    let emulated = specs
        .iter()
        .any(|(spec, _)| spec.arch.name() != host_arch.name());

    // The machines started so far, the forwarded endpoints at which `bi` reaches them, and the
    // node id each one printed when ready.
    let mut machines: Vec<Vm> = Vec::new();
    let mut endpoints: Vec<SocketAddr> = Vec::new();
    let mut nodes: Vec<u64> = Vec::new();
    let mut specs = specs.into_iter();

    // 4. The founder, named with the operator's key. Its founded line gives the join address.
    let (mut founder, founder_endpoint) =
        specs.next().context("there is no machine to found with")?;
    progress.step(format!(
        "4. start {} ({}) founding the mainframe",
        founder.name,
        founder.arch.name()
    ));
    founder
        .kernel_arguments
        .extend(["bi.found".to_owned(), operator_setting]);
    let mut machine = Vm::start(&founder)?;
    let ready = machine.wait_for_line(READY_LINE, BOOT_LIMIT)?;
    println!("acceptance: {ready}");
    nodes.push(ready_node(&ready, &founder)?);
    let founded = machine.wait_for_line(FOUNDED_LINE, BOOT_LIMIT)?;
    let join_address = field(&founded, "join=")?.to_owned();
    machines.push(machine);
    endpoints.push(founder_endpoint);

    // 5. The operator collects their certificate, reaching the founder through its forwarded port.
    progress.step("5. bi connect");
    bi.run(&[
        "connect",
        &join_address,
        "--endpoint",
        &founder_endpoint.to_string(),
    ])?;

    // 6. Each other machine joins, one at a time: it waits until the operator commissions the code
    //    it shows, and is then admitted.
    for (mut spec, endpoint) in specs {
        let name = spec.name.clone();
        progress.step(format!("6. bi mainframe address for {name}"));
        let address = bi.run(&["mainframe", "address"])?;
        spec.kernel_arguments.push(format!("bi.join={address}"));

        progress.step(format!("6. start {name} ({}) joining", spec.arch.name()));
        let mut machine = Vm::start(&spec)?;
        endpoints.push(endpoint);
        let waiting = machine.wait_for_line(WAITING_LINE, BOOT_LIMIT)?;
        println!("acceptance: {waiting}");
        let code = field(&waiting, "code=")?.to_owned();
        let symbols = code.chars().filter(|symbol| *symbol != '-').count();
        if symbols != JOIN_CODE_SYMBOLS
            || !code.chars().all(|c| c == '-' || c.is_ascii_alphanumeric())
        {
            bail!("{name} shows the join code {code:?}, not {JOIN_CODE_SYMBOLS} symbols");
        }

        // Proved once, on the first joiner: a machine nobody commissions does not get in.
        let first_joiner = machines.len() == 1;
        if first_joiner {
            progress.step(format!("6. leave {name} uncommissioned"));
            thread::sleep(UNCOMMISSIONED_WAIT);
            let status = bi.status(&endpoints)?;
            if status.machines.len() != 1 {
                bail!("before commissioning {name}, the status lists {status:?}");
            }

            let console = fs::read_to_string(&spec.log)
                .with_context(|| format!("cannot read {}", spec.log.display()))?;
            if console.contains(READY_LINE) {
                bail!("{name} printed its ready line before it was commissioned");
            }

            println!("acceptance: {name} waits until commissioned");
        }

        progress.step(format!("6. commission {name}"));
        bi.run(&["machine", "commission", &code])?;
        let ready = machine.wait_for_line(READY_LINE, JOIN_LIMIT)?;
        println!("acceptance: {ready}");
        nodes.push(ready_node(&ready, &spec)?);

        progress.step(format!("6. wait for {name} to be up"));
        let status = bi.poll_status(
            &endpoints,
            &format!("{name} up"),
            Instant::now(),
            JOIN_LIMIT,
            |status| {
                status
                    .machines
                    .iter()
                    .any(|line| line.name == name && line.status == "Up")
            },
        )?;
        // A mainframe goes from one voter to three, never two.
        if first_joiner && status.voters.len() != 1 {
            bail!("with {name} up the voters are {:?}, not one", status.voters);
        }

        machines.push(machine);
    }

    // 7. The final status. The two joiners become voters together a moment after the last is up.
    progress.step("7. check the final status");
    let status = bi.poll_status(
        &endpoints,
        "three voters",
        Instant::now(),
        JOIN_LIMIT,
        |status| status.voters.len() == 3,
    )?;
    if status.machines.len() != MACHINES || status.machines.iter().any(|line| line.status != "Up") {
        bail!("the mainframe is not {MACHINES} machines all up: {status:?}");
    }

    let mut voters = status.voters.clone();
    voters.sort_unstable();
    nodes.sort_unstable();
    let listed: Vec<u64> = status.machines.iter().map(|line| line.node).collect();
    if voters != nodes || nodes.iter().any(|node| !listed.contains(node)) {
        bail!("the voters {voters:?} are not the machines' nodes {nodes:?}: {status:?}");
    }

    let leader_is_a_machine = status
        .leader
        .as_ref()
        .is_some_and(|leader| status.machines.iter().any(|line| &line.name == leader));
    if !leader_is_a_machine {
        bail!("the status names no leader among the machines: {status:?}");
    }

    let arches: Vec<&str> = status
        .machines
        .iter()
        .map(|line| line.arch.as_str())
        .collect();
    if !arches.contains(&host_arch.name()) || !arches.contains(&other_arch.name()) {
        bail!("the machines are not of both CPU types: {arches:?}");
    }

    println!(
        "acceptance: {MACHINES} machines booted ({})",
        arches.join(", ")
    );
    println!("acceptance: mainframe formed, {} voters", voters.len());
    Ok(Formed {
        bi,
        machines,
        hub,
        endpoints,
        app_endpoints,
        voters,
        emulated,
    })
}

/// Step 8: deploys the demo app, waits for its placement, and reaches it through every machine,
/// each answering with the unit on the machine it is placed on.
fn deploy_app(root: &Path, formed: &Formed, progress: &mut Progress) -> Result<()> {
    let bi = &formed.bi;
    progress.step("8. build the demo app");
    let component = app::build(root)?;
    let component = component
        .to_str()
        .with_context(|| format!("{} is not UTF-8", component.display()))?;

    progress.step(format!("8. bi deploy {APP_NAME}"));
    let port = UNIT_PORT.to_string();
    let endpoint_args: Vec<String> = formed.endpoints.iter().map(ToString::to_string).collect();
    let mut args = vec!["deploy", APP_NAME, component, "--port", &port];
    for endpoint in &endpoint_args {
        args.extend(["--endpoint", endpoint]);
    }
    bi.run(&args)?;

    progress.step(format!("8. wait for {APP_NAME} to be placed"));
    let status = bi.poll_status(
        &formed.endpoints,
        &format!("placement of {APP_NAME}"),
        Instant::now(),
        JOIN_LIMIT,
        |status| status.placement(APP_NAME).is_some(),
    )?;
    let placed_on = status
        .placement(APP_NAME)
        .context("the placement vanished from the status")?;
    println!("acceptance: app {APP_NAME} placed on {placed_on}");

    // Every machine answers for the app, each within its own limit, which includes compiling
    // the unit.
    let answer_limit = if formed.emulated {
        ANSWER_LIMIT_EMULATED
    } else {
        ANSWER_LIMIT
    };
    for app_endpoint in &formed.app_endpoints {
        let machine = &app_endpoint.machine;
        progress.step(format!("8. reach {APP_NAME} through {machine}"));
        wait_for_answer(app_endpoint, placed_on, Instant::now(), answer_limit)?;

        let query = format!("through={machine}");
        let answer = http::get(app_endpoint.endpoint, &format!("/echo?{query}"))?;
        if answer.status != 200
            || answer.body != query
            || answer.machine.as_deref() != Some(placed_on)
        {
            bail!(
                "{machine} answered /echo?{query} with {answer:?}, not {query:?} from {placed_on}"
            );
        }
    }

    let machines: Vec<&str> = formed
        .app_endpoints
        .iter()
        .map(|app_endpoint| app_endpoint.machine.as_str())
        .collect();
    println!(
        "acceptance: {APP_NAME} answered through {}",
        machines.join(", ")
    );
    Ok(())
}

/// Steps 9 and 10: kills the machine that runs the app, like pulling its power, and waits until
/// the mainframe marks it down, places the app on another machine, and the app answers from there
/// through every surviving machine. Returns the index of the killed machine.
fn fail_over(formed: &mut Formed, progress: &mut Progress) -> Result<usize> {
    progress.step(format!("9. find the machine that runs {APP_NAME}"));
    let status = formed.bi.status(&formed.endpoints)?;
    let killed = status
        .placement(APP_NAME)
        .with_context(|| format!("{APP_NAME} is not placed: {status:?}"))?
        .to_owned();
    let killed_index = formed
        .app_endpoints
        .iter()
        .position(|app_endpoint| app_endpoint.machine == killed)
        .with_context(|| {
            format!("{APP_NAME} is placed on {killed}, which the rig did not start")
        })?;

    progress.step(format!("9. kill {killed}"));
    formed.machines[killed_index].kill()?;
    let killed_at = Instant::now();
    println!("acceptance: killed {killed}");

    // From now on `bi` is given only the survivors, as a person would after losing a machine.
    let survivors: Vec<usize> = (0..formed.machines.len())
        .filter(|index| *index != killed_index)
        .collect();
    let survivor_endpoints: Vec<SocketAddr> = survivors
        .iter()
        .map(|index| formed.endpoints[*index])
        .collect();
    let recovery_limit = if formed.emulated {
        RECOVERY_LIMIT_EMULATED
    } else {
        RECOVERY_LIMIT
    };

    progress.step(format!(
        "10. wait for {killed} to be down and {APP_NAME} placed elsewhere"
    ));
    let status = formed.bi.poll_status(
        &survivor_endpoints,
        &format!("{killed} down with {APP_NAME} placed elsewhere"),
        killed_at,
        recovery_limit,
        |status| {
            let down = status
                .machines
                .iter()
                .any(|line| line.name == killed && line.status == "Down");
            down && status
                .placement(APP_NAME)
                .is_some_and(|placed_on| placed_on != killed)
        },
    )?;
    let placed_on = status
        .placement(APP_NAME)
        .context("the placement vanished from the status")?
        .to_owned();
    println!("acceptance: app {APP_NAME} placed on {placed_on}");

    // No spare machine can take the vote, and a voter is never dropped without a replacement.
    let mut voters = status.voters.clone();
    voters.sort_unstable();
    if voters != formed.voters {
        bail!(
            "after the kill the voters are {voters:?}, not {:?} as before: {status:?}",
            formed.voters
        );
    }

    for index in &survivors {
        let endpoint = formed.endpoints[*index];
        let status = formed.bi.status(&[endpoint])?;
        if !status.connected {
            bail!(
                "{} reports it is disconnected from the mainframe: {status:?}",
                formed.app_endpoints[*index].machine
            );
        }
    }

    let mut names = Vec::new();
    for index in &survivors {
        let app_endpoint = &formed.app_endpoints[*index];
        progress.step(format!(
            "10. reach {APP_NAME} through {} again",
            app_endpoint.machine
        ));
        wait_for_answer(app_endpoint, &placed_on, killed_at, recovery_limit)?;
        names.push(app_endpoint.machine.as_str());
    }

    let recovered = killed_at.elapsed();
    println!(
        "acceptance: {APP_NAME} answered through {}",
        names.join(", ")
    );
    println!("acceptance: recovered in {} s", recovered.as_secs());
    Ok(killed_index)
}

/// Asks the app for `/` through `app_endpoint` every [`ANSWER_POLL_INTERVAL`] until it answers
/// 200, then checks that the answer is the greeting from `placed_on`. While a unit compiles or
/// moves the answer is 502 or 503; a refused or cut connection, before a machine's listener is
/// open, also only means "not yet". Fails once `limit` has passed since `started`.
fn wait_for_answer(
    app_endpoint: &AppEndpoint,
    placed_on: &str,
    started: Instant,
    limit: Duration,
) -> Result<()> {
    let machine = &app_endpoint.machine;
    let answer = loop {
        let last = http::get(app_endpoint.endpoint, "/");
        match &last {
            Ok(answer) if answer.status == 200 => break last?,
            Ok(answer) if answer.status != 502 && answer.status != 503 => {
                bail!("{machine} answered / with {answer:?}");
            }
            _ => {}
        }

        if started.elapsed() >= limit {
            let last = match last {
                Ok(answer) => format!("{answer:?}"),
                Err(error) => format!("{error:#}"),
            };
            bail!(
                "{machine} did not answer / with 200 within {} seconds; last answer: {last}",
                limit.as_secs()
            );
        }

        thread::sleep(ANSWER_POLL_INTERVAL);
    };
    if answer.body != APP_GREETING || answer.machine.as_deref() != Some(placed_on) {
        bail!("{machine} answered / with {answer:?}, not {APP_GREETING:?} from {placed_on}");
    }

    Ok(())
}

/// After a pass with `--keep`: prints how to reach the surviving machines and waits until SIGINT
/// or SIGTERM arrives, so a person can explore with `bi` and `curl`. The machines reach each other
/// only through the hub in this process, so this process has to stay.
fn keep_until_signalled(formed: &Formed, killed: usize) -> Result<()> {
    // Watched before anything is printed, so a signal sent right after reading the output counts.
    let mut signals =
        Signals::new([SIGINT, SIGTERM]).context("cannot watch for SIGINT and SIGTERM")?;

    let mut survivor_endpoints = Vec::new();
    let mut process_ids = Vec::new();
    for (index, machine) in formed.machines.iter().enumerate() {
        if index == killed {
            continue;
        }

        let endpoint = formed.endpoints[index];
        let app_endpoint = &formed.app_endpoints[index];
        println!(
            "acceptance: keep: {} machine port {endpoint}, app port {} (curl http://{}/)",
            app_endpoint.machine, app_endpoint.endpoint, app_endpoint.endpoint
        );
        survivor_endpoints.push(endpoint);
        process_ids.push(machine.process_id().to_string());
    }

    println!(
        "acceptance: keep: operator file {}",
        formed.bi.config.display()
    );
    println!(
        "acceptance: keep: {} --config {} {}",
        formed.bi.program.display(),
        formed.bi.config.display(),
        Bi::status_args(&survivor_endpoints, false).join(" ")
    );
    println!(
        "acceptance: keep: QEMU process ids {}",
        process_ids.join(" ")
    );
    println!(
        "acceptance: keep: running until Ctrl-C or SIGTERM to process {}",
        process::id()
    );

    if let Some(signal) = signals.forever().next() {
        println!("acceptance: keep: received signal {signal}, stopping");
    }

    Ok(())
}

impl Progress {
    /// Enters the next step and prints it.
    fn step(&mut self, step: impl Into<String>) {
        self.current = step.into();
        println!("acceptance: {}", self.current);
    }
}

/// The value after `key` in a console line of `key=value` words.
fn field<'a>(line: &'a str, key: &str) -> Result<&'a str> {
    line.split_whitespace()
        .find_map(|word| word.strip_prefix(key))
        .with_context(|| format!("no {key} in {line:?}"))
}

/// Checks that a ready line shows the machine's address on the shared segment and returns the
/// node id it shows.
fn ready_node(line: &str, spec: &VmSpec) -> Result<u64> {
    let index = spec.peer_network.as_ref().map_or(0, |peer| peer.index);
    let expected = format!("10.10.0.{index}:{MACHINE_PORT}");
    if field(line, "address=")? != expected {
        bail!(
            "{}'s ready line does not show address={expected}: {line}",
            spec.name
        );
    }

    let node = field(line, "node=")?;
    node.parse().with_context(|| {
        format!(
            "{}'s ready line shows node={node}, not a node id",
            spec.name
        )
    })
}

/// Formats a time as `YYYYMMDDTHHMMSSZ` in UTC.
fn utc_timestamp(time: SystemTime) -> Result<String> {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .context("the clock is before 1970")?
        .as_secs();
    let days = seconds / 86_400;
    let second_of_day = seconds % 86_400;

    // Days since 1970-01-01 to a civil date: Howard Hinnant's `civil_from_days`, for dates after
    // 1970 only.
    let days = days + 719_468;
    let era = days / 146_097;
    let day_of_era = days % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);

    Ok(format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        second_of_day / 3_600,
        second_of_day % 3_600 / 60,
        second_of_day % 60
    ))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::{field, utc_timestamp};

    #[test]
    fn formats_utc_timestamps() {
        let at = |seconds| utc_timestamp(UNIX_EPOCH + Duration::from_secs(seconds)).unwrap();
        assert_eq!(at(0), "19700101T000000Z");
        assert_eq!(at(951_782_400), "20000229T000000Z");
        assert_eq!(at(1_796_860_800 + 3_723), "20261210T010203Z");
        assert_eq!(at(1_798_761_599), "20261231T235959Z");
    }

    #[test]
    fn reads_console_fields() {
        let line =
            "big-iron: waiting to be commissioned name=machine-2 code=K7QF-2M9X-PTRA-4WZC-81DN";
        assert_eq!(field(line, "code=").unwrap(), "K7QF-2M9X-PTRA-4WZC-81DN");
        assert_eq!(field(line, "name=").unwrap(), "machine-2");
        assert!(field(line, "join=").is_err());
    }
}
