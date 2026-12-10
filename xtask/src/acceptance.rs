//! The acceptance scenario, `cargo xtask acceptance`: three machines of two CPU types, attached to
//! one hub, form one mainframe. The rig plays the operator: it runs the `bi` binary the way a
//! person would and reads each new machine's join code off that machine's console. No secret
//! is passed to any machine. Later slices extend the same scenario.

use std::env;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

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
/// How often the rig asks for the status while it waits for a change.
const STATUS_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// How long each machine may take to answer for a newly placed app, which includes compiling its
/// unit: when any machine is emulated, and when none is.
const ANSWER_LIMIT_EMULATED: Duration = Duration::from_secs(120);
const ANSWER_LIMIT: Duration = Duration::from_secs(60);
/// How often the rig asks an app again while it waits for an answer.
const ANSWER_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// How long one request to an app may take to connect, and then to each send or receive.
const REQUEST_LIMIT: Duration = Duration::from_secs(40);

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

/// The `bi mainframe status --json` output the rig reads. The rig reads `bi`'s output as a
/// person's script would, so these mirror the JSON and not the program's types.
#[derive(Debug, Deserialize)]
struct StatusView {
    machines: Vec<MachineView>,
    voters: Vec<u64>,
    apps: Vec<AppView>,
    leader: Option<String>,
}

/// One app in [`StatusView`].
#[derive(Debug, Deserialize)]
struct AppView {
    name: String,
    placed_on: Option<String>,
}

/// A machine's name and the host endpoint forwarded to its [`UNIT_PORT`].
struct AppEndpoint {
    machine: String,
    endpoint: SocketAddr,
}

/// What an app answered to one request.
#[derive(Debug)]
struct Answer {
    status: u16,
    /// The [`MACHINE_HEADER`] value, when present.
    machine: Option<String>,
    body: String,
}

/// One machine in [`StatusView`].
#[derive(Debug, Deserialize)]
struct MachineView {
    node: u64,
    name: String,
    arch: String,
    status: String,
}

/// The `bi` binary run against one operator file, writing every invocation to `bi.log`.
struct Bi {
    program: PathBuf,
    config: PathBuf,
    log: PathBuf,
}

/// The step the scenario is in, which a failure names.
struct Progress {
    current: String,
}

/// Runs the scenario in a fresh `target/acceptance/<UTC timestamp>/` directory and names the
/// failed step and that directory when it fails.
///
/// # Errors
///
/// Fails when an image or `bi` does not build, a machine does not start or join in time, or the
/// mainframe does not end with three machines up, three voters and both CPU types, or the demo app
/// is not placed or does not answer through every machine.
pub(crate) fn run(root: &Path) -> Result<()> {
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
    let result = form_mainframe(root, &run_dir, &mut progress);
    result.with_context(|| {
        format!(
            "acceptance failed at step {}; see {}",
            progress.current,
            run_dir.display()
        )
    })
}

fn form_mainframe(root: &Path, run_dir: &Path, progress: &mut Progress) -> Result<()> {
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

    // An emulated machine compiles a unit far more slowly.
    let answer_limit = if specs
        .iter()
        .any(|(spec, _)| spec.arch.name() != host_arch.name())
    {
        ANSWER_LIMIT_EMULATED
    } else {
        ANSWER_LIMIT
    };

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
        let status = bi.poll_status(&endpoints, &format!("{name} up"), |status| {
            status
                .machines
                .iter()
                .any(|line| line.name == name && line.status == "Up")
        })?;
        // A mainframe goes from one voter to three, never two.
        if first_joiner && status.voters.len() != 1 {
            bail!("with {name} up the voters are {:?}, not one", status.voters);
        }

        machines.push(machine);
    }

    // 7. The final status. The two joiners become voters together a moment after the last is up.
    progress.step("7. check the final status");
    let status = bi.poll_status(&endpoints, "three voters", |status| {
        status.voters.len() == 3
    })?;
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

    deploy_app(
        root,
        &bi,
        &endpoints,
        &app_endpoints,
        answer_limit,
        progress,
    )?;

    // 9. Done. Dropping the machines kills their QEMU processes; dropping the hub removes its
    //    socket.
    drop(machines);
    let socket = hub.socket().to_owned();
    drop(hub);
    if socket.exists() {
        bail!("the hub socket {} outlived the hub", socket.display());
    }

    println!(
        "acceptance: {MACHINES} machines booted ({})",
        arches.join(", ")
    );
    println!(
        "acceptance: mainframe formed, {} voters",
        status.voters.len()
    );
    println!("acceptance: passed");
    Ok(())
}

/// Step 8: deploys the demo app, waits for its placement, and reaches it through every machine,
/// each answering with the unit on the machine it is placed on.
fn deploy_app(
    root: &Path,
    bi: &Bi,
    endpoints: &[SocketAddr],
    app_endpoints: &[AppEndpoint],
    answer_limit: Duration,
    progress: &mut Progress,
) -> Result<()> {
    progress.step("8. build the demo app");
    let component = app::build(root)?;
    let component = component
        .to_str()
        .with_context(|| format!("{} is not UTF-8", component.display()))?;

    progress.step(format!("8. bi deploy {APP_NAME}"));
    let port = UNIT_PORT.to_string();
    let endpoint_args: Vec<String> = endpoints.iter().map(ToString::to_string).collect();
    let mut args = vec!["deploy", APP_NAME, component, "--port", &port];
    for endpoint in &endpoint_args {
        args.extend(["--endpoint", endpoint]);
    }
    bi.run(&args)?;

    progress.step(format!("8. wait for {APP_NAME} to be placed"));
    let status = bi.poll_status(endpoints, &format!("placement of {APP_NAME}"), |status| {
        status
            .apps
            .iter()
            .any(|app| app.name == APP_NAME && app.placed_on.is_some())
    })?;
    let placed_on = status
        .apps
        .iter()
        .find(|app| app.name == APP_NAME)
        .and_then(|app| app.placed_on.clone())
        .context("the placement vanished from the status")?;
    println!("acceptance: app {APP_NAME} placed on {placed_on}");

    // Every machine answers for the app. While the unit compiles the answer is 502 or 503; a
    // refused or cut connection, before a machine's listener is open, also only means "not yet".
    for app_endpoint in app_endpoints {
        let machine = &app_endpoint.machine;
        progress.step(format!("8. reach {APP_NAME} through {machine}"));
        let started = Instant::now();
        let answer = loop {
            let last = http_get(app_endpoint.endpoint, "/");
            match &last {
                Ok(answer) if answer.status == 200 => break last?,
                Ok(answer) if answer.status != 502 && answer.status != 503 => {
                    bail!("{machine} answered / with {answer:?}");
                }
                _ => {}
            }

            if started.elapsed() >= answer_limit {
                let last = match last {
                    Ok(answer) => format!("{answer:?}"),
                    Err(error) => format!("{error:#}"),
                };
                bail!(
                    "{machine} did not answer / with 200 after {} seconds; last answer: {last}",
                    answer_limit.as_secs()
                );
            }

            thread::sleep(ANSWER_POLL_INTERVAL);
        };
        if answer.body != APP_GREETING || answer.machine.as_deref() != Some(placed_on.as_str()) {
            bail!("{machine} answered / with {answer:?}, not {APP_GREETING:?} from {placed_on}");
        }

        let query = format!("through={machine}");
        let answer = http_get(app_endpoint.endpoint, &format!("/echo?{query}"))?;
        if answer.status != 200
            || answer.body != query
            || answer.machine.as_deref() != Some(placed_on.as_str())
        {
            bail!(
                "{machine} answered /echo?{query} with {answer:?}, not {query:?} from {placed_on}"
            );
        }
    }

    let machines: Vec<&str> = app_endpoints
        .iter()
        .map(|app_endpoint| app_endpoint.machine.as_str())
        .collect();
    println!(
        "acceptance: {APP_NAME} answered through {}",
        machines.join(", ")
    );
    Ok(())
}

/// Sends `GET <path>` over HTTP/1.1 to `endpoint` with `connection: close`, reads the response to
/// the end and parses it, decoding a chunked body.
fn http_get(endpoint: SocketAddr, path: &str) -> Result<Answer> {
    let mut stream = TcpStream::connect_timeout(&endpoint, REQUEST_LIMIT)
        .with_context(|| format!("cannot connect to {endpoint}"))?;
    stream.set_read_timeout(Some(REQUEST_LIMIT))?;
    stream.set_write_timeout(Some(REQUEST_LIMIT))?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nhost: {endpoint}\r\nconnection: close\r\n\r\n"
    )
    .with_context(|| format!("cannot send a request to {endpoint}"))?;
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .with_context(|| format!("cannot read the response from {endpoint}"))?;

    let response = String::from_utf8(response)
        .with_context(|| format!("the response from {endpoint} is not UTF-8"))?;
    let (head, body) = response
        .split_once("\r\n\r\n")
        .with_context(|| format!("the response from {endpoint} is cut short: {response:?}"))?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status = status_line
        .strip_prefix("HTTP/1.1 ")
        .and_then(|rest| rest.get(..3))
        .and_then(|code| code.parse().ok())
        .with_context(|| format!("{endpoint} answered with the status line {status_line:?}"))?;

    let mut machine = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            bail!("{endpoint} answered with the header line {line:?}");
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case(MACHINE_HEADER) {
            machine = Some(value.to_owned());
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            chunked = value.eq_ignore_ascii_case("chunked");
        }
    }

    // A chunked body is `<size in hex>\r\n<data>\r\n` repeated, ending with a size of 0.
    let body = if chunked {
        let mut decoded = String::new();
        let mut rest = body;
        loop {
            let (size_line, after) = rest
                .split_once("\r\n")
                .with_context(|| format!("a chunk from {endpoint} has no size line"))?;
            let size = size_line.split(';').next().unwrap_or_default().trim();
            let size = usize::from_str_radix(size, 16)
                .with_context(|| format!("a chunk from {endpoint} has the size {size_line:?}"))?;
            if size == 0 {
                break decoded;
            }

            decoded.push_str(
                after
                    .get(..size)
                    .with_context(|| format!("a chunk from {endpoint} is cut short"))?,
            );
            rest = after
                .get(size..)
                .and_then(|after| after.strip_prefix("\r\n"))
                .with_context(|| format!("a chunk from {endpoint} does not end its line"))?;
        }
    } else {
        body.to_owned()
    };

    Ok(Answer {
        status,
        machine,
        body,
    })
}

impl Progress {
    /// Enters the next step and prints it.
    fn step(&mut self, step: impl Into<String>) {
        self.current = step.into();
        println!("acceptance: {}", self.current);
    }
}

impl Bi {
    /// Runs `bi --config <operator file> <args>`, appends the command and its whole output to
    /// `bi.log`, and returns its standard output without surrounding white space.
    fn run(&self, args: &[&str]) -> Result<String> {
        let output = Command::new(&self.program)
            .arg("--config")
            .arg(&self.config)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("cannot start {}", self.program.display()))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        let mut entry = format!(
            "$ {} --config {} {}\n",
            self.program.display(),
            self.config.display(),
            args.join(" ")
        );
        writeln!(
            entry,
            "{}\nstdout:\n{stdout}stderr:\n{stderr}",
            output.status
        )?;
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .and_then(|mut log| log.write_all(entry.as_bytes()))
            .with_context(|| format!("cannot write {}", self.log.display()))?;

        if !output.status.success() {
            bail!(
                "bi {} failed with {}: {}",
                args.join(" "),
                output.status,
                stderr.trim()
            );
        }

        Ok(stdout.trim().to_owned())
    }

    /// `bi mainframe status --json`, reaching the mainframe at `endpoints`.
    fn status(&self, endpoints: &[SocketAddr]) -> Result<StatusView> {
        let endpoints: Vec<String> = endpoints.iter().map(ToString::to_string).collect();
        let mut args = vec!["mainframe", "status", "--json"];
        for endpoint in &endpoints {
            args.extend(["--endpoint", endpoint]);
        }

        let json = self.run(&args)?;
        serde_json::from_str(&json).with_context(|| format!("unreadable status: {json}"))
    }

    /// Asks for the status every [`STATUS_POLL_INTERVAL`] until `reached` holds, for at most
    /// [`JOIN_LIMIT`]. A failed request only means "not yet".
    fn poll_status(
        &self,
        endpoints: &[SocketAddr],
        goal: &str,
        reached: impl Fn(&StatusView) -> bool,
    ) -> Result<StatusView> {
        let started = Instant::now();
        loop {
            let last = self.status(endpoints);
            if let Ok(status) = &last
                && reached(status)
            {
                return last;
            }

            if started.elapsed() >= JOIN_LIMIT {
                let last = match last {
                    Ok(status) => format!("{status:?}"),
                    Err(error) => format!("{error:#}"),
                };
                bail!(
                    "no {goal} after {} seconds; last status: {last}",
                    JOIN_LIMIT.as_secs()
                );
            }

            thread::sleep(STATUS_POLL_INTERVAL);
        }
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
