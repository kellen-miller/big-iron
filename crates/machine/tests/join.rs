//! Machines founding a mainframe and joining it, on loopback in one process, started the way
//! `main.rs` starts them and observed only through their methods. The test plays the operator by
//! hand: it makes a key, starts the founder with that key's digest, collects its certificate from
//! `JoinService/Join`, and calls `OperatorService` with it.

use std::error::Error;
use std::io;
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::time::Duration;

use big_iron::config::{ConfigError, MachineConfig};
use big_iron::machine::{Machine, MachineError};
use big_iron_identity::{
    AuthorityFingerprint, JoinAddress, JoinCode, PendingIdentity, SERVER_NAME, join_tls,
};
use big_iron_mainframe::api::{
    CommissionRequest, CommissionResponse, JoinRequest, JoinResponse, Joined, MainframeStatus,
};
use big_iron_mainframe::{
    Claim, InvalidInfo, MachineInfo, MachineStatus, NodeId, OperatorGrant, Outcome,
};
use big_iron_proto::connect::bigiron::v1::{JoinServiceClient, OperatorServiceClient};
use big_iron_proto::generated::bigiron::v1 as proto;
use connectrpc::client::{
    CallOptions, ClientConfig as GrpcConfig, Http2Connection, SharedHttp2Connection,
};
use connectrpc::{ConnectError, ErrorCode, Protocol};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::header::CONTENT_TYPE;
use hyper::http::Uri;
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;
/// A machine's answer to a join request, or the error it refused with.
type JoinAnswer = Result<JoinResponse, ConnectError>;

const OPERATOR: &str = "ada";
/// Longer than the 10 seconds a machine looks for a leader before it answers `Unavailable`.
const CALL_LIMIT: Duration = Duration::from_secs(15);
const JOINED_WITHIN: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(200);
const JOIN: &str = "/bigiron.v1.JoinService/Join";
const OPERATOR_METHODS: [&str; 4] = [
    "/bigiron.v1.OperatorService/GetStatus",
    "/bigiron.v1.OperatorService/Commission",
    "/bigiron.v1.OperatorService/Deploy",
    "/bigiron.v1.OperatorService/Decommission",
];
const CONSENSUS_METHODS: [&str; 5] = [
    "/bigiron.v1.ConsensusService/AppendEntries",
    "/bigiron.v1.ConsensusService/Vote",
    "/bigiron.v1.ConsensusService/PreVote",
    "/bigiron.v1.ConsensusService/InstallSnapshot",
    "/bigiron.v1.ConsensusService/Propose",
];

/// One request on a fresh connection made with `tls`, shaped as a gRPC call with an empty
/// message whatever the path, and the HTTP status of its answer. A method the gate lets through
/// answers 200, with its own gRPC status.
async fn send(
    tls: Arc<ClientConfig>,
    to: SocketAddr,
    method: Method,
    path: &str,
) -> TestResult<StatusCode> {
    let exchange = async {
        let tcp = TcpStream::connect(to).await?;
        let tls = TlsConnector::from(tls)
            .connect(ServerName::try_from(SERVER_NAME)?, tcp)
            .await?;
        let (mut sender, connection) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls)).await?;
        tokio::spawn(connection);
        let request = Request::builder()
            .method(method)
            .uri(format!("https://{SERVER_NAME}{path}"))
            .header(CONTENT_TYPE, "application/grpc")
            .header("te", "trailers")
            .body(Full::new(Bytes::from_static(&[0, 0, 0, 0, 0])))?;
        let response = sender.send_request(request).await?;
        let status = response.status();
        response.into_body().collect().await?;
        Ok::<_, Box<dyn Error>>(status)
    };
    tokio::time::timeout(CALL_LIMIT, exchange).await?
}

/// A gRPC client made by `new` over a fresh connection to `to`, opened by its first call with
/// `tls`.
fn client<C>(
    tls: Arc<ClientConfig>,
    to: SocketAddr,
    new: impl FnOnce(SharedHttp2Connection, GrpcConfig) -> C,
) -> TestResult<C> {
    let connector = TlsConnector::from(tls);
    let opener = tower::service_fn(move |_: Uri| {
        let connector = connector.clone();
        async move {
            let tcp = TcpStream::connect(to).await?;
            let tls = connector
                .connect(
                    ServerName::try_from(SERVER_NAME).map_err(io::Error::other)?,
                    tcp,
                )
                .await?;
            Ok::<_, io::Error>(TokioIo::new(tls))
        }
    });
    let uri: Uri = format!("https://{SERVER_NAME}").parse()?;
    let connection = Http2Connection::lazy_with_connector(opener, uri.clone()).shared(1);
    Ok(new(
        connection,
        GrpcConfig::new(uri).with_protocol(Protocol::Grpc),
    ))
}

fn options() -> CallOptions {
    CallOptions::default().with_timeout(CALL_LIMIT)
}

/// One call of `JoinService/Join` on a fresh gRPC connection, as an anonymous client that trusts
/// only `authority`. The answer is converted; an error the machine sent is returned as it is.
async fn ask(
    to: SocketAddr,
    authority: &AuthorityFingerprint,
    request: impl Into<proto::JoinRequest>,
) -> TestResult<JoinAnswer> {
    let client = client(join_tls(authority)?, to, JoinServiceClient::new)?;
    let call = client.join_with_options(request.into(), options());
    match tokio::time::timeout(CALL_LIMIT, call).await? {
        Ok(answer) => Ok(Ok(JoinResponse::try_from(answer.into_owned())?)),
        Err(refused) => Ok(Err(refused)),
    }
}

/// The error code a machine refused with, if it refused.
fn refusal(answer: &JoinAnswer) -> Option<ErrorCode> {
    answer.as_ref().err().map(|error| error.code)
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

/// The certificate an answer carries, if any.
fn joined(answer: JoinAnswer) -> Option<Joined> {
    match answer {
        Ok(JoinResponse::Joined(joined)) => Some(joined),
        _ => None,
    }
}

/// Whether an answer carries a certificate.
fn has_certificate(answer: &JoinAnswer) -> bool {
    matches!(answer, Ok(JoinResponse::Joined(_)))
}

fn is_waiting(answer: &JoinAnswer) -> bool {
    matches!(answer, Ok(JoinResponse::Waiting(_)))
}

/// The operator, with the certificate it collected from `JoinService/Join`.
struct Operator {
    tls: Arc<ClientConfig>,
}

impl Operator {
    async fn connect(key: &PendingIdentity, machine: &Machine) -> TestResult<Operator> {
        let authority = machine.join_address().authority;
        let request = operator_request(key, OPERATOR);
        let answer = ask(machine.address(), &authority, request).await?;
        let joined = joined(answer).ok_or("the operator was not admitted")?;
        let identity = key
            .clone()
            .complete(joined.certificate, joined.authority, &authority)?;
        Ok(Operator {
            tls: identity.client_tls()?,
        })
    }

    fn client(&self, at: SocketAddr) -> TestResult<OperatorServiceClient<SharedHttp2Connection>> {
        client(Arc::clone(&self.tls), at, OperatorServiceClient::new)
    }

    async fn status(&self, at: SocketAddr) -> TestResult<MainframeStatus> {
        let client = self.client(at)?;
        let call = client.get_status_with_options(proto::GetStatusRequest::default(), options());
        let answer = tokio::time::timeout(CALL_LIMIT, call).await??;
        Ok(MainframeStatus::try_from(answer.into_owned())?)
    }

    async fn commission(&self, at: SocketAddr, code: JoinCode) -> TestResult<CommissionResponse> {
        let request = CommissionRequest {
            code: code.to_string(),
        };
        let client = self.client(at)?;
        let call = client.commission_with_options(request.into(), options());
        let answer = tokio::time::timeout(CALL_LIMIT, call).await??;
        let commissioned = CommissionResponse::try_from(answer.into_owned())?;
        if commissioned.outcome != Outcome::Applied {
            return Err(format!("the commission was {:?}", commissioned.outcome).into());
        }

        Ok(commissioned)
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
        let last = match operator.status(at).await {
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
    // A joiner whose code is commissioned while there is a leader, and that asks only later.
    let everyone = JoinAddress {
        authority: machines[0].join_address().authority,
        endpoints: machines.iter().map(Machine::address).collect(),
    };
    let late = Machine::prepare(joiner("late", everyone)).await?;
    operator
        .commission(at, late.join_code().ok_or("a joiner has a join code")?)
        .await?;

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
    let request = machine_request(&key, 4_000_001, "other");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let answer = ask(survivor.address(), &authority, request.clone()).await?;
        assert!(!has_certificate(&answer), "a certificate without a leader");
        let code = refusal(&answer);
        assert_ne!(
            code,
            Some(ErrorCode::PermissionDenied),
            "no leader is not a refusal"
        );
        if code == Some(ErrorCode::Unavailable) {
            break;
        }

        assert!(
            Instant::now() < deadline,
            "no Unavailable within 20 seconds"
        );
        tokio::time::sleep(POLL).await;
    }

    // The joiner is answered `Unavailable` by the survivor, cannot reach the others, and keeps
    // asking past the 10 seconds the survivor looks for a leader.
    let starting = tokio::spawn(late.start());
    tokio::time::sleep(CALL_LIMIT).await;
    assert!(!starting.is_finished(), "the joiner stopped asking");
    starting.abort();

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

    // A public key one byte short, and none at all, do not convert; the refusal says why.
    let valid = proto::JoinRequest::from(machine_request(&PendingIdentity::generate()?, 7, "x"));
    let mut short = valid.clone();
    let mut key = proto::PublicKey::from(PendingIdentity::generate()?.public_key());
    key.raw.pop();
    short.key = key.into();
    let mut keyless = valid.clone();
    keyless.key = None.into();
    for (request, why) in [(short, "PublicKey.raw"), (keyless, "JoinRequest.key")] {
        let answer = ask(at, &authority, request).await?;
        let error = answer
            .err()
            .ok_or("a request that does not convert was answered")?;
        assert_eq!(error.code, ErrorCode::InvalidArgument, "{why}");
        let message = error.message.unwrap_or_default();
        assert!(message.contains(why), "{message}");
    }

    // An anonymous caller cannot make the machine hold more than 64 KiB.
    let mut huge = valid;
    huge.key = proto::PublicKey {
        raw: vec![7; 1024 * 1024],
        ..Default::default()
    }
    .into();
    let answer = ask(at, &authority, huge).await?;
    assert_eq!(refusal(&answer), Some(ErrorCode::ResourceExhausted));

    let stranger = PendingIdentity::generate()?;
    for _ in 0..20 {
        let request = machine_request(&stranger, 5_000_001, "stranger");
        let answer = ask(at, &authority, request).await?;
        assert!(is_waiting(&answer), "{:?}", refusal(&answer));
    }

    assert_eq!(operator.status(at).await?, before);

    // Rejected admissions: the founder's node id, and a name the mainframe refuses.
    let taken = PendingIdentity::generate()?;
    operator.commission(at, code(&taken)).await?;
    let request = machine_request(&taken, machine.node(), "copy");
    let answer = ask(at, &authority, request).await?;
    assert_eq!(refusal(&answer), Some(ErrorCode::PermissionDenied));
    assert_eq!(operator.status(at).await?, before);

    let badly_named = PendingIdentity::generate()?;
    operator.commission(at, code(&badly_named)).await?;
    let request = machine_request(&badly_named, 5_000_002, "has space");
    let answer = ask(at, &authority, request).await?;
    assert_eq!(refusal(&answer), Some(ErrorCode::PermissionDenied));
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
    let answer = ask(at, &authority, machine_request(&b, 6_000_002, "b")).await?;
    assert!(is_waiting(&answer), "{:?}", refusal(&answer));
    let request = machine_request(&a, 6_000_001, "a");
    let answer = ask(at, &authority, request.clone()).await?;
    let joined = joined(answer).ok_or("the commissioned key was not admitted")?;

    // Asking again gets the certificate again, and the machine is listed once.
    let answer = ask(at, &authority, request).await?;
    assert!(has_certificate(&answer), "{:?}", refusal(&answer));
    let status = operator.status(at).await?;
    let listed = status
        .status
        .machines
        .iter()
        .filter(|line| line.node == 6_000_001);
    assert_eq!(listed.count(), 1);

    // The commission is used up: the same key cannot come in as another machine.
    let answer = ask(at, &authority, machine_request(&a, 6_000_003, "a")).await?;
    assert_eq!(refusal(&answer), Some(ErrorCode::PermissionDenied));

    // A machine certificate does not open the operator methods.
    let identity = a.complete(joined.certificate, joined.authority, &authority)?;
    for path in OPERATOR_METHODS {
        let status = send(identity.client_tls()?, at, Method::POST, path).await?;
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

    // `Join` is reachable without a certificate.
    let stranger = PendingIdentity::generate()?;
    let answer = ask(at, &authority, operator_request(&stranger, OPERATOR)).await?;
    assert_eq!(refusal(&answer), Some(ErrorCode::PermissionDenied));
    let answer = ask(at, &authority, operator_request(&operator_key, "bob")).await?;
    assert_eq!(refusal(&answer), Some(ErrorCode::PermissionDenied));
    for _ in 0..2 {
        let answer = ask(at, &authority, operator_request(&operator_key, OPERATOR)).await?;
        assert!(has_certificate(&answer), "{:?}", refusal(&answer));
    }

    // Every other entry is refused to an anonymous caller.
    for path in OPERATOR_METHODS.into_iter().chain(CONSENSUS_METHODS) {
        let status = send(join_tls(&authority)?, at, Method::POST, path).await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }

    let status = send(join_tls(&authority)?, at, Method::GET, "/nowhere").await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The JSON route is gone.
    let status = send(join_tls(&authority)?, at, Method::POST, "/join").await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    machine.stop().await;
    Ok(())
}

/// Who calls, with which TLS settings, and whether each method lets them in.
struct Caller {
    label: &'static str,
    tls: Arc<ClientConfig>,
    join: bool,
    operator: bool,
    consensus: bool,
}

#[tokio::test(flavor = "multi_thread")]
async fn each_role_reaches_only_its_methods_and_the_json_routes_are_gone() -> TestResult {
    let Founded {
        machine, operator, ..
    } = found("first").await?;
    let at = machine.address();
    let authority = machine.join_address().authority;

    // A machine's certificate, for a key commissioned and admitted as node 8 000 001.
    let key = PendingIdentity::generate()?;
    operator.commission(at, code(&key)).await?;
    let answer = ask(at, &authority, machine_request(&key, 8_000_001, "member")).await?;
    let joined = joined(answer).ok_or("the commissioned key was not admitted")?;
    let member = key.complete(joined.certificate, joined.authority, &authority)?;

    let callers = [
        Caller {
            label: "anonymous",
            tls: join_tls(&authority)?,
            join: true,
            operator: false,
            consensus: false,
        },
        Caller {
            label: "machine",
            tls: member.client_tls()?,
            join: true,
            operator: false,
            consensus: true,
        },
        Caller {
            label: "operator",
            tls: Arc::clone(&operator.tls),
            join: true,
            operator: true,
            consensus: false,
        },
    ];
    for caller in &callers {
        let methods = [(JOIN, caller.join)]
            .into_iter()
            .chain(OPERATOR_METHODS.map(|path| (path, caller.operator)))
            .chain(CONSENSUS_METHODS.map(|path| (path, caller.consensus)));
        for (path, reached) in methods {
            let expected = if reached {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            };
            let status = send(Arc::clone(&caller.tls), at, Method::POST, path).await?;
            assert_eq!(status, expected, "{} on {path}", caller.label);
        }

        // The routes of the JSON wire are gone for everyone.
        for (method, path) in [
            (Method::GET, "/api/status"),
            (Method::POST, "/api/commissions"),
            (Method::POST, "/api/apps"),
            (Method::POST, "/api/machines/x/decommission"),
            (Method::POST, "/raft/append"),
            (Method::POST, "/internal/propose"),
        ] {
            let status = send(Arc::clone(&caller.tls), at, method, path).await?;
            assert_eq!(status, StatusCode::NOT_FOUND, "{} on {path}", caller.label);
        }
    }

    // What the operator reached are the handlers: each answers the empty request as it must.
    let client = operator.client(at)?;
    let refusals = [
        client
            .commission_with_options(proto::CommissionRequest::default(), options())
            .await
            .err()
            .map(|error| error.code),
        client
            .deploy_with_options(proto::DeployRequest::default(), options())
            .await
            .err()
            .map(|error| error.code),
        client
            .decommission_with_options(proto::DecommissionRequest::default(), options())
            .await
            .err()
            .map(|error| error.code),
    ];
    assert_eq!(
        refusals,
        [
            Some(ErrorCode::InvalidArgument),
            Some(ErrorCode::InvalidArgument),
            Some(ErrorCode::NotFound)
        ]
    );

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
        let answer = ask(second.address(), &authority, request.clone()).await?;
        if has_certificate(&answer) {
            break;
        }

        assert!(
            Instant::now() < deadline,
            "not admitted through a follower: {:?}",
            refusal(&answer)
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
