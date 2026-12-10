//! The openraft messages to and from their protobuf messages. An entry can carry the authority's
//! private key, so these tests compare encoded bytes with `==` and never format a message.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use big_iron_identity::{Authority, KeyDigest, PendingIdentity};
use big_iron_proto::generated::bigiron::v1 as proto;
use buffa::Message as _;
use futures::stream;
use openraft::raft::{
    AppendEntriesRequest, SnapshotResponse, StreamAppendError, StreamAppendResult, VoteRequest,
    VoteResponse,
};
use openraft::storage::RaftStateMachine as _;
use openraft::type_config::alias::{
    EntryOf, LogIdOf, MembershipOf, SnapshotMetaOf, SnapshotOf, StoredMembershipOf, VoteOf,
};
use openraft::vote::leader_id_adv::LeaderId;
use openraft::{
    Entry, EntryPayload, LogId, Membership, RaftSnapshotBuilder as _, Snapshot, SnapshotMeta,
    StoredMembership, Vote,
};

use super::RaftMessage;
use crate::app::{AppName, Component};
use crate::raft::{StateMachine, TypeConfig};
use crate::state::{Command, MachineInfo, NodeId, OperatorGrant, Outcome, State};
use crate::wire::{WireError, WireFault, encode_state};

const FOUNDER: NodeId = 1;
/// Seconds since the Unix epoch at which the commands happen.
const NOW: u64 = 1_800_000_000;

/// The value's message as bytes.
fn encoded<T>(value: T) -> Vec<u8>
where
    T: RaftMessage,
    T::Message: buffa::Message,
{
    value.into_message().encode_to_vec()
}

/// Domain to message, through encoded bytes, and back to domain; returns what came back after
/// checking that it encodes to the same bytes.
fn round_trip<T>(value: T) -> T
where
    T: RaftMessage + Clone,
    T::Message: buffa::Message,
{
    let bytes = encoded(value);
    let message = T::Message::decode_from_slice(&bytes).expect("decode");
    let back = T::from_message(message).expect("from the message");
    assert!(
        encoded(back.clone()) == bytes,
        "the value read back encodes differently"
    );
    back
}

/// Checks that `result` failed in `field`, and that its text names the field. Returns the fault.
fn refused<T>(result: Result<T, WireError>, field: &str) -> WireFault {
    let Some(error) = result.err() else {
        panic!("{field}: converted, expected a refusal");
    };
    assert_eq!(error.field, field, "{error}");
    assert!(error.to_string().contains(field), "{error}");
    error.fault
}

fn vote(term: u64, node_id: NodeId, committed: bool) -> VoteOf<TypeConfig> {
    Vote {
        leader_id: LeaderId { term, node_id },
        committed,
    }
}

fn log_id(term: u64, node_id: NodeId, index: u64) -> LogIdOf<TypeConfig> {
    LogId::new(LeaderId { term, node_id }, index)
}

fn info(node: NodeId) -> MachineInfo {
    MachineInfo {
        name: format!("machine-{node}"),
        address: format!("192.0.2.{node}:7443").parse().expect("address"),
        arch: "aarch64".to_owned(),
    }
}

fn membership(configs: &[&[NodeId]], nodes: &[NodeId]) -> MembershipOf<TypeConfig> {
    Membership::new(
        configs
            .iter()
            .map(|config| config.iter().copied().collect())
            .collect(),
        nodes
            .iter()
            .map(|node| (*node, info(*node)))
            .collect::<BTreeMap<_, _>>(),
    )
    .expect("membership")
}

fn key() -> KeyDigest {
    PendingIdentity::generate()
        .expect("key")
        .public_key()
        .digest()
}

fn found(authority: &Authority) -> Command {
    Command::Found {
        authority: authority.clone(),
        founder: FOUNDER,
        info: info(FOUNDER),
        operator: OperatorGrant {
            name: "ada".to_owned(),
            key: key(),
        },
    }
}

fn entry(
    index: u64,
    payload: EntryPayload<Command, MembershipOf<TypeConfig>>,
) -> EntryOf<TypeConfig> {
    Entry {
        log_id: log_id(1, FOUNDER, index),
        payload,
    }
}

#[test]
fn a_vote_committed_or_not_converts_both_ways() {
    for committed in [false, true] {
        let value = vote(7, 3, committed);
        assert_eq!(round_trip(value), value);
    }

    assert!(encoded(vote(7, 3, false)) != encoded(vote(7, 3, true)));
    assert_eq!(round_trip(vote(0, 0, false)), vote(0, 0, false));
}

#[test]
fn a_log_id_converts_both_ways() {
    for value in [
        log_id(0, 0, 0),
        log_id(4, 2, 99),
        log_id(u64::MAX, 9, u64::MAX),
    ] {
        assert_eq!(round_trip(value), value);
    }
}

#[test]
fn a_membership_keeps_its_configurations_in_order_and_every_node() {
    let one = membership(&[&[1, 2, 3]], &[1, 2, 3]);
    let changing = membership(&[&[1, 2, 3], &[2, 3, 4]], &[1, 2, 3, 4]);
    let reversed = membership(&[&[2, 3, 4], &[1, 2, 3]], &[1, 2, 3, 4]);
    let learner = membership(&[&[1]], &[1, 5]);
    for value in [one, changing.clone(), reversed.clone(), learner.clone()] {
        assert_eq!(round_trip(value.clone()), value);
    }

    assert!(encoded(changing) != encoded(reversed));
    let back = round_trip(learner);
    assert_eq!(back.get_joint_config(), &vec![BTreeSet::from([1])]);
    assert_eq!(
        back.nodes().map(|(node, _)| *node).collect::<Vec<_>>(),
        [1, 5]
    );
    assert_eq!(round_trip(Membership::default()), Membership::default());
}

#[test]
fn a_stored_membership_and_snapshot_meta_convert_both_ways() {
    let stored = StoredMembership::new(Some(log_id(2, 1, 5)), membership(&[&[1, 2]], &[1, 2, 3]));
    let values: [StoredMembershipOf<TypeConfig>; 3] = [
        stored.clone(),
        StoredMembership::new(None, membership(&[&[1]], &[1])),
        StoredMembership::default(),
    ];
    for value in values {
        assert_eq!(round_trip(value.clone()), value);
    }

    let metas: [SnapshotMetaOf<TypeConfig>; 2] = [
        SnapshotMeta {
            last_log_id: Some(log_id(2, 1, 9)),
            last_membership: stored,
        },
        SnapshotMeta {
            last_log_id: None,
            last_membership: StoredMembership::default(),
        },
    ];
    for value in metas {
        assert_eq!(round_trip(value.clone()), value);
    }
}

#[test]
fn an_entry_of_each_payload_converts_both_ways() {
    let authority = Authority::create().expect("authority");
    let normal = entry(2, EntryPayload::Normal(found(&authority)));
    let back = round_trip(normal);
    assert!(matches!(
        back.payload,
        EntryPayload::Normal(Command::Found { .. })
    ));
    assert_eq!(back.log_id, log_id(1, FOUNDER, 2));

    let blank = round_trip(entry(1, EntryPayload::Blank));
    assert!(matches!(blank.payload, EntryPayload::Blank));

    let changing = membership(&[&[1, 2], &[1, 2, 3]], &[1, 2, 3, 4]);
    let back = round_trip(entry(3, EntryPayload::Membership(changing.clone())));
    assert!(matches!(back.payload, EntryPayload::Membership(read) if read == changing));
}

#[test]
fn an_append_request_with_no_entries_or_several_converts_both_ways() {
    let heartbeat = AppendEntriesRequest::<TypeConfig> {
        vote: vote(3, FOUNDER, true),
        prev_log_id: None,
        entries: Vec::new(),
        leader_commit: None,
    };
    let back = round_trip(heartbeat);
    assert_eq!(back.vote, vote(3, FOUNDER, true));
    assert_eq!((back.prev_log_id, back.leader_commit), (None, None));
    assert!(back.entries.is_empty());

    let authority = Authority::create().expect("authority");
    let several = AppendEntriesRequest::<TypeConfig> {
        vote: vote(3, FOUNDER, true),
        prev_log_id: Some(log_id(1, FOUNDER, 0)),
        entries: vec![
            entry(1, EntryPayload::Blank),
            entry(2, EntryPayload::Normal(found(&authority))),
            entry(3, EntryPayload::Membership(membership(&[&[1]], &[1, 2]))),
        ],
        leader_commit: Some(log_id(1, FOUNDER, 2)),
    };
    let back = round_trip(several);
    assert_eq!(back.prev_log_id, Some(log_id(1, FOUNDER, 0)));
    assert_eq!(back.leader_commit, Some(log_id(1, FOUNDER, 2)));
    assert_eq!(
        back.entries
            .iter()
            .map(|entry| entry.log_id.index)
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );
}

#[test]
fn each_append_answer_converts_both_ways_and_matched_up_to_nothing_stays_distinct() {
    let answers: [StreamAppendResult<TypeConfig>; 4] = [
        Ok(Some(log_id(2, 1, 7))),
        Ok(None),
        Err(StreamAppendError::Conflict(log_id(2, 1, 4))),
        Err(StreamAppendError::HigherVote(vote(5, 2, false))),
    ];
    for answer in answers {
        assert_eq!(round_trip(answer.clone()), answer);
    }

    let nothing: StreamAppendResult<TypeConfig> = Ok(None);
    assert!(encoded(nothing) != proto::AppendEntriesResponse::default().encode_to_vec());
}

#[test]
fn vote_requests_and_answers_convert_both_ways() {
    let requests: [VoteRequest<TypeConfig>; 3] = [
        VoteRequest::new(vote(4, 2, false), None),
        VoteRequest::new(vote(4, 2, false), Some(log_id(3, 1, 12))),
        VoteRequest {
            vote: vote(4, 2, false),
            last_log_id: Some(log_id(3, 1, 12)),
            leadership_transfer_from: Some(vote(3, 1, true)),
        },
    ];
    for request in requests {
        assert_eq!(round_trip(request.clone()), request);
    }

    let answers: [VoteResponse<TypeConfig>; 2] = [
        VoteResponse::new(vote(4, 2, false), Some(log_id(3, 1, 12)), true),
        VoteResponse::new(vote(5, 3, true), None, false),
    ];
    for answer in answers {
        assert_eq!(round_trip(answer.clone()), answer);
    }

    let answer = SnapshotResponse::<TypeConfig>::new(vote(6, 1, true));
    assert_eq!(round_trip(answer.clone()), answer);
}

#[test]
fn a_snapshot_request_carries_the_vote_the_meta_and_the_state() {
    let mut state = State::default();
    state.set_membership(vec![BTreeSet::from([FOUNDER])], BTreeSet::new());
    let authority = Authority::create().expect("authority");
    assert_eq!(state.apply(&found(&authority)), Outcome::Applied);
    let meta: SnapshotMetaOf<TypeConfig> = SnapshotMeta {
        last_log_id: Some(log_id(1, FOUNDER, 3)),
        last_membership: StoredMembership::new(
            Some(log_id(1, FOUNDER, 0)),
            membership(&[&[FOUNDER]], &[FOUNDER]),
        ),
    };
    let request: (VoteOf<TypeConfig>, SnapshotOf<TypeConfig, Arc<State>>) = (
        vote(1, FOUNDER, true),
        Snapshot {
            meta: meta.clone(),
            snapshot: Arc::new(state.clone()),
        },
    );

    let (read_vote, snapshot) = round_trip(request);
    assert_eq!(read_vote, vote(1, FOUNDER, true));
    assert_eq!(snapshot.meta, meta);
    assert!(encode_state(&snapshot.snapshot) == encode_state(&state));
}

#[test]
fn an_append_answer_with_no_result_is_refused() {
    let fault = refused(
        StreamAppendResult::<TypeConfig>::from_message(proto::AppendEntriesResponse::default()),
        "AppendEntriesResponse.result",
    );
    assert_eq!(fault, WireFault::Missing);
}

#[test]
fn a_membership_naming_a_node_it_does_not_hold_is_refused() {
    let message = proto::Membership {
        configs: vec![proto::NodeSet {
            nodes: vec![1, 2],
            ..Default::default()
        }],
        nodes: vec![proto::MembershipNode {
            node: 1,
            info: proto::MachineInfo::from(info(1)).into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let fault = refused(
        MembershipOf::<TypeConfig>::from_message(message),
        "Membership.configs",
    );
    assert_eq!(fault, WireFault::NodeNotFound { node: 2 });
}

#[test]
fn an_entry_with_no_payload_is_refused() {
    let message = proto::Entry {
        log_id: log_id(1, FOUNDER, 1).into_message().into(),
        payload: None,
        ..Default::default()
    };
    let fault = refused(
        EntryOf::<TypeConfig>::from_message(message),
        "Entry.payload",
    );
    assert_eq!(fault, WireFault::Missing);
}

#[tokio::test]
async fn a_snapshot_with_an_app_and_several_machines_installs_as_an_equal_state() {
    let authority = Authority::create().expect("authority");
    let app: AppName = "hello".parse().expect("app name");
    let mut commands = vec![found(&authority)];
    for (node, joiner) in [(2, key()), (3, key())] {
        commands.push(Command::Commission {
            code: joiner.code(),
            issued_at: NOW,
            expires_at: NOW + 900,
        });
        commands.push(Command::AdmitMachine {
            key: joiner,
            node,
            info: info(node),
            now: NOW,
        });
    }

    commands.push(Command::DeployApp {
        name: app.clone(),
        port: 8080,
        component: Component::new(b"\0asm\x01\0\0\0".to_vec()),
    });
    let entries = [
        entry(
            0,
            EntryPayload::Membership(membership(&[&[FOUNDER]], &[FOUNDER])),
        ),
        entry(1, EntryPayload::Blank),
    ]
    .into_iter()
    .chain(
        (2..)
            .zip(commands)
            .map(|(index, command)| entry(index, EntryPayload::Normal(command))),
    );
    let (mut source, source_state) = StateMachine::new();
    source
        .apply(stream::iter(entries.map(|entry| Ok((entry, None)))))
        .await
        .expect("apply");
    let original: Arc<State> = source_state.borrow().clone();
    assert_eq!(original.machines().count(), 3);
    assert!(original.app(&app).is_some());

    let snapshot = source.build_snapshot().await.expect("snapshot");
    let request = (vote(1, FOUNDER, true), snapshot);
    let bytes = encoded(request);
    let message = proto::InstallSnapshotRequest::decode_from_slice(&bytes).expect("decode");
    let (_, received) =
        <(VoteOf<TypeConfig>, SnapshotOf<TypeConfig, Arc<State>>)>::from_message(message)
            .expect("from the message");
    let (mut fresh, mut fresh_state) = StateMachine::new();
    fresh
        .install_snapshot(&received.meta, received.snapshot)
        .await
        .expect("install");

    assert!(fresh_state.has_changed().expect("state machine alive"));
    let installed = fresh_state.borrow_and_update().clone();
    assert!(encode_state(&installed) == encode_state(&original));
    assert_eq!(installed.machines().count(), 3);
    assert!(installed.app(&app).is_some());
}
