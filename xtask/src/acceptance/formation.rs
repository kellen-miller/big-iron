//! Steps 1 to 7 of the acceptance scenario: builds everything, starts the machines one at a time,
//! and checks that they form one mainframe.

use std::env;
use std::fs;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::Path;
use std::process::{self, Command};
use std::thread;
use std::time::Instant;

use anyhow::{Context, Result, bail};

use super::bi::Bi;
use super::{
    AppEndpoint, BOOT_LIMIT, COUNTER_PORT, FOUNDED_LINE, FRONT_PORT, Formed, JOIN_CODE_SYMBOLS,
    JOIN_LIMIT, MACHINE_PORT, MACHINES, Progress, READY_LINE, UNCOMMISSIONED_WAIT, UNIT_PORT,
    USER_NET_GATEWAY, USER_NET_PREFIX, WAITING_LINE,
};
use crate::hub::Hub;
use crate::image::{self, Arch, ImagePaths};
use crate::toolchain;
use crate::vm::{HostForward, PeerNetwork, Vm, VmSpec};

/// What step 1 builds: an image for the host's CPU type and one for the other, and `bi`.
struct Built {
    host_arch: Arch,
    other_arch: Arch,
    host_image: ImagePaths,
    other_image: ImagePaths,
    bi: Bi,
}

/// What step 3 prepares: the hub, and every machine's spec with the host endpoint forwarded to its
/// machine port. `specs[i]` and `app_endpoints[i]` are the same machine.
struct Planned {
    hub: Hub,
    specs: Vec<(VmSpec, SocketAddr)>,
    app_endpoints: Vec<AppEndpoint>,
    /// Whether any machine is emulated, which makes every step slower.
    emulated: bool,
}

/// The first machine once it is ready.
struct Founded {
    machine: Vm,
    node: u64,
    join_address: String,
}

/// A further machine once it is up.
struct Joined {
    machine: Vm,
    node: u64,
}

/// The fourth machine, planned with the others but started only when [`join_spare`] joins it.
pub(super) struct Spare {
    spec: VmSpec,
    endpoint: SocketAddr,
    app_endpoint: AppEndpoint,
}

/// Steps 1 to 7: builds everything, starts the machines, forms the mainframe and checks it.
/// Returns it with the fourth machine, not yet started.
pub(super) fn form_mainframe(
    root: &Path,
    run_dir: &Path,
    progress: &mut Progress,
) -> Result<(Formed, Spare)> {
    let built = build(root, run_dir, progress)?;
    let operator_setting = init_operator(&built.bi, progress)?;
    let planned = start_hub_and_plan(&built, run_dir, progress)?;
    let mut specs = planned.specs.into_iter();

    let (mut founder_spec, founder_endpoint) =
        specs.next().context("there is no machine to found with")?;
    let founded = found(&mut founder_spec, operator_setting, progress)?;
    let mut machines = vec![founded.machine];
    let mut endpoints = vec![founder_endpoint];
    let mut nodes = vec![founded.node];

    // 5. The operator collects their certificate, reaching the founder through its forwarded port.
    progress.step("5. bi connect");
    built.bi.run(&[
        "connect",
        &founded.join_address,
        "--endpoint",
        &founder_endpoint.to_string(),
    ])?;

    // 6. Each other machine joins, one at a time.
    for (spec, endpoint) in specs.by_ref().take(MACHINES - 1) {
        let first_joiner = machines.len() == 1;
        let joined = join(
            &built.bi,
            spec,
            endpoint,
            &mut endpoints,
            first_joiner,
            progress,
        )?;
        machines.push(joined.machine);
        nodes.push(joined.node);
    }

    let (spare_spec, spare_endpoint) = specs.next().context("there is no fourth machine")?;
    let mut app_endpoints = planned.app_endpoints;
    let spare = Spare {
        spec: spare_spec,
        endpoint: spare_endpoint,
        app_endpoint: app_endpoints.pop().context("there is no fourth machine")?,
    };

    let (voters, arches) = check_final_status(&built, &endpoints, &mut nodes, progress)?;
    println!(
        "acceptance: {MACHINES} machines booted ({})",
        arches.join(", ")
    );
    println!("acceptance: mainframe formed, {} voters", voters.len());
    let formed = Formed {
        bi: built.bi,
        machines,
        hub: planned.hub,
        endpoints,
        app_endpoints,
        voters,
        emulated: planned.emulated,
    };
    Ok((formed, spare))
}

/// Step 14: boots the fourth machine of the host's CPU type and joins and commissions it as the
/// others were, then waits until the status shows four machines up. It does not vote: a machine
/// joins as a voter only to replace one.
pub(super) fn join_spare(formed: &mut Formed, spare: Spare, progress: &mut Progress) -> Result<()> {
    let joined = join(
        &formed.bi,
        spare.spec,
        spare.endpoint,
        &mut formed.endpoints,
        false,
        progress,
    )?;
    formed.machines.push(joined.machine);
    formed.app_endpoints.push(spare.app_endpoint);

    progress.step("14. wait for four machines up");
    let status = formed.bi.poll_status(
        &formed.endpoints,
        "four machines up",
        Instant::now(),
        JOIN_LIMIT,
        |status| {
            status.machines.len() == MACHINES + 1
                && status.machines.iter().all(|line| line.status == "Up")
        },
    )?;
    if status.voters != formed.voters {
        bail!(
            "with the fourth machine up the voters are {:?}, not {:?}",
            status.voters,
            formed.voters
        );
    }

    println!("acceptance: {} machines up", MACHINES + 1);
    Ok(())
}

/// Step 1: images for both CPU types, and `bi` for the host.
fn build(root: &Path, run_dir: &Path, progress: &mut Progress) -> Result<Built> {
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
        log: run_dir.join("logs/bi.log"),
    };

    Ok(Built {
        host_arch,
        other_arch,
        host_image,
        other_image,
        bi,
    })
}

/// Step 2: the operator's key. Returns the setting that names it to the founder.
fn init_operator(bi: &Bi, progress: &mut Progress) -> Result<String> {
    progress.step("2. bi init");
    let operator_setting = bi.run(&["init", "--name", "acceptance"])?;
    if operator_setting.lines().count() != 1
        || !operator_setting.starts_with("bi.operator=acceptance:")
    {
        bail!("bi init printed {operator_setting:?}, not one bi.operator=acceptance:<key> line");
    }

    Ok(operator_setting)
}

/// Step 3: a hub for the segment the machines share, and the machines' specs: two of the host's CPU
/// type, which are accelerated, and one of the other. Starts the hub but no machine.
fn start_hub_and_plan(built: &Built, run_dir: &Path, progress: &mut Progress) -> Result<Planned> {
    // Unix socket paths are limited to about 100 bytes, too short for a path under target/, so the
    // socket lives in the temp directory. Every listener is held until all ports are chosen, so no
    // port is chosen twice.
    progress.step("3. start the hub and choose the machines");
    let hub = Hub::start(&env::temp_dir().join(format!("big-iron-hub-{}.sock", process::id())))?;
    println!("acceptance: hub listening on {}", hub.socket().display());
    let listeners = (0..(MACHINES + 1) * 4)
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
    // endpoints forwarded to its three unit ports.
    let mut specs: Vec<(VmSpec, SocketAddr)> = Vec::new();
    let mut app_endpoints: Vec<AppEndpoint> = Vec::new();
    for (index, (arch, image)) in [
        (built.host_arch, &built.host_image),
        (built.host_arch, &built.host_image),
        (built.other_arch, &built.other_image),
        (built.host_arch, &built.host_image),
    ]
    .into_iter()
    .enumerate()
    {
        let number = index + 1;
        let name = format!("machine-{number}");
        let mac = format!("52:54:00:00:01:{number:02x}");
        app_endpoints.push(AppEndpoint {
            machine: name.clone(),
            endpoint: SocketAddr::from((Ipv4Addr::LOCALHOST, ports[4 * index + 1])),
            counter_endpoint: SocketAddr::from((Ipv4Addr::LOCALHOST, ports[4 * index + 2])),
            front_endpoint: SocketAddr::from((Ipv4Addr::LOCALHOST, ports[4 * index + 3])),
        });
        let spec = VmSpec {
            kernel_arguments: vec![
                format!("bi.name={name}"),
                format!("bi.net={mac},{USER_NET_PREFIX},{USER_NET_GATEWAY}"),
            ],
            host_forwards: vec![
                HostForward {
                    host_port: ports[4 * index],
                    guest_port: MACHINE_PORT,
                },
                HostForward {
                    host_port: ports[4 * index + 1],
                    guest_port: UNIT_PORT,
                },
                HostForward {
                    host_port: ports[4 * index + 2],
                    guest_port: COUNTER_PORT,
                },
                HostForward {
                    host_port: ports[4 * index + 3],
                    guest_port: FRONT_PORT,
                },
            ],
            peer_network: Some(PeerNetwork {
                hub_socket: hub.socket().to_owned(),
                index: u8::try_from(number).context("too many machines for the peer network")?,
            }),
            log: run_dir.join("logs").join(format!("{name}.log")),
            name,
            arch,
            image: image.clone(),
            mac,
        };
        specs.push((
            spec,
            SocketAddr::from((Ipv4Addr::LOCALHOST, ports[4 * index])),
        ));
    }

    // An emulated machine compiles a unit far more slowly.
    let emulated = specs
        .iter()
        .any(|(spec, _)| spec.arch.name() != built.host_arch.name());

    Ok(Planned {
        hub,
        specs,
        app_endpoints,
        emulated,
    })
}

/// Step 4: starts the founder, named with the operator's key, and waits for its ready and founded
/// lines. The founded line gives the join address.
fn found(spec: &mut VmSpec, operator_setting: String, progress: &mut Progress) -> Result<Founded> {
    progress.step(format!(
        "4. start {} ({}) founding the mainframe",
        spec.name,
        spec.arch.name()
    ));
    spec.kernel_arguments
        .extend(["bi.found".to_owned(), operator_setting]);
    let mut machine = Vm::start(spec)?;
    let ready = machine.wait_for_line(READY_LINE, BOOT_LIMIT)?;
    println!("acceptance: {ready}");
    let node = ready_node(&ready, spec)?;
    let founded = machine.wait_for_line(FOUNDED_LINE, BOOT_LIMIT)?;
    let join_address = field(&founded, "join=")?.to_owned();

    Ok(Founded {
        machine,
        node,
        join_address,
    })
}

/// Step 6 for one machine: it waits until the operator commissions the code it shows, and is then
/// admitted. `endpoints` lists the machines already up; this machine's `endpoint` is added once it
/// is started. The first joiner is also left uncommissioned for a while, to prove that a machine
/// nobody commissions does not get in.
fn join(
    bi: &Bi,
    mut spec: VmSpec,
    endpoint: SocketAddr,
    endpoints: &mut Vec<SocketAddr>,
    first_joiner: bool,
    progress: &mut Progress,
) -> Result<Joined> {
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
    if symbols != JOIN_CODE_SYMBOLS || !code.chars().all(|c| c == '-' || c.is_ascii_alphanumeric())
    {
        bail!("{name} shows the join code {code:?}, not {JOIN_CODE_SYMBOLS} symbols");
    }

    // Proved once, on the first joiner: a machine nobody commissions does not get in.
    if first_joiner {
        progress.step(format!("6. leave {name} uncommissioned"));
        thread::sleep(UNCOMMISSIONED_WAIT);
        let status = bi.status(endpoints)?;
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
    let node = ready_node(&ready, &spec)?;

    progress.step(format!("6. wait for {name} to be up"));
    let status = bi.poll_status(
        endpoints,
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

    Ok(Joined { machine, node })
}

/// Step 7: the final status. The two joiners become voters together a moment after the last is up.
/// Returns the voters, sorted, and the CPU type of each machine as the status lists them.
fn check_final_status(
    built: &Built,
    endpoints: &[SocketAddr],
    nodes: &mut [u64],
    progress: &mut Progress,
) -> Result<(Vec<u64>, Vec<String>)> {
    progress.step("7. check the final status");
    let status = built.bi.poll_status(
        endpoints,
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

    let arches: Vec<String> = status
        .machines
        .iter()
        .map(|line| line.arch.clone())
        .collect();
    let has = |arch: Arch| arches.iter().any(|listed| listed == arch.name());
    if !has(built.host_arch) || !has(built.other_arch) {
        bail!("the machines are not of both CPU types: {arches:?}");
    }

    Ok((voters, arches))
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

#[cfg(test)]
mod tests {
    use super::field;

    #[test]
    fn reads_console_fields() {
        let line =
            "big-iron: waiting to be commissioned name=machine-2 code=K7QF-2M9X-PTRA-4WZC-81DN";
        assert_eq!(field(line, "code=").unwrap(), "K7QF-2M9X-PTRA-4WZC-81DN");
        assert_eq!(field(line, "name=").unwrap(), "machine-2");
        assert!(field(line, "join=").is_err());
    }
}
