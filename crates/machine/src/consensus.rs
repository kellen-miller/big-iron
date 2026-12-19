//! Raft consensus over the transport. Every Raft message travels as a call of the gRPC
//! `ConsensusService` through [`Peers`], so it reaches only the machine whose certificate names
//! the target node id, and each receiving method checks that the sender named in the message is
//! the caller. Messages convert with [`RaftMessage`] and are never formatted or logged: an entry
//! can carry the authority's private key.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use big_iron_mainframe::{
    COMPONENT_LIMIT, Command, LogStore, MachineCommand, MachineInfo, NodeId, Observation, Outcome,
    RaftMessage, SERVE_LEASE, State, StateMachine, TypeConfig, WireError,
};
use big_iron_proto::connect::bigiron::v1::{
    CONSENSUS_SERVICE_APPEND_ENTRIES_SPEC, CONSENSUS_SERVICE_INSTALL_SNAPSHOT_SPEC,
    CONSENSUS_SERVICE_PRE_VOTE_SPEC, CONSENSUS_SERVICE_PROPOSE_SPEC, CONSENSUS_SERVICE_VOTE_SPEC,
    ConsensusService,
};
use big_iron_proto::generated::bigiron::v1 as proto;
use connectrpc::client::CallOptions;
use connectrpc::{
    ConnectError, Encodable, ErrorCode, RequestContext, Response, ServiceRequest, ServiceResult,
};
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
use openraft::type_config::alias::{InstantOf, SnapshotOf, VoteOf};
use openraft::vote::RaftLeaderId as _;
use openraft::{
    ChangeMembers, Config, Instant as _, RaftMetrics, RaftNetworkFactory, RaftNetworkV2,
};
use proto::__buffa::oneof::propose_response;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::transport::{
    Access, Caller, DEFAULT_MESSAGE_LIMIT, GrpcMethod, Peer, Peers, Services, TransportError,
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
/// The largest `AppendEntries` or `InstallSnapshot` message: one can carry a whole snapshot, or
/// a batch of at most [`ENTRIES_PER_MESSAGE`] commands with an app each.
const MESSAGE_LIMIT: usize = 256 * 1024 * 1024;
/// The largest `Propose` message: one command, which carries at most one app's component.
const PROPOSE_LIMIT: usize = COMPONENT_LIMIT + 1024 * 1024;
/// The most entries in one `AppendEntries`. openraft counts entries, not bytes, and its default of
/// 300 would let a batch of large apps outgrow [`MESSAGE_LIMIT`]; the other machine would then
/// refuse it every time and the same batch would be retried forever.
const ENTRIES_PER_MESSAGE: u64 = 8;

const _: () = assert!(
    ENTRIES_PER_MESSAGE * PROPOSE_LIMIT as u64 <= MESSAGE_LIMIT as u64,
    "a full batch of entries must fit in one message"
);

/// How long [`Consensus::propose_through_leader`] keeps looking for a leader that accepts.
const RELAY_PATIENCE: Duration = Duration::from_secs(10);
/// The pause between two attempts to reach a leader.
const RELAY_PAUSE: Duration = Duration::from_millis(200);

/// The methods of `ConsensusService`, all for machines only.
const METHODS: [GrpcMethod; 5] = [
    GrpcMethod::new(
        CONSENSUS_SERVICE_APPEND_ENTRIES_SPEC.procedure,
        Access::MachineOnly,
        MESSAGE_LIMIT,
    ),
    GrpcMethod::new(
        CONSENSUS_SERVICE_VOTE_SPEC.procedure,
        Access::MachineOnly,
        DEFAULT_MESSAGE_LIMIT,
    ),
    GrpcMethod::new(
        CONSENSUS_SERVICE_PRE_VOTE_SPEC.procedure,
        Access::MachineOnly,
        DEFAULT_MESSAGE_LIMIT,
    ),
    GrpcMethod::new(
        CONSENSUS_SERVICE_INSTALL_SNAPSHOT_SPEC.procedure,
        Access::MachineOnly,
        MESSAGE_LIMIT,
    ),
    GrpcMethod::new(
        CONSENSUS_SERVICE_PROPOSE_SPEC.procedure,
        Access::MachineOnly,
        PROPOSE_LIMIT,
    ),
];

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
    Relay(ConnectError),
    #[error("the leader's answer does not convert: {0}")]
    BadAnswer(String),
    /// openraft stopped; the machine must stop too.
    #[error("consensus stopped: {0}")]
    Fatal(String),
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
            max_payload_entries: ENTRIES_PER_MESSAGE,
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
    /// leader's `Propose` method. With no known leader, when the machine called answers that it
    /// is not the leader, or when it is unavailable, it tries again for up to 10 seconds.
    ///
    /// # Errors
    ///
    /// `NoLeader` when no leader accepted the command in time; `Relay` when the leader refused it
    /// for another reason; `BadAnswer` when its answer does not convert; `Fatal` when openraft
    /// stopped.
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
        let request = proto::ProposeRequest {
            command: proto::Command::from(command.clone()).into(),
            ..Default::default()
        };
        let answer = self
            .peers
            .consensus(leader)
            .propose_with_options(request, call_options(remaining, PROPOSE_LIMIT))
            .await;
        match answer.map(|answer| answer.into_owned().result) {
            Ok(Some(propose_response::Result::Outcome(outcome))) => Attempt::Answered(
                Outcome::try_from(*outcome)
                    .map_err(|error| ConsensusError::BadAnswer(error.to_string())),
            ),

            Ok(Some(propose_response::Result::NotLeader(_))) => {
                Attempt::Retry(format!("node {} is not the leader", leader.node))
            }

            Ok(None) => Attempt::Answered(Err(ConsensusError::BadAnswer(
                "it holds neither an outcome nor not_leader".to_owned(),
            ))),

            // The patience ran out while waiting, which the check in the caller reports.
            Err(error)
                if matches!(
                    error.code,
                    ErrorCode::Unavailable | ErrorCode::DeadlineExceeded
                ) =>
            {
                Attempt::Retry(error.to_string())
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

    /// The term this machine is in. A machine that becomes leader does so in a new term.
    #[must_use]
    pub(crate) fn term(&self) -> u64 {
        self.raft.metrics().borrow_watched().current_term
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

    /// The `ConsensusService` other machines call, with every method listed for machines only:
    /// the Raft messages, and `Propose`, which proposes on this machine and never relays further.
    #[must_use]
    pub fn services(&self) -> Services {
        let service = Arc::new(RaftService {
            raft: self.raft.clone(),
        });
        Services::new().add(service, &METHODS)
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

    /// Stops Raft on this machine. Takes `&self` because the routes and services share the
    /// consensus; every call after the first changes nothing.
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

/// The `ConsensusService` this machine serves: each message goes to its Raft. A Raft message
/// whose sender, the node id in its vote, is not the machine on the other end of the connection
/// is refused with `PermissionDenied`.
struct RaftService {
    raft: RaftHandle,
}

impl ConsensusService for RaftService {
    async fn append_entries<'a>(
        &'a self,
        ctx: RequestContext,
        request: ServiceRequest<'_, proto::AppendEntriesRequest>,
    ) -> ServiceResult<impl Encodable<proto::AppendEntriesResponse> + Send + use<'a>> {
        let (caller, rpc) = receive("AppendEntries", &ctx, || {
            AppendEntriesRequest::from_message(request.to_owned_message())
        })?;
        sent_by(caller, *rpc.vote.leader_id().node_id())?;
        let result = self.raft.append_entries(rpc).await.map_err(unavailable)?;
        let result: StreamAppendResult<TypeConfig> = result.map_err(Into::into);
        Response::ok(result.into_message())
    }

    async fn vote<'a>(
        &'a self,
        ctx: RequestContext,
        request: ServiceRequest<'_, proto::VoteRequest>,
    ) -> ServiceResult<impl Encodable<proto::VoteResponse> + Send + use<'a>> {
        // An absent candidacy reads as an empty one, which does not convert: it has no vote.
        let (caller, rpc) = receive("Vote", &ctx, || {
            let candidacy = request.to_owned_message().candidacy.into_option();
            VoteRequest::from_message(candidacy.unwrap_or_default())
        })?;
        sent_by(caller, *rpc.vote.leader_id().node_id())?;
        let ballot = self.raft.vote(rpc).await.map_err(unavailable)?;
        Response::ok(proto::VoteResponse {
            ballot: ballot.into_message().into(),
            ..Default::default()
        })
    }

    async fn pre_vote<'a>(
        &'a self,
        ctx: RequestContext,
        request: ServiceRequest<'_, proto::PreVoteRequest>,
    ) -> ServiceResult<impl Encodable<proto::PreVoteResponse> + Send + use<'a>> {
        let (caller, rpc) = receive("PreVote", &ctx, || {
            let candidacy = request.to_owned_message().candidacy.into_option();
            VoteRequest::from_message(candidacy.unwrap_or_default())
        })?;
        sent_by(caller, *rpc.vote.leader_id().node_id())?;
        let ballot = self.raft.pre_vote(rpc).await.map_err(unavailable)?;
        Response::ok(proto::PreVoteResponse {
            ballot: ballot.into_message().into(),
            ..Default::default()
        })
    }

    async fn install_snapshot<'a>(
        &'a self,
        ctx: RequestContext,
        request: ServiceRequest<'_, proto::InstallSnapshotRequest>,
    ) -> ServiceResult<impl Encodable<proto::InstallSnapshotResponse> + Send + use<'a>> {
        let (caller, (vote, snapshot)) = receive("InstallSnapshot", &ctx, || {
            <(VoteOf<TypeConfig>, SnapshotOf<TypeConfig, Arc<State>>)>::from_message(
                request.to_owned_message(),
            )
        })?;
        sent_by(caller, *vote.leader_id().node_id())?;
        let answer = self
            .raft
            .install_full_snapshot(vote, snapshot)
            .await
            .map_err(unavailable)?;
        Response::ok(answer.into_message())
    }

    async fn propose<'a>(
        &'a self,
        ctx: RequestContext,
        request: ServiceRequest<'_, proto::ProposeRequest>,
    ) -> ServiceResult<impl Encodable<proto::ProposeResponse> + Send + use<'a>> {
        // An absent command reads as an empty one, which does not convert: it has no kind.
        let (caller, command) = receive("Propose", &ctx, || {
            let command = request.to_owned_message().command.into_option();
            Command::try_from(command.unwrap_or_default())
        })?;
        may_propose(caller, &command)?;
        let result = match write(&self.raft, command).await {
            Ok(outcome) => propose_response::Result::from(proto::Outcome::from(outcome)),
            Err(ConsensusError::NotLeader { leader }) => {
                propose_response::Result::from(proto::NotLeader {
                    leader,
                    ..Default::default()
                })
            }

            Err(error) => return Err(unavailable(error)),
        };
        Response::ok(proto::ProposeResponse {
            result: Some(result),
            ..Default::default()
        })
    }
}

/// Reads a message of `method` from the machine calling: the caller from what the gate put in
/// the request, then the message `convert` reads. A message that does not convert is logged with
/// the method and the sender's node id, never with the message, and refused with
/// `InvalidArgument`.
fn receive<T>(
    method: &'static str,
    ctx: &RequestContext,
    convert: impl FnOnce() -> Result<T, WireError>,
) -> Result<(NodeId, T), ConnectError> {
    let Some(Caller::Machine { node: caller }) = ctx.extensions().get::<Caller>() else {
        return Err(ConnectError::permission_denied(
            "only a machine may send consensus messages",
        ));
    };
    match convert() {
        Ok(message) => Ok((*caller, message)),
        Err(error) => {
            tracing::error!(method, sender = caller, %error, "a consensus message does not convert");
            Err(ConnectError::invalid_argument(format!(
                "the message does not convert: {error}"
            )))
        }
    }
}

/// Refuses a Raft message whose named sender is not the caller.
fn sent_by(caller: NodeId, named: NodeId) -> Result<(), ConnectError> {
    if named == caller {
        Ok(())
    } else {
        Err(ConnectError::permission_denied(format!(
            "the message names node {named} as its sender, not the caller"
        )))
    }
}

/// Refuses a command that ends a machine, proposed by a machine that may not: a machine proposes
/// `FinishDrain` for its own drain alone, and `MarkDown` is the leader's, which proposes it on
/// itself and never through `Propose`.
fn may_propose(caller: NodeId, command: &Command) -> Result<(), ConnectError> {
    match command {
        Command::Machine(MachineCommand::FinishDrain { node }) if *node != caller => {
            Err(ConnectError::permission_denied(format!(
                "a machine may finish only its own drain, not that of node {node}"
            )))
        }

        Command::Machine(MachineCommand::MarkDown { .. }) => Err(ConnectError::permission_denied(
            "only the leader marks a machine down",
        )),
        _ => Ok(()),
    }
}

/// The answer when this machine's Raft could not handle a message.
fn unavailable(error: impl std::fmt::Display) -> ConnectError {
    ConnectError::unavailable(error.to_string())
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
    type SnapshotData = Arc<State>;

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

        let client = self.peers.consensus(&self.to);
        let call = client
            .append_entries_with_options(rpc.into_message(), call_options(limit, MESSAGE_LIMIT));
        let answer = answered(limit, call).await?.into_owned();
        let result = StreamAppendResult::<TypeConfig>::from_message(answer)
            .map_err(|error| RPCError::Network(NetworkError::new(&error)))?;
        Ok(result.map_err(Into::into))
    }

    async fn vote(
        &mut self,
        rpc: VoteRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<VoteResponse<TypeConfig>, RPCError<TypeConfig>> {
        let limit = option.soft_ttl();
        let request = proto::VoteRequest {
            candidacy: rpc.into_message().into(),
            ..Default::default()
        };
        let client = self.peers.consensus(&self.to);
        let call = client.vote_with_options(request, call_options(limit, DEFAULT_MESSAGE_LIMIT));
        // An absent ballot reads as an empty one, which does not convert: it has no vote.
        let ballot = answered(limit, call).await?.into_owned().ballot;
        VoteResponse::from_message(ballot.into_option().unwrap_or_default())
            .map_err(|error| RPCError::Network(NetworkError::new(&error)))
    }

    async fn pre_vote(
        &mut self,
        rpc: VoteRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<VoteResponse<TypeConfig>, RPCError<TypeConfig>> {
        let limit = option.soft_ttl();
        let request = proto::PreVoteRequest {
            candidacy: rpc.into_message().into(),
            ..Default::default()
        };
        let client = self.peers.consensus(&self.to);
        let call =
            client.pre_vote_with_options(request, call_options(limit, DEFAULT_MESSAGE_LIMIT));
        let ballot = answered(limit, call).await?.into_owned().ballot;
        VoteResponse::from_message(ballot.into_option().unwrap_or_default())
            .map_err(|error| RPCError::Network(NetworkError::new(&error)))
    }

    /// Sends the whole snapshot in one call. When openraft closes the replication, `cancel`
    /// resolves and dropping the call cancels it on the other machine too.
    async fn full_snapshot(
        &mut self,
        vote: VoteOf<TypeConfig>,
        snapshot: SnapshotOf<TypeConfig, Arc<State>>,
        cancel: impl Future<Output = ReplicationClosed> + Send + 'static,
        option: RPCOption,
    ) -> Result<SnapshotResponse<TypeConfig>, StreamingError<TypeConfig>> {
        let limit = option.soft_ttl();
        let client = self.peers.consensus(&self.to);
        let call = client.install_snapshot_with_options(
            (vote, snapshot).into_message(),
            call_options(limit, MESSAGE_LIMIT),
        );
        tokio::select! {
            answer = answered(limit, call) => {
                SnapshotResponse::from_message(answer?.into_owned())
                    .map_err(|error| RPCError::Network(NetworkError::new(&error)).into())
            }
            closed = cancel => Err(StreamingError::Closed(closed)),
        }
    }
}

/// The options of a call to another machine: `limit` for the whole call, which the other
/// machine also stops at, and the largest answer the method's route accepts as a request.
pub(crate) fn call_options(limit: Duration, answer_limit: usize) -> CallOptions {
    CallOptions::default()
        .with_timeout(limit)
        .with_max_message_size(answer_limit)
}

/// Awaits `call` for at most `limit`. A failure to reach the machine named, which the connector
/// reports as a [`TransportError`], tells openraft to back off; any other failure, a time limit
/// or a refusal from the other machine among them, is a transient network error. A refusal
/// because the message is too large or does not convert is a bug that retrying cannot fix, so it
/// is logged where it can be seen.
async fn answered<T>(
    limit: Duration,
    call: impl Future<Output = Result<T, ConnectError>>,
) -> Result<T, RPCError<TypeConfig>> {
    match tokio::time::timeout(limit, call).await {
        Ok(Ok(answer)) => Ok(answer),
        Ok(Err(error))
            if error
                .source_arc()
                .is_some_and(|source| source.downcast_ref::<TransportError>().is_some()) =>
        {
            Err(RPCError::Unreachable(Unreachable::new(&error)))
        }

        Ok(Err(error)) => {
            if matches!(
                error.code,
                ErrorCode::ResourceExhausted | ErrorCode::InvalidArgument
            ) {
                tracing::warn!(
                    code = ?error.code,
                    message = error.message.as_deref().unwrap_or_default(),
                    "the other machine refused a consensus message"
                );
            }

            Err(RPCError::Network(NetworkError::new(&error)))
        }

        Err(elapsed) => Err(RPCError::Network(NetworkError::new(&elapsed))),
    }
}

#[cfg(test)]
mod tests;
