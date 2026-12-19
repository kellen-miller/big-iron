//! The operator's tool end to end, against machines on loopback: the library driven only through
//! [`Operator`], and the `bi` program run as a person runs it.

mod command_line;
mod formation;
mod stand_in;

use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use bi::Operator;
use big_iron_identity::{Authority, JoinAddress, KeyDigest, PendingIdentity};
use big_iron_mainframe::{
    AppName, AppStatusLine, Component, LastMoveStatus, MachineStatus, MoveEnd, MoveFailure,
    MoveStatus, OperatorGrant, Status, StorageStatus,
};
use command_line::bi;
use formation::{
    OPERATOR, TestResult, all_up_and_voting, form, found, free_port, hello_component, scratch,
    wait_status,
};
use serde_json::Value;
use stand_in::stand_in;

/// An address on loopback where nothing listens.
fn nothing_listens() -> TestResult<SocketAddr> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?)
}

#[cfg(unix)]
fn assert_owner_only(path: &Path) -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let mode = std::fs::metadata(path)?.permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "{}", path.display());
    Ok(())
}

#[cfg(not(unix))]
fn assert_owner_only(_path: &Path) -> TestResult {
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn three_machines_form_a_mainframe_and_any_of_them_answers() -> TestResult {
    let formation = form("three-machines").await?;
    let addresses: Vec<SocketAddr> = formation
        .machines
        .iter()
        .map(|machine| machine.address())
        .collect();
    let authority = formation.machines[0].join_address().authority;

    // The join address lists every machine that is up, in status order: by name, which here is
    // the order they started in.
    let address = formation.operator.join_address().await?;
    assert_eq!(address.authority, authority);
    assert_eq!(address.endpoints, addresses);

    // A code no machine has shown admits nobody.
    let before = formation.operator.status().await?;
    let stranger = PendingIdentity::generate()?.public_key().digest().code();
    let commissioned = formation.operator.commission(&stranger).await?;
    assert_eq!(commissioned.code, stranger);
    assert_eq!(formation.operator.status().await?.status, before.status);

    // Connecting again stores the endpoints of the new join address, and a loaded operator uses
    // them: with the founder gone, the next machine answers.
    Operator::connect(&formation.path, &address, Vec::new()).await?;
    let operator = Operator::load(&formation.path)?;
    let mut machines = formation.machines.into_iter();
    let founder = machines.next().ok_or("a founder")?;
    founder.stop().await;
    let status = wait_status(
        &operator,
        Duration::from_secs(20),
        "a status without the founder",
        |status| all_up_and_voting(status, 3),
    )
    .await?;
    assert_eq!(status.authority, authority);

    for machine in machines {
        machine.stop().await;
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_operator_file_keeps_its_key_until_the_founder_answers() -> TestResult {
    let dir = scratch("operator-file")?;
    let path = dir.join("missing").join("operator.toml");

    // Twice the same grant, and the file is untouched by the second.
    let grant = Operator::init(&path, OPERATOR)?;
    let initialized = std::fs::read_to_string(&path)?;
    assert_owner_only(&path)?;
    assert_eq!(Operator::init(&path, OPERATOR)?, grant);
    assert_eq!(std::fs::read_to_string(&path)?, initialized);
    let waiting = Operator::load(&path)
        .err()
        .ok_or("load of a waiting file succeeded")?;
    assert!(waiting.to_string().contains("still waiting"), "{waiting}");

    let founder = found("first", Ipv4Addr::LOCALHOST, &grant).await?;
    let address = founder.join_address();

    // Nothing answers: the key stays as it was.
    let dead = nothing_listens()?;
    let failed = Operator::connect(&path, &address, vec![dead])
        .await
        .err()
        .ok_or("connected to nothing")?;
    assert!(
        failed
            .to_string()
            .contains(&format!("no machine answered at {dead}")),
        "{failed}"
    );
    assert_eq!(std::fs::read_to_string(&path)?, initialized);

    let operator = Operator::connect(&path, &address, Vec::new()).await?;
    assert_eq!(operator.name(), OPERATOR);
    assert_owner_only(&path)?;
    let connected = std::fs::read_to_string(&path)?;
    assert_ne!(connected, initialized);

    // A connected file is never overwritten.
    assert!(Operator::init(&path, OPERATOR).is_err());
    assert_eq!(std::fs::read_to_string(&path)?, connected);

    // Connecting again to the same mainframe succeeds, and the loaded operator still works.
    Operator::connect(&path, &address, vec![founder.address()]).await?;
    assert_owner_only(&path)?;
    let status = Operator::load(&path)?.status().await?;
    assert_eq!(status.status.machines.len(), 1);
    assert_eq!(status.authority, address.authority);

    // Another operator's key is told which setting the founder would have needed.
    let other_path = dir.join("other.toml");
    let other = Operator::init(&other_path, "bob")?;
    let refused = Operator::connect(&other_path, &address, Vec::new())
        .await
        .err()
        .ok_or("a stranger connected")?;
    let setting = format!("bi.operator={}:{}", other.name, other.key);
    assert!(refused.to_string().contains(&setting), "{refused}");
    assert!(Operator::load(&other_path).is_err());

    // A join address with another authority is refused before anything is changed.
    let elsewhere = JoinAddress {
        authority: "0".repeat(64).parse()?,
        endpoints: vec![founder.address()],
    };
    let stored = std::fs::read_to_string(&path)?;
    assert!(
        Operator::connect(&path, &elsewhere, Vec::new())
            .await
            .is_err()
    );
    assert_eq!(std::fs::read_to_string(&path)?, stored);

    founder.stop().await;
    Ok(())
}

/// The keys of a JSON object, sorted.
fn keys(value: &Value) -> TestResult<Vec<String>> {
    let mut keys: Vec<String> = value
        .as_object()
        .ok_or_else(|| format!("not an object: {value}"))?
        .keys()
        .cloned()
        .collect();
    keys.sort();
    Ok(keys)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_status_json_keeps_its_keys() -> TestResult {
    let formation = form("status-json").await?;
    let port = free_port()?;
    formation
        .operator
        .deploy("hello", port, std::fs::read(hello_component()?)?)
        .await?;
    wait_status(
        &formation.operator,
        Duration::from_secs(20),
        "hello placed",
        |status| {
            status
                .status
                .apps
                .iter()
                .any(|line| line.placed_on.is_some())
        },
    )
    .await?;

    let json = succeeds(&formation.path, &["mainframe", "status", "--json"]).await?;
    assert_eq!(json.lines().count(), 1);
    let status: Value = serde_json::from_str(&json)?;
    assert_eq!(
        keys(&status)?,
        [
            "apps",
            "authority",
            "connected",
            "leader",
            "machines",
            "replaced_voters",
            "storage",
            "voters"
        ]
    );
    // Null once the change of voters that made three is over, and the set replaced until then.
    let replaced = &status["replaced_voters"];
    assert!(
        replaced.is_null()
            || replaced
                .as_array()
                .is_some_and(|nodes| nodes.iter().all(Value::is_u64)),
        "{replaced}"
    );
    assert!(status["authority"].is_string());
    assert!(status["connected"].is_boolean());
    assert!(status["leader"].is_string());
    assert_eq!(keys(&status["storage"])?, ["budget", "used"], "{status}");
    assert!(status["storage"]["used"].is_u64());
    assert!(status["storage"]["budget"].is_u64());

    let voters = status["voters"].as_array().ok_or("voters is a list")?;
    assert_eq!(voters.len(), 3);
    assert!(voters.iter().all(Value::is_u64));

    let machines = status["machines"].as_array().ok_or("machines is a list")?;
    assert_eq!(machines.len(), 3);
    for machine in machines {
        assert_eq!(
            keys(machine)?,
            [
                "address", "arch", "drain", "name", "node", "status", "voter"
            ]
        );
        assert!(machine["drain"].is_null());
        assert!(machine["node"].is_u64());
        assert!(machine["address"].is_string());
        assert_eq!(machine["status"], "Up");
        assert_eq!(machine["voter"], true);
    }

    let apps = status["apps"].as_array().ok_or("apps is a list")?;
    assert_eq!(apps.len(), 1);
    let app = &apps[0];
    assert_eq!(
        keys(app)?,
        [
            "digest",
            "incarnation",
            "last_move",
            "last_restart",
            "moving",
            "name",
            "placed_on",
            "port"
        ]
    );
    assert!(app["last_restart"].is_null());
    assert!(app["moving"].is_null() && app["last_move"].is_null());
    assert!(app["incarnation"].is_u64());
    assert_eq!(app["name"], "hello");
    assert_eq!(app["port"], port);
    assert!(app["placed_on"].is_string());
    assert_eq!(app["digest"].as_str().map(str::len), Some(64));

    for machine in formation.machines {
        machine.stop().await;
    }

    Ok(())
}

/// An app's line with the given moves, placed under incarnation 7.
fn line(
    name: &str,
    moving: Option<MoveStatus>,
    last_move: Option<LastMoveStatus>,
) -> TestResult<AppStatusLine> {
    Ok(AppStatusLine {
        name: name.parse::<AppName>()?,
        port: 8080,
        placed_on: Some("machine-1".to_owned()),
        digest: Component::new(b"wasm".to_vec()).digest_hex(),
        last_restart: None,
        incarnation: Some(7),
        moving,
        last_move,
    })
}

fn last_move(id: u64, end: MoveEnd) -> LastMoveStatus {
    LastMoveStatus {
        id,
        from: "machine-1".to_owned(),
        to: "machine-3".to_owned(),
        started_at: 1_799_999_990,
        at: 1_800_000_000,
        end,
    }
}

/// Nothing yet carries a move out, so a stand-in machine answers with a status that holds one of
/// each: a move in progress, a move that completed and a move given up.
#[tokio::test(flavor = "multi_thread")]
async fn the_status_shows_a_move_in_progress_and_the_last_move() -> TestResult {
    let apps = vec![
        line(
            "given-up",
            None,
            Some(last_move(3, MoveEnd::Aborted(MoveFailure::Busy))),
        )?,
        line("idle", None, None)?,
        line(
            "moved",
            None,
            Some(last_move(
                2,
                MoveEnd::Completed {
                    frozen_millis: 1400,
                },
            )),
        )?,
        line(
            "moving",
            Some(MoveStatus {
                id: 4,
                to: "machine-3".to_owned(),
            }),
            None,
        )?,
    ];
    let status = Status {
        machines: Vec::new(),
        voters: Vec::new(),
        replaced_voters: None,
        apps,
        storage: StorageStatus { used: 0, budget: 1 },
        last_move_id: 4,
    };

    let authority = Arc::new(Authority::create()?);
    let machine = stand_in(&authority, 1, "machine-1", true, status).await?;
    let path = scratch("move-status")?.join("operator.toml");
    Operator::init(&path, OPERATOR)?;
    let address = JoinAddress {
        authority: authority.certificate().fingerprint(),
        endpoints: vec![machine.address()],
    };
    Operator::connect(&path, &address, Vec::new()).await?;

    // As a person sees it.
    let table = succeeds(&path, &["mainframe", "status"]).await?;
    for shown in [
        "moving to machine-3",
        "moved to machine-3 (frozen 1.4 s)",
        "move to machine-3 given up: busy",
    ] {
        assert_eq!(table.matches(shown).count(), 1, "{shown}: {table}");
    }

    // As a script does: the same facts, with the ids and the incarnation.
    let json = succeeds(&path, &["mainframe", "status", "--json"]).await?;
    let json: Value = serde_json::from_str(&json)?;
    let apps = &json["apps"];
    assert_eq!(apps[0]["name"], "given-up");
    assert_eq!(apps[0]["incarnation"], 7);
    assert!(apps[0]["moving"].is_null());
    assert_eq!(apps[0]["last_move"]["id"], 3);
    assert_eq!(apps[0]["last_move"]["end"]["Aborted"], "Busy");
    assert!(apps[1]["moving"].is_null() && apps[1]["last_move"].is_null());
    let moved = &apps[2]["last_move"];
    assert_eq!(moved["id"], 2);
    assert_eq!(moved["from"], "machine-1");
    assert_eq!(moved["to"], "machine-3");
    assert_eq!(moved["started_at"], 1_799_999_990_u64);
    assert_eq!(moved["end"]["Completed"]["frozen_millis"], 1400);
    assert_eq!(apps[3]["moving"]["id"], 4);
    assert_eq!(apps[3]["moving"]["to"], "machine-3");
    assert!(apps[3]["last_move"].is_null());

    machine.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_decommission_that_would_leave_the_voters_without_a_majority_is_refused() -> TestResult {
    let config = scratch("decommission-refused")?.join("operator.toml");
    let grant = Operator::init(&config, OPERATOR)?;
    let founder = found("first", Ipv4Addr::LOCALHOST, &grant).await?;
    let operator = Operator::connect(&config, &founder.join_address(), Vec::new()).await?;

    // The founder is the only voter: retiring it would leave nobody who can vote.
    let output = bi(&config, &["machine", "decommission", "first"]).await?;
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr.contains(
            "the voters would be left without a majority: add a machine, or wait until the \
             voter retired before has been replaced"
        ),
        "{stderr}"
    );
    let status = operator.status().await?;
    let statuses: Vec<MachineStatus> = status
        .status
        .machines
        .iter()
        .map(|line| line.status)
        .collect();
    assert_eq!(statuses, [MachineStatus::Up]);

    founder.stop().await;
    Ok(())
}

/// The standard output of a run that must succeed.
async fn succeeds(config: &Path, arguments: &[&str]) -> TestResult<String> {
    let output = bi(config, arguments).await?;
    if !output.status.success() {
        return Err(format!(
            "bi {arguments:?} failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }

    Ok(String::from_utf8(output.stdout)?)
}

/// Reads the one line `bi init` prints: `bi.operator=<name>:<64 lowercase hex digits>`.
fn read_grant(stdout: &str) -> TestResult<OperatorGrant> {
    let mut lines = stdout.lines();
    let line = lines.next().ok_or("bi init printed nothing")?;
    assert_eq!(lines.next(), None, "bi init printed more than one line");
    let (name, key) = line
        .strip_prefix("bi.operator=")
        .and_then(|setting| setting.split_once(':'))
        .ok_or("not a bi.operator= setting")?;
    assert_eq!(key.len(), 64);
    assert!(
        key.bytes()
            .all(|digit| digit.is_ascii_digit() || (b'a'..=b'f').contains(&digit))
    );
    Ok(OperatorGrant {
        name: name.to_owned(),
        key: key.parse::<KeyDigest>()?,
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn bi_manages_a_mainframe_from_the_command_line() -> TestResult {
    let config = scratch("command-line")?.join("operator.toml");
    let grant = read_grant(&succeeds(&config, &["init", "--name", OPERATOR]).await?)?;
    assert_eq!(grant.name, OPERATOR);
    // Without a name, a waiting file still gives its own grant.
    assert_eq!(read_grant(&succeeds(&config, &["init"]).await?)?, grant);

    let founder = found("first", Ipv4Addr::LOCALHOST, &grant).await?;
    let address = founder.join_address();
    let connected = succeeds(&config, &["connect", &address.to_string()]).await?;
    assert_eq!(connected, format!("connected to mainframe as {OPERATOR}\n"));

    let json = succeeds(&config, &["mainframe", "status", "--json"]).await?;
    assert_eq!(json.lines().count(), 1);
    let status: Value = serde_json::from_str(&json)?;
    assert_eq!(status["machines"].as_array().map(Vec::len), Some(1));
    assert_eq!(status["leader"], "first");
    let table = succeeds(&config, &["mainframe", "status"]).await?;
    assert!(
        table.starts_with("MAINFRAME  1 machine up, 1 voter, leader first\n"),
        "{table}"
    );
    assert!(
        table.contains(&format!("{:016x}", founder.node())),
        "{table}"
    );

    let printed = succeeds(&config, &["mainframe", "address"]).await?;
    assert_eq!(printed.trim_end().parse::<JoinAddress>()?, address);

    // --endpoint before and after the subcommand.
    let endpoint = founder.address().to_string();
    let endpoint = endpoint.as_str();
    for arguments in [
        ["--endpoint", endpoint, "mainframe", "status", "--json"],
        ["mainframe", "status", "--json", "--endpoint", endpoint],
    ] {
        let status: Value = serde_json::from_str(&succeeds(&config, &arguments).await?)?;
        assert_eq!(status["authority"], address.authority.to_string());
    }

    // A code as a person might type it: lower case, without dashes.
    let code = PendingIdentity::generate()?.public_key().digest().code();
    let typed = code.to_string().replace('-', "").to_lowercase();
    let commissioned = succeeds(&config, &["machine", "commission", &typed]).await?;
    assert_eq!(
        commissioned,
        format!("commissioned {code}, valid for 15 minutes\n")
    );

    // A code one symbol short is refused before anything is sent: the listener named as the
    // only endpoint never sees a connection.
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let watched = listener.local_addr()?.to_string();
    let short = &typed[..19];
    let output = bi(
        &config,
        &["--endpoint", &watched, "machine", "commission", short],
    )
    .await?;
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("shorter than 20 symbols"), "{stderr}");
    let accepted = listener.accept();
    assert!(
        matches!(&accepted, Err(error) if error.kind() == ErrorKind::WouldBlock),
        "bi connected: {accepted:?}"
    );

    // Deploy the demo app, and see it in the status.
    let component = hello_component()?;
    let component = component.to_str().ok_or("a component path in UTF-8")?;
    let port = free_port()?.to_string();
    let deployed = succeeds(&config, &["deploy", "hello", component, "--port", &port]).await?;
    assert_eq!(deployed, format!("deployed hello on port {port}\n"));
    let status: Value =
        serde_json::from_str(&succeeds(&config, &["mainframe", "status", "--json"]).await?)?;
    let apps: Vec<(String, String)> = status["apps"]
        .as_array()
        .ok_or("apps is a list")?
        .iter()
        .map(|line| (line["name"].to_string(), line["port"].to_string()))
        .collect();
    assert_eq!(apps, [("\"hello\"".to_owned(), port.clone())]);
    let table = succeeds(&config, &["mainframe", "status"]).await?;
    assert!(table.contains("\nAPP    PORT"), "{table}");
    assert!(table.contains("\nSTORAGE  "), "{table}");
    assert!(table.ends_with(" of 32 MiB used by apps\n"), "{table}");

    // A missing file, a refusal and an unreachable mainframe are each one sentence on standard
    // error.
    let missing = scratch("command-line-missing")?.join("missing.wasm");
    let missing = missing.to_str().ok_or("a path in UTF-8")?;
    let dead = nothing_listens()?.to_string();
    for arguments in [
        vec!["deploy", "other", missing, "--port", &port],
        vec!["deploy", "other", component, "--port", &port],
        vec![
            "--endpoint",
            &dead,
            "deploy",
            "other",
            component,
            "--port",
            &port,
        ],
    ] {
        let output = bi(&config, &arguments).await?;
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr)?;
        assert_eq!(stderr.lines().count(), 1, "{stderr}");
    }

    founder.stop().await;
    Ok(())
}
