//! The steps every end-to-end test repeats, done the way a person does them: make an operator
//! key, start a founder with its grant, connect, and let more machines in by commissioning the
//! join code each one shows. Machines run on loopback in the test's process; the test reaches
//! them only through [`Operator`].

use std::error::Error;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use bi::Operator;
use big_iron::config::MachineConfig;
use big_iron::machine::Machine;
use big_iron_mainframe::api::MainframeStatus;
use big_iron_mainframe::{MachineStatus, OperatorGrant};
use tokio::time::Instant;

/// A test's result. Its error can travel to another task, so a test can spawn its requests.
pub(crate) type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

/// The operator name every formation uses.
pub(crate) const OPERATOR: &str = "ada";
/// How long three machines may take to be up and voting.
const FORMED_WITHIN: Duration = Duration::from_secs(60);
/// How long a commissioned machine may take to get its certificate and start.
const STARTED_WITHIN: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(200);

/// A fresh, empty directory for one test's files, under Cargo's directory for test files.
pub(crate) fn scratch(test: &str) -> TestResult<PathBuf> {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{test}-{}", std::process::id()));
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }

    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// The demo component in `apps/hello`, built once per test run with the command a person uses.
pub(crate) fn hello_component() -> TestResult<PathBuf> {
    static BUILT: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    Ok(BUILT
        .get_or_init(|| build_component("apps/hello", "hello", "wasm32-wasip2"))
        .clone()?)
}

/// Builds the WebAssembly component of the package in `package`, a directory relative to the
/// repository, for the Rust target `target` (the WASI version it speaks), and returns the path of
/// its `<name>.wasm`. The child gets none of the flags or target directory Cargo set for these
/// tests, so it builds in the package's own directory.
pub(crate) fn build_component(package: &str, name: &str, target: &str) -> Result<PathBuf, String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = Command::new(env!("CARGO"))
        .args(["build", "--release", "--locked", "--target", target])
        .arg("--manifest-path")
        .arg(format!("{package}/Cargo.toml"))
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_TARGET_DIR")
        .current_dir(&root)
        .output()
        .map_err(|error| format!("cannot run cargo: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "building {package} failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    Ok(root.join(format!("{package}/target/{target}/release/{name}.wasm")))
}

/// A port no app uses yet: the system picks a free one, and it is closed again at once.
pub(crate) fn free_port() -> TestResult<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

/// A machine on the loopback address `ip` with a port the system picks.
fn machine_config(name: &str, ip: Ipv4Addr) -> MachineConfig {
    MachineConfig {
        name: name.to_owned(),
        listen: SocketAddr::from((ip, 0)),
        advertise: None,
        found: false,
        join: None,
        operator: None,
        interfaces: Vec::new(),
    }
}

/// Starts a machine on `ip` that founds a new mainframe with `grant` as its first operator.
pub(crate) async fn found(name: &str, ip: Ipv4Addr, grant: &OperatorGrant) -> TestResult<Machine> {
    let config = MachineConfig {
        found: true,
        operator: Some(grant.clone()),
        ..machine_config(name, ip)
    };
    Ok(Machine::prepare(config).await?.start().await?)
}

/// Prepares a machine on `ip` with the operator's join address, commissions the code it shows,
/// and starts it.
pub(crate) async fn join(operator: &Operator, name: &str, ip: Ipv4Addr) -> TestResult<Machine> {
    join_as(operator, machine_config(name, ip)).await
}

/// [`join`] for a machine set up as `config` says.
pub(crate) async fn join_as(operator: &Operator, config: MachineConfig) -> TestResult<Machine> {
    let config = MachineConfig {
        join: Some(operator.join_address().await?),
        ..config
    };
    let prepared = Machine::prepare(config).await?;
    let code = prepared
        .join_code()
        .ok_or("a joining machine shows a join code")?;
    operator.commission(&code).await?;
    Ok(tokio::time::timeout(STARTED_WITHIN, prepared.start()).await??)
}

/// Asks for the status until `check` holds, tolerating failed answers until `limit`.
pub(crate) async fn wait_status(
    operator: &Operator,
    limit: Duration,
    what: &str,
    check: impl Fn(&MainframeStatus) -> bool,
) -> TestResult<MainframeStatus> {
    let deadline = Instant::now() + limit;
    loop {
        let last = match operator.status().await {
            Ok(status) if check(&status) => return Ok(status),
            Ok(status) => format!("{status:?}"),
            Err(error) => error.to_string(),
        };
        if Instant::now() >= deadline {
            return Err(format!("timed out waiting for {what}; last: {last}").into());
        }

        tokio::time::sleep(POLL).await;
    }
}

/// Whether the status lists `machines` machines, all up, and as many voters.
pub(crate) fn all_up_and_voting(status: &MainframeStatus, machines: usize) -> bool {
    status.status.machines.len() == machines
        && status
            .status
            .machines
            .iter()
            .all(|line| line.status == MachineStatus::Up)
        && status.status.voters.len() == machines
}

/// A mainframe of three machines and its operator.
pub(crate) struct Formation {
    /// The operator file.
    pub(crate) path: PathBuf,
    pub(crate) operator: Operator,
    /// The founder first, then the machines in the order they joined.
    pub(crate) machines: Vec<Machine>,
}

/// [`form_on`] with every machine on `127.0.0.1`.
pub(crate) async fn form(test: &str) -> TestResult<Formation> {
    form_on(test, [Ipv4Addr::LOCALHOST; 3]).await
}

/// Initializes an operator in a fresh directory for `test`, founds a mainframe with its grant,
/// connects, lets two more machines in, and waits until all three are up and voting. The
/// machines `first`, `second` and `third` listen on the loopback addresses `ips`, in order.
pub(crate) async fn form_on(test: &str, ips: [Ipv4Addr; 3]) -> TestResult<Formation> {
    let mut formation = found_alone(test, ips[0]).await?;
    join_others(&mut formation, [ips[1], ips[2]]).await?;
    Ok(formation)
}

/// The first steps of [`form_on`]: an operator in a fresh directory for `test`, and the founder
/// `first` on `ip`, alone, with the operator connected to it.
pub(crate) async fn found_alone(test: &str, ip: Ipv4Addr) -> TestResult<Formation> {
    let path = scratch(test)?.join("operator.toml");
    let grant = Operator::init(&path, OPERATOR)?;
    let founder = found("first", ip, &grant).await?;
    let operator = Operator::connect(&path, &founder.join_address(), Vec::new()).await?;
    Ok(Formation {
        path,
        operator,
        machines: vec![founder],
    })
}

/// The last steps of [`form_on`]: lets `second` and `third` into the founder's mainframe, on the
/// loopback addresses `ips` in order, and waits until all three are up and voting.
pub(crate) async fn join_others(formation: &mut Formation, ips: [Ipv4Addr; 2]) -> TestResult {
    for (name, ip) in ["second", "third"].into_iter().zip(ips) {
        let machine = join(&formation.operator, name, ip).await?;
        formation.machines.push(machine);
    }

    wait_status(
        &formation.operator,
        FORMED_WITHIN,
        "three machines up and voting",
        |status| all_up_and_voting(status, 3),
    )
    .await?;
    Ok(())
}
