//! Machines joining a mainframe: a founder and the machines that join it, on loopback in one
//! process, started the way `main.rs` starts them and observed only through their methods. The
//! test plays the operator by hand, as described in the `founded` module, and commissions each
//! joiner's code.

mod founded;

use std::net::{SocketAddr, TcpListener};
use std::time::Duration;

use big_iron::config::{ConfigError, MachineConfig};
use big_iron::machine::{Machine, MachineError};
use big_iron_identity::{JoinAddress, PendingIdentity};
use big_iron_mainframe::api::MainframeStatus;
use big_iron_mainframe::{InvalidInfo, MachineStatus, NodeId, OperatorGrant};
use big_iron_proto::generated::bigiron::v1 as proto;
use connectrpc::ErrorCode;
use founded::{
    CALL_LIMIT, Founded, OPERATOR, Operator, TestResult, ask, code, config, found, has_certificate,
    is_waiting, machine_request, refusal,
};
use tokio::time::Instant;

const JOINED_WITHIN: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(200);

fn joiner(name: &str, address: JoinAddress) -> MachineConfig {
    MachineConfig {
        join: Some(address),
        ..config(name)
    }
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
    let Founded { machine, operator } = found("first").await?;
    let at = machine.address();
    let address = machine.join_address();
    let second = join(&operator, at, joiner("second", address.clone())).await?;
    let third = join(&operator, at, joiner("third", address)).await?;
    wait_status(
        &operator,
        at,
        Duration::from_secs(60),
        "three voters",
        |status| all_up(status, 3) && status.status.voters.len() == 3,
    )
    .await?;
    Ok((vec![machine, second, third], operator))
}

#[tokio::test(flavor = "multi_thread")]
async fn machines_join_when_an_operator_commissions_their_code() -> TestResult {
    let Founded {
        machine: founder,
        operator,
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
    let Founded { machine, operator } = found("first").await?;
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
async fn a_machine_that_is_not_the_leader_admits_a_commissioned_key() -> TestResult {
    let Founded {
        machine: founder,
        operator,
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
