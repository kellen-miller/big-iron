//! Machines founding a mainframe and joining it, on loopback in one process, started the way
//! `main.rs` starts them and observed only through their routes. The test plays the operator by
//! hand: it makes a key, starts the founder with that key's digest, collects its certificate
//! from `/join`, and calls the operator routes with it.

use std::error::Error;
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::time::Duration;

use big_iron::config::{ConfigError, MachineConfig};
use big_iron::machine::{Machine, MachineError};
use big_iron_identity::{
    AuthorityFingerprint, JoinAddress, JoinCode, PendingIdentity, SERVER_NAME, join_tls,
};
use big_iron_mainframe::api::{
    CommissionRequest, Commissioned, JoinRequest, Joined, MainframeStatus,
};
use big_iron_mainframe::{Claim, InvalidInfo, MachineInfo, MachineStatus, NodeId, OperatorGrant};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::header::CONTENT_TYPE;
use hyper::{Request, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

const OPERATOR: &str = "ada";
/// Longer than the 10 seconds a machine looks for a leader before it answers 503.
const CALL_LIMIT: Duration = Duration::from_secs(15);
const JOINED_WITHIN: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(200);

/// One request on a fresh connection made with `tls`: a POST with `body`, or a GET without one.
async fn send(
    tls: Arc<ClientConfig>,
    to: SocketAddr,
    path: &str,
    body: Option<Vec<u8>>,
) -> TestResult<(StatusCode, Vec<u8>)> {
    let exchange = async {
        let tcp = TcpStream::connect(to).await?;
        let tls = TlsConnector::from(tls)
            .connect(ServerName::try_from(SERVER_NAME)?, tcp)
            .await?;
        let (mut sender, connection) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls)).await?;
        tokio::spawn(connection);
        let uri = format!("https://{SERVER_NAME}{path}");
        let request = match body {
            Some(body) => Request::post(uri)
                .header(CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from(body)))?,
            None => Request::get(uri).body(Full::new(Bytes::new()))?,
        };
        let response = sender.send_request(request).await?;
        let status = response.status();
        let bytes = response.into_body().collect().await?.to_bytes();
        Ok::<_, Box<dyn Error>>((status, bytes.to_vec()))
    };
    tokio::time::timeout(CALL_LIMIT, exchange).await?
}

/// `POST /join` as an anonymous client that trusts only `authority`.
async fn ask(
    to: SocketAddr,
    authority: &AuthorityFingerprint,
    request: &JoinRequest,
) -> TestResult<(StatusCode, Vec<u8>)> {
    send(
        join_tls(authority)?,
        to,
        "/join",
        Some(serde_json::to_vec(request)?),
    )
    .await
}

fn machine_request(key: &PendingIdentity, node: NodeId, name: &str) -> JoinRequest {
    JoinRequest {
        key: key.public_key(),
        claim: Claim::Machine {
            node,
            info: MachineInfo {
                name: name.to_owned(),
                address: SocketAddr::from(([127, 0, 0, 1], 9)),
                arch: "test".to_owned(),
            },
        },
    }
}

fn operator_request(key: &PendingIdentity, name: &str) -> JoinRequest {
    JoinRequest {
        key: key.public_key(),
        claim: Claim::Operator {
            name: name.to_owned(),
        },
    }
}

fn code(key: &PendingIdentity) -> JoinCode {
    key.public_key().digest().code()
}

/// Whether an answer carries a certificate.
fn has_certificate(body: &[u8]) -> bool {
    serde_json::from_slice::<Joined>(body).is_ok()
}

/// The operator, with the certificate it collected from `/join`.
struct Operator {
    tls: Arc<ClientConfig>,
}

impl Operator {
    async fn connect(key: &PendingIdentity, machine: &Machine) -> TestResult<Operator> {
        let authority = machine.join_address().authority;
        let request = operator_request(key, OPERATOR);
        let (status, body) = ask(machine.address(), &authority, &request).await?;
        if status != StatusCode::OK {
            return Err(format!("the operator was not admitted: {status}").into());
        }

        let joined: Joined = serde_json::from_slice(&body)?;
        let identity = key
            .clone()
            .complete(joined.certificate, joined.authority, &authority)?;
        Ok(Operator {
            tls: identity.client_tls()?,
        })
    }

    async fn status(&self, at: SocketAddr) -> TestResult<MainframeStatus> {
        let (status, body) = send(Arc::clone(&self.tls), at, "/api/status", None).await?;
        if status != StatusCode::OK {
            return Err(format!("status answered {status}").into());
        }

        Ok(serde_json::from_slice(&body)?)
    }

    async fn commission(&self, at: SocketAddr, code: JoinCode) -> TestResult<Commissioned> {
        let request = CommissionRequest {
            code: code.to_string(),
        };
        let body = serde_json::to_vec(&request)?;
        let (status, body) =
            send(Arc::clone(&self.tls), at, "/api/commissions", Some(body)).await?;
        if status != StatusCode::OK {
            return Err(format!("commission answered {status}").into());
        }

        Ok(serde_json::from_slice(&body)?)
    }
}

/// A founder, its operator, and the key the operator holds.
struct Founded {
    machine: Machine,
    operator: Operator,
    operator_key: PendingIdentity,
}

fn config(name: &str) -> MachineConfig {
    MachineConfig {
        name: name.to_owned(),
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        advertise: None,
        found: false,
        join: None,
        operator: None,
        interfaces: Vec::new(),
    }
}

fn joiner(name: &str, address: JoinAddress) -> MachineConfig {
    MachineConfig {
        join: Some(address),
        ..config(name)
    }
}

async fn found(name: &str) -> TestResult<Founded> {
    let operator_key = PendingIdentity::generate()?;
    let config = MachineConfig {
        found: true,
        operator: Some(OperatorGrant {
            name: OPERATOR.to_owned(),
            key: operator_key.public_key().digest(),
        }),
        ..config(name)
    };
    let prepared = Machine::prepare(config).await?;
    assert_eq!(prepared.join_code(), None);
    let machine = prepared.start().await?;
    let operator = Operator::connect(&operator_key, &machine).await?;
    Ok(Founded {
        machine,
        operator,
        operator_key,
    })
}

/// Prepares a joiner, starts it in a task, commissions its code at `at`, and waits for `start`.
async fn join(operator: &Operator, at: SocketAddr, config: MachineConfig) -> TestResult<Machine> {
    let prepared = Machine::prepare(config).await?;
    let code = prepared.join_code().ok_or("a joiner has a join code")?;
    let starting = tokio::spawn(prepared.start());
    operator.commission(at, code).await?;
    Ok(tokio::time::timeout(JOINED_WITHIN, starting).await???)
}

/// Asks `at` for the status until `check` holds, tolerating answers that are not 200 yet.
async fn wait_status(
    operator: &Operator,
    at: SocketAddr,
    limit: Duration,
    what: &str,
    check: impl Fn(&MainframeStatus) -> bool,
) -> TestResult<MainframeStatus> {
    let deadline = Instant::now() + limit;
    loop {
        match status_that(operator, at, &check).await {
            Ok(status) => return Ok(status),
            Err(last) if Instant::now() >= deadline => {
                return Err(format!("timed out waiting for {what}; last: {last}").into());
            }
            Err(_) => tokio::time::sleep(POLL).await,
        }
    }
}

/// One status request at `at`: the status when `check` holds, else the text of what came back
/// instead, which is the status that failed the check or the error.
async fn status_that(
    operator: &Operator,
    at: SocketAddr,
    check: &impl Fn(&MainframeStatus) -> bool,
) -> Result<MainframeStatus, String> {
    match operator.status(at).await {
        Ok(status) if check(&status) => Ok(status),
        Ok(status) => Err(format!("{status:?}")),
        Err(error) => Err(error.to_string()),
    }
}

fn all_up(status: &MainframeStatus, machines: usize) -> bool {
    status.status.machines.len() == machines
        && status
            .status
            .machines
            .iter()
            .all(|line| line.status == MachineStatus::Up)
}

/// A founder and two machines that joined it, all up and all voting.
async fn three_machines() -> TestResult<(Vec<Machine>, Operator)> {
    let founded = found("first").await?;
    let at = founded.machine.address();
    let address = founded.machine.join_address();
    let second = join(&founded.operator, at, joiner("second", address.clone())).await?;
    let third = join(&founded.operator, at, joiner("third", address)).await?;
    wait_status(
        &founded.operator,
        at,
        Duration::from_secs(60),
        "three voters",
        |status| all_up(status, 3) && status.status.voters.len() == 3,
    )
    .await?;
    Ok((vec![founded.machine, second, third], founded.operator))
}

#[tokio::test(flavor = "multi_thread")]
async fn machines_join_when_an_operator_commissions_their_code() -> TestResult {
    let Founded {
        machine: founder,
        operator,
        ..
    } = found("first").await?;
    let at = founder.address();
    let status = operator.status(at).await?;
    assert!(all_up(&status, 1), "{status:?}");
    assert_eq!(status.status.voters, [founder.node()]);
    assert_eq!(status.leader.as_deref(), Some("first"));
    assert_eq!(status.authority, founder.join_address().authority);

    // A joiner shows its code and waits; nothing changes until the code is commissioned.
    let prepared = Machine::prepare(joiner("second", founder.join_address())).await?;
    let code = prepared.join_code().ok_or("a joiner has a join code")?;
    assert_eq!(code.to_string().replace('-', "").len(), 20);
    let starting = tokio::spawn(prepared.start());
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!starting.is_finished());
    assert_eq!(operator.status(at).await?.status.machines.len(), 1);

    operator.commission(at, code).await?;
    let second = tokio::time::timeout(JOINED_WITHIN, starting).await???;
    let second_node = second.node();
    wait_status(
        &operator,
        at,
        JOINED_WITHIN,
        "the second machine up",
        |status| all_up(status, 2) && status.status.voters == [founder.node()],
    )
    .await?;
    assert!(status_has(&operator.status(at).await?, second_node));

    let third = join(&operator, at, joiner("third", founder.join_address())).await?;
    wait_status(
        &operator,
        at,
        Duration::from_secs(60),
        "three voters",
        |status| all_up(status, 3) && status.status.voters.len() == 3,
    )
    .await?;

    third.stop().await;
    for machine in [&founder, &second] {
        let status = operator.status(machine.address()).await?;
        assert_eq!(status.status.machines.len(), 3, "{status:?}");
    }

    second.stop().await;
    founder.stop().await;
    Ok(())
}

fn status_has(status: &MainframeStatus, node: NodeId) -> bool {
    status.status.machines.iter().any(|line| line.node == node)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_can_take_the_address_of_one_that_stopped() -> TestResult {
    let (mut machines, operator) = three_machines().await?;
    let third = machines.pop().ok_or("three machines")?;
    let (third_node, reused) = (third.node(), third.address());
    third.stop().await;

    let at = machines[0].address();
    let config = MachineConfig {
        listen: reused,
        ..joiner("fourth", machines[0].join_address())
    };
    let fourth = join(&operator, at, config).await?;
    assert_eq!(fourth.address(), reused);
    let fourth_node = fourth.node();
    let status = wait_status(
        &operator,
        at,
        Duration::from_secs(30),
        "the fourth up",
        |status| all_up(status, 4) && status_has(status, fourth_node),
    )
    .await?;
    assert_eq!(status.status.voters.len(), 3);
    assert!(status.status.voters.contains(&third_node));
    assert!(!status.status.voters.contains(&fourth_node));

    // A new command still commits.
    let fresh = PendingIdentity::generate()?;
    operator.commission(at, code(&fresh)).await?;

    machines.push(fourth);
    for machine in &mut machines {
        let stopped = tokio::time::timeout(Duration::from_millis(200), machine.stopped()).await;
        assert!(stopped.is_err(), "a machine stopped: {stopped:?}");
    }

    for machine in machines {
        machine.stop().await;
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn no_leader_is_not_a_refusal() -> TestResult {
    let (mut machines, operator) = three_machines().await?;
    let at = machines[0].address();
    let key = PendingIdentity::generate()?;
    operator.commission(at, code(&key)).await?;

    // Once a machine's status shows the newcomer it has the commission too: the log is applied
    // in order.
    let newcomer = join(&operator, at, joiner("fourth", machines[0].join_address())).await?;
    let newcomer_node = newcomer.node();
    for address in machines
        .iter()
        .map(Machine::address)
        .chain([newcomer.address()])
    {
        wait_status(
            &operator,
            address,
            Duration::from_secs(20),
            "the newcomer",
            |status| status_has(status, newcomer_node),
        )
        .await?;
    }

    let status = operator.status(at).await?;
    let leader = status
        .status
        .machines
        .iter()
        .find(|line| Some(&line.name) == status.leader.as_ref())
        .map(|line| line.node)
        .ok_or("a leader")?;
    let survivor = machines
        .iter()
        .position(|machine| machine.node() != leader)
        .ok_or("a machine that is not the leader")?;
    let survivor = machines.swap_remove(survivor);
    for machine in machines {
        machine.stop().await;
    }

    let authority = survivor.join_address().authority;
    let request = machine_request(&key, 4_000_001, "late");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (status, body) = ask(survivor.address(), &authority, &request).await?;
        assert!(!has_certificate(&body), "a certificate without a leader");
        assert_ne!(status, StatusCode::FORBIDDEN, "no leader is not a refusal");
        if status == StatusCode::SERVICE_UNAVAILABLE {
            break;
        }

        assert!(Instant::now() < deadline, "no 503 within 20 seconds");
        tokio::time::sleep(POLL).await;
    }

    survivor.stop().await;
    newcomer.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_changes_without_a_commission() -> TestResult {
    let Founded {
        machine, operator, ..
    } = found("first").await?;
    let at = machine.address();
    let authority = machine.join_address().authority;
    let before = operator.status(at).await?;

    // A public key of the wrong length, or not base64 at all.
    let claim = serde_json::to_value(machine_request(&PendingIdentity::generate()?, 7, "x").claim)?;
    for key in ["AAAA", "not base64!"] {
        let body = serde_json::json!({ "key": key, "claim": claim });
        let (status, _) = send(
            join_tls(&authority)?,
            at,
            "/join",
            Some(body.to_string().into_bytes()),
        )
        .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{key}");
    }

    let stranger = PendingIdentity::generate()?;
    for _ in 0..20 {
        let (status, body) = ask(
            at,
            &authority,
            &machine_request(&stranger, 5_000_001, "stranger"),
        )
        .await?;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(!has_certificate(&body));
    }

    assert_eq!(operator.status(at).await?, before);

    // Rejected admissions: the founder's node id, and a name the mainframe refuses.
    let taken = PendingIdentity::generate()?;
    operator.commission(at, code(&taken)).await?;
    let (status, body) = ask(
        at,
        &authority,
        &machine_request(&taken, machine.node(), "copy"),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!has_certificate(&body));
    assert_eq!(operator.status(at).await?, before);

    let badly_named = PendingIdentity::generate()?;
    operator.commission(at, code(&badly_named)).await?;
    let request = machine_request(&badly_named, 5_000_002, "has space");
    let (status, body) = ask(at, &authority, &request).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!has_certificate(&body));
    assert_eq!(operator.status(at).await?, before);

    machine.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn one_commission_admits_only_its_key_and_only_once() -> TestResult {
    let Founded {
        machine, operator, ..
    } = found("first").await?;
    let at = machine.address();
    let authority = machine.join_address().authority;

    let (a, b) = (PendingIdentity::generate()?, PendingIdentity::generate()?);
    operator.commission(at, code(&a)).await?;
    let (status, _) = ask(at, &authority, &machine_request(&b, 6_000_002, "b")).await?;
    assert_eq!(status, StatusCode::ACCEPTED);
    let request = machine_request(&a, 6_000_001, "a");
    let (status, body) = ask(at, &authority, &request).await?;
    assert_eq!(status, StatusCode::OK);
    let joined: Joined = serde_json::from_slice(&body)?;

    // Asking again gets the certificate again, and the machine is listed once.
    let (status, body) = ask(at, &authority, &request).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(has_certificate(&body));
    let status = operator.status(at).await?;
    let listed = status
        .status
        .machines
        .iter()
        .filter(|line| line.node == 6_000_001);
    assert_eq!(listed.count(), 1);

    // The commission is used up: the same key cannot come in as another machine.
    let (status, body) = ask(at, &authority, &machine_request(&a, 6_000_003, "a")).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!has_certificate(&body));

    // A machine certificate does not open the operator routes.
    let identity = a.complete(joined.certificate, joined.authority, &authority)?;
    for path in ["/api/status", "/api/commissions"] {
        let (status, _) = send(identity.client_tls()?, at, path, Some(b"{}".to_vec())).await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }

    machine.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_founding_operator_and_anyone_on_join_get_in() -> TestResult {
    let Founded {
        machine,
        operator_key,
        ..
    } = found("first").await?;
    let at = machine.address();
    let authority = machine.join_address().authority;

    let stranger = PendingIdentity::generate()?;
    let (status, _) = ask(at, &authority, &operator_request(&stranger, OPERATOR)).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = ask(at, &authority, &operator_request(&operator_key, "bob")).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    for _ in 0..2 {
        let (status, body) =
            ask(at, &authority, &operator_request(&operator_key, OPERATOR)).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(has_certificate(&body));
    }

    for path in [
        "/api/status",
        "/api/commissions",
        "/raft/append",
        "/raft/vote",
        "/raft/pre-vote",
        "/raft/snapshot",
        "/internal/propose",
    ] {
        let (status, _) = send(join_tls(&authority)?, at, path, Some(b"{}".to_vec())).await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }

    let (status, _) = send(join_tls(&authority)?, at, "/nowhere", None).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    machine.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_is_not_the_leader_admits_a_commissioned_key() -> TestResult {
    let Founded {
        machine: founder,
        operator,
        ..
    } = found("first").await?;
    let at = founder.address();
    let second = join(&operator, at, joiner("second", founder.join_address())).await?;

    let key = PendingIdentity::generate()?;
    operator.commission(at, code(&key)).await?;
    let request = machine_request(&key, 7_000_001, "late");
    let authority = founder.join_address().authority;
    let deadline = Instant::now() + JOINED_WITHIN;
    loop {
        let (status, body) = ask(second.address(), &authority, &request).await?;
        if status == StatusCode::OK {
            assert!(has_certificate(&body));
            break;
        }

        assert!(
            Instant::now() < deadline,
            "not admitted through a follower: {status}"
        );
        tokio::time::sleep(POLL).await;
    }

    second.stop().await;
    founder.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_joiner_never_gets_into_another_mainframe() -> TestResult {
    let first = found("first").await?;
    let other = found("other").await?;
    let before = other.operator.status(other.machine.address()).await?;

    let address = JoinAddress {
        authority: first.machine.join_address().authority,
        endpoints: vec![other.machine.address()],
    };
    let prepared = Machine::prepare(joiner("lost", address)).await?;
    let started = tokio::time::timeout(Duration::from_secs(6), prepared.start()).await;
    assert!(started.is_err(), "the joiner stopped waiting");
    assert_eq!(
        other.operator.status(other.machine.address()).await?,
        before
    );

    first.machine.stop().await;
    other.machine.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn prepare_refuses_what_cannot_work_before_binding() -> TestResult {
    let nothing = Machine::prepare(config("idle")).await;
    assert!(
        matches!(nothing, Err(MachineError::NothingToDo)),
        "{:?}",
        nothing.err()
    );

    // The address is taken, so a machine that bound first would fail differently.
    let taken = TcpListener::bind("127.0.0.1:0")?;
    let grant = OperatorGrant {
        name: OPERATOR.to_owned(),
        key: PendingIdentity::generate()?.public_key().digest(),
    };
    let founder = MachineConfig {
        listen: taken.local_addr()?,
        found: true,
        operator: Some(grant.clone()),
        ..config("has space")
    };
    let refused = Machine::prepare(founder.clone()).await;
    assert!(
        matches!(
            refused,
            Err(MachineError::Config(ConfigError::Details(
                InvalidInfo::Name
            )))
        ),
        "{:?}",
        refused.err()
    );

    let address: JoinAddress = format!("{}@127.0.0.1:1", "0".repeat(64)).parse()?;
    let cases = [
        (
            MachineConfig {
                operator: None,
                ..founder.clone()
            },
            ConfigError::FoundWithoutOperator,
        ),
        (
            MachineConfig {
                join: Some(address.clone()),
                ..founder.clone()
            },
            ConfigError::FoundAndJoin,
        ),
        (
            MachineConfig {
                operator: Some(grant),
                ..joiner("a", address)
            },
            ConfigError::OperatorWithoutFound,
        ),
    ];
    for (config, expected) in cases {
        let refused = Machine::prepare(config).await;
        assert!(
            matches!(&refused, Err(MachineError::Config(error)) if *error == expected),
            "{:?}",
            refused.err()
        );
    }

    Ok(())
}
