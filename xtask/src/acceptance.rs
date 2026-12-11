//! The acceptance scenario, `cargo xtask acceptance`: three machines of two CPU types, attached to
//! one hub, form one mainframe, and an app is deployed and answers through every machine. The rig
//! plays the operator: it runs the `bi` binary the way a person would and reads each new
//! machine's join code off that machine's console. No secret is passed to any machine. Later
//! slices extend the same scenario.

mod bi;
mod formation;
mod http;

use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};

use self::bi::Bi;
use self::formation::form_mainframe;
use crate::app;
use crate::hub::Hub;
use crate::vm::Vm;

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
    /// The CPU type of each machine, as the status lists them.
    arches: Vec<String>,
    /// Whether any machine is emulated, which makes every step slower.
    emulated: bool,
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
    let result = scenario(root, &run_dir, &mut progress);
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
fn scenario(root: &Path, run_dir: &Path, progress: &mut Progress) -> Result<()> {
    let formed = form_mainframe(root, run_dir, progress)?;
    deploy_app(root, &formed, progress)?;

    // 9. Done. Dropping the machines kills their QEMU processes; dropping the hub removes its
    //    socket.
    drop(formed.machines);
    let socket = formed.hub.socket().to_owned();
    drop(formed.hub);
    if socket.exists() {
        bail!("the hub socket {} outlived the hub", socket.display());
    }

    println!(
        "acceptance: {MACHINES} machines booted ({})",
        formed.arches.join(", ")
    );
    println!(
        "acceptance: mainframe formed, {} voters",
        formed.voters.len()
    );
    println!("acceptance: passed");
    Ok(())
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
        wait_for_answer(app_endpoint, placed_on, answer_limit)?;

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

/// Waits until `app_endpoint` answers `/` with 200, then checks that the answer is the greeting
/// from `placed_on`.
fn wait_for_answer(app_endpoint: &AppEndpoint, placed_on: &str, limit: Duration) -> Result<()> {
    let machine = &app_endpoint.machine;
    let answer = poll_until_ok(app_endpoint, limit)?;
    if answer.body != APP_GREETING || answer.machine.as_deref() != Some(placed_on) {
        bail!("{machine} answered / with {answer:?}, not {APP_GREETING:?} from {placed_on}");
    }

    Ok(())
}

/// Asks the app for `/` through `app_endpoint` every [`ANSWER_POLL_INTERVAL`] until it answers
/// 200. While a unit compiles the answer is 502 or 503; a refused or cut connection, before a
/// machine's listener is open, also only means "not yet". Fails once `limit` has passed.
fn poll_until_ok(app_endpoint: &AppEndpoint, limit: Duration) -> Result<http::Answer> {
    let machine = &app_endpoint.machine;
    let started = Instant::now();
    loop {
        let last = http::get(app_endpoint.endpoint, "/");
        match &last {
            Ok(answer) if answer.status == 200 => return last,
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
                "{machine} did not answer / with 200 after {} seconds; last answer: {last}",
                limit.as_secs()
            );
        }

        thread::sleep(ANSWER_POLL_INTERVAL);
    }
}

impl Progress {
    /// Enters the next step and prints it.
    fn step(&mut self, step: impl Into<String>) {
        self.current = step.into();
        println!("acceptance: {}", self.current);
    }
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
