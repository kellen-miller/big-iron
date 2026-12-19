//! The openraft messages of [`TypeConfig`] to and from the messages of
//! `proto/bigiron/v1/consensus.proto`.
//!
//! These are replicated, like the state, so reading one checks only that each value can be the
//! type: a present required message, a known payload, node sets and nodes in strictly ascending
//! order, and a membership whose configurations name only nodes it holds. Domain to message to
//! domain is exact. Nothing here formats a message: an entry can carry the authority's private key.

use std::sync::Arc;

use big_iron_proto::generated::bigiron::v1 as proto;
use buffa::{Inline, MessageField};
use openraft::raft::{
    AppendEntriesRequest, SnapshotResponse, StreamAppendError, StreamAppendResult, VoteRequest,
    VoteResponse,
};
use openraft::type_config::alias::{
    EntryOf, LogIdOf, MembershipOf, SnapshotMetaOf, SnapshotOf, StoredMembershipOf, VoteOf,
};
use openraft::vote::leader_id_adv::LeaderId;
use openraft::{
    Entry, EntryPayload, LogId, Membership, Snapshot, SnapshotMeta, StoredMembership, Vote,
};
use proto::__buffa::oneof::{append_entries_response as answer, entry as payload};

use super::TypeConfig;
use crate::state::{Command, MachineInfo, State};
use crate::wire::{WireError, WireFault, ascending, ascending_set, present};

/// An openraft value of [`TypeConfig`] and the protobuf message it travels as. Neither is this
/// crate's type, so Rust's orphan rule forbids `From` and `TryFrom` between them; this trait is
/// those two conversions.
pub trait RaftMessage: Sized {
    /// The message of `consensus.proto` this value travels as.
    type Message;

    /// The message that stands for this value.
    fn into_message(self) -> Self::Message;

    /// Reads back the value a message stands for.
    ///
    /// # Errors
    ///
    /// A [`WireError`] naming the first field that does not convert.
    fn from_message(message: Self::Message) -> Result<Self, WireError>;
}

fn leader_message(leader: LeaderId<u64, u64>) -> proto::LeaderId {
    proto::LeaderId {
        term: leader.term,
        node_id: leader.node_id,
        ..Default::default()
    }
}

fn leader(message: &proto::LeaderId) -> LeaderId<u64, u64> {
    LeaderId {
        term: message.term,
        node_id: message.node_id,
    }
}

/// A log id that may be absent, as `prev_log_id`, `leader_commit` and others are.
fn optional_log_id(
    message: MessageField<proto::LogId, Inline<proto::LogId>>,
) -> Result<Option<LogIdOf<TypeConfig>>, WireError> {
    message
        .into_option()
        .map(LogIdOf::<TypeConfig>::from_message)
        .transpose()
}

impl RaftMessage for VoteOf<TypeConfig> {
    type Message = proto::Vote;

    fn into_message(self) -> proto::Vote {
        proto::Vote {
            leader_id: leader_message(self.leader_id).into(),
            committed: self.committed,
            ..Default::default()
        }
    }

    fn from_message(message: proto::Vote) -> Result<Self, WireError> {
        let leader_id = present("Vote.leader_id", message.leader_id.into_option())?;
        Ok(Vote {
            leader_id: leader(&leader_id),
            committed: message.committed,
        })
    }
}

impl RaftMessage for LogIdOf<TypeConfig> {
    type Message = proto::LogId;

    fn into_message(self) -> proto::LogId {
        proto::LogId {
            leader_id: leader_message(self.leader_id).into(),
            index: self.index,
            ..Default::default()
        }
    }

    fn from_message(message: proto::LogId) -> Result<Self, WireError> {
        let leader_id = present("LogId.leader_id", message.leader_id.into_option())?;
        Ok(LogId::new(leader(&leader_id), message.index))
    }
}

/// The configurations in their order and every node in ascending node order, a node in no
/// configuration included.
impl RaftMessage for MembershipOf<TypeConfig> {
    type Message = proto::Membership;

    fn into_message(self) -> proto::Membership {
        proto::Membership {
            configs: self
                .get_joint_config()
                .iter()
                .map(|config| proto::NodeSet {
                    nodes: config.iter().copied().collect(),
                    ..Default::default()
                })
                .collect(),
            nodes: self
                .nodes()
                .map(|(node, info)| proto::MembershipNode {
                    node: *node,
                    info: proto::MachineInfo::from(info.clone()).into(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    /// Rebuilt with [`Membership::new`], which refuses a configuration naming a node that is not
    /// among the nodes.
    fn from_message(message: proto::Membership) -> Result<Self, WireError> {
        let configs = message
            .configs
            .into_iter()
            .map(|config| ascending_set("Membership.configs", config.nodes))
            .collect::<Result<Vec<_>, WireError>>()?;
        let nodes = message
            .nodes
            .into_iter()
            .map(|node| {
                let info = present("MembershipNode.info", node.info.into_option())?;
                Ok((node.node, MachineInfo::try_from(info)?))
            })
            .collect::<Result<Vec<_>, WireError>>()?;

        Membership::new(configs, ascending("Membership.nodes", nodes)?).map_err(|missing| {
            WireError {
                field: "Membership.configs",
                fault: WireFault::NodeNotFound {
                    node: missing.node_id,
                },
            }
        })
    }
}

impl RaftMessage for StoredMembershipOf<TypeConfig> {
    type Message = proto::StoredMembership;

    fn into_message(self) -> proto::StoredMembership {
        proto::StoredMembership {
            log_id: self
                .log_id()
                .map(LogIdOf::<TypeConfig>::into_message)
                .into(),
            membership: self.membership().clone().into_message().into(),
            ..Default::default()
        }
    }

    fn from_message(message: proto::StoredMembership) -> Result<Self, WireError> {
        let membership = present(
            "StoredMembership.membership",
            message.membership.into_option(),
        )?;
        Ok(StoredMembership::new(
            optional_log_id(message.log_id)?,
            MembershipOf::<TypeConfig>::from_message(membership)?,
        ))
    }
}

impl RaftMessage for EntryOf<TypeConfig> {
    type Message = proto::Entry;

    fn into_message(self) -> proto::Entry {
        let payload = match self.payload {
            EntryPayload::Blank => payload::Payload::from(proto::Blank::default()),
            EntryPayload::Normal(command) => payload::Payload::from(proto::Command::from(command)),
            EntryPayload::Membership(membership) => {
                payload::Payload::from(membership.into_message())
            }
        };

        proto::Entry {
            log_id: self.log_id.into_message().into(),
            payload: Some(payload),
            ..Default::default()
        }
    }

    fn from_message(message: proto::Entry) -> Result<Self, WireError> {
        let log_id = present("Entry.log_id", message.log_id.into_option())?;
        let payload = match present("Entry.payload", message.payload)? {
            payload::Payload::Blank(_) => EntryPayload::Blank,
            payload::Payload::Normal(command) => EntryPayload::Normal(Command::try_from(*command)?),
            payload::Payload::Membership(membership) => {
                EntryPayload::Membership(MembershipOf::<TypeConfig>::from_message(*membership)?)
            }
        };

        Ok(Entry {
            log_id: LogIdOf::<TypeConfig>::from_message(log_id)?,
            payload,
        })
    }
}

impl RaftMessage for SnapshotMetaOf<TypeConfig> {
    type Message = proto::SnapshotMeta;

    fn into_message(self) -> proto::SnapshotMeta {
        proto::SnapshotMeta {
            last_log_id: self
                .last_log_id
                .map(LogIdOf::<TypeConfig>::into_message)
                .into(),
            last_membership: self.last_membership.into_message().into(),
            ..Default::default()
        }
    }

    fn from_message(message: proto::SnapshotMeta) -> Result<Self, WireError> {
        let last_membership = present(
            "SnapshotMeta.last_membership",
            message.last_membership.into_option(),
        )?;
        Ok(SnapshotMeta {
            last_log_id: optional_log_id(message.last_log_id)?,
            last_membership: StoredMembershipOf::<TypeConfig>::from_message(last_membership)?,
        })
    }
}

impl RaftMessage for AppendEntriesRequest<TypeConfig> {
    type Message = proto::AppendEntriesRequest;

    fn into_message(self) -> proto::AppendEntriesRequest {
        proto::AppendEntriesRequest {
            vote: self.vote.into_message().into(),
            prev_log_id: self
                .prev_log_id
                .map(LogIdOf::<TypeConfig>::into_message)
                .into(),
            entries: self
                .entries
                .into_iter()
                .map(EntryOf::<TypeConfig>::into_message)
                .collect(),
            leader_commit: self
                .leader_commit
                .map(LogIdOf::<TypeConfig>::into_message)
                .into(),
            ..Default::default()
        }
    }

    fn from_message(message: proto::AppendEntriesRequest) -> Result<Self, WireError> {
        let vote = present("AppendEntriesRequest.vote", message.vote.into_option())?;
        Ok(AppendEntriesRequest {
            vote: VoteOf::<TypeConfig>::from_message(vote)?,
            prev_log_id: optional_log_id(message.prev_log_id)?,
            entries: message
                .entries
                .into_iter()
                .map(EntryOf::<TypeConfig>::from_message)
                .collect::<Result<_, _>>()?,
            leader_commit: optional_log_id(message.leader_commit)?,
        })
    }
}

/// The answer to an append: matched up to a log id, or up to nothing, which is `Matched` with no
/// log id; a conflict; or a higher vote. An answer with none of the three set is refused, so it
/// never reads as `Ok(None)`.
impl RaftMessage for StreamAppendResult<TypeConfig> {
    type Message = proto::AppendEntriesResponse;

    fn into_message(self) -> proto::AppendEntriesResponse {
        let result = match self {
            Ok(matched) => answer::Result::from(proto::Matched {
                log_id: matched.map(LogIdOf::<TypeConfig>::into_message).into(),
                ..Default::default()
            }),
            Err(StreamAppendError::Conflict(log_id)) => answer::Result::from(log_id.into_message()),
            Err(StreamAppendError::HigherVote(vote)) => answer::Result::from(vote.into_message()),
        };
        proto::AppendEntriesResponse {
            result: Some(result),
            ..Default::default()
        }
    }

    fn from_message(message: proto::AppendEntriesResponse) -> Result<Self, WireError> {
        let result = match present("AppendEntriesResponse.result", message.result)? {
            answer::Result::Matched(matched) => Ok(optional_log_id(matched.log_id)?),
            answer::Result::Conflict(log_id) => {
                let log_id = LogIdOf::<TypeConfig>::from_message(*log_id)?;
                Err(StreamAppendError::Conflict(log_id))
            }

            answer::Result::HigherVote(vote) => {
                let vote = VoteOf::<TypeConfig>::from_message(*vote)?;
                Err(StreamAppendError::HigherVote(vote))
            }
        };
        Ok(result)
    }
}

/// A vote or pre-vote request: the `Candidacy` that `VoteRequest` and `PreVoteRequest` both hold.
impl RaftMessage for VoteRequest<TypeConfig> {
    type Message = proto::Candidacy;

    fn into_message(self) -> proto::Candidacy {
        proto::Candidacy {
            vote: self.vote.into_message().into(),
            last_log_id: self
                .last_log_id
                .map(LogIdOf::<TypeConfig>::into_message)
                .into(),
            leadership_transfer_from: self
                .leadership_transfer_from
                .map(VoteOf::<TypeConfig>::into_message)
                .into(),
            ..Default::default()
        }
    }

    fn from_message(message: proto::Candidacy) -> Result<Self, WireError> {
        let vote = present("Candidacy.vote", message.vote.into_option())?;
        Ok(VoteRequest {
            vote: VoteOf::<TypeConfig>::from_message(vote)?,
            last_log_id: optional_log_id(message.last_log_id)?,
            leadership_transfer_from: message
                .leadership_transfer_from
                .into_option()
                .map(VoteOf::<TypeConfig>::from_message)
                .transpose()?,
        })
    }
}

/// A vote or pre-vote answer: the `Ballot` that `VoteResponse` and `PreVoteResponse` both hold.
impl RaftMessage for VoteResponse<TypeConfig> {
    type Message = proto::Ballot;

    fn into_message(self) -> proto::Ballot {
        proto::Ballot {
            vote: self.vote.into_message().into(),
            vote_granted: self.vote_granted,
            last_log_id: self
                .last_log_id
                .map(LogIdOf::<TypeConfig>::into_message)
                .into(),
            ..Default::default()
        }
    }

    fn from_message(message: proto::Ballot) -> Result<Self, WireError> {
        let vote = present("Ballot.vote", message.vote.into_option())?;
        Ok(VoteResponse {
            vote: VoteOf::<TypeConfig>::from_message(vote)?,
            vote_granted: message.vote_granted,
            last_log_id: optional_log_id(message.last_log_id)?,
        })
    }
}

/// A whole snapshot and the leader's vote, as `Raft::install_full_snapshot` takes them. The state
/// is shared with the leader's state machine, so encoding copies it once.
impl RaftMessage for (VoteOf<TypeConfig>, SnapshotOf<TypeConfig, Arc<State>>) {
    type Message = proto::InstallSnapshotRequest;

    fn into_message(self) -> proto::InstallSnapshotRequest {
        let (vote, snapshot) = self;
        proto::InstallSnapshotRequest {
            vote: vote.into_message().into(),
            meta: snapshot.meta.into_message().into(),
            state: proto::State::from(Arc::unwrap_or_clone(snapshot.snapshot)).into(),
            ..Default::default()
        }
    }

    fn from_message(message: proto::InstallSnapshotRequest) -> Result<Self, WireError> {
        let vote = present("InstallSnapshotRequest.vote", message.vote.into_option())?;
        let meta = present("InstallSnapshotRequest.meta", message.meta.into_option())?;
        let state = present("InstallSnapshotRequest.state", message.state.into_option())?;
        Ok((
            VoteOf::<TypeConfig>::from_message(vote)?,
            Snapshot {
                meta: SnapshotMetaOf::<TypeConfig>::from_message(meta)?,
                snapshot: Arc::new(State::try_from(state)?),
            },
        ))
    }
}

impl RaftMessage for SnapshotResponse<TypeConfig> {
    type Message = proto::InstallSnapshotResponse;

    fn into_message(self) -> proto::InstallSnapshotResponse {
        proto::InstallSnapshotResponse {
            vote: self.vote.into_message().into(),
            ..Default::default()
        }
    }

    fn from_message(message: proto::InstallSnapshotResponse) -> Result<Self, WireError> {
        let vote = present("InstallSnapshotResponse.vote", message.vote.into_option())?;
        Ok(SnapshotResponse::new(VoteOf::<TypeConfig>::from_message(
            vote,
        )?))
    }
}

#[cfg(test)]
mod tests;
