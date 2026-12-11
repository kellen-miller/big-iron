//! A unit lives as long as its placement's incarnation: deploying an app again starts its unit
//! empty even when the file is the same, and a restart of a unit shows in the status, with its
//! reason, until the app is deployed again. Three machines in this process, apps deployed with
//! [`Operator::deploy`], and plain HTTP/1.1 to the app's port.

mod answered_by;
mod app_reply;
mod app_requests;
mod command_line;
mod formation;

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use app_requests::{get, wait_for, wait_ok};
use bi::Operator;
use big_iron_mainframe::api::MainframeStatus;
use big_iron_mainframe::{AppStatusLine, RestartReason, UnitRestart};
use command_line::bi;
use formation::{TestResult, build_component, form, free_port, hello_component, wait_status};
use hyper::StatusCode;
use serde_json::Value;

/// How long a deployed app may take to be placed.
const PLACED_WITHIN: Duration = Duration::from_secs(30);
/// How long a restart may take to show in the status: the unit's machine tells the leader as soon
/// as it sees the restart.
const SHOWN_WITHIN: Duration = Duration::from_secs(10);
/// The Rust target of components that keep state: WASI 0.3.
const STATEFUL_TARGET: &str = "wasm32-wasip3";

/// The components of the guests that keep state, built once per test run.
struct Guests {
    /// The demo app that counts across requests.
    counter: PathBuf,
    /// The guest of the units tests that counts, and crashes on request.
    stateful: PathBuf,
}

fn guests() -> TestResult<&'static Guests> {
    static BUILT: OnceLock<Result<Guests, String>> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            Ok(Guests {
                counter: build_component("apps/counter", "counter", STATEFUL_TARGET)?,
                stateful: build_component(
                    "crates/units/tests/guests/stateful",
                    "stateful",
                    STATEFUL_TARGET,
                )?,
            })
        })
        .as_ref()
        .map_err(|error| error.clone().into())
}

/// The address of an app's port on the first machine's computer.
fn entrance(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

/// What the answers of the counting apps say once they have counted to `count`.
fn counted(count: u32) -> String {
    format!("counter={count}\n")
}

/// The line the status has for `app`.
fn line<'a>(status: &'a MainframeStatus, app: &str) -> Option<&'a AppStatusLine> {
    status
        .status
        .apps
        .iter()
        .find(|line| line.name.as_str() == app)
}

/// The last restart the status shows for `app`.
fn last_restart(status: &MainframeStatus, app: &str) -> Option<UnitRestart> {
    line(status, app).and_then(|line| line.last_restart)
}

/// Waits until the status places `app` on a machine, and returns the name of the machine.
async fn wait_placed(operator: &Operator, app: &str) -> TestResult<String> {
    let status = wait_status(operator, PLACED_WITHIN, "the app placed", |status| {
        line(status, app).is_some_and(|line| line.placed_on.is_some())
    })
    .await?;
    line(&status, app)
        .and_then(|line| line.placed_on.clone())
        .ok_or_else(|| "the app is placed".into())
}

#[tokio::test(flavor = "multi_thread")]
async fn deploying_an_app_again_starts_its_unit_empty_even_with_the_same_file() -> TestResult {
    let counter = std::fs::read(&guests()?.counter)?;
    let hello = std::fs::read(hello_component()?)?;
    let formation = form("incarnation-redeploy").await?;
    let operator = &formation.operator;

    let counting = entrance({
        let port = free_port()?;
        operator.deploy("counter", port, counter.clone()).await?;
        port
    });
    let machine = wait_placed(operator, "counter").await?;
    let first = wait_ok(counting, "/").await?;
    assert_eq!(first.body, counted(1));
    assert_eq!(first.machine, Some(machine));
    for count in [2, 3] {
        assert_eq!(get(counting, "/").await?.body, counted(count));
    }

    // The same file again: the unit is replaced, so it counts from one. It may keep answering
    // for a moment, from the old unit, until its machine has seen the new incarnation; between
    // the two, the unit is starting and asks for a retry.
    let port = counting.port();
    operator.deploy("counter", port, counter).await?;
    let restarted = counted(1);
    wait_for(counting, "/", "a count from one", |reply| {
        assert!(
            reply.status != StatusCode::SERVICE_UNAVAILABLE || reply.retry_after,
            "{reply:?}"
        );
        reply.body == restarted
    })
    .await?;
    assert_eq!(get(counting, "/").await?.body, counted(2));

    // A unit that keeps no state is replaced the same way and answers again.
    let port = free_port()?;
    operator.deploy("hello", port, hello.clone()).await?;
    wait_placed(operator, "hello").await?;
    assert_eq!(
        wait_ok(entrance(port), "/").await?.body,
        "hello from big iron\n"
    );
    operator.deploy("hello", port, hello).await?;
    let answer = wait_ok(entrance(port), "/").await?;
    assert_eq!(answer.body, "hello from big iron\n");

    for machine in formation.machines {
        machine.stop().await;
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_shows_in_the_status_with_its_reason_until_the_app_is_deployed_again()
-> TestResult {
    let stateful = std::fs::read(&guests()?.stateful)?;
    let formation = form("incarnation-restart").await?;
    let operator = &formation.operator;

    let port = free_port()?;
    operator.deploy("stateful", port, stateful.clone()).await?;
    wait_placed(operator, "stateful").await?;
    let unit = entrance(port);
    assert_eq!(wait_ok(unit, "/").await?.body, counted(1));
    let status = operator.status().await?;
    assert_eq!(last_restart(&status, "stateful"), None);

    // The guest crashes, and its machine starts a fresh instance and tells the mainframe.
    get(unit, "/trap?ms=0").await?;
    let status = wait_status(
        operator,
        SHOWN_WITHIN,
        "the restart in the status",
        |status| last_restart(status, "stateful").is_some(),
    )
    .await?;
    let restart = last_restart(&status, "stateful").ok_or("the restart is in the status")?;
    assert_eq!(restart.reason, RestartReason::Trapped);
    assert!(restart.at > 0);
    assert_eq!(wait_ok(unit, "/").await?.body, counted(1));

    // As a person sees it, and as a script does.
    let table = bi(&formation.path, ["mainframe", "status"]).await?;
    let table = String::from_utf8(table.stdout)?;
    assert!(
        table.contains("restarted ") && table.contains("UTC: the unit crashed"),
        "{table}"
    );
    let json = bi(&formation.path, ["mainframe", "status", "--json"]).await?;
    let json: Value = serde_json::from_slice(&json.stdout)?;
    let shown = &json["apps"][0]["last_restart"];
    assert_eq!(shown["reason"], "Trapped", "{json}");
    assert_eq!(shown["incarnation"], restart.incarnation);
    assert_eq!(shown["at"], restart.at);

    // Deploying again replaces the unit, and the restart of the old one is gone.
    operator.deploy("stateful", port, stateful).await?;
    let status = operator.status().await?;
    assert_eq!(last_restart(&status, "stateful"), None);
    wait_for(unit, "/", "a count from one", |reply| {
        reply.body == counted(1)
    })
    .await?;
    let status = operator.status().await?;
    assert_eq!(last_restart(&status, "stateful"), None);

    for machine in formation.machines {
        machine.stop().await;
    }

    Ok(())
}
