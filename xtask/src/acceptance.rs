//! The acceptance scenario, `cargo xtask acceptance`: boot one ARM and one Intel machine, both
//! attached to one hub, and see both report ready with the peer address they advertise. Later
//! slices extend the same scenario.

use std::net::TcpListener;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, fs, process};

use anyhow::{Context, Result, bail};

use crate::hub::Hub;
use crate::image::{self, Arch};
use crate::toolchain;
use crate::vm::{HostForward, PeerNetwork, Vm, VmSpec};

/// How long a machine may take to print its ready line when hardware-accelerated.
const READY_LIMIT_ACCELERATED: Duration = Duration::from_secs(60);
/// How long a machine may take to print its ready line when emulated.
const READY_LIMIT_EMULATED: Duration = Duration::from_secs(180);

/// The line the program prints once its network is configured.
const READY_LINE: &str = "big-iron: ready";

/// The guest side of QEMU's built-in user network, the same for every machine.
const USER_NET_PREFIX: &str = "10.0.2.15/24";
const USER_NET_GATEWAY: &str = "10.0.2.2";

/// The port the program listens on inside a machine (`big_iron::config::MACHINE_PORT`).
const MACHINE_PORT: u16 = 7443;

/// Runs the scenario in a fresh `target/acceptance/<UTC timestamp>/` directory and prints that
/// directory when it fails.
///
/// # Errors
///
/// Fails when an image does not build, a machine does not start, or a machine does not report
/// ready with its address within the time limit.
pub(crate) fn run(root: &Path) -> Result<()> {
    // 1. A fresh run directory. `logs/` is uploaded by CI on failure: never write secrets there.
    let run_dir = root
        .join("target/acceptance")
        .join(utc_timestamp(SystemTime::now())?);
    let logs = run_dir.join("logs");
    fs::create_dir_all(&logs).with_context(|| format!("cannot create {}", logs.display()))?;
    println!("acceptance: run directory {}", run_dir.display());

    let result = boot_two_machines(root, &logs);
    if result.is_err() {
        eprintln!("acceptance: failed; see {}", run_dir.display());
    }

    result
}

fn boot_two_machines(root: &Path, logs: &Path) -> Result<()> {
    // 2. Images for both CPU types.
    println!("acceptance: building images");
    let tools = toolchain::install(root)?;
    let arm_image = image::build(root, &tools, Arch::Aarch64)?;
    let intel_image = image::build(root, &tools, Arch::X86_64)?;

    // 3. A hub for the segment the machines share. Unix socket paths are limited to about 100
    //    bytes, too short for a path under target/, so the socket lives in the temp directory.
    let hub = Hub::start(&env::temp_dir().join(format!("big-iron-hub-{}.sock", process::id())))?;
    println!("acceptance: hub listening on {}", hub.socket().display());

    // 4. Start one machine of each CPU type on the hub, each founding its own mainframe.
    let mut machines = Vec::new();
    for (index, (arch, image)) in [(Arch::Aarch64, arm_image), (Arch::X86_64, intel_image)]
        .into_iter()
        .enumerate()
    {
        let number = index + 1;
        let name = format!("machine-{number}");
        let mac = format!("52:54:00:00:01:{number:02x}");
        let host_port = TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .context("cannot find a free local port")?
            .port();
        let spec = VmSpec {
            kernel_arguments: vec![
                format!("bi.name={name}"),
                format!("bi.net={mac},{USER_NET_PREFIX},{USER_NET_GATEWAY}"),
                "bi.found".to_owned(),
                // A founder must name its first operator. Nobody connects as an operator in this
                // scenario, so this is a fingerprint no key has; the next task replaces it with
                // a real operator key.
                format!("bi.operator=acceptance:{}", "0".repeat(64)),
            ],
            host_forwards: vec![HostForward {
                host_port,
                guest_port: MACHINE_PORT,
            }],
            peer_network: Some(PeerNetwork {
                hub_socket: hub.socket().to_owned(),
                index: u8::try_from(number).context("too many machines for the peer network")?,
            }),
            log: logs.join(format!("{name}.log")),
            name,
            arch,
            image,
            mac,
        };
        println!(
            "acceptance: starting {} ({}), port {host_port} forwarded to {MACHINE_PORT}",
            spec.name,
            arch.name()
        );
        machines.push(Vm::start(&spec)?);
    }

    // 5. Each machine reports ready with the peer address it advertises, which it prints only
    //    once both network devices are up.
    for (index, machine) in machines.iter_mut().enumerate() {
        let limit = if machine.accelerated() {
            READY_LIMIT_ACCELERATED
        } else {
            READY_LIMIT_EMULATED
        };
        let line = machine.wait_for_line(READY_LINE, limit)?;
        println!("acceptance: {line}");
        let expected = format!("address=10.10.0.{}:{MACHINE_PORT}", index + 1);
        if !line.split_whitespace().any(|word| word == expected) {
            bail!("ready line does not show {expected}: {line}");
        }
    }

    // 6. Done. Dropping the machines kills their QEMU processes; dropping the hub removes its
    //    socket.
    drop(machines);
    let socket = hub.socket().to_owned();
    drop(hub);
    if socket.exists() {
        bail!("the hub socket {} outlived the hub", socket.display());
    }

    println!("acceptance: 2 machines booted (aarch64, x86_64) on one hub");
    println!("acceptance: passed");
    Ok(())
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

    use super::utc_timestamp;

    #[test]
    fn formats_utc_timestamps() {
        let at = |seconds| utc_timestamp(UNIX_EPOCH + Duration::from_secs(seconds)).unwrap();
        assert_eq!(at(0), "19700101T000000Z");
        assert_eq!(at(951_782_400), "20000229T000000Z");
        assert_eq!(at(1_796_860_800 + 3_723), "20261210T010203Z");
        assert_eq!(at(1_798_761_599), "20261231T235959Z");
    }
}
