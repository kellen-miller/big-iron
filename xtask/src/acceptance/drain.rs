//! Decommissioning the founder while it runs the counter, and the counter carrying on elsewhere.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::bi::StatusView;
use super::{COUNTER_NAME, FRONT_NAME, Formed, Progress, expect_count, movement, poll_until_ok};

/// The console line a machine prints when the mainframe marks it down, as the program prints it
/// (see `crates/machine/src/main.rs`).
const MARKED_DOWN_LINE: &str = "marked down by the mainframe";
/// How long the drained machine may take, once `bi` says it is down, to print that line, and then
/// its QEMU process to exit: each is waited for within this. The machine learns from the
/// replicated state, a moment after the machine `bi` asked does.
const STOP_LIMIT: Duration = Duration::from_secs(60);
/// The place of the founder among the machines the rig runs: the first, whose endpoint is the one
/// `bi connect` stored.
const FOUNDER: usize = 0;

/// Steps 14a to 14e: decommissions the founder while it runs the counter, requires the counter to
/// carry on from `last_count` on the machine `bi` names, and `front` to see the count after that.
/// Takes the founder out of `formed`, waits until the voters are the machines that remain and no
/// change of voters is under way, and makes them the baseline for the fail-over. Returns the last
/// count answered.
pub(super) fn drain_steps(
    formed: &mut Formed,
    last_count: u64,
    progress: &mut Progress,
) -> Result<u64> {
    let (drained, target) = decommission_founder(formed, progress)?;

    // The drained machine is gone from here on: `bi` is given only the machines that remain.
    let survivor = &formed.app_endpoints[0];
    let count = last_count + 1;
    progress.step(format!(
        "14c. call {COUNTER_NAME} through {}",
        survivor.machine
    ));
    expect_count(
        survivor,
        count,
        &target,
        Instant::now(),
        formed.answer_limit(),
    )?;
    println!(
        "acceptance: decommissioned {drained}; {COUNTER_NAME} moved to {target} with its state: \
         counter={count}"
    );

    progress.step(format!(
        "14d. call {FRONT_NAME} through {}",
        survivor.machine
    ));
    let status = formed.bi.poll_status(
        &formed.endpoints,
        &format!("{FRONT_NAME} placed away from {drained}"),
        Instant::now(),
        formed.recovery_limit(),
        |status| {
            status
                .placement(FRONT_NAME)
                .is_some_and(|placed_on| placed_on != drained)
        },
    )?;
    let front_on = status
        .placement(FRONT_NAME)
        .context("the placement vanished from the status")?;
    let answer = poll_until_ok(
        &survivor.machine,
        survivor.front_endpoint,
        Instant::now(),
        formed.answer_limit(),
    )?;
    let front_count = count + 1;
    let expected = format!("front saw counter={front_count}\n");
    if answer.body != expected || answer.machine.as_deref() != Some(front_on) {
        bail!(
            "{} answered front with {answer:?}, not {expected:?} from {front_on}",
            survivor.machine
        );
    }

    println!("acceptance: {FRONT_NAME} on {front_on} called {COUNTER_NAME}: counter={front_count}");

    wait_for_voters(formed, &drained, progress)?;
    Ok(front_count)
}

/// Step 14a and 14b: moves the counter onto the founder if it is elsewhere, so that the machine
/// retired runs the counter, led first and is the endpoint `bi connect` stored; prints who leads;
/// runs `bi machine decommission` for the founder, given every endpoint the rig still has, and
/// requires exit zero, the counter's `moved` line and the `is down` line. Then requires the
/// founder to have stopped by itself, and takes it out of `formed`. Returns the founder and the
/// machine the counter moved to.
fn decommission_founder(formed: &mut Formed, progress: &mut Progress) -> Result<(String, String)> {
    let drained = formed.app_endpoints[FOUNDER].machine.clone();
    progress.step(format!(
        "14a. retire the founder {drained}, which must run {COUNTER_NAME}"
    ));
    movement::move_counter_onto(
        formed,
        &drained,
        "14a",
        movement::WhenTooSlow::Fail,
        progress,
    )?;
    let status = formed.bi.status(&formed.endpoints)?;
    if status.placement(COUNTER_NAME) != Some(drained.as_str()) {
        bail!("{COUNTER_NAME} is not placed on {drained}, the founder: {status:?}");
    }

    println!(
        "acceptance: {} led when the drain of {drained} began",
        status.leader.as_deref().unwrap_or("no machine")
    );

    progress.step(format!("14b. bi machine decommission {drained}"));
    let output = formed
        .bi
        .run_at(&formed.endpoints, &["machine", "decommission", &drained])?;
    let target = decommissioned_to(&output, &drained)?.to_owned();

    // `bi` says the machine is down from the replicated state, which does not show that its
    // process ended: it must have stopped by itself, and not be stopped by the rig.
    progress.step(format!("14b. wait for {drained} to stop by itself"));
    let machine = &mut formed.machines[FOUNDER];
    machine
        .wait_for_line(MARKED_DOWN_LINE, STOP_LIMIT)
        .with_context(|| format!("{drained} did not print that it was marked down"))?;
    let exit = machine
        .wait_for_exit(STOP_LIMIT)
        .with_context(|| format!("{drained} did not stop by itself after it was marked down"))?;
    println!("acceptance: {drained} stopped by itself ({exit})");

    formed.machines.remove(FOUNDER);
    formed.endpoints.remove(FOUNDER);
    formed.app_endpoints.remove(FOUNDER);
    Ok((drained, target))
}

/// The machine the counter moved to, from what `bi machine decommission` printed in `output` for
/// `drained`, once the output is what it must be: the node of `drained` named once, the counter's
/// `moved` line naming another machine, and `<drained> is down`.
fn decommissioned_to<'a>(output: &'a str, drained: &str) -> Result<&'a str> {
    let announced = format!("decommissioning {drained}, node ");
    let named = output
        .lines()
        .filter(|line| line.starts_with(&announced))
        .count();
    if named != 1 {
        bail!("bi did not name the node of {drained} once: {output:?}");
    }

    let target = moved_to(output, COUNTER_NAME).with_context(|| {
        format!("bi did not print `{COUNTER_NAME} moved to <machine> with its state`: {output:?}")
    })?;
    if !output
        .lines()
        .any(|line| line == format!("{drained} is down"))
    {
        bail!("bi did not print `{drained} is down`: {output:?}");
    }

    if target == drained {
        bail!("{COUNTER_NAME} moved to {drained}, the machine that was drained: {output:?}");
    }

    Ok(target)
}

/// Step 14e: waits until every machine that remains reports the voters to be exactly the machines
/// that remain with no change of voters under way, and takes them as the voters the fail-over
/// compares against. The newest voter set is the machines that remain as soon as the change to it
/// begins, while the majority of the set it replaces is still needed, so it is each machine's own
/// report that the change is over that says another machine may be stopped.
fn wait_for_voters(formed: &mut Formed, drained: &str, progress: &mut Progress) -> Result<()> {
    progress.step("14e. wait for the voters to be the machines that remain");
    let status = formed.bi.status(&formed.endpoints)?;
    let mut expected: Vec<u64> = status
        .machines
        .iter()
        .filter(|line| line.name != drained)
        .map(|line| line.node)
        .collect();
    expected.sort_unstable();
    if expected.len() != formed.endpoints.len() {
        bail!("the machines that remain are not the ones the rig runs: {status:?}");
    }

    for (endpoint, app_endpoint) in formed.endpoints.iter().zip(&formed.app_endpoints) {
        formed.bi.poll_status(
            &[*endpoint],
            &format!(
                "voters {expected:?} and no change of voters under way at {}",
                app_endpoint.machine
            ),
            Instant::now(),
            formed.recovery_limit(),
            |status| voters_settled(status, &expected),
        )?;
    }

    let names: Vec<&str> = formed
        .app_endpoints
        .iter()
        .map(|app_endpoint| app_endpoint.machine.as_str())
        .collect();
    println!("acceptance: voters are {}", names.join(", "));
    formed.voters = expected;
    Ok(())
}

/// Whether `status` shows the voters to be exactly `expected`, sorted, with the change to them
/// over: while a change is under way the set it replaces is still needed as well.
fn voters_settled(status: &StatusView, expected: &[u64]) -> bool {
    let mut voters = status.voters.clone();
    voters.sort_unstable();
    voters == expected && status.replaced_voters.is_none()
}

/// The machine on the `<app> moved to <machine> with its state` line of `bi machine decommission`'s
/// `output`.
fn moved_to<'a>(output: &'a str, app: &str) -> Option<&'a str> {
    let prefix = format!("{app} moved to ");
    output
        .lines()
        .find_map(|line| line.strip_prefix(&prefix)?.strip_suffix(" with its state"))
}

#[cfg(test)]
mod tests {
    use super::{StatusView, decommissioned_to, moved_to, voters_settled};

    #[test]
    fn finds_the_counters_line_among_the_apps_of_a_machine() {
        let said = "front moved to machine-3 with its state\n\
                    counter moved to machine-4 with its state\n\
                    machine-2 is down";
        assert_eq!(moved_to(said, "counter"), Some("machine-4"));
        assert_eq!(moved_to(said, "hello"), None);
        assert_eq!(
            moved_to("counter started fresh on machine-4", "counter"),
            None
        );
    }

    #[test]
    fn what_bi_prints_for_the_founder_names_its_node_once_and_where_the_counter_went() {
        let said = "decommissioning machine-1, node 0000000000000001\n\
                    counter moved to machine-4 with its state\n\
                    machine-1 is down";
        assert_eq!(decommissioned_to(said, "machine-1").unwrap(), "machine-4");

        let unnamed = "counter moved to machine-4 with its state\nmachine-1 is down";
        assert!(decommissioned_to(unnamed, "machine-1").is_err());
        let home = "decommissioning machine-1, node 0000000000000001\n\
                    counter moved to machine-1 with its state\n\
                    machine-1 is down";
        assert!(decommissioned_to(home, "machine-1").is_err());
        let fresh = "decommissioning machine-1, node 0000000000000001\n\
                     counter restarted fresh on machine-4: it is busy\n\
                     machine-1 is down";
        assert!(decommissioned_to(fresh, "machine-1").is_err());
    }

    /// What `bi mainframe status --json` prints for these voters, with a change of voters under
    /// way when `replaced` is a set.
    fn status(voters: &str, replaced: &str) -> StatusView {
        let json = format!(
            r#"{{"machines":[],"voters":{voters},"replaced_voters":{replaced},"apps":[],"leader":null,"connected":true}}"#
        );
        serde_json::from_str(&json).unwrap()
    }

    #[test]
    fn the_voters_are_settled_only_once_no_change_of_voters_is_under_way() {
        let expected = [2, 3, 4];

        assert!(voters_settled(&status("[4,2,3]", "null"), &expected));
        // The newest set is the machines that remain, but the one it replaces is still required.
        assert!(!voters_settled(&status("[2,3,4]", "[1,2,3]"), &expected));
        assert!(!voters_settled(&status("[1,2,3]", "null"), &expected));
    }
}
