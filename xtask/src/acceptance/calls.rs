//! One app calling another by name, across machines.

use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result, bail};

use super::{
    COUNTER_NAME, FRONT_NAME, FRONT_PORT, Formed, Progress, build_component, deploy, http,
    movement, poll_until_ok,
};
use crate::app;

/// Steps 12a to 12c: deploys `front` on a machine other than the counter's (moving it there when
/// the mainframe placed it beside the counter), calls it through the machine that runs neither,
/// and requires it to answer with the count after `last_count`. Then requires its call outside the
/// mainframe to be refused. Returns the count `front` saw.
pub(super) fn front_steps(
    root: &Path,
    formed: &Formed,
    last_count: u64,
    progress: &mut Progress,
) -> Result<u64> {
    progress.step("12a. build the front app");
    let component = build_component(root, app::FRONT)?;
    let mut front_on = deploy(formed, 12, FRONT_NAME, &component, FRONT_PORT, progress)?;

    let status = formed.bi.status(&formed.endpoints)?;
    let counter_on = status
        .placement(COUNTER_NAME)
        .with_context(|| format!("{COUNTER_NAME} is not placed: {status:?}"))?
        .to_owned();
    if front_on == counter_on {
        let target = formed
            .app_endpoints
            .iter()
            .map(|app_endpoint| app_endpoint.machine.as_str())
            .find(|machine| *machine != counter_on)
            .context("no machine other than the counter's")?;
        progress.step(format!("12b. bi app move {FRONT_NAME} {target}"));
        movement::run_move(&formed.bi, &formed.endpoints, FRONT_NAME, target)?;
        formed.bi.poll_status(
            &formed.endpoints,
            &format!("{FRONT_NAME} placed on {target}"),
            Instant::now(),
            formed.calls_limit(),
            |status| status.placement(FRONT_NAME) == Some(target),
        )?;
        front_on = target.to_owned();
    }

    let through = formed
        .app_endpoints
        .iter()
        .find(|app_endpoint| app_endpoint.machine != front_on && app_endpoint.machine != counter_on)
        .context("no machine runs neither front nor the counter")?;
    progress.step(format!(
        "12c. call {FRONT_NAME} through {}",
        through.machine
    ));
    let answer = poll_until_ok(
        &through.machine,
        through.front_endpoint,
        Instant::now(),
        formed.answer_limit(),
    )?;
    let count = last_count + 1;
    let expected = format!("front saw counter={count}\n");
    if answer.body != expected || answer.machine.as_deref() != Some(front_on.as_str()) {
        bail!(
            "{} answered front with {answer:?}, not {expected:?} from {front_on}",
            through.machine
        );
    }

    println!(
        "acceptance: {FRONT_NAME} on {front_on} called {COUNTER_NAME} on {counter_on}: counter={count}"
    );

    let outside = http::get(through.front_endpoint, "/outside")?;
    if outside.status != 502 || !outside.body.contains("HttpRequestDenied") {
        bail!("{FRONT_NAME} answered /outside with {outside:?}, not a denied request");
    }

    println!("acceptance: a call outside the mainframe was refused");
    Ok(count)
}
