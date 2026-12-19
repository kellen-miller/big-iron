use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use big_iron_identity::{Authority, JoinCode, KeyDigest, PendingIdentity};
use futures::stream;
use openraft::errors::{RPCError, ReplicationClosed, StreamingError};
use openraft::network::RPCOption;
use openraft::raft::{
    AppendEntriesRequest, AppendResult, SnapshotResponse, VoteRequest, VoteResponse,
};
use openraft::storage::RaftStateMachine;
use openraft::type_config::alias::{EntryOf, SnapshotOf, VoteOf};
use openraft::vote::leader_id_adv::LeaderId;
use openraft::{
    Config, Entry, EntryPayload, LogId, Membership, OptionalSend, Raft, RaftNetworkFactory,
    RaftNetworkV2, RaftSnapshotBuilder,
};
use tokio::sync::watch;

use super::{LogStore, StateMachine, TypeConfig};
use crate::app::{AppName, Component};
use crate::placement;
use crate::state::{
    AppCommand, Claim, Command, MachineCommand, MachineInfo, MachineStatus, NodeId, OperatorGrant,
    Outcome, State,
};
use crate::wire::encode_state;

const NODE: NodeId = 1;
/// Seconds since the Unix epoch at which commissions are issued.
const NOW: u64 = 1_800_000_000;

fn info() -> MachineInfo {
    MachineInfo {
        name: "solo".to_owned(),
        address: "192.0.2.1:7443".parse().expect("address"),
        arch: "aarch64".to_owned(),
    }
}

fn key() -> KeyDigest {
    PendingIdentity::generate()
        .expect("key")
        .public_key()
        .digest()
}

fn found(authority: Authority, operator: KeyDigest) -> Command {
    Command::Found {
        authority,
        founder: NODE,
        info: info(),
        operator: OperatorGrant {
            name: "ada".to_owned(),
            key: operator,
        },
    }
}

fn commission(code: JoinCode) -> Command {
    Command::Machine(MachineCommand::Commission {
        code,
        issued_at: NOW,
        expires_at: NOW + 900,
    })
}

/// A network factory for a group of one, which has no peers to reach.
struct NoPeers;

/// A connection to a peer, which a group of one never makes.
enum NoPeer {}

impl RaftNetworkFactory<TypeConfig> for NoPeers {
    type Network = NoPeer;

    async fn new_client(&mut self, target: NodeId, _node: &MachineInfo) -> NoPeer {
        panic!("a group of one has no peer to reach, but was asked for node {target}")
    }
}

impl RaftNetworkV2<TypeConfig> for NoPeer {
    type SnapshotData = Arc<State>;

    async fn append_entries(
        &mut self,
        _rpc: AppendEntriesRequest<TypeConfig>,
        _option: RPCOption,
    ) -> Result<AppendResult<TypeConfig>, RPCError<TypeConfig>> {
        match *self {}
    }

    async fn vote(
        &mut self,
        _rpc: VoteRequest<TypeConfig>,
        _option: RPCOption,
    ) -> Result<VoteResponse<TypeConfig>, RPCError<TypeConfig>> {
        match *self {}
    }

    async fn full_snapshot(
        &mut self,
        _vote: VoteOf<TypeConfig>,
        _snapshot: SnapshotOf<TypeConfig, Arc<State>>,
        _cancel: impl Future<Output = ReplicationClosed> + OptionalSend + 'static,
        _option: RPCOption,
    ) -> Result<SnapshotResponse<TypeConfig>, StreamingError<TypeConfig>> {
        match *self {}
    }
}

/// A raft of one initialized member, [`NODE`], with no peers, and the receiver of the state it
/// publishes.
async fn single_node_raft() -> (Raft<TypeConfig, StateMachine>, watch::Receiver<Arc<State>>) {
    let (state_machine, published) = StateMachine::new();
    let config = Arc::new(Config::default().validate().expect("config"));
    let raft = Raft::new(NODE, config, NoPeers, LogStore::default(), state_machine)
        .await
        .expect("raft");
    raft.initialize(BTreeMap::from([(NODE, info())]))
        .await
        .expect("initialize");
    (raft, published)
}

#[tokio::test]
async fn a_single_node_raft_applies_writes_and_publishes_the_state() {
    let (raft, mut published) = single_node_raft().await;

    let authority = Authority::create().expect("authority");
    let code = key().code();
    let founded = raft
        .client_write(found(authority.clone(), key()))
        .await
        .expect("write found");
    let commissioned = raft
        .client_write(commission(code))
        .await
        .expect("write commission");
    assert_eq!(founded.data, Outcome::Applied);
    assert_eq!(commissioned.data, Outcome::Applied);

    let state = tokio::time::timeout(
        Duration::from_secs(5),
        published.wait_for(|state| state.commission(&code) == Some(NOW + 900)),
    )
    .await
    .expect("published in time")
    .expect("state machine alive")
    .clone();
    assert_eq!(
        state.authority().map(Authority::certificate),
        Some(authority.certificate())
    );
    assert_eq!(
        state.machine(NODE).map(|record| record.status),
        Some(MachineStatus::Up)
    );
    assert_eq!(state.voters(), &[NODE].into());
    assert_eq!(state.replaced_voters(), None);

    raft.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_deployed_app_is_placed_through_raft_and_cleared_when_its_machine_goes_down() {
    let (raft, mut published) = single_node_raft().await;
    let app: AppName = "hello".parse().expect("app name");

    let founded = raft
        .client_write(found(Authority::create().expect("authority"), key()))
        .await
        .expect("write found");
    let deployed = raft
        .client_write(Command::App(AppCommand::Deploy {
            name: app.clone(),
            port: 8080,
            component: Component::new(b"wasm".to_vec()),
        }))
        .await
        .expect("write deploy");
    assert_eq!(founded.data, Outcome::Applied);
    assert_eq!(deployed.data, Outcome::Applied);

    let state = published.borrow_and_update().clone();
    let decided = placement::decide(&state);
    assert_eq!(decided.len(), 1);
    for command in decided {
        let placed = raft.client_write(command).await.expect("write placement");
        assert_eq!(placed.data, Outcome::Applied);
    }

    let placed = published.borrow_and_update().clone();
    assert_eq!(placed.placement(&app).map(|placed| placed.node), Some(NODE));
    assert!(placement::decide(&placed).is_empty());

    let marked = raft
        .client_write(Command::Machine(MachineCommand::MarkDown { node: NODE }))
        .await
        .expect("write mark down");
    assert_eq!(marked.data, Outcome::Applied);
    let cleared = published.borrow_and_update().clone();
    assert_eq!(cleared.placement(&app), None);
    assert!(cleared.app(&app).is_some());

    raft.shutdown().await.expect("shutdown");
}

fn entry(
    index: u64,
    payload: EntryPayload<Command, Membership<NodeId, MachineInfo>>,
) -> EntryOf<TypeConfig> {
    Entry {
        log_id: LogId::new(
            LeaderId {
                term: 1,
                node_id: NODE,
            },
            index,
        ),
        payload,
    }
}

#[tokio::test]
async fn a_snapshot_installs_into_a_fresh_state_machine_as_an_equal_state() {
    let authority = Authority::create().expect("authority");
    let operator = key();
    let waiting = key().code();
    let joiner = key();
    let entries = vec![
        entry(
            0,
            EntryPayload::Membership(Membership::from(BTreeMap::from([(NODE, info())]))),
        ),
        entry(1, EntryPayload::Blank),
        entry(2, EntryPayload::Normal(found(authority, operator))),
        entry(3, EntryPayload::Normal(commission(waiting))),
        entry(4, EntryPayload::Normal(commission(joiner.code()))),
        entry(
            5,
            EntryPayload::Normal(Command::Machine(MachineCommand::Admit {
                key: joiner,
                node: 2,
                info: info(),
                now: NOW,
            })),
        ),
    ];
    let (mut source, source_state) = StateMachine::new();
    source
        .apply(stream::iter(
            entries.into_iter().map(|entry| Ok((entry, None))),
        ))
        .await
        .expect("apply");

    let snapshot = source.build_snapshot().await.expect("snapshot");
    let (mut fresh, mut fresh_state) = StateMachine::new();
    fresh
        .install_snapshot(&snapshot.meta, Arc::clone(&snapshot.snapshot))
        .await
        .expect("install");

    assert!(fresh_state.has_changed().expect("state machine alive"));
    let installed = fresh_state.borrow_and_update().clone();
    let original: Arc<State> = source_state.borrow().clone();
    assert!(encode_state(&installed) == encode_state(&original));
    assert_eq!(installed.voters(), &[NODE].into());
    assert!(installed.authority().is_some());
    assert_eq!(installed.commission(&waiting), Some(NOW + 900));
    assert_eq!(
        installed.admission(&operator),
        Some(&Claim::Operator {
            name: "ada".to_owned()
        })
    );
    assert_eq!(
        installed.admission(&joiner),
        Some(&Claim::Machine {
            node: 2,
            info: info()
        })
    );

    let (applied, membership) = fresh.applied_state().await.expect("applied state");
    assert_eq!(applied, snapshot.meta.last_log_id);
    assert_eq!(membership, snapshot.meta.last_membership);
    let current = fresh
        .get_current_snapshot()
        .await
        .expect("current snapshot")
        .expect("a snapshot");
    assert_eq!(current.meta, snapshot.meta);
}
