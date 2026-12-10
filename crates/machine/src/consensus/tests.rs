//! The network client openraft uses, against a stand-in `ConsensusService`.

use std::sync::Arc;
use std::time::Duration;

use big_iron_identity::{Authority, Identity, PendingIdentity, Role};
use big_iron_mainframe::{State, TypeConfig};
use big_iron_proto::connect::bigiron::v1::ConsensusService;
use big_iron_proto::generated::bigiron::v1 as proto;
use connectrpc::{Encodable, RequestContext, Response, ServiceRequest, ServiceResult};
use openraft::errors::{ReplicationClosed, StreamingError};
use openraft::network::RPCOption;
use openraft::type_config::alias::VoteOf;
use openraft::{RaftNetworkV2, Snapshot, SnapshotMeta, StoredMembership};
use tokio::sync::{Mutex, oneshot};

use super::{Client, METHODS};
use crate::transport::{BoundListener, Peer, Peers, RouteTable, Services};

fn issue_identity(authority: &Authority, node: u64) -> Identity {
    let pending = PendingIdentity::generate().expect("key");
    let issued = authority
        .issue(&pending.public_key(), &Role::Machine { node })
        .expect("certificate");
    let certificate = authority.certificate().clone();
    let fingerprint = certificate.fingerprint();
    pending
        .complete(issued, certificate, &fingerprint)
        .expect("identity")
}

/// Tells its receiver when it is dropped.
struct DropSignal(Option<oneshot::Sender<()>>);

impl Drop for DropSignal {
    fn drop(&mut self) {
        // No receiver left means the test stopped waiting, which it reports itself.
        if let Some(signal) = self.0.take() {
            signal.send(()).unwrap_or(());
        }
    }
}

/// A stand-in whose `InstallSnapshot` reports that it started and then never finishes, and
/// reports again when its future is dropped. The other methods answer at once.
struct Stalling {
    entered: Mutex<Option<oneshot::Sender<()>>>,
    dropped: Mutex<Option<oneshot::Sender<()>>>,
}

impl ConsensusService for Stalling {
    async fn append_entries<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, proto::AppendEntriesRequest>,
    ) -> ServiceResult<impl Encodable<proto::AppendEntriesResponse> + Send + use<'a>> {
        Response::ok(proto::AppendEntriesResponse::default())
    }

    async fn vote<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, proto::VoteRequest>,
    ) -> ServiceResult<impl Encodable<proto::VoteResponse> + Send + use<'a>> {
        Response::ok(proto::VoteResponse::default())
    }

    async fn pre_vote<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, proto::PreVoteRequest>,
    ) -> ServiceResult<impl Encodable<proto::PreVoteResponse> + Send + use<'a>> {
        Response::ok(proto::PreVoteResponse::default())
    }

    async fn install_snapshot<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, proto::InstallSnapshotRequest>,
    ) -> ServiceResult<impl Encodable<proto::InstallSnapshotResponse> + Send + use<'a>> {
        let _dropped = DropSignal(self.dropped.lock().await.take());
        if let Some(entered) = self.entered.lock().await.take() {
            entered
                .send(())
                .expect("the test waits for the snapshot to start");
        }

        std::future::pending::<()>().await;
        Response::ok(proto::InstallSnapshotResponse::default())
    }

    async fn propose<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, proto::ProposeRequest>,
    ) -> ServiceResult<impl Encodable<proto::ProposeResponse> + Send + use<'a>> {
        Response::ok(proto::ProposeResponse::default())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_closed_by_openraft_is_cancelled_on_the_other_machine() {
    let authority = Authority::create().expect("authority");
    let (entered_tx, entered_rx) = oneshot::channel();
    let (dropped_tx, dropped_rx) = oneshot::channel();
    let stalling = Arc::new(Stalling {
        entered: Mutex::new(Some(entered_tx)),
        dropped: Mutex::new(Some(dropped_tx)),
    });
    let bound = BoundListener::bind("127.0.0.1:0".parse().expect("address"))
        .await
        .expect("bind");
    let address = bound.address();
    let table = RouteTable {
        routes: Vec::new(),
        services: Services::new().add(stalling, &METHODS),
    };
    let listener = bound
        .serve(&issue_identity(&authority, 1), table)
        .expect("serve");

    let mut client = Client {
        peers: Arc::new(Peers::new(&issue_identity(&authority, 2)).expect("peers")),
        to: Peer { node: 1, address },
    };
    let snapshot = Snapshot {
        meta: SnapshotMeta {
            last_log_id: None,
            last_membership: StoredMembership::default(),
        },
        snapshot: Arc::new(State::default()),
    };
    // openraft closes the replication once the other machine is installing the snapshot.
    let cancel = async move {
        entered_rx
            .await
            .expect("the stand-in signals when the snapshot starts");
        ReplicationClosed::new("the test closed the replication")
    };
    let sent = client
        .full_snapshot(
            VoteOf::<TypeConfig>::new(1, 2),
            snapshot,
            cancel,
            RPCOption::new(Duration::from_secs(60)),
        )
        .await;
    assert!(matches!(sent, Err(StreamingError::Closed(_))), "{sent:?}");

    tokio::time::timeout(Duration::from_secs(5), dropped_rx)
        .await
        .expect("the snapshot was not cancelled on the other machine")
        .expect("the stand-in went away");

    listener.stop().await;
}
