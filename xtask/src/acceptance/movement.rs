//! The counter moving between CPU types while callers always have a request in flight.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::bi::{Bi, MachineView};
use super::{
    AppEndpoint, CALL_MS, CALLERS, CALLS_AFTER_MOVE, CALLS_BEFORE_MOVE, COUNTER_NAME, Formed,
    HELD_MIB, Progress, http,
};

/// How often the rig counts the callers' finished calls while it waits for them.
const CALLER_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// One call a caller made: how it was answered, and when it was sent and answered.
#[derive(Debug)]
struct RecordedCall {
    /// The HTTP status, or 0 when no answer came.
    status: u16,
    /// The count the counter answered with.
    count: Option<u64>,
    /// The machine that answered, from the `x-big-iron-machine` header; when no answer came, why.
    machine: Option<String>,
    sent: Instant,
    answered: Instant,
}

/// Threads that call the counter back to back, each recording its calls.
struct Callers {
    stop: Arc<AtomicBool>,
    logs: Vec<Arc<Mutex<Vec<RecordedCall>>>>,
    threads: Vec<JoinHandle<()>>,
}

/// Holds [`HELD_MIB`] MiB in the counter, then moves it to a machine of the other CPU type and
/// back, under load each time.
///
/// Each move goes through the one machine that is neither the source nor the target.
pub(super) fn move_steps(formed: &Formed, progress: &mut Progress) -> Result<()> {
    progress.step(format!("12. hold {HELD_MIB} MiB in {COUNTER_NAME}"));
    let held = http::get(
        formed.app_endpoints[0].counter_endpoint,
        &format!("/grow?mib={HELD_MIB}"),
    )?;
    if held.status != 200 || held.body != format!("held={HELD_MIB}\n") {
        bail!("{COUNTER_NAME} answered /grow?mib={HELD_MIB} with {held:?}");
    }

    let status = formed.bi.status(&formed.endpoints)?;
    let source_name = status
        .placement(COUNTER_NAME)
        .with_context(|| format!("{COUNTER_NAME} is not placed: {status:?}"))?;
    let source = status
        .machines
        .iter()
        .find(|machine| machine.name == source_name)
        .with_context(|| format!("{source_name} is not in the status: {status:?}"))?;
    let target = status
        .machines
        .iter()
        .find(|machine| machine.arch != source.arch)
        .with_context(|| format!("no machine has a CPU type other than {}", source.arch))?;
    let third = formed
        .app_endpoints
        .iter()
        .find(|app_endpoint| {
            app_endpoint.machine != source.name && app_endpoint.machine != target.name
        })
        .context("no machine is neither the source nor the target")?;

    move_counter(formed, 13, source, target, third, progress)?;
    move_counter(formed, 14, target, source, third, progress)
}

/// Moves the counter from `source` to `target` while the callers call it through `third`, and
/// requires that the move lost nothing: no call failed, the counts ran on without a repeat or a
/// gap, the answering machine changed once, and the held memory is still held.
fn move_counter(
    formed: &Formed,
    step: u8,
    source: &MachineView,
    target: &MachineView,
    third: &AppEndpoint,
    progress: &mut Progress,
) -> Result<()> {
    progress.step(format!(
        "{step}. start {CALLERS} callers of {COUNTER_NAME} through {}",
        third.machine
    ));
    let before = http::get(third.counter_endpoint, "/")?;
    let baseline = parse_count(&before.body)
        .with_context(|| format!("{COUNTER_NAME} answered / with {before:?}"))?;
    let mut callers = Callers::start(third.counter_endpoint)?;
    callers.wait_for_more(CALLS_BEFORE_MOVE, formed.calls_limit())?;

    progress.step(format!(
        "{step}. bi app move {COUNTER_NAME} {}",
        target.name
    ));
    let move_started = Instant::now();
    let frozen = run_move(&formed.bi, &target.name)?;
    callers.wait_for_more(CALLS_AFTER_MOVE, formed.calls_limit())?;
    let mut calls = callers.stop()?;

    check_calls(
        &mut calls,
        baseline,
        &source.name,
        &target.name,
        move_started,
    )?;

    let held = http::get(third.counter_endpoint, "/grow?mib=0")?;
    if held.status != 200 || held.body != format!("held={HELD_MIB}\n") {
        bail!(
            "{COUNTER_NAME} no longer holds {HELD_MIB} MiB after the move: /grow?mib=0 answered {held:?}"
        );
    }

    formed.bi.poll_status(
        &formed.endpoints,
        &format!("{COUNTER_NAME} placed on {}", target.name),
        Instant::now(),
        formed.calls_limit(),
        |status| status.placement(COUNTER_NAME) == Some(target.name.as_str()),
    )?;

    println!(
        "acceptance: moved {COUNTER_NAME} from {} ({}) to {} ({}), frozen {frozen} s",
        source.name, source.arch, target.name, target.arch
    );
    println!(
        "acceptance: {} calls across the move, 0 failed, counts unbroken, answered by {} then {}",
        calls.len(),
        source.name,
        target.name
    );
    Ok(())
}

/// Moves the counter onto `machine` with no callers, unless it is already there.
pub(super) fn move_counter_onto(
    formed: &Formed,
    machine: &str,
    progress: &mut Progress,
) -> Result<()> {
    let status = formed.bi.status(&formed.endpoints)?;
    if status.placement(COUNTER_NAME) == Some(machine) {
        return Ok(());
    }

    progress.step(format!("15. bi app move {COUNTER_NAME} {machine}"));
    run_move(&formed.bi, machine)?;
    formed.bi.poll_status(
        &formed.endpoints,
        &format!("{COUNTER_NAME} placed on {machine}"),
        Instant::now(),
        formed.calls_limit(),
        |status| status.placement(COUNTER_NAME) == Some(machine),
    )?;
    Ok(())
}

/// Runs `bi app move counter <machine>`, requires the `moved` line, and returns the frozen time in
/// seconds as it prints it.
fn run_move(bi: &Bi, machine: &str) -> Result<String> {
    let output = bi.run(&["app", "move", COUNTER_NAME, machine])?;
    let prefix = format!("moved {COUNTER_NAME} to {machine} with its state (frozen ");
    output
        .lines()
        .find_map(|line| {
            line.strip_prefix(&prefix)
                .and_then(|rest| rest.strip_suffix(" s)"))
        })
        .map(str::to_owned)
        .with_context(|| format!("bi app move did not print the moved line: {output:?}"))
}

/// Requires every recorded call to have been answered 200 with counts that run on from `baseline`
/// without a repeat or a gap, answered by `source` for a prefix and by `target` for the rest with
/// at least one call on each side, and one call to have been sent before the move began and
/// answered after.
fn check_calls(
    calls: &mut [RecordedCall],
    baseline: u64,
    source: &str,
    target: &str,
    move_started: Instant,
) -> Result<()> {
    if let Some(call) = calls.iter().find(|call| call.status != 200) {
        bail!(
            "a call across the move was not answered 200: {call:?}; sent {:?} after the move \
             began, or {:?} before it",
            call.sent.checked_duration_since(move_started),
            move_started.checked_duration_since(call.sent)
        );
    }

    calls.sort_by_key(|call| call.count);
    for (call, expected) in calls.iter().zip(baseline + 1..) {
        if call.count != Some(expected) {
            bail!("the counts are not unbroken: expected {expected}, got {call:?}");
        }
    }

    let on_source = calls
        .iter()
        .take_while(|call| call.machine.as_deref() == Some(source))
        .count();
    let on_target = calls
        .iter()
        .skip(on_source)
        .take_while(|call| call.machine.as_deref() == Some(target))
        .count();
    if on_source == 0 || on_target == 0 || on_source + on_target != calls.len() {
        bail!(
            "by count the answers were not {source} for a prefix then {target} for the rest: \
             {on_source} from {source}, {on_target} from {target}, {} calls: {calls:?}",
            calls.len()
        );
    }

    if !calls
        .iter()
        .any(|call| call.sent < move_started && call.answered > move_started)
    {
        bail!("no call was in flight when the move began: {calls:?}");
    }

    Ok(())
}

/// The count in a counter's answer `counter=<count>`.
fn parse_count(body: &str) -> Option<u64> {
    body.strip_prefix("counter=")?.trim().parse().ok()
}

/// Calls `/slow?ms=<CALL_MS>` over `connection` back to back until `stop` is set, recording each
/// call. A call that fails is recorded as failed and not tried again.
fn call_until_stopped(
    mut connection: http::Connection,
    stop: &AtomicBool,
    log: &Mutex<Vec<RecordedCall>>,
) {
    while !stop.load(Ordering::Relaxed) {
        let sent = Instant::now();
        let answer = connection.get(&format!("/slow?ms={CALL_MS}"));
        let answered = Instant::now();
        let call = match answer {
            Ok(answer) => RecordedCall {
                status: answer.status,
                count: parse_count(&answer.body),
                machine: answer.machine,
                sent,
                answered,
            },
            Err(error) => RecordedCall {
                status: 0,
                count: None,
                machine: Some(format!("no answer: {error:#}")),
                sent,
                answered,
            },
        };
        log.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
    }
}

impl Callers {
    /// Opens one connection per caller to `endpoint`, one after another, each proven with a call to
    /// `/history`, which does not count; then starts [`CALLERS`] threads that each call
    /// `/slow?ms=<CALL_MS>` over theirs back to back until stopped.
    fn start(endpoint: SocketAddr) -> Result<Self> {
        let mut connections = Vec::new();
        for _ in 0..CALLERS {
            let mut connection = http::Connection::open(endpoint)?;
            let proof = connection.get("/history")?;
            if proof.status != 200 {
                bail!("{COUNTER_NAME} answered /history with {proof:?}");
            }

            connections.push(connection);
        }

        let stop = Arc::new(AtomicBool::new(false));
        let mut logs = Vec::new();
        let mut threads = Vec::new();
        for (index, connection) in connections.into_iter().enumerate() {
            let log = Arc::new(Mutex::new(Vec::new()));
            logs.push(Arc::clone(&log));
            let stop = Arc::clone(&stop);
            let thread = thread::Builder::new()
                .name(format!("caller-{index}"))
                .spawn(move || call_until_stopped(connection, &stop, &log))
                .context("cannot start a caller thread")?;
            threads.push(thread);
        }

        println!(
            "acceptance: {CALLERS} callers started, each calling /slow?ms={CALL_MS} back to back"
        );
        Ok(Self {
            stop,
            logs,
            threads,
        })
    }

    /// How many calls each caller has finished.
    fn completed(&self) -> Vec<usize> {
        self.logs
            .iter()
            .map(|log| log.lock().unwrap_or_else(PoisonError::into_inner).len())
            .collect()
    }

    /// Waits until every caller has finished `more` calls beyond what it had when this began.
    fn wait_for_more(&self, more: usize, limit: Duration) -> Result<()> {
        let goals: Vec<usize> = self.completed().iter().map(|done| done + more).collect();
        let started = Instant::now();
        while self
            .completed()
            .iter()
            .zip(&goals)
            .any(|(done, goal)| done < goal)
        {
            if started.elapsed() >= limit {
                bail!(
                    "the callers did not finish {more} more calls each within {} seconds: {:?} done",
                    limit.as_secs(),
                    self.completed()
                );
            }

            thread::sleep(CALLER_POLL_INTERVAL);
        }

        Ok(())
    }

    /// Stops the callers, waits for their last calls, and returns every call they recorded.
    fn stop(&mut self) -> Result<Vec<RecordedCall>> {
        self.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            if thread.join().is_err() {
                bail!("a caller thread panicked");
            }
        }

        let mut calls = Vec::new();
        for log in &self.logs {
            calls.append(&mut log.lock().unwrap_or_else(PoisonError::into_inner));
        }

        Ok(calls)
    }
}

impl Drop for Callers {
    /// Tells the callers to finish when a step fails before they were stopped.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}
