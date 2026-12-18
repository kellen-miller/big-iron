//! Raft over the transport: several machines in one process, each with its own listener on
//! loopback and real TLS.

use std::collections::BTreeSet;
use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use big_iron::consensus::{Consensus, ConsensusError};
use big_iron::transport::{BoundListener, Listener, Peer, Peers, RouteTable, TransportError};
use big_iron_identity::{Authority, Identity, JoinCode, PendingIdentity, Role};
use big_iron_mainframe::{
    Command, MachineCommand, MachineInfo, MachineStatus, NodeId, OperatorGrant, Outcome,
    RaftMessage, State, TypeConfig,
};
use big_iron_proto::generated::bigiron::v1 as proto;
use buffa::Message as _;
use connectrpc::{ConnectError, ErrorCode};
use openraft::raft::{VoteRequest, VoteResponse};
use openraft::type_config::alias::VoteOf;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// Long enough for an election (2 to 4 seconds) and a few round trips.
const WAIT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(100);
const CAUGHT_UP: u64 = 3;
/// Seconds since the Unix epoch at which the sample commissions are issued.
const ISSUED_AT: u64 = 1_800_000_000;

/// One machine: its listener and its consensus.
struct Member {
    node: NodeId,
    info: MachineInfo,
    listener: Listener,
    consensus: Consensus,
}

impl Member {
    async fn stop(self) {
        self.listener.stop().await;
        self.consensus.stop().await;
    }
}

fn issue_identity(authority: &Authority, role: &Role) -> TestResult<Identity> {
    let pending = PendingIdentity::generate()?;
    let issued = authority.issue(&pending.public_key(), role)?;
    let certificate = authority.certificate().clone();
    let fingerprint = certificate.fingerprint();
    Ok(pending.complete(issued, certificate, &fingerprint)?)
}

/// Binds, gets a certificate, starts consensus and serves its service, in the order a machine
/// does.
async fn start_member(authority: &Authority, node: NodeId) -> TestResult<Member> {
    let bound = BoundListener::bind("127.0.0.1:0".parse()?).await?;
    let identity = issue_identity(authority, &Role::Machine { node })?;
    let info = MachineInfo {
        name: format!("machine-{node}"),
        address: bound.address(),
        arch: "test".to_owned(),
    };
    let consensus = Consensus::start(node, info.clone(), Arc::new(Peers::new(&identity)?)).await?;
    let table = RouteTable {
        routes: Vec::new(),
        services: consensus.services(),
    };
    let listener = bound.serve(&identity, table)?;
    Ok(Member {
        node,
        info,
        listener,
        consensus,
    })
}

/// Polls `check` until it holds, or fails naming `what`.
async fn eventually(what: &str, check: impl Fn() -> bool) -> TestResult {
    let deadline = tokio::time::Instant::now() + WAIT;
    while !check() {
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("timed out waiting for {what}").into());
        }

        tokio::time::sleep(POLL).await;
    }

    Ok(())
}

/// Waits until `member`'s state satisfies `check`.
async fn wait_state(member: &Member, what: &str, check: impl Fn(&State) -> bool) -> TestResult {
    let mut state = member.consensus.state();
    tokio::time::timeout(WAIT, state.wait_for(|state| check(state)))
        .await
        .map_err(|_| format!("timed out waiting for {what} on node {}", member.node))??;
    Ok(())
}

/// A sample command: commissioning a fresh key's join code.
fn commission() -> TestResult<(JoinCode, Command)> {
    let code = PendingIdentity::generate()?.public_key().digest().code();
    let command = Command::Machine(MachineCommand::Commission {
        code,
        issued_at: ISSUED_AT,
        expires_at: ISSUED_AT + 900,
    });
    Ok((code, command))
}

/// Founds a group on node 1 and adds `learners` as non-voting members, waiting until each is
/// caught up.
async fn found_with_learners(
    authority: &Authority,
    learners: &[NodeId],
) -> TestResult<Vec<Member>> {
    let founder = start_member(authority, 1).await?;
    founder.consensus.initialize_alone().await?;
    eventually("node 1 to lead", || founder.consensus.is_leader()).await?;
    let found = Command::Found {
        authority: authority.clone(),
        founder: 1,
        info: founder.info.clone(),
        operator: OperatorGrant {
            name: "ada".to_owned(),
            key: PendingIdentity::generate()?.public_key().digest(),
        },
    };
    assert_eq!(founder.consensus.propose(found).await?, Outcome::Applied);

    let mut members = vec![founder];
    for node in learners {
        let member = start_member(authority, *node).await?;
        members[0]
            .consensus
            .add_learner(*node, member.info.clone())
            .await?;
        members.push(member);
    }

    eventually("every learner to catch up", || {
        let followers = members[0].consensus.followers();
        learners.iter().all(|node| {
            followers
                .get(node)
                .is_some_and(|seen| seen.behind <= CAUGHT_UP)
        })
    })
    .await?;
    Ok(members)
}

/// A group with nodes 1, 2 and 3 as voters; node 1 leads.
async fn three_voters(authority: &Authority) -> TestResult<Vec<Member>> {
    let members = found_with_learners(authority, &[2, 3]).await?;
    members[0]
        .consensus
        .set_voters(BTreeSet::from([1, 2, 3]))
        .await?;
    for member in &members {
        wait_state(member, "three voters", |state| {
            state.voters() == &BTreeSet::from([1, 2, 3]) && state.replaced_voters().is_none()
        })
        .await?;
    }

    Ok(members)
}

#[tokio::test(flavor = "multi_thread")]
async fn three_machines_form_a_group_and_relay_to_the_leader() -> TestResult {
    let authority = Authority::create()?;
    let members = three_voters(&authority).await?;
    let [leader, follower, other] = &members[..] else {
        return Err("expected three members".into());
    };
    assert!(leader.consensus.is_leader());
    assert_eq!(follower.consensus.leader().map(|peer| peer.node), Some(1));

    // Through the leader from a follower: applied everywhere.
    let (relayed, command) = commission()?;
    assert_eq!(
        follower.consensus.propose_through_leader(command).await?,
        Outcome::Applied
    );
    for member in &members {
        wait_state(member, "the relayed command", |state| {
            state.commission(&relayed).is_some()
        })
        .await?;
    }

    // Directly on a follower: refused, and nothing is applied anywhere.
    let (direct, command) = commission()?;
    let refused = follower.consensus.propose(command).await;
    assert!(
        matches!(refused, Err(ConsensusError::NotLeader { .. })),
        "{refused:?}"
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    for member in &members {
        assert!(
            member
                .consensus
                .state()
                .borrow()
                .commission(&direct)
                .is_none()
        );
    }

    // Membership changes only on the leader.
    let refused = other.consensus.add_learner(9, follower.info.clone()).await;
    assert!(
        matches!(refused, Err(ConsensusError::NotLeader { .. })),
        "{refused:?}"
    );
    assert!(follower.consensus.followers().is_empty());

    // A member that never answers: its socket is bound but nothing accepts on it.
    let silent = BoundListener::bind("127.0.0.1:0".parse()?).await?;
    let silent_info = MachineInfo {
        name: "silent".to_owned(),
        address: silent.address(),
        arch: "test".to_owned(),
    };
    leader.consensus.add_learner(9, silent_info).await?;
    eventually("the leader to replicate to node 9", || {
        leader.consensus.followers().contains_key(&9)
    })
    .await?;
    let first = leader.consensus.followers()[&9];
    assert!(first.silent_for < Duration::from_secs(2), "{first:?}");
    tokio::time::sleep(Duration::from_secs(2)).await;
    let later = leader.consensus.followers();
    assert!(
        later[&9].silent_for >= first.silent_for + Duration::from_millis(1500),
        "{first:?} then {:?}",
        later[&9]
    );
    for node in [2, 3] {
        assert!(
            later[&node].silent_for < Duration::from_secs(2),
            "node {node}: {:?}",
            later[&node]
        );
    }

    // The silent member does not hold up the others.
    let (after, command) = commission()?;
    assert_eq!(leader.consensus.propose(command).await?, Outcome::Applied);
    for member in &members {
        wait_state(member, "a command after the silent member", |state| {
            state.commission(&after).is_some()
        })
        .await?;
    }

    for member in members {
        member.stop().await;
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_of_voters_left_half_done_is_finished_by_asking_again() -> TestResult {
    let authority = Authority::create()?;
    let members = found_with_learners(&authority, &[2, 3]).await?;
    let leader = &members[0].consensus;
    let all = BTreeSet::from([1, 2, 3]);

    // Start the change and drop it as soon as the joint membership is applied. The state is
    // published before openraft answers the call, so the watcher wins.
    let mut state = leader.state();
    state.borrow_and_update();
    let mut change = Box::pin(leader.set_voters(all.clone()));
    loop {
        tokio::select! {
            biased;
            changed = state.changed() => {
                changed?;
                if state.borrow_and_update().replaced_voters().is_some() {
                    break;
                }
            }
            result = &mut change => {
                return Err(format!("the change finished before it was seen half done: {result:?}").into());
            }
        }
    }

    drop(change);

    for member in &members {
        wait_state(member, "the half-done change", |state| {
            state.replaced_voters() == Some(&BTreeSet::from([1])) && state.voters() == &all
        })
        .await?;
    }

    // Nothing finishes it by itself.
    tokio::time::sleep(Duration::from_secs(3)).await;
    for member in &members {
        let state = member.consensus.state();
        let state = state.borrow();
        assert_eq!(state.replaced_voters(), Some(&BTreeSet::from([1])));
    }

    leader.set_voters(all.clone()).await?;
    for member in &members {
        wait_state(member, "the finished change", |state| {
            state.voters() == &all && state.replaced_voters().is_none()
        })
        .await?;
    }

    for member in members {
        member.stop().await;
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_raft_message_must_come_from_the_node_it_names() -> TestResult {
    let authority = Authority::create()?;
    let target = start_member(&authority, 1).await?;
    let peers = Peers::new(&issue_identity(&authority, &Role::Machine { node: 2 })?)?;
    let to = Peer {
        node: 1,
        address: target.listener.address(),
    };

    let impostor = vote_request(3);
    let refused = peers.consensus(&to).vote(impostor).await;
    assert!(
        matches!(&refused, Err(error) if error.code == ErrorCode::PermissionDenied),
        "{:?}",
        refused.map(|_| ())
    );

    // The same message from the node it names gets an answer.
    let honest = vote_request(2);
    let answer = peers.consensus(&to).vote(honest).await?.into_owned();
    let ballot = answer.ballot.into_option().ok_or("no ballot")?;
    VoteResponse::<TypeConfig>::from_message(ballot)?;

    target.stop().await;
    Ok(())
}

/// A `Propose` of `command`.
fn proposal(command: MachineCommand) -> proto::ProposeRequest {
    proto::ProposeRequest {
        command: proto::Command::from(Command::Machine(command)).into(),
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_may_propose_the_end_of_its_own_drain_and_of_no_other_machine() -> TestResult {
    let authority = Authority::create()?;
    let members = found_with_learners(&authority, &[2]).await?;
    let [leader, drained] = &members[..] else {
        return Err("expected two members".into());
    };
    // Node 2, admitted and a member, starts draining. It holds nothing, so it may finish.
    let key = PendingIdentity::generate()?.public_key().digest();
    let admit = [
        MachineCommand::Commission {
            code: key.code(),
            issued_at: ISSUED_AT,
            expires_at: ISSUED_AT + 900,
        },
        MachineCommand::Admit {
            key,
            node: 2,
            info: drained.info.clone(),
            now: ISSUED_AT,
        },
        MachineCommand::Drain { node: 2 },
    ];
    for command in admit {
        let proposed = leader.consensus.propose(Command::Machine(command)).await?;
        assert_eq!(proposed, Outcome::Applied);
    }

    let to = Peer {
        node: 1,
        address: leader.listener.address(),
    };
    let other = Peers::new(&issue_identity(&authority, &Role::Machine { node: 3 })?)?;
    for refused in [
        MachineCommand::FinishDrain { node: 2 },
        MachineCommand::MarkDown { node: 2 },
    ] {
        let answer = other.consensus(&to).propose(proposal(refused)).await;
        assert!(
            matches!(&answer, Err(error) if error.code == ErrorCode::PermissionDenied),
            "{:?}",
            answer.map(|_| ())
        );
    }

    let draining = leader
        .consensus
        .state()
        .borrow()
        .machine(2)
        .map(|record| record.status);
    assert_eq!(draining, Some(MachineStatus::Draining));

    let itself = Peers::new(&issue_identity(&authority, &Role::Machine { node: 2 })?)?;
    let finish = proposal(MachineCommand::FinishDrain { node: 2 });
    itself.consensus(&to).propose(finish).await?;
    wait_state(leader, "node 2 down", |state| {
        state.machine(2).map(|record| record.status) == Some(MachineStatus::Down)
    })
    .await?;

    for member in members {
        member.stop().await;
    }

    Ok(())
}

/// A vote request in term 5 that names `sender` as its candidate.
fn vote_request(sender: NodeId) -> proto::VoteRequest {
    let candidacy = VoteRequest::<TypeConfig>::new(VoteOf::<TypeConfig>::new(5, sender), None);
    proto::VoteRequest {
        candidacy: candidacy.into_message().into(),
        ..Default::default()
    }
}

/// The transport error the connector reported for a failed call, if that is why it failed.
fn transport_error(error: &ConnectError) -> Option<String> {
    let source = error.source_arc()?;
    let transport = source.downcast_ref::<TransportError>()?;
    Some(format!("{transport:?}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_reaches_only_the_machine_it_names() -> TestResult {
    let authority = Authority::create()?;
    let target = start_member(&authority, 1).await?;
    let peers = Peers::new(&issue_identity(&authority, &Role::Machine { node: 3 })?)?;

    // Node 1 answers where node 2 is expected: the call never reaches it.
    let misdirected = Peer {
        node: 2,
        address: target.listener.address(),
    };
    let refused = peers.consensus(&misdirected).vote(vote_request(3)).await;
    let error = refused.err().ok_or("the wrong machine answered the call")?;
    let reason = transport_error(&error).ok_or_else(|| format!("{error}"))?;
    assert!(
        reason.starts_with("WrongMachine { expected: 2") && reason.contains("Machine { node: 1 }"),
        "{reason}"
    );

    // Named rightly, the same call gets an answer, and the next one uses the same client.
    let right = Peer {
        node: 1,
        address: target.listener.address(),
    };
    for _ in 0..2 {
        peers.consensus(&right).vote(vote_request(3)).await?;
    }

    // Nothing answers on a stopped listener. A call that meets the old connection while it is
    // still closing fails with that; the first one that dials again finds nobody there.
    target.stop().await;
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let gone = peers.consensus(&right).vote(vote_request(3)).await;
        let error = gone.err().ok_or("a stopped machine answered")?;
        if let Some(reason) = transport_error(&error) {
            assert!(reason.starts_with("Unreachable"), "{reason}");
            return Ok(());
        }

        if tokio::time::Instant::now() >= deadline {
            return Err(format!("no call dialed again within {WAIT:?}: {error}").into());
        }

        tokio::time::sleep(POLL).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_learner_catches_up_from_a_snapshot() -> TestResult {
    let authority = Authority::create()?;
    let mut members = three_voters(&authority).await?;
    for _ in 0..20 {
        let (_, command) = commission()?;
        assert_eq!(
            members[0].consensus.propose(command).await?,
            Outcome::Applied
        );
    }

    let late = start_member(&authority, 4).await?;
    members[0]
        .consensus
        .add_learner(4, late.info.clone())
        .await?;
    members.push(late);

    let leader_state = members[0].consensus.state();
    eventually("node 4 to reach the leader's state", || {
        let follower = proto::State::from(State::clone(&members[3].consensus.state().borrow()));
        let leader = proto::State::from(State::clone(&leader_state.borrow()));
        follower.encode_to_vec() == leader.encode_to_vec()
    })
    .await?;
    let state = members[3].consensus.state();
    assert!(state.borrow().learners().contains(&4));
    assert_eq!(state.borrow().voters(), &BTreeSet::from([1, 2, 3]));

    for member in members {
        member.stop().await;
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_others_elect_a_new_leader_when_the_leader_stops() -> TestResult {
    let authority = Authority::create()?;
    let mut members = three_voters(&authority).await?;
    let old_leader = members.remove(0);
    old_leader.stop().await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while !members.iter().any(|member| member.consensus.is_leader()) {
        if tokio::time::Instant::now() >= deadline {
            return Err("no new leader within 15 seconds".into());
        }

        tokio::time::sleep(POLL).await;
    }

    for member in &members {
        let (code, command) = commission()?;
        assert_eq!(
            member.consensus.propose_through_leader(command).await?,
            Outcome::Applied
        );
        for other in &members {
            wait_state(other, "a command after the failover", |state| {
                state.commission(&code).is_some()
            })
            .await?;
        }
    }

    for member in members {
        member.stop().await;
    }

    Ok(())
}
