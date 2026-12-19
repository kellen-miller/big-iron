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

/// The most a completed move may report as its frozen time: `FROZEN_LIMIT` in
/// `crates/machine/src/moves.rs`, in seconds.
const FROZEN_LIMIT_SECONDS: f64 = 20.0;
/// What `bi app move` says of a move given up because it took too long: `plain` for
/// `MoveFailure::TimedOut` in `crates/bi/src/app_move.rs`.
const MOVE_TOO_SLOW: &str = "was not moved: the move took too long";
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
/// `last_count` is the count the counter last answered; returns the one it answered last here.
pub(super) fn move_steps(formed: &Formed, last_count: u64, progress: &mut Progress) -> Result<u64> {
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

    let last_count = move_counter(formed, 13, source, target, third, last_count, progress)?;
    move_counter(formed, 14, target, source, third, last_count, progress)
}

/// Moves the counter from `source` to `target` while the callers call it through `third`, and
/// requires that the move lost nothing: no call failed, the counts ran on from `last_count`
/// without a repeat or a gap, the answering machine changed once, a request waited through the
/// handoff, and `target` holds the held memory unchanged. Returns the last count answered.
fn move_counter(
    formed: &Formed,
    step: u8,
    source: &MachineView,
    target: &MachineView,
    third: &AppEndpoint,
    last_count: u64,
    progress: &mut Progress,
) -> Result<u64> {
    progress.step(format!(
        "{step}. start {CALLERS} callers of {COUNTER_NAME} through {}",
        third.machine
    ));
    let before = http::get(third.counter_endpoint, "/")?;
    let baseline = last_count + 1;
    if parse_count(&before.body) != Some(baseline) {
        bail!("{COUNTER_NAME} answered / with {before:?}, not the count {baseline}");
    }

    let mut callers = Callers::start(third.counter_endpoint)?;
    callers.wait_for_more(CALLS_BEFORE_MOVE, formed.calls_limit())?;

    progress.step(format!(
        "{step}. bi app move {COUNTER_NAME} {}",
        target.name
    ));
    let move_started = Instant::now();
    let frozen = run_move(&formed.bi, &formed.endpoints, COUNTER_NAME, &target.name)?;
    callers.wait_for_more(CALLS_AFTER_MOVE, formed.calls_limit())?;
    let mut calls = callers.stop()?;

    let longest_wait = check_calls(
        &mut calls,
        baseline,
        &source.name,
        &target.name,
        move_started,
    )?;

    formed.bi.poll_status(
        &formed.endpoints,
        &format!("{COUNTER_NAME} placed on {}", target.name),
        Instant::now(),
        formed.calls_limit(),
        |status| status.placement(COUNTER_NAME) == Some(target.name.as_str()),
    )?;

    println!(
        "acceptance: moved {COUNTER_NAME} from {} ({}) to {} ({}), frozen {frozen}",
        source.name, source.arch, target.name, target.arch
    );
    println!(
        "acceptance: {} calls across the move, 0 failed, counts unbroken, answered by {} then {}, \
         longest wait {:.1} s",
        calls.len(),
        source.name,
        target.name,
        longest_wait.as_secs_f64()
    );
    check_held_memory(formed, &target.name)?;
    Ok(baseline + calls.len() as u64)
}

/// Asks the counter through `machine`, which it moved to, to read back every byte it holds, and
/// requires all [`HELD_MIB`] MiB intact, answered by that machine's unit.
fn check_held_memory(formed: &Formed, machine: &str) -> Result<()> {
    let app_endpoint = formed
        .app_endpoints
        .iter()
        .find(|app_endpoint| app_endpoint.machine == machine)
        .with_context(|| format!("the rig did not start {machine}"))?;
    let held = http::get(app_endpoint.counter_endpoint, "/grow?mib=0")?;
    if held.status != 200
        || held.body != format!("held={HELD_MIB} intact\n")
        || held.machine.as_deref() != Some(machine)
    {
        bail!(
            "{COUNTER_NAME} does not hold {HELD_MIB} MiB intact on {machine} after the move: \
             /grow?mib=0 answered {held:?}"
        );
    }

    println!("acceptance: {COUNTER_NAME} holds {HELD_MIB} MiB intact on {machine}");
    Ok(())
}

/// What [`move_counter_onto`] does when `bi` reports the move given up because it took too long.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WhenTooSlow {
    /// Fails: the move is what the step proves, or the machines are not under such strain.
    Fail,
    /// Says so and tries the move once more, failing if that is given up as well. For a move that
    /// only sets up what the step after it proves, and that may land on the emulated machine
    /// seconds after it became leader, while the host starves its CPUs: preparing there compiles
    /// the component with nothing cached.
    TryOnceMore,
}

/// Moves the counter onto `machine` with no callers, unless it is already there. `step` names the
/// step of the scenario it is part of. `bi` is given every machine the rig still runs.
pub(super) fn move_counter_onto(
    formed: &Formed,
    machine: &str,
    step: &str,
    when_too_slow: WhenTooSlow,
    progress: &mut Progress,
) -> Result<()> {
    let status = formed.bi.status(&formed.endpoints)?;
    if status.placement(COUNTER_NAME) == Some(machine) {
        return Ok(());
    }

    progress.step(format!("{step}. bi app move {COUNTER_NAME} {machine}"));
    let mut moved = run_move(&formed.bi, &formed.endpoints, COUNTER_NAME, machine);
    if let Err(error) = &moved
        && when_too_slow == WhenTooSlow::TryOnceMore
        && format!("{error:#}").contains(MOVE_TOO_SLOW)
    {
        println!(
            "acceptance: the move of {COUNTER_NAME} to {machine} was given up as too slow ({error:#}); trying once more"
        );
        moved = run_move(&formed.bi, &formed.endpoints, COUNTER_NAME, machine);
    }

    moved?;
    formed.bi.poll_status(
        &formed.endpoints,
        &format!("{COUNTER_NAME} placed on {machine}"),
        Instant::now(),
        formed.calls_limit(),
        |status| status.placement(COUNTER_NAME) == Some(machine),
    )?;
    Ok(())
}

/// Runs `bi app move <app> <machine>` reaching the mainframe at `endpoints`, requires the `moved`
/// line with a frozen time that passes [`check_frozen`], and returns that time as it prints it,
/// such as `42 ms` or `1.4 s`.
pub(super) fn run_move(
    bi: &Bi,
    endpoints: &[SocketAddr],
    app: &str,
    machine: &str,
) -> Result<String> {
    let output = bi.run_at(endpoints, &["app", "move", app, machine])?;
    frozen_in(&output, app, machine).map(str::to_owned)
}

/// The frozen time on the `moved` line of `bi app move <app> <machine>`'s `output`, once
/// [`check_frozen`] has passed it.
fn frozen_in<'a>(output: &'a str, app: &str, machine: &str) -> Result<&'a str> {
    let prefix = format!("moved {app} to {machine} with its state (frozen ");
    let frozen = output
        .lines()
        .find_map(|line| {
            line.strip_prefix(&prefix)
                .and_then(|rest| rest.strip_suffix(')'))
        })
        .with_context(|| format!("bi app move did not print the moved line: {output:?}"))?;
    check_frozen(frozen)?;
    Ok(frozen)
}

/// Requires the frozen time `bi` printed to be what it prints for a freeze that completed a move
/// and at most [`FROZEN_LIMIT_SECONDS`]: whole milliseconds below a second (`0 ms` is a freeze
/// shorter than a millisecond), and seconds with one decimal from a second on.
fn check_frozen(printed: &str) -> Result<()> {
    let seconds = match printed.split_once(' ') {
        Some((millis, "ms")) => millis
            .parse::<u32>()
            .ok()
            .filter(|millis| *millis < 1000)
            .map(|millis| f64::from(millis) / 1000.0),
        Some((seconds, "s")) => seconds
            .parse::<f64>()
            .ok()
            .filter(|seconds| *seconds >= 1.0),
        _ => None,
    };
    let seconds = seconds.with_context(|| {
        format!("the frozen time {printed:?} is not `<n> ms` below a second or `<n.n> s` above it")
    })?;
    if seconds <= FROZEN_LIMIT_SECONDS {
        return Ok(());
    }

    bail!("the frozen time {printed} is above the limit of {FROZEN_LIMIT_SECONDS} s")
}

/// Requires every recorded call to have been answered 200 with counts that run on from `baseline`
/// without a repeat or a gap, answered by `source` for a prefix and by `target` for the rest with
/// at least one call on each side, and one request to have waited through the handoff: sent
/// before the last answer from `source` arrived, so while the source still served, and answered
/// by `target`. Returns the longest any caller waited for an answer beyond the [`CALL_MS`] the
/// call itself takes.
fn check_calls(
    calls: &mut [RecordedCall],
    baseline: u64,
    source: &str,
    target: &str,
    move_started: Instant,
) -> Result<Duration> {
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

    let (from_source, from_target) = calls.split_at(on_source);
    let last_source = from_source.iter().map(|call| call.answered).max();
    if !from_target.iter().any(|call| Some(call.sent) < last_source) {
        bail!(
            "no request waited through the handoff: none sent before the last answer from \
             {source} was answered by {target}: {calls:?}"
        );
    }

    let longest = calls
        .iter()
        .map(|call| call.answered.duration_since(call.sent))
        .max()
        .unwrap_or_default();
    Ok(longest.saturating_sub(Duration::from_millis(CALL_MS)))
}

/// The count in a counter's answer `counter=<count>`.
fn parse_count(body: &str) -> Option<u64> {
    body.strip_prefix("counter=")?.trim().parse().ok()
}

/// Calls `/slow?ms=<CALL_MS>` over `connection` back to back until `stop` is set, recording each
/// call. A call that gets no answer is recorded as failed, sets `stop` so the other callers
/// finish too, and ends this one: its connection is of no further use.
fn call_until_stopped(
    mut connection: http::Connection,
    stop: &AtomicBool,
    log: &Mutex<Vec<RecordedCall>>,
) {
    while !stop.load(Ordering::Relaxed) {
        let sent = Instant::now();
        let answer = connection.get(&format!("/slow?ms={CALL_MS}"));
        let answered = Instant::now();
        let broken = answer.is_err();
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

        if broken {
            // Released after the push, so whoever sees the flag also sees the failed call.
            stop.store(true, Ordering::Release);
            return;
        }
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

    /// Waits until every caller has finished `more` calls beyond what it had when this began. Fails
    /// at once when a caller has stopped at a call that got no answer.
    fn wait_for_more(&self, more: usize, limit: Duration) -> Result<()> {
        let goals: Vec<usize> = self.completed().iter().map(|done| done + more).collect();
        let started = Instant::now();
        while self
            .completed()
            .iter()
            .zip(&goals)
            .any(|(done, goal)| done < goal)
        {
            if self.stop.load(Ordering::Acquire) {
                let unanswered: Vec<String> = self
                    .logs
                    .iter()
                    .flat_map(|log| {
                        log.lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .iter()
                            .filter(|call| call.status == 0)
                            .map(|call| format!("{call:?}"))
                            .collect::<Vec<_>>()
                    })
                    .collect();
                bail!("a caller stopped at a call that got no answer: {unanswered:?}");
            }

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

#[cfg(test)]
mod tests {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::{TcpListener, TcpStream};

    use super::*;

    /// A recorded call that `machine` answered with `count`, sent and answered so many
    /// milliseconds after `start`.
    fn call(start: Instant, count: u64, machine: &str, sent: u64, answered: u64) -> RecordedCall {
        RecordedCall {
            status: 200,
            count: Some(count),
            machine: Some(machine.to_owned()),
            sent: start + Duration::from_millis(sent),
            answered: start + Duration::from_millis(answered),
        }
    }

    /// Checks two calls the source answered, the last after 210 ms, and one the target answered
    /// that was sent `sent` milliseconds after the start.
    fn handoff(sent: u64) -> Result<Duration> {
        let start = Instant::now();
        let mut calls = [
            call(start, 6, "old", 0, 200),
            call(start, 7, "old", 10, 210),
            call(start, 8, "new", sent, 1000),
        ];
        check_calls(&mut calls, 5, "old", "new", start)
    }

    #[test]
    fn a_request_sent_after_the_source_last_answered_did_not_wait_through_the_handoff() {
        let failure = handoff(220).unwrap_err().to_string();

        assert!(
            failure.starts_with("no request waited through the handoff"),
            "{failure}"
        );
    }

    #[test]
    fn a_request_that_waited_through_the_handoff_passes_and_gives_the_longest_wait() {
        let longest_wait = handoff(205).unwrap();

        assert_eq!(longest_wait, Duration::from_millis(795 - CALL_MS));
    }

    #[test]
    fn a_frozen_time_must_be_one_a_move_can_print_and_within_the_limit() {
        // `bi` says a freeze under a second in milliseconds, so a move frozen for under 50 ms,
        // which would print as `0.0 s` in seconds, or for under a millisecond, is a good move.
        for printed in [
            "0 ms", "7 ms", "42 ms", "999 ms", "1.0 s", "2.9 s", "20.0 s",
        ] {
            assert!(check_frozen(printed).is_ok(), "{printed}");
        }

        for printed in [
            "20.1 s", "25.0 s", "0.0 s", "1000 ms", "42", "42 s", "a while", "NaN s", "-1 ms",
        ] {
            assert!(check_frozen(printed).is_err(), "{printed}");
        }
    }

    #[test]
    fn the_moved_line_of_a_move_frozen_for_under_50_ms_is_accepted() {
        let said = "moved counter to machine-2 with its state (frozen 42 ms)\n";
        assert_eq!(frozen_in(said, "counter", "machine-2").unwrap(), "42 ms");

        let said = "moved counter to machine-2 with its state (frozen 0 ms)\n";
        assert_eq!(frozen_in(said, "counter", "machine-2").unwrap(), "0 ms");

        let said = "moved counter to machine-2 with its state (frozen 3.1 s)\n";
        assert_eq!(frozen_in(said, "counter", "machine-2").unwrap(), "3.1 s");

        let other = "moved front to machine-2 with its state (frozen 42 ms)\n";
        assert!(frozen_in(other, "counter", "machine-2").is_err());
    }

    /// Answers the request that proves a connection, then closes it at the next one.
    fn answer_once(stream: TcpStream) {
        let mut requests = BufReader::new(stream);
        let mut line = String::new();
        while line != "\r\n" {
            line.clear();
            requests.read_line(&mut line).unwrap();
        }

        requests
            .get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
            .unwrap();
        requests.read_line(&mut line).unwrap();
    }

    #[test]
    fn a_broken_connection_stops_the_callers_and_ends_the_wait() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for stream in listener.incoming().take(CALLERS) {
                let stream = stream.unwrap();
                thread::spawn(move || answer_once(stream));
            }
        });

        let mut callers = Callers::start(endpoint).unwrap();
        let failure = callers
            .wait_for_more(1000, Duration::from_secs(60))
            .unwrap_err()
            .to_string();
        let calls = callers.stop().unwrap();
        server.join().unwrap();

        assert!(
            failure.starts_with("a caller stopped at a call that got no answer"),
            "{failure}"
        );
        assert!((1..=CALLERS).contains(&calls.len()), "{calls:?}");
    }
}
