//! Deploying apps end to end, against three machines on loopback, driven only through
//! [`Operator`]: what is placed where, what is refused, and the size and storage limits.

mod formation;

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

use bi::{Operator, OperatorError};
use big_iron_mainframe::api::MainframeStatus;
use big_iron_mainframe::{AppStatusLine, COMPONENT_LIMIT, MachineStatus};
use connectrpc::ErrorCode;
use formation::{TestResult, form, free_port, hello_component, wait_status};

/// How long a deployed app may take to be placed.
const PLACED_WITHIN: Duration = Duration::from_secs(30);
/// The eight bytes every WebAssembly component begins with.
const COMPONENT_HEADER: [u8; 8] = [0x00, 0x61, 0x73, 0x6d, 0x0d, 0x00, 0x01, 0x00];

/// A file of `len` bytes that begins as a component does, then `filler`. It never loads.
fn padded_component(len: usize, filler: u8) -> Vec<u8> {
    let mut bytes = vec![filler; len];
    bytes[..COMPONENT_HEADER.len()].copy_from_slice(&COMPONENT_HEADER);
    bytes
}

/// The line of the app `name`, when the status lists it.
fn app<'a>(status: &'a MainframeStatus, name: &str) -> Option<&'a AppStatusLine> {
    status
        .status
        .apps
        .iter()
        .find(|line| line.name.as_str() == name)
}

/// Whether the app `name` is placed on a machine that is up.
fn placed_on_up(status: &MainframeStatus, name: &str) -> bool {
    app(status, name)
        .and_then(|line| line.placed_on.as_deref())
        .is_some_and(|machine| {
            status
                .status
                .machines
                .iter()
                .any(|line| line.name == machine && line.status == MachineStatus::Up)
        })
}

/// Runs the built `bi` with `--config <config>` and `arguments`, off the async workers.
async fn bi(config: &Path, arguments: Vec<String>) -> TestResult<Output> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_bi"));
    command.arg("--config").arg(config).args(arguments);
    Ok(tokio::task::spawn_blocking(move || command.output()).await??)
}

/// Why a deploy was refused; an error when it was not refused.
async fn refused(
    operator: &Operator,
    name: &str,
    port: u16,
    component: Vec<u8>,
) -> TestResult<OperatorError> {
    match operator.deploy(name, port, component).await {
        Ok(()) => Err(format!("deploying {name} on port {port} was not refused").into()),
        Err(error) => Ok(error),
    }
}

/// Whether a machine refused the call as invalid, before anything was proposed.
fn invalid(error: &OperatorError) -> bool {
    matches!(
        error,
        OperatorError::Refused {
            code: ErrorCode::InvalidArgument,
            ..
        }
    )
}

/// Whether the mainframe applied the command and rejected it.
fn rejected(error: &OperatorError) -> bool {
    matches!(error, OperatorError::Rejected(_))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deployed_app_is_placed_on_a_machine_that_is_up_and_keeps_its_place() -> TestResult {
    let hello = std::fs::read(hello_component()?)?;
    let formation = form("deploy-placed").await?;
    let operator = &formation.operator;

    let port = free_port()?;
    operator.deploy("hello", port, hello.clone()).await?;
    let status = wait_status(operator, PLACED_WITHIN, "hello placed", |status| {
        placed_on_up(status, "hello")
    })
    .await?;
    let line = app(&status, "hello").ok_or("hello is listed")?;
    assert_eq!(line.port, port);
    let placed = line.placed_on.clone();

    // The same name on the same port again: accepted, and the app stays where it is.
    operator.deploy("hello", port, hello).await?;
    let status = operator.status().await?;
    assert_eq!(
        app(&status, "hello").ok_or("hello is listed")?.placed_on,
        placed
    );
    tokio::time::sleep(Duration::from_secs(2)).await;
    let status = operator.status().await?;
    assert_eq!(
        app(&status, "hello").ok_or("hello is listed")?.placed_on,
        placed
    );

    // Two more apps: each of the three machines runs one.
    for name in ["second", "third"] {
        let mut component = padded_component(1024, 0);
        component.extend_from_slice(name.as_bytes());
        operator.deploy(name, free_port()?, component).await?;
    }

    let status = wait_status(operator, PLACED_WITHIN, "three apps placed", |status| {
        ["hello", "second", "third"]
            .iter()
            .all(|name| placed_on_up(status, name))
    })
    .await?;
    let machines: BTreeSet<&str> = status
        .status
        .apps
        .iter()
        .filter_map(|line| line.placed_on.as_deref())
        .collect();
    assert_eq!(machines.len(), 3, "{:?}", status.status.apps);

    for machine in formation.machines {
        machine.stop().await;
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_not_an_app_is_refused() -> TestResult {
    let hello = std::fs::read(hello_component()?)?;
    let formation = form("deploy-refused").await?;
    let operator = &formation.operator;

    // What a machine can tell by itself is refused as invalid, before it is proposed.
    let error = refused(
        operator,
        "notes",
        free_port()?,
        b"just some text\n".to_vec(),
    )
    .await?;
    assert!(
        error.to_string().contains("not a WebAssembly component"),
        "{error}"
    );
    assert!(invalid(&error), "{error:?}");
    // A core module is WebAssembly but not a component.
    let module = b"\0asm\x01\0\0\0".to_vec();
    let error = refused(operator, "module", free_port()?, module).await?;
    assert!(
        error.to_string().contains("not a WebAssembly component"),
        "{error}"
    );
    assert!(invalid(&error), "{error:?}");
    assert!(operator.status().await?.status.apps.is_empty());

    // What depends on the state is the mainframe's rejection.
    let error = refused(operator, "hello", 7443, hello.clone()).await?;
    assert!(error.to_string().contains("7443"), "{error}");
    assert!(rejected(&error), "{error:?}");
    let error = refused(operator, "hello", 80, hello.clone()).await?;
    assert!(error.to_string().contains("1024"), "{error}");
    assert!(rejected(&error), "{error:?}");
    for name in ["Hello", "1hello", "hello_world", "", &"a".repeat(64)] {
        let error = refused(operator, name, free_port()?, hello.clone()).await?;
        assert!(error.to_string().contains("app name"), "{name:?}: {error}");
        assert!(invalid(&error), "{name:?}: {error:?}");
    }

    let port = free_port()?;
    operator.deploy("hello", port, hello.clone()).await?;
    let error = refused(operator, "other", port, hello.clone()).await?;
    assert!(
        error
            .to_string()
            .contains("another app already uses this port"),
        "{error}"
    );
    assert!(rejected(&error), "{error:?}");
    let status = operator.status().await?;
    let names: Vec<&str> = status
        .status
        .apps
        .iter()
        .map(|line| line.name.as_str())
        .collect();
    assert_eq!(names, ["hello"]);

    for machine in formation.machines {
        machine.stop().await;
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_largest_app_reaches_every_machine_and_the_budget_holds() -> TestResult {
    let hello = std::fs::read(hello_component()?)?;
    let formation = form("deploy-limits").await?;
    let operator = &formation.operator;

    // Exactly 16 MiB, sent to a machine that is not the leader, so it is relayed to the leader
    // and then replicated to every machine.
    let status = operator.status().await?;
    let follower: SocketAddr = status
        .status
        .machines
        .iter()
        .find(|line| Some(&line.name) != status.leader.as_ref())
        .ok_or("a machine that does not lead")?
        .address;
    let through_follower = Operator::load(&formation.path)?.with_endpoints(vec![follower]);
    through_follower
        .deploy("large", free_port()?, padded_component(COMPONENT_LIMIT, 1))
        .await?;
    for machine in &formation.machines {
        let one = Operator::load(&formation.path)?.with_endpoints(vec![machine.address()]);
        wait_status(
            &one,
            PLACED_WITHIN,
            "the large app on this machine",
            |status| app(status, "large").is_some(),
        )
        .await?;
    }

    // One byte more is refused by the machine asked, as invalid, and never proposed.
    let error = refused(
        operator,
        "larger",
        free_port()?,
        padded_component(COMPONENT_LIMIT + 1, 1),
    )
    .await?;
    assert!(error.to_string().contains("16 MiB"), "{error}");
    assert!(invalid(&error), "{error:?}");
    assert!(app(&operator.status().await?, "larger").is_none());

    // A second app of 16 MiB fills the 32 MiB budget; nothing more fits, which the mainframe
    // rejects like any other command.
    let second_port = free_port()?;
    operator
        .deploy("second", second_port, padded_component(COMPONENT_LIMIT, 2))
        .await?;
    let error = refused(operator, "hello", free_port()?, hello).await?;
    assert!(
        matches!(&error, OperatorError::Rejected(reason) if reason.contains("storage budget")),
        "{error:?}"
    );
    let storage = operator.status().await?.status.storage;
    assert_eq!(storage.used, 32 * 1024 * 1024);
    assert_eq!(storage.budget, 32 * 1024 * 1024);

    // `bi deploy` prints the rejection and stops after the first machine: the listener named as
    // the second endpoint never sees a connection.
    let watched = TcpListener::bind("127.0.0.1:0")?;
    watched.set_nonblocking(true)?;
    let component = hello_component()?;
    let output = bi(
        &formation.path,
        vec![
            "--endpoint".to_owned(),
            follower.to_string(),
            "--endpoint".to_owned(),
            watched.local_addr()?.to_string(),
            "deploy".to_owned(),
            "hello".to_owned(),
            component.to_str().ok_or("a path in UTF-8")?.to_owned(),
            "--port".to_owned(),
            free_port()?.to_string(),
        ],
    )
    .await?;
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr)?;
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(stderr.starts_with("refused: "), "{stderr}");
    assert!(stderr.contains("storage budget"), "{stderr}");
    let accepted = watched.accept();
    assert!(
        matches!(&accepted, Err(error) if error.kind() == ErrorKind::WouldBlock),
        "bi asked a second machine: {accepted:?}"
    );

    // Replacing one of them with another 16 MiB file still fits.
    operator
        .deploy("second", second_port, padded_component(COMPONENT_LIMIT, 3))
        .await?;
    let names: Vec<String> = operator
        .status()
        .await?
        .status
        .apps
        .iter()
        .map(|line| line.name.to_string())
        .collect();
    assert_eq!(names, ["large", "second"]);

    for machine in formation.machines {
        machine.stop().await;
    }

    Ok(())
}
