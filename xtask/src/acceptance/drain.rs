//! Decommissioning the machine that runs the counter, and the counter carrying on elsewhere.

use std::time::Instant;

use anyhow::{Context, Result, bail};

use super::{COUNTER_NAME, FRONT_NAME, Formed, Progress, expect_count, poll_until_ok};

/// Steps 14a to 14e: decommissions the machine that runs the counter, requires the counter to
/// carry on from `last_count` on the machine `bi` names, and `front` to see the count after that.
/// Takes the drained machine out of `formed`, waits until the voters are the machines that remain,
/// and makes them the baseline for the fail-over. Returns the last count answered.
pub(super) fn drain_steps(
    formed: &mut Formed,
    last_count: u64,
    progress: &mut Progress,
) -> Result<u64> {
    let (drained, target) = decommission_counter_machine(formed, progress)?;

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

/// Step 14a and 14b: runs `bi machine decommission` on the machine that runs the counter and
/// requires exit zero, the counter's `moved` line and the `is down` line; then makes sure the
/// machine's virtual machine is stopped and takes it out of `formed`. Returns the drained machine
/// and the one the counter moved to.
fn decommission_counter_machine(
    formed: &mut Formed,
    progress: &mut Progress,
) -> Result<(String, String)> {
    progress.step(format!("14a. find the machine that runs {COUNTER_NAME}"));
    let status = formed.bi.status(&formed.endpoints)?;
    let drained = status
        .placement(COUNTER_NAME)
        .with_context(|| format!("{COUNTER_NAME} is not placed: {status:?}"))?
        .to_owned();
    let drained_index = formed
        .app_endpoints
        .iter()
        .position(|app_endpoint| app_endpoint.machine == drained)
        .with_context(|| {
            format!("{COUNTER_NAME} is placed on {drained}, which the rig did not start")
        })?;

    progress.step(format!("14b. bi machine decommission {drained}"));
    let output = formed.bi.run(&["machine", "decommission", &drained])?;
    let target = moved_to(&output, COUNTER_NAME)
        .with_context(|| {
            format!(
                "bi did not print `{COUNTER_NAME} moved to <machine> with its state`: {output:?}"
            )
        })?
        .to_owned();
    if !output
        .lines()
        .any(|line| line == format!("{drained} is down"))
    {
        bail!("bi did not print `{drained} is down`: {output:?}");
    }

    if target == drained {
        bail!("{COUNTER_NAME} moved to {drained}, the machine that was drained: {output:?}");
    }

    // Stopped by its process, if it has not exited by itself.
    formed.machines[drained_index].kill()?;
    formed.machines.remove(drained_index);
    formed.endpoints.remove(drained_index);
    formed.app_endpoints.remove(drained_index);
    Ok((drained, target))
}

/// Step 14e: waits until every machine that remains reports the voters to be exactly the machines
/// that remain, and takes them as the voters the fail-over compares against. The status shows only
/// the newest voter set, not whether the change to it has finished, so it is every remaining
/// machine's own view agreeing that says the change has reached them all.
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
            &format!("voters {expected:?} at {}", app_endpoint.machine),
            Instant::now(),
            formed.recovery_limit(),
            |status| {
                let mut voters = status.voters.clone();
                voters.sort_unstable();
                voters == expected
            },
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
    use super::moved_to;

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
}
