//! The in-memory storage openraft needs: the log, and the state machine that applies it to a
//! [`State`]. Nothing here touches the network or a disk.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::io;
use std::ops::RangeBounds;
use std::sync::Arc;

use futures::{Stream, StreamExt};
use openraft::storage::{EntryResponder, IOFlushed, RaftLogStorage, RaftStateMachine};
use openraft::type_config::alias::{
    EntryOf, LogIdOf, SnapshotMetaOf, SnapshotOf, StoredMembershipOf, VoteOf,
};
use openraft::{
    EntryPayload, LogState, OptionalSend, RaftLogReader, RaftSnapshotBuilder, Snapshot,
    SnapshotMeta, StoredMembership,
};
use tokio::sync::{Mutex, watch};

use crate::state::{Command, MachineInfo, NodeId, Outcome, State};

mod wire;

pub use wire::RaftMessage;

openraft::declare_raft_types!(
    /// The types the mainframe's consensus group uses.
    pub TypeConfig:
        D = Command,
        R = Outcome,
        NodeId = NodeId,
        Node = MachineInfo,
);

/// The Raft log and the vote, in memory. Clones share the same log, so a clone serves as the
/// log reader for replication.
#[derive(Clone, Default)]
pub struct LogStore {
    log: Arc<Mutex<Log>>,
}

#[derive(Default)]
struct Log {
    last_purged: Option<LogIdOf<TypeConfig>>,
    /// Entries by index, with no holes.
    entries: BTreeMap<u64, EntryOf<TypeConfig>>,
    vote: Option<VoteOf<TypeConfig>>,
    committed: Option<LogIdOf<TypeConfig>>,
}

impl RaftLogReader<TypeConfig> for LogStore {
    async fn try_get_log_entries<RB: RangeBounds<u64> + Clone + Debug + OptionalSend>(
        &mut self,
        range: RB,
    ) -> Result<Vec<EntryOf<TypeConfig>>, io::Error> {
        let log = self.log.lock().await;
        Ok(log
            .entries
            .range(range)
            .map(|(_, entry)| entry.clone())
            .collect())
    }

    async fn read_vote(&mut self) -> Result<Option<VoteOf<TypeConfig>>, io::Error> {
        Ok(self.log.lock().await.vote)
    }
}

impl RaftLogStorage<TypeConfig> for LogStore {
    type LogReader = LogStore;

    async fn get_log_state(&mut self) -> Result<LogState<TypeConfig>, io::Error> {
        let log = self.log.lock().await;
        let last_log_id = match log.entries.last_key_value() {
            Some((_, entry)) => Some(entry.log_id),
            None => log.last_purged,
        };
        Ok(LogState {
            last_purged_log_id: log.last_purged,
            last_log_id,
        })
    }

    async fn get_log_reader(&mut self) -> Self::LogReader {
        self.clone()
    }

    async fn save_vote(&mut self, vote: &VoteOf<TypeConfig>) -> Result<(), io::Error> {
        self.log.lock().await.vote = Some(*vote);
        Ok(())
    }

    async fn save_committed(
        &mut self,
        committed: Option<LogIdOf<TypeConfig>>,
    ) -> Result<(), io::Error> {
        self.log.lock().await.committed = committed;
        Ok(())
    }

    async fn read_committed(&mut self) -> Result<Option<LogIdOf<TypeConfig>>, io::Error> {
        Ok(self.log.lock().await.committed)
    }

    /// The entries are stored, and so "flushed", before the callback is called.
    async fn append<I>(
        &mut self,
        entries: I,
        callback: IOFlushed<TypeConfig>,
    ) -> Result<(), io::Error>
    where
        I: IntoIterator<Item = EntryOf<TypeConfig>> + OptionalSend,
        I::IntoIter: OptionalSend,
    {
        let mut log = self.log.lock().await;
        for entry in entries {
            log.entries.insert(entry.log_id.index, entry);
        }

        drop(log);
        callback.io_completed(Ok(()));
        Ok(())
    }

    async fn truncate_after(
        &mut self,
        last_log_id: Option<LogIdOf<TypeConfig>>,
    ) -> Result<(), io::Error> {
        let first_removed = last_log_id.map_or(0, |id| id.index + 1);
        let mut log = self.log.lock().await;
        log.entries.split_off(&first_removed);
        Ok(())
    }

    async fn purge(&mut self, log_id: LogIdOf<TypeConfig>) -> Result<(), io::Error> {
        let mut log = self.log.lock().await;
        let kept = log.entries.split_off(&(log_id.index + 1));
        log.entries = kept;
        log.last_purged = Some(log_id);
        Ok(())
    }
}

/// Applies the log to a [`State`] and publishes the state after each batch. Clones share the
/// same state, so a clone serves as the snapshot builder.
#[derive(Clone)]
pub struct StateMachine {
    machine: Arc<Mutex<Machine>>,
}

struct Machine {
    state: Arc<State>,
    last_applied: Option<LogIdOf<TypeConfig>>,
    membership: StoredMembershipOf<TypeConfig>,
    snapshot: Option<SnapshotOf<TypeConfig, Arc<State>>>,
    published: watch::Sender<Arc<State>>,
}

impl Machine {
    /// Replaces the state and tells every receiver.
    fn publish(&mut self, state: Arc<State>) {
        self.state = state;
        self.published.send_replace(Arc::clone(&self.state));
    }
}

impl StateMachine {
    /// An empty state machine, and a receiver that sees the state after every applied batch and
    /// every installed snapshot.
    #[must_use]
    pub fn new() -> (StateMachine, watch::Receiver<Arc<State>>) {
        let state = Arc::new(State::default());
        let (published, receiver) = watch::channel(Arc::clone(&state));
        let machine = Machine {
            state,
            last_applied: None,
            membership: StoredMembership::default(),
            snapshot: None,
            published,
        };
        (
            StateMachine {
                machine: Arc::new(Mutex::new(machine)),
            },
            receiver,
        )
    }
}

impl RaftStateMachine<TypeConfig> for StateMachine {
    /// The state itself, shared with the state machine, so building or installing a snapshot
    /// serializes nothing. The snapshot's metadata carries the last applied log id and the
    /// membership.
    type SnapshotData = Arc<State>;
    type SnapshotBuilder = StateMachine;

    async fn applied_state(
        &mut self,
    ) -> Result<(Option<LogIdOf<TypeConfig>>, StoredMembershipOf<TypeConfig>), io::Error> {
        let machine = self.machine.lock().await;
        Ok((machine.last_applied, machine.membership.clone()))
    }

    /// Applies a batch, publishes the new state, then answers the waiting clients, so a client
    /// that hears back can already read its change. An entry the stream fails to deliver ends the
    /// batch; the entries before it stay applied and published.
    async fn apply<Strm>(&mut self, mut entries: Strm) -> Result<(), io::Error>
    where
        Strm: Stream<Item = Result<EntryResponder<TypeConfig>, io::Error>> + Unpin + OptionalSend,
    {
        let mut machine = self.machine.lock().await;
        let mut state = State::clone(&machine.state);
        let mut answers = Vec::new();
        let mut failure = None;
        while let Some(item) = entries.next().await {
            let (entry, responder) = match item {
                Ok(item) => item,
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            };
            let outcome = match entry.payload {
                EntryPayload::Blank => Outcome::Applied,
                EntryPayload::Normal(command) => state.apply(&command),
                EntryPayload::Membership(membership) => {
                    // `non_write_voter_ids` is the non-voting members; 0.10 renamed `learner_ids`.
                    state.set_membership(
                        membership.get_joint_config().clone(),
                        membership.non_write_voter_ids().collect(),
                    );
                    machine.membership = StoredMembership::new(Some(entry.log_id), membership);
                    Outcome::Applied
                }
            };
            machine.last_applied = Some(entry.log_id);
            if let Some(responder) = responder {
                answers.push((responder, outcome));
            }
        }

        machine.publish(Arc::new(state));
        drop(machine);
        for (responder, outcome) in answers {
            responder.send(outcome);
        }

        failure.map_or(Ok(()), Err)
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        self.clone()
    }

    async fn install_snapshot(
        &mut self,
        meta: &SnapshotMetaOf<TypeConfig>,
        snapshot: Self::SnapshotData,
    ) -> Result<(), io::Error> {
        let mut machine = self.machine.lock().await;
        machine.last_applied = meta.last_log_id;
        machine.membership = meta.last_membership.clone();
        machine.publish(Arc::clone(&snapshot));
        machine.snapshot = Some(Snapshot {
            meta: meta.clone(),
            snapshot,
        });
        Ok(())
    }

    async fn get_current_snapshot(
        &mut self,
    ) -> Result<Option<SnapshotOf<TypeConfig, Self::SnapshotData>>, io::Error> {
        Ok(self.machine.lock().await.snapshot.clone())
    }
}

impl RaftSnapshotBuilder<TypeConfig> for StateMachine {
    type SnapshotData = Arc<State>;

    async fn build_snapshot(
        &mut self,
    ) -> Result<SnapshotOf<TypeConfig, Self::SnapshotData>, io::Error> {
        let mut machine = self.machine.lock().await;
        let snapshot = Snapshot {
            meta: SnapshotMeta {
                last_log_id: machine.last_applied,
                last_membership: machine.membership.clone(),
            },
            snapshot: Arc::clone(&machine.state),
        };
        machine.snapshot = Some(snapshot.clone());
        Ok(snapshot)
    }
}

#[cfg(test)]
mod tests;
