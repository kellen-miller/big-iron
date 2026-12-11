//! Raft consensus over the transport. Every Raft message travels as `POST /raft/<name>` through
//! [`Peers`], so it reaches only the machine whose certificate names the target node id, and each
//! receiving route checks that the sender named in the message is the caller.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use big_iron_mainframe::{
    Command, LogStore, MachineInfo, NodeId, Observation, Outcome, SERVE_LEASE, State, StateMachine,
    TypeConfig,
};
use hyper::StatusCode;
use openraft::async_runtime::WatchReceiver as _;
use openraft::errors::{
    ChangeMembershipError, ClientWriteError, NetworkError, RPCError, RaftError, ReplicationClosed,
    StreamingError, Unreachable,
};
use openraft::metrics::SerdeInstant;
use openraft::network::RPCOption;
use openraft::raft::{
    AppendEntriesRequest, AppendResult, SnapshotResponse, StreamAppendResult, VoteRequest,
    VoteResponse,
};
use openraft::type_config::alias::{InstantOf, SnapshotMetaOf, SnapshotOf, VoteOf};
use openraft::vote::RaftLeaderId as _;
use openraft::{
    ChangeMembers, Config, Instant as _, RaftMetrics, RaftNetworkFactory, RaftNetworkV2, Snapshot,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::transport::{
    Access, Caller, Peer, Peers, Route, Routes, TransportError, json_response, read_json, refusal,
};

/// How often the leader sends a heartbeat.
const HEARTBEAT: Duration = Duration::from_millis(500);
/// A follower that hears nothing for a random time in this range starts an election. Slow on
/// purpose: some machines are emulated.
const ELECTION_TIMEOUT_MIN: Duration = Duration::from_secs(2);
const ELECTION_TIMEOUT_MAX: Duration = Duration::from_secs(4);
/// How long sending or installing a snapshot may take.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(60);
/// How long sending log entries to another machine may take. One entry can carry an app of
/// 16 MiB and a machine that joins late is sent several at once, so the limit openraft derives
/// from the heartbeat (under half a second) would never let it catch up.
const ENTRIES_TIMEOUT: Duration = SNAPSHOT_TIMEOUT;
/// A snapshot is built after this many applied entries. Frequent, because one entry can be
/// 16 MiB and the log lives in memory.
const SNAPSHOT_EVERY: u64 = 4;
/// Entries kept behind a snapshot; everything older is purged.
const KEPT_BEHIND_SNAPSHOT: u64 = 4;
/// The largest consensus message: one can carry a whole snapshot, or a command with an app.
const MESSAGE_LIMIT: usize = 256 * 1024 * 1024;
/// How long [`Consensus::propose_through_leader`] keeps looking for a leader that accepts.
const RELAY_PATIENCE: Duration = Duration::from_secs(10);
/// The pause between two attempts to reach a leader.
const RELAY_PAUSE: Duration = Duration::from_millis(200);

const APPEND_PATH: &str = "/raft/append";
const VOTE_PATH: &str = "/raft/vote";
const PRE_VOTE_PATH: &str = "/raft/pre-vote";
const SNAPSHOT_PATH: &str = "/raft/snapshot";
const PROPOSE_PATH: &str = "/internal/propose";

type RaftHandle = openraft::Raft<TypeConfig, StateMachine>;

/// Why a consensus operation failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConsensusError {
    #[error("this machine is not the leader (the leader is {leader:?})")]
    NotLeader { leader: Option<NodeId> },
    #[error("no leader accepted the command within {RELAY_PATIENCE:?}: {last}")]
    NoLeader { last: String },
    #[error("another membership change is not committed yet: {0}")]
    ChangeInProgress(String),
    #[error("membership change refused: {0}")]
    Membership(String),
    #[error("initialize: {0}")]
    Initialize(String),
    #[error("consensus settings: {0}")]
    Config(String),
    #[error("relay to the leader: {0}")]
    Relay(TransportError),
    /// openraft stopped; the machine must stop too.
    #[error("consensus stopped: {0}")]
    Fatal(String),
}

/// A snapshot as it travels: the leader's vote, the snapshot's metadata, and its bytes in
/// base64, because openraft's snapshot type is not serializable.
#[derive(Serialize, Deserialize)]
struct SnapshotMessage {
    vote: VoteOf<TypeConfig>,
    meta: SnapshotMetaOf<TypeConfig>,
    data: String,
}

/// When this leader first replicated to each other member, so a member that never acknowledged
/// counts as silent from then. Belongs to one leader term; cleared when this machine stops leading.
#[derive(Default)]
struct FirstReplication {
    term: u64,
    since: BTreeMap<NodeId, tokio::time::Instant>,
}

/// The most recent contact with the mainframe this machine has seen, kept because openraft
/// clears its own record of it during an election, which is not a loss of contact.
type LastContact = Mutex<Option<InstantOf<TypeConfig>>>;

/// How one try of a proposal ended: with the answer to give, or with a reason to try again.
enum Attempt {
    Answered(Result<Outcome, ConsensusError>),
    Retry(String),
}

/// This machine's part in the consensus group.
pub struct Consensus {
    node: NodeId,
    info: MachineInfo,
    raft: RaftHandle,
    peers: Arc<Peers>,
    state: watch::Receiver<Arc<State>>,
    first_replication: Arc<Mutex<FirstReplication>>,
    last_contact: Arc<LastContact>,
    tracking: JoinHandle<()>,
}

impl Consensus {
    /// Starts Raft for `node` with empty storage. It does nothing until it is initialized as a
    /// group of one or a leader adds it.
    ///
    /// # Errors
    ///
    /// Fails if openraft refuses the settings.
    pub async fn start(
        node: NodeId,
        info: MachineInfo,
        peers: Arc<Peers>,
    ) -> Result<Consensus, ConsensusError> {
        let config = Config {
            cluster_name: "big-iron".to_owned(),
            heartbeat_interval: millis(HEARTBEAT),
            election_timeout_min: millis(ELECTION_TIMEOUT_MIN),
            election_timeout_max: millis(ELECTION_TIMEOUT_MAX),
            enable_pre_vote: Some(true),
            install_snapshot_timeout: millis(SNAPSHOT_TIMEOUT),
            snapshot_policy: openraft::SnapshotPolicy::LogsSinceLast(SNAPSHOT_EVERY),
            max_in_snapshot_log_to_keep: KEPT_BEHIND_SNAPSHOT,
            ..Config::default()
        }
        .validate()
        .map_err(|error| ConsensusError::Config(error.to_string()))?;

        let (state_machine, state) = StateMachine::new();
        let network = Network {
            peers: Arc::clone(&peers),
        };
        let raft = RaftHandle::new(
            node,
            Arc::new(config),
            network,
            LogStore::default(),
            state_machine,
        )
        .await
        .map_err(|error| ConsensusError::Config(error.to_string()))?;

        // Records when this machine, as leader, starts replicating to each member, and the most
        // recent contact with the mainframe.
        let first_replication = Arc::new(Mutex::new(FirstReplication::default()));
        let last_contact = Arc::new(LastContact::default());
        let tracking = tokio::spawn(track_metrics(
            raft.clone(),
            Arc::clone(&first_replication),
            Arc::clone(&last_contact),
        ));

        Ok(Consensus {
            node,
            info,
            raft,
            peers,
            state,
            first_replication,
            last_contact,
            tracking,
        })
    }

    /// Makes this machine a group of one, its only voter and so its leader. Only the founder
    /// calls it.
    ///
    /// # Errors
    ///
    /// Fails if this machine already has a log or a vote.
    pub async fn initialize_alone(&self) -> Result<(), ConsensusError> {
        let members = BTreeMap::from([(self.node, self.info.clone())]);
        self.raft
            .initialize(members)
            .await
            .map_err(|error| match error {
                RaftError::APIError(error) => ConsensusError::Initialize(error.to_string()),
                RaftError::Fatal(fatal) => ConsensusError::Fatal(fatal.to_string()),
            })
    }

    /// Writes `command` to the log on this machine and returns its outcome once applied.
    ///
    /// # Errors
    ///
    /// `NotLeader`, without sending anything anywhere, when this machine is not the leader;
    /// `Fatal` when openraft stopped.
    pub async fn propose(&self, command: Command) -> Result<Outcome, ConsensusError> {
        write(&self.raft, command).await
    }

    /// Proposes `command` on this machine when it is the leader, and otherwise relays it to the
    /// leader's `/internal/propose`. With no known leader, or when the leader changes during the
    /// call, it tries again for up to 10 seconds.
    ///
    /// # Errors
    ///
    /// `NoLeader` when no leader accepted the command in time; `Relay` when the leader refused it
    /// for another reason; `Fatal` when openraft stopped.
    pub async fn propose_through_leader(
        &self,
        command: Command,
    ) -> Result<Outcome, ConsensusError> {
        let deadline = tokio::time::Instant::now() + RELAY_PATIENCE;
        loop {
            let attempt = match self.leader() {
                None => Attempt::Retry("no leader is known".to_owned()),
                Some(leader) if leader.node == self.node => {
                    self.propose_here(command.clone()).await
                }

                Some(leader) => self.relay_to(&leader, &command, deadline).await,
            };
            let failure = match attempt {
                Attempt::Answered(result) => return result,
                Attempt::Retry(failure) => failure,
            };

            if tokio::time::Instant::now() + RELAY_PAUSE >= deadline {
                return Err(ConsensusError::NoLeader { last: failure });
            }

            tokio::time::sleep(RELAY_PAUSE).await;
        }
    }

    /// One try of [`Consensus::propose_through_leader`] on the machine that is the leader.
    async fn propose_here(&self, command: Command) -> Attempt {
        match write(&self.raft, command).await {
            Err(error @ ConsensusError::NotLeader { .. }) => Attempt::Retry(error.to_string()),
            result => Attempt::Answered(result),
        }
    }

    /// One try of [`Consensus::propose_through_leader`]: relays `command` to `leader` over the
    /// network, within what is left of `deadline`.
    async fn relay_to(
        &self,
        leader: &Peer,
        command: &Command,
        deadline: tokio::time::Instant,
    ) -> Attempt {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match self
            .peers
            .post::<_, Outcome>(leader, PROPOSE_PATH, command, remaining)
            .await
        {
            Ok(outcome) => Attempt::Answered(Ok(outcome)),
            Err(
                error @ (TransportError::Unreachable { .. } | TransportError::WrongMachine { .. }),
            ) => Attempt::Retry(error.to_string()),
            Err(TransportError::Refused { status, message })
                if status == StatusCode::MISDIRECTED_REQUEST =>
            {
                Attempt::Retry(message)
            }

            Err(error) => Attempt::Answered(Err(ConsensusError::Relay(error))),
        }
    }

    /// Starts replicating to `node` as a non-voting member, without waiting for it to catch up.
    /// Calling it again for a member changes nothing.
    ///
    /// # Errors
    ///
    /// `NotLeader` on a machine that is not the leader; `ChangeInProgress` while another
    /// membership entry is uncommitted.
    pub async fn add_learner(&self, node: NodeId, info: MachineInfo) -> Result<(), ConsensusError> {
        self.raft
            .add_learner(node, info, false)
            .await
            .map(|_| ())
            .map_err(write_error)
    }

    /// Removes the non-voting member `node` from the membership, so the leader stops replicating
    /// to it, and returns when that is committed. Calling it again for a machine that is already
    /// gone succeeds.
    ///
    /// # Errors
    ///
    /// `NotLeader` on a machine that is not the leader; `ChangeInProgress` while another
    /// membership entry is uncommitted; `Membership` when openraft refuses, as it does for a
    /// voter.
    pub async fn drop_learner(&self, node: NodeId) -> Result<(), ConsensusError> {
        self.raft
            .change_membership(ChangeMembers::RemoveNodes(BTreeSet::from([node])), false)
            .await
            .map(|_| ())
            .map_err(write_error)
    }

    /// Makes `voters` exactly the voting members; members that stop voting leave the membership.
    /// Returns when the change is committed. Called with the same set after a change was left
    /// half done (old and new voters deciding together), it finishes that change with one entry.
    ///
    /// # Errors
    ///
    /// `NotLeader` on a machine that is not the leader; `ChangeInProgress` while another
    /// membership entry is uncommitted; `Membership` when openraft refuses the set.
    pub async fn set_voters(&self, voters: BTreeSet<NodeId>) -> Result<(), ConsensusError> {
        self.raft
            .change_membership(ChangeMembers::ReplaceAllVoters(voters), false)
            .await
            .map(|_| ())
            .map_err(write_error)
    }

    /// Every other member, voting or not, as this leader sees it; empty when this machine is not
    /// the leader.
    #[must_use]
    pub fn followers(&self) -> BTreeMap<NodeId, Observation> {
        let metrics = self.raft.metrics();
        let metrics = metrics.borrow_watched();
        let (true, Some(replication), Some(heartbeat)) = (
            metrics.state.is_leader(),
            &metrics.replication,
            &metrics.heartbeat,
        ) else {
            return BTreeMap::new();
        };

        let committed = metrics.cluster_committed.map_or(0, |id| id.index + 1);
        let first = self
            .first_replication
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        replication
            .iter()
            .filter(|(node, _)| **node != self.node)
            .map(|(node, matched)| {
                let silent_for = match heartbeat.get(node).copied().flatten() {
                    Some(acknowledged) => acknowledged.elapsed(),
                    None => first
                        .since
                        .get(node)
                        .map_or(Duration::ZERO, tokio::time::Instant::elapsed),
                };
                let behind = committed.saturating_sub(matched.map_or(0, |id| id.index + 1));
                (*node, Observation { silent_for, behind })
            })
            .collect()
    }

    /// The replicated state, as this machine has applied it.
    #[must_use]
    pub fn state(&self) -> watch::Receiver<Arc<State>> {
        self.state.clone()
    }

    #[must_use]
    pub fn is_leader(&self) -> bool {
        self.raft.is_leader()
    }

    /// Whether this machine was in contact with the mainframe within [`SERVE_LEASE`], and so may
    /// serve apps. A leader that is the only voter always is. Before its first contact a machine
    /// is not.
    #[must_use]
    pub fn connected(&self) -> bool {
        let metrics = self.raft.metrics();
        let metrics = metrics.borrow_watched();
        if metrics.state.is_leader()
            && metrics
                .membership_config
                .membership()
                .voter_ids()
                .eq([self.node])
        {
            return true;
        }

        remember_contact(&self.last_contact, &metrics)
            .is_some_and(|contact| contact.elapsed() <= SERVE_LEASE)
    }

    /// The leader this machine knows of, and where to reach it.
    #[must_use]
    pub fn leader(&self) -> Option<Peer> {
        let metrics = self.raft.metrics();
        let metrics = metrics.borrow_watched();
        let node = metrics.current_leader?;
        let info = metrics.membership_config.membership().get_node(&node)?;
        Some(Peer {
            node,
            address: info.address,
        })
    }

    /// The routes other machines call: the Raft messages, and `/internal/propose`, which
    /// proposes on this machine and never relays further. All are for machines only.
    #[must_use]
    pub fn routes(&self) -> Routes {
        let raft = self.raft.clone();
        let propose = Route::new(
            PROPOSE_PATH,
            Access::MachineOnly,
            MESSAGE_LIMIT,
            move |_caller, request| {
                let raft = raft.clone();
                async move {
                    let command: Command = match read_json(request).await {
                        Ok(command) => command,
                        Err(refused) => return refused,
                    };
                    match write(&raft, command).await {
                        Ok(outcome) => json_response(StatusCode::OK, &outcome),
                        Err(error @ ConsensusError::NotLeader { .. }) => {
                            refusal(StatusCode::MISDIRECTED_REQUEST, &error.to_string())
                        }

                        Err(error) => refusal(StatusCode::SERVICE_UNAVAILABLE, &error.to_string()),
                    }
                }
            },
        );

        vec![
            raft_route(
                APPEND_PATH,
                &self.raft,
                |rpc: &AppendEntriesRequest<TypeConfig>| *rpc.vote.leader_id().node_id(),
                |raft, rpc| async move {
                    let result = raft.append_entries(rpc).await.map_err(|e| e.to_string())?;
                    Ok::<StreamAppendResult<TypeConfig>, _>(result.map_err(Into::into))
                },
            ),
            raft_route(
                VOTE_PATH,
                &self.raft,
                |rpc: &VoteRequest<TypeConfig>| *rpc.vote.leader_id().node_id(),
                |raft, rpc| async move { raft.vote(rpc).await.map_err(|e| e.to_string()) },
            ),
            raft_route(
                PRE_VOTE_PATH,
                &self.raft,
                |rpc: &VoteRequest<TypeConfig>| *rpc.vote.leader_id().node_id(),
                |raft, rpc| async move { raft.pre_vote(rpc).await.map_err(|e| e.to_string()) },
            ),
            raft_route(
                SNAPSHOT_PATH,
                &self.raft,
                |message: &SnapshotMessage| *message.vote.leader_id().node_id(),
                |raft, message| async move {
                    let snapshot = Snapshot {
                        meta: message.meta,
                        snapshot: STANDARD.decode(&message.data).map_err(|e| e.to_string())?,
                    };
                    raft.install_full_snapshot(message.vote, snapshot)
                        .await
                        .map_err(|e| e.to_string())
                },
            ),
            propose,
        ]
    }

    /// Resolves when openraft reports a fatal error, with that error. The machine must stop then.
    pub async fn failed(&self) -> ConsensusError {
        let mut metrics = self.raft.metrics();
        loop {
            let running = metrics.borrow_watched().running_state.clone();
            if let Err(fatal) = running {
                return ConsensusError::Fatal(fatal.to_string());
            }

            if metrics.changed().await.is_err() {
                return ConsensusError::Fatal("the metrics channel closed".to_owned());
            }
        }
    }

    /// Stops Raft on this machine. Takes `&self` because the routes share the consensus; every
    /// call after the first changes nothing.
    pub async fn stop(&self) {
        self.tracking.abort();
        if let Err(error) = self.raft.shutdown().await {
            tracing::warn!(%error, "consensus did not shut down cleanly");
        }
    }
}

/// Proposes `command` through openraft on this machine.
async fn write(raft: &RaftHandle, command: Command) -> Result<Outcome, ConsensusError> {
    raft.client_write(command)
        .await
        .map(|response| response.data)
        .map_err(write_error)
}

fn write_error(error: RaftError<TypeConfig, ClientWriteError<TypeConfig>>) -> ConsensusError {
    match error {
        RaftError::APIError(
            ClientWriteError::ForwardToLeader(forward)
            | ClientWriteError::LogEntryDiscarded(forward),
        ) => ConsensusError::NotLeader {
            leader: forward.leader_id,
        },
        RaftError::APIError(ClientWriteError::ChangeMembershipError(
            ChangeMembershipError::InProgress(in_progress),
        )) => ConsensusError::ChangeInProgress(in_progress.to_string()),
        RaftError::APIError(error) => ConsensusError::Membership(error.to_string()),
        RaftError::Fatal(fatal) => ConsensusError::Fatal(fatal.to_string()),
    }
}

/// A route that hands one kind of Raft message to the local Raft. It refuses with 403 a message
/// whose sender, the node id in its vote, is not the machine on the other end of the connection.
fn raft_route<Message, Answer, Call, Fut>(
    path: &str,
    raft: &RaftHandle,
    sender: fn(&Message) -> NodeId,
    call: Call,
) -> Route
where
    Message: DeserializeOwned + Send + 'static,
    Answer: Serialize,
    Call: Fn(RaftHandle, Message) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Result<Answer, String>> + Send,
{
    let raft = raft.clone();
    Route::new(
        path,
        Access::MachineOnly,
        MESSAGE_LIMIT,
        move |caller, request| {
            let raft = raft.clone();
            let call = call.clone();
            async move {
                let message: Message = match read_json(request).await {
                    Ok(message) => message,
                    Err(refused) => return refused,
                };
                let named = sender(&message);
                if caller != (Caller::Machine { node: named }) {
                    return refusal(
                        StatusCode::FORBIDDEN,
                        &format!("the message names node {named} as its sender, not the caller"),
                    );
                }

                match call(raft, message).await {
                    Ok(answer) => json_response(StatusCode::OK, &answer),
                    Err(error) => refusal(StatusCode::SERVICE_UNAVAILABLE, &error),
                }
            }
        },
    )
}

/// Follows every change of the metrics. It keeps [`FirstReplication`] in step with the leader's
/// replication targets: a target gets a time when it first appears, and everything is forgotten
/// when the term changes or this machine is not the leader. It also keeps `last_contact` up to
/// date, so a contact openraft reports and clears again before anyone asks is not lost.
async fn track_metrics(
    raft: RaftHandle,
    first: Arc<Mutex<FirstReplication>>,
    last_contact: Arc<LastContact>,
) {
    let mut metrics = raft.metrics();
    loop {
        {
            let current = metrics.borrow_watched();
            remember_contact(&last_contact, &current);
            let mut first = first.lock().unwrap_or_else(PoisonError::into_inner);
            match (&current.replication, current.state.is_leader()) {
                (Some(replication), true) => {
                    if first.term != current.current_term {
                        first.term = current.current_term;
                        first.since.clear();
                    }

                    first.since.retain(|node, _| replication.contains_key(node));
                    for node in replication.keys() {
                        first
                            .since
                            .entry(*node)
                            .or_insert_with(tokio::time::Instant::now);
                    }
                }

                _ => first.since.clear(),
            }
        }

        if metrics.changed().await.is_err() {
            return;
        }
    }
}

/// Records in `last` the contact with the mainframe that `metrics` report, when it is newer, and
/// returns the most recent contact seen. On the leader, contact is the last time a majority of
/// the voters acknowledged it; on any other machine, the last time it accepted a message from
/// the leader. openraft reports each only where it applies and leaves the other empty, so the
/// newer of the two is the one that applies.
fn remember_contact(
    last: &LastContact,
    metrics: &RaftMetrics<TypeConfig>,
) -> Option<InstantOf<TypeConfig>> {
    let reported = metrics
        .last_quorum_acked
        .max(metrics.last_leader_contact)
        .map(SerdeInstant::into_inner);
    let mut last = last.lock().unwrap_or_else(PoisonError::into_inner);
    *last = (*last).max(reported);
    *last
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Creates a [`Client`] per target. Creating one does not connect.
struct Network {
    peers: Arc<Peers>,
}

impl RaftNetworkFactory<TypeConfig> for Network {
    type Network = Client;

    async fn new_client(&mut self, target: NodeId, node: &MachineInfo) -> Client {
        Client {
            peers: Arc::clone(&self.peers),
            to: Peer {
                node: target,
                address: node.address,
            },
        }
    }
}

/// Sends Raft messages to one member, addressed to its node id, so [`Peers`] delivers them only
/// to a machine whose certificate names that id.
struct Client {
    peers: Arc<Peers>,
    to: Peer,
}

impl RaftNetworkV2<TypeConfig> for Client {
    type SnapshotData = Vec<u8>;

    async fn append_entries(
        &mut self,
        rpc: AppendEntriesRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<AppendResult<TypeConfig>, RPCError<TypeConfig>> {
        // A request without entries is a heartbeat and keeps openraft's short limit, so a
        // machine that stopped answering is noticed quickly.
        let limit = if rpc.entries.is_empty() {
            option.soft_ttl()
        } else {
            ENTRIES_TIMEOUT
        };

        let result: StreamAppendResult<TypeConfig> = self
            .peers
            .post(&self.to, APPEND_PATH, &rpc, limit)
            .await
            .map_err(|error| rpc_error(&error))?;
        Ok(result.map_err(Into::into))
    }

    async fn vote(
        &mut self,
        rpc: VoteRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<VoteResponse<TypeConfig>, RPCError<TypeConfig>> {
        self.peers
            .post(&self.to, VOTE_PATH, &rpc, option.soft_ttl())
            .await
            .map_err(|error| rpc_error(&error))
    }

    async fn pre_vote(
        &mut self,
        rpc: VoteRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<VoteResponse<TypeConfig>, RPCError<TypeConfig>> {
        self.peers
            .post(&self.to, PRE_VOTE_PATH, &rpc, option.soft_ttl())
            .await
            .map_err(|error| rpc_error(&error))
    }

    async fn full_snapshot(
        &mut self,
        vote: VoteOf<TypeConfig>,
        snapshot: SnapshotOf<TypeConfig, Vec<u8>>,
        cancel: impl Future<Output = ReplicationClosed> + Send + 'static,
        option: RPCOption,
    ) -> Result<SnapshotResponse<TypeConfig>, StreamingError<TypeConfig>> {
        let message = SnapshotMessage {
            vote,
            meta: snapshot.meta,
            data: STANDARD.encode(&snapshot.snapshot),
        };
        tokio::select! {
            result = self.peers.post(&self.to, SNAPSHOT_PATH, &message, option.soft_ttl()) => {
                result.map_err(|error| StreamingError::from(rpc_error(&error)))
            }
            closed = cancel => Err(StreamingError::Closed(closed)),
        }
    }
}

/// A connection failure tells openraft to back off; anything else is a transient network error.
fn rpc_error(error: &TransportError) -> RPCError<TypeConfig> {
    match error {
        TransportError::Unreachable { .. } | TransportError::WrongMachine { .. } => {
            RPCError::Unreachable(Unreachable::new(error))
        }

        _ => RPCError::Network(NetworkError::new(error)),
    }
}
