//! Raft over the transport: several machines in one process, each with its own listener on
//! loopback and real TLS.

use std::collections::BTreeSet;
use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use big_iron::consensus::{Consensus, ConsensusError};
use big_iron::transport::{BoundListener, Listener, Peer, Peers, TransportError};
use big_iron_identity::{Authority, Identity, JoinCode, PendingIdentity, Role};
use big_iron_mainframe::{Command, MachineInfo, NodeId, OperatorGrant, Outcome, State, TypeConfig};
use hyper::StatusCode;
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

/// Binds, gets a certificate, starts consensus and serves its routes, in the order a machine does.
async fn start_member(authority: &Authority, node: NodeId) -> TestResult<Member> {
    let bound = BoundListener::bind("127.0.0.1:0".parse()?).await?;
    let identity = issue_identity(authority, &Role::Machine { node })?;
    let info = MachineInfo {
        name: format!("machine-{node}"),
        address: bound.address(),
        arch: "test".to_owned(),
    };
    let consensus = Consensus::start(node, info.clone(), Arc::new(Peers::new(&identity)?)).await?;
    let listener = bound.serve(&identity, consensus.routes())?;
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
    let command = Command::Commission {
        code,
        issued_at: ISSUED_AT,
        expires_at: ISSUED_AT + 900,
    };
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

    let impostor = VoteRequest::<TypeConfig>::new(VoteOf::<TypeConfig>::new(5, 3), None);
    let refused = peers
        .post::<_, VoteResponse<TypeConfig>>(&to, "/raft/vote", &impostor, WAIT)
        .await;
    assert!(
        matches!(&refused, Err(TransportError::Refused { status, .. }) if *status == StatusCode::FORBIDDEN),
        "{refused:?}"
    );

    // The same message from the node it names gets an answer.
    let honest = VoteRequest::<TypeConfig>::new(VoteOf::<TypeConfig>::new(5, 2), None);
    peers
        .post::<_, VoteResponse<TypeConfig>>(&to, "/raft/vote", &honest, WAIT)
        .await?;

    target.stop().await;
    Ok(())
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
    let expected = || serde_json::to_value(&**leader_state.borrow());
    eventually("node 4 to reach the leader's state", || {
        let reached = serde_json::to_value(&**members[3].consensus.state().borrow());
        matches!((reached, expected()), (Ok(reached), Ok(expected)) if reached == expected)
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
