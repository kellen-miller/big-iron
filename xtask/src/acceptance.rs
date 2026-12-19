//! The acceptance scenario, `cargo xtask acceptance`: three machines of two CPU types, attached to
//! one hub, form one mainframe; an app is deployed and answers through every machine; a second app
//! that keeps a count is deployed and counts through every machine, and starts again from 1 when
//! deployed again; the counter is moved with its state between CPU types and back while callers
//! keep requests in flight, and reads its held memory back after each move; a third app, deployed
//! on a machine other than the counter's, calls the counter by name, and is refused a call outside
//! the mainframe; a fourth machine joins, and the founder, which was the first leader and is the
//! endpoint `bi connect` stored, is decommissioned while it runs the counter, which is moved onto
//! it first if it was elsewhere. The counter carries on from another machine with its state and
//! `front` sees its next count; the founder stops by itself, and the run goes on once the voters
//! are the three machines that remain and no change of voters is under way. Every `bi` command
//! after the join of the first machines is given every endpoint the run still has: the survivors
//! only, once the founder is gone. The machine running the first app, with the counter moved onto
//! it and still counting there, is killed, the first app answers again from another machine and
//! the counter starts from 1. The rig plays the operator: it runs the `bi` binary the way a person
//! would and reads each new machine's join code off that machine's console. No secret is passed
//! to any machine.

mod bi;
mod calls;
mod drain;
mod formation;
mod http;
mod movement;

use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::process;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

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
/// How long after the kill the killed machine may take to be `down`, the app to be placed
/// elsewhere and to answer through every surviving machine: when any machine is emulated, and
/// when none is.
const RECOVERY_LIMIT_EMULATED: Duration = Duration::from_secs(180);
const RECOVERY_LIMIT: Duration = Duration::from_secs(90);
/// How long the callers may take to finish their next calls, which on a move includes the time the
/// unit is frozen and moved, and the move command itself: when any machine is emulated, and when
/// none is.
const CALLS_LIMIT_EMULATED: Duration = Duration::from_secs(240);
const CALLS_LIMIT: Duration = Duration::from_secs(120);
/// How many callers keep a request in flight while the counter moves.
const CALLERS: usize = 4;
/// How long the counter waits, in milliseconds, before answering each caller's request.
const CALL_MS: u64 = 200;
/// How many calls each caller finishes before the move starts, and after it ends.
const CALLS_BEFORE_MOVE: usize = 2;
const CALLS_AFTER_MOVE: usize = 2;
/// How many MiB the counter holds, which the moves must carry.
const HELD_MIB: u64 = 16;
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
/// The port the counter app answers on inside every machine.
const COUNTER_PORT: u16 = 8081;
/// The name the counter app is deployed as.
const COUNTER_NAME: &str = "counter";
/// The port the front app answers on inside every machine.
const FRONT_PORT: u16 = 8082;
/// The name the front app is deployed as.
const FRONT_NAME: &str = "front";
/// The response header naming the machine whose unit answered.
const MACHINE_HEADER: &str = "x-big-iron-machine";

/// How many machines form the mainframe. A fourth joins later, to take over from the one drained.
const MACHINES: usize = 3;
/// The symbols in a join code, without its dashes.
const JOIN_CODE_SYMBOLS: usize = 20;

/// A machine's name and the host endpoints forwarded to its [`UNIT_PORT`], [`COUNTER_PORT`] and
/// [`FRONT_PORT`].
struct AppEndpoint {
    machine: String,
    endpoint: SocketAddr,
    counter_endpoint: SocketAddr,
    front_endpoint: SocketAddr,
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
    let (mut formed, spare) = form_mainframe(root, run_dir, progress)?;
    deploy_app(root, &formed, progress)?;
    let last_count = counter_steps(root, &formed, progress)?;
    let last_count = movement::move_steps(&formed, last_count, progress)?;
    let last_count = calls::front_steps(root, &formed, last_count, progress)?;
    formation::join_spare(&mut formed, spare, progress)?;
    let last_count = drain::drain_steps(&mut formed, last_count, progress)?;
    let killed = fail_over(&mut formed, last_count, progress)?;

    // 17. Done. Dropping the machines kills their QEMU processes; dropping the hub removes its
    //     socket. With `keep`, the pass is reported first and both stay until a signal.
    if keep {
        println!("acceptance: passed");
        keep_until_signalled(&formed, killed)?;
    }

    // Not printed, so `acceptance: passed` follows the recovery time directly.
    "17. stop the machines and the hub".clone_into(&mut progress.current);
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

/// Step 8: deploys the demo app, waits for its placement, and reaches it through every machine,
/// each answering with the unit on the machine it is placed on.
fn deploy_app(root: &Path, formed: &Formed, progress: &mut Progress) -> Result<()> {
    progress.step("8. build the demo app");
    let component = build_component(root, app::HELLO)?;
    let placed_on = deploy(formed, 8, APP_NAME, &component, UNIT_PORT, progress)?;

    // Every machine answers for the app, each within its own limit, which includes compiling
    // the unit.
    for app_endpoint in &formed.app_endpoints {
        let machine = &app_endpoint.machine;
        progress.step(format!("8. reach {APP_NAME} through {machine}"));
        wait_for_answer(
            app_endpoint,
            &placed_on,
            Instant::now(),
            formed.answer_limit(),
        )?;

        let query = format!("through={machine}");
        let answer = http::get(app_endpoint.endpoint, &format!("/echo?{query}"))?;
        if answer.status != 200
            || answer.body != query
            || answer.machine.as_deref() != Some(placed_on.as_str())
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

/// Builds `app` and returns the path of its component.
fn build_component(root: &Path, app: app::App) -> Result<String> {
    let component = app::build(root, app)?;
    component
        .to_str()
        .map(str::to_owned)
        .with_context(|| format!("{} is not UTF-8", component.display()))
}

/// Runs `bi deploy <name> <component> --port <port>` and waits until the mainframe places the app,
/// then returns the machine it is placed on. Deploying a name again replaces the app.
fn deploy(
    formed: &Formed,
    step: u8,
    name: &str,
    component: &str,
    port: u16,
    progress: &mut Progress,
) -> Result<String> {
    progress.step(format!("{step}. bi deploy {name}"));
    let incarnation_before = formed.bi.status(&formed.endpoints)?.incarnation(name);
    let port = port.to_string();
    formed.bi.run_at(
        &formed.endpoints,
        &["deploy", name, component, "--port", &port],
    )?;

    progress.step(format!("{step}. wait for {name} to be placed"));
    // Each machine is asked by itself, so none still answers for the old unit.
    let mut placed_on = None;
    for endpoint in &formed.endpoints {
        let status = formed.bi.poll_status(
            &[*endpoint],
            &format!("placement of {name} under a new incarnation at {endpoint}"),
            Instant::now(),
            JOIN_LIMIT,
            |status| {
                status.placement(name).is_some() && status.incarnation(name) > incarnation_before
            },
        )?;
        placed_on = status.placement(name).map(str::to_owned);
    }

    let placed_on = placed_on.context("there is no machine to ask for the placement")?;
    println!("acceptance: app {name} placed on {placed_on}");
    Ok(placed_on)
}

/// Steps 9 to 11: deploys the counter app beside the demo app, calls it once through each machine
/// and requires the count to rise by one each time, then deploys it again and requires it to start
/// from 1. Returns the count it answered last.
fn counter_steps(root: &Path, formed: &Formed, progress: &mut Progress) -> Result<u64> {
    progress.step("9. build the counter app");
    let component = build_component(root, app::COUNTER)?;
    let placed_on = deploy(formed, 9, COUNTER_NAME, &component, COUNTER_PORT, progress)?;

    let mut counts = Vec::new();
    let mut machines = Vec::new();
    for (index, app_endpoint) in formed.app_endpoints.iter().enumerate() {
        let count = index as u64 + 1;
        progress.step(format!(
            "10. call {COUNTER_NAME} through {}",
            app_endpoint.machine
        ));
        let limit = formed.answer_limit();
        expect_count(app_endpoint, count, &placed_on, Instant::now(), limit)?;
        counts.push(count.to_string());
        machines.push(app_endpoint.machine.as_str());
    }

    println!(
        "acceptance: {COUNTER_NAME} answered {} through {}",
        counts.join(", "),
        machines.join(", ")
    );

    let placed_on = deploy(formed, 11, COUNTER_NAME, &component, COUNTER_PORT, progress)?;
    let first = &formed.app_endpoints[0];
    progress.step(format!(
        "11. call {COUNTER_NAME} through {} again",
        first.machine
    ));
    expect_count(first, 1, &placed_on, Instant::now(), formed.answer_limit())?;
    println!("acceptance: {COUNTER_NAME} starts again from 1 when deployed again");
    Ok(1)
}

/// Step 16, after the kill: calls the counter, which ran on the killed machine, through the first
/// survivor and requires it to start again from 1 on `placed_on`, where it is placed now.
fn counter_after_kill(
    formed: &Formed,
    killed_index: usize,
    placed_on: &str,
    killed_at: Instant,
    limit: Duration,
    progress: &mut Progress,
) -> Result<()> {
    let survivor = formed
        .app_endpoints
        .iter()
        .enumerate()
        .find(|(index, _)| *index != killed_index)
        .map(|(_, app_endpoint)| app_endpoint)
        .context("no machine survived")?;
    progress.step(format!(
        "16. call {COUNTER_NAME} through {} after the kill",
        survivor.machine
    ));
    expect_count(survivor, 1, placed_on, killed_at, limit)?;
    println!("acceptance: {COUNTER_NAME} restarted from 1 after its machine was killed");

    Ok(())
}

/// Calls the counter through `app_endpoint`, waiting until it answers 200, and requires the unit
/// on `placed_on` to answer `counter=<count>`. Fails once `limit` has passed since `started`.
fn expect_count(
    app_endpoint: &AppEndpoint,
    count: u64,
    placed_on: &str,
    started: Instant,
    limit: Duration,
) -> Result<()> {
    let machine = &app_endpoint.machine;
    let answer = poll_until_ok(machine, app_endpoint.counter_endpoint, started, limit)?;
    let expected = format!("counter={count}\n");
    if answer.body != expected || answer.machine.as_deref() != Some(placed_on) {
        bail!("{machine} answered the counter with {answer:?}, not {expected:?} from {placed_on}");
    }

    Ok(())
}

/// Steps 15 and 16: moves the counter onto the machine that runs the app, requires it to count on
/// there from `last_count` (a move given up as too slow is tried once more, for this step only),
/// kills that machine, like pulling its power, and waits until the
/// mainframe marks it down, places the apps on another machine, and the app answers from there
/// through every surviving machine, while the counter starts again from 1. Returns the index of
/// the killed machine.
fn fail_over(formed: &mut Formed, last_count: u64, progress: &mut Progress) -> Result<usize> {
    progress.step(format!("15. find the machine that runs {APP_NAME}"));
    let status = formed.bi.status(&formed.endpoints)?;
    let killed = status
        .placement(APP_NAME)
        .with_context(|| format!("{APP_NAME} is not placed: {status:?}"))?
        .to_owned();
    movement::move_counter_onto(
        formed,
        &killed,
        "15",
        movement::WhenTooSlow::TryOnceMore,
        progress,
    )?;
    let killed_index = formed
        .app_endpoints
        .iter()
        .position(|app_endpoint| app_endpoint.machine == killed)
        .with_context(|| {
            format!("{APP_NAME} is placed on {killed}, which the rig did not start")
        })?;

    // What the kill must erase: the count, held on the machine about to be killed.
    progress.step(format!("15. call {COUNTER_NAME} through {killed}"));
    let count = last_count + 1;
    let app_endpoint = &formed.app_endpoints[killed_index];
    let limit = formed.answer_limit();
    expect_count(app_endpoint, count, &killed, Instant::now(), limit)?;
    println!("acceptance: {COUNTER_NAME} answered {count} on {killed} before the kill");

    progress.step(format!("15. kill {killed}"));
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
    let recovery_limit = formed.recovery_limit();

    progress.step(format!(
        "16. wait for {killed} to be down and the apps placed elsewhere"
    ));
    let status = formed.bi.poll_status(
        &survivor_endpoints,
        &format!("{killed} down with {APP_NAME} and {COUNTER_NAME} placed elsewhere"),
        killed_at,
        recovery_limit,
        |status| {
            let down = status
                .machines
                .iter()
                .any(|line| line.name == killed && line.status == "Down");
            down && [APP_NAME, COUNTER_NAME].iter().all(|app| {
                status
                    .placement(app)
                    .is_some_and(|placed_on| placed_on != killed)
            })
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
            "16. reach {APP_NAME} through {} again",
            app_endpoint.machine
        ));
        wait_for_answer(app_endpoint, &placed_on, killed_at, recovery_limit)?;
        names.push(app_endpoint.machine.as_str());
    }

    let counter_on = status
        .placement(COUNTER_NAME)
        .context("the placement vanished from the status")?;
    counter_after_kill(
        formed,
        killed_index,
        counter_on,
        killed_at,
        recovery_limit,
        progress,
    )?;

    let recovered = killed_at.elapsed();
    println!(
        "acceptance: {APP_NAME} answered through {}",
        names.join(", ")
    );
    println!("acceptance: recovered in {} s", recovered.as_secs());
    Ok(killed_index)
}

/// Waits until `app_endpoint` answers `/` with 200, then checks that the answer is the greeting
/// from `placed_on`. Fails once `limit` has passed since `started`.
fn wait_for_answer(
    app_endpoint: &AppEndpoint,
    placed_on: &str,
    started: Instant,
    limit: Duration,
) -> Result<()> {
    let machine = &app_endpoint.machine;
    let answer = poll_until_ok(machine, app_endpoint.endpoint, started, limit)?;
    if answer.body != APP_GREETING || answer.machine.as_deref() != Some(placed_on) {
        bail!("{machine} answered / with {answer:?}, not {APP_GREETING:?} from {placed_on}");
    }

    Ok(())
}

/// Asks the app for `/` at `endpoint`, reached through `machine`, every [`ANSWER_POLL_INTERVAL`]
/// until it answers 200. While a unit compiles or moves the answer is 502 or 503; a refused or cut connection,
/// before a machine's listener is open, also only means "not yet". Fails once `limit` has passed
/// since `started`.
fn poll_until_ok(
    machine: &str,
    endpoint: SocketAddr,
    started: Instant,
    limit: Duration,
) -> Result<http::Answer> {
    loop {
        let last = http::get(endpoint, "/");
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
                "{machine} did not answer / with 200 within {} seconds; last answer: {last}",
                limit.as_secs()
            );
        }

        thread::sleep(ANSWER_POLL_INTERVAL);
    }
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
        Bi::with_endpoints(&["mainframe", "status"], &survivor_endpoints).join(" ")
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

impl Formed {
    /// How long the callers may take to finish their next calls.
    fn calls_limit(&self) -> Duration {
        if self.emulated {
            CALLS_LIMIT_EMULATED
        } else {
            CALLS_LIMIT
        }
    }

    /// How long a lost or drained machine may take to be down, its apps to be placed elsewhere and
    /// the voters to be replaced.
    fn recovery_limit(&self) -> Duration {
        if self.emulated {
            RECOVERY_LIMIT_EMULATED
        } else {
            RECOVERY_LIMIT
        }
    }

    /// How long each machine may take to answer for a newly placed app.
    fn answer_limit(&self) -> Duration {
        if self.emulated {
            ANSWER_LIMIT_EMULATED
        } else {
            ANSWER_LIMIT
        }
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
