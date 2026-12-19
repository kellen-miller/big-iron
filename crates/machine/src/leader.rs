//! Leader duties: one loop that, while this machine is the leader, carries out what the
//! mainframe's policies decide. The policies live in `big_iron_mainframe`; this loop only acts on
//! them. On each wake it detects failed machines, changes the membership, places units, aborts
//! moves that took too long, and moves the units off draining machines, in that order. Later
//! slices add their steps to the same loop.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::Duration;

use big_iron_mainframe::{
    AppFate, AppName, Command, MachineCommand, MachineStatus, MembershipChange, MoveCommand,
    MoveFailure, NodeId, Outcome, State, drain, next_change, placement, suspects,
};
use tokio::time::Instant;

use crate::consensus::{Consensus, ConsensusError};
use crate::join::unix_now;

/// The loop wakes at least this often, as well as whenever the replicated state changes.
const WAKE_EVERY: Duration = Duration::from_secs(1);
/// How long one membership call or proposal may take before the loop gives up on it.
const CALL_LIMIT: Duration = Duration::from_secs(5);
/// How long a move may be in progress, by the leader's clock, before the leader aborts it. A
/// machine that carries a move out gives up long before, so this ends only a move whose machine
/// is gone or cannot propose.
pub(crate) const MOVE_LIMIT: Duration = Duration::from_secs(120);
/// How long a machine may drain, by the leader's clock, before the leader marks it down, whatever
/// is left on it. The machine finishes a drain itself long before, once its units have moved and
/// the requests through it are answered; this ends a drain that cannot finish.
const DRAIN_LIMIT: Duration = Duration::from_secs(120);

/// When this machine, as leader, first saw each move in progress, on its own monotonic clock, by
/// term and move id. A new term has new keys, so a machine that becomes leader starts the count
/// again. Another machine's clock, which a move's `started_at` is read from, is never compared.
type MovesSeen = BTreeMap<(u64, u64), Instant>;

/// When this machine, as leader, first saw each machine draining, kept as [`MovesSeen`] keeps the
/// moves: by term and node, on its own monotonic clock. The state records no time for a drain.
type DrainsSeen = BTreeMap<(u64, NodeId), Instant>;

/// How long, by the leader's clock, a unit whose move from a draining machine ended is left alone
/// before the drain tries it again.
const REST: Duration = Duration::from_secs(2);

/// When this machine, as leader, first saw each move away from a draining machine ended, kept as
/// [`MovesSeen`] keeps the moves: by term and move id, on its own monotonic clock. The time a
/// move's end carries was read from the clock of the machine that proposed it, and is never
/// compared.
type EndsSeen = BTreeMap<(u64, u64), Instant>;

/// Runs the leader duties of machine `node` until the consensus stops. Every command goes through
/// [`Consensus::propose`] or a membership call that works only on the leader, so a machine that
/// has just lost leadership cannot push a decision into the next leader's term.
pub(crate) async fn run(consensus: Arc<Consensus>, node: NodeId) {
    let mut changes = consensus.state();
    let mut moves_seen = MovesSeen::new();
    let mut drains_seen = DrainsSeen::new();
    let mut ends_seen = EndsSeen::new();
    loop {
        let state = Arc::clone(&changes.borrow_and_update());
        // Detect first. A machine that turns out not to be the leader any more ends this wake.
        if consensus.is_leader()
            && mark_down_suspects(&consensus, node, &state)
                .await
                .is_continue()
        {
            change_membership(&consensus, node, &state).await;
            propose_each(&consensus, "placed a unit", placement::decide(&state)).await;
            let (term, now) = (consensus.term(), Instant::now());
            let overdue = overdue_moves(&state, term, now, &mut moves_seen);
            propose_each(&consensus, "aborted a move that took too long", overdue).await;
            let late = overdue_drains(&state, term, now, &mut drains_seen);
            let resting = resting_units(&state, term, now, &mut ends_seen);
            let draining = drain::decide(&state, &late, &resting, unix_now());
            propose_each(&consensus, "drained a machine", draining).await;
        }

        tokio::select! {
            changed = changes.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            () = tokio::time::sleep(WAKE_EVERY) => {}
        }
    }
}

/// The detect step: proposes marking down every machine [`suspects`] names, one at a
/// time, each awaited for at most [`CALL_LIMIT`], so no proposal is left queued behind the loop.
/// The other steps see the result on the next wake, which the change itself causes. Breaks when
/// this machine is no longer the leader; any other failure ends the step and the next wake tries
/// again.
async fn mark_down_suspects(consensus: &Consensus, node: NodeId, state: &State) -> ControlFlow<()> {
    for suspect in suspects(state, node, &consensus.followers()) {
        let marked = tokio::time::timeout(
            CALL_LIMIT,
            consensus.propose(Command::Machine(MachineCommand::MarkDown { node: suspect })),
        )
        .await;
        match marked {
            Ok(Ok(Outcome::Applied)) => {
                tracing::warn!(node = suspect, "marked a silent machine down");
            }

            Ok(Ok(Outcome::Rejected { reason })) => {
                tracing::debug!(node = suspect, %reason, "marking down rejected");
            }

            Ok(Err(ConsensusError::NotLeader { .. })) => return ControlFlow::Break(()),
            Ok(Err(error)) => {
                tracing::warn!(node = suspect, %error, "marking down failed; trying again");
                break;
            }

            Err(_) => {
                tracing::warn!(
                    node = suspect,
                    "marking down did not finish in {CALL_LIMIT:?}; trying again"
                );
                break;
            }
        }
    }

    ControlFlow::Continue(())
}

/// Membership: the one change the policy names, if any. A failure is logged and nothing is
/// remembered: the next wake asks again from the state as it then is, which also finishes a
/// change of voters that was cut off half done.
async fn change_membership(consensus: &Consensus, node: NodeId, state: &State) {
    match next_change(state, node, &consensus.followers()) {
        Some(MembershipChange::AddLearner(learner)) => {
            if let Some(record) = state.machine(learner) {
                let added = tokio::time::timeout(
                    CALL_LIMIT,
                    consensus.add_learner(learner, record.info.clone()),
                )
                .await;
                report("add a non-voting member", added);
            }
        }

        Some(MembershipChange::DropLearner(learner)) => {
            let dropped = tokio::time::timeout(CALL_LIMIT, consensus.drop_learner(learner)).await;
            report("drop a non-voting member that is down", dropped);
        }

        Some(MembershipChange::SetVoters(voters)) => {
            let set = tokio::time::timeout(CALL_LIMIT, consensus.set_voters(voters)).await;
            report("change the voters", set);
        }

        None => {}
    }
}

/// Time limit of moves: an abort for every move in `state` that the leader of `term` first saw
/// more than [`MOVE_LIMIT`] before `now`. `seen` is brought in line with the moves in `state`: a
/// move not seen in this term is first seen `now`.
fn overdue_moves(state: &State, term: u64, now: Instant, seen: &mut MovesSeen) -> Vec<Command> {
    let mut in_progress = MovesSeen::new();
    let mut overdue = Vec::new();
    for (app, _) in state.apps() {
        let Some(moving) = state.moving(app) else {
            continue;
        };
        let key = (term, moving.id);
        let first = seen.get(&key).copied().unwrap_or(now);
        in_progress.insert(key, first);
        if now.duration_since(first) > MOVE_LIMIT {
            overdue.push(Command::Move(MoveCommand::Abort {
                app: app.clone(),
                id: moving.id,
                reason: MoveFailure::TimedOut,
                now: unix_now(),
            }));
        }
    }

    *seen = in_progress;
    overdue
}

/// Time limit of drains: the machines in `state` that are draining and that the leader of `term`
/// first saw draining more than [`DRAIN_LIMIT`] before `now`. `seen` is brought in line with the
/// drains in `state`: a drain not seen in this term is first seen `now`.
fn overdue_drains(
    state: &State,
    term: u64,
    now: Instant,
    seen: &mut DrainsSeen,
) -> BTreeSet<NodeId> {
    let mut draining = DrainsSeen::new();
    let mut overdue = BTreeSet::new();
    for (node, record) in state.machines() {
        if record.status != MachineStatus::Draining {
            continue;
        }

        let key = (term, node);
        let first = seen.get(&key).copied().unwrap_or(now);
        draining.insert(key, first);
        if now.duration_since(first) > DRAIN_LIMIT {
            overdue.insert(node);
        }
    }

    *seen = draining;
    overdue
}

/// The rest between attempts of a drain: the apps still placed on a draining machine whose last
/// move from it, given up in this drain, the leader of `term` first saw ended less than [`REST`]
/// before `now`. `seen` is brought in line with those moves, the only ones a drain under way can
/// still ask about: a move not seen ended in this term is first seen `now`.
fn resting_units(state: &State, term: u64, now: Instant, seen: &mut EndsSeen) -> BTreeSet<AppName> {
    let mut ended = EndsSeen::new();
    let mut resting = BTreeSet::new();
    for (node, record) in state.machines() {
        let given_up = record
            .drain
            .iter()
            .filter(|_| record.status == MachineStatus::Draining)
            .flat_map(|drain| &drain.apps)
            .filter(|(app, fate)| {
                matches!(fate, AppFate::Staying { given_up: Some(_) })
                    && state
                        .placement(app)
                        .is_some_and(|placed| placed.node == node)
            });
        for (app, _) in given_up {
            let Some(last) = state.last_move(app) else {
                continue;
            };
            let key = (term, last.id);
            let first = seen.get(&key).copied().unwrap_or(now);
            ended.insert(key, first);
            if now.duration_since(first) < REST {
                resting.insert(app.clone());
            }
        }
    }

    *seen = ended;
    resting
}

/// Proposes each of `commands`, which a policy decided on `what`, one at a time. The state may
/// move on while they are proposed, so a rejection is expected now and then; the next wake decides
/// again. A failure or a proposal that runs out of time ends the step.
async fn propose_each(consensus: &Consensus, what: &str, commands: Vec<Command>) {
    for command in commands {
        let description = command.to_string();
        match tokio::time::timeout(CALL_LIMIT, consensus.propose(command)).await {
            Ok(Ok(Outcome::Applied)) => tracing::info!(%description, "{what}"),
            Ok(Ok(Outcome::Rejected { reason })) => {
                tracing::debug!(%description, %reason, "rejected: {what}");
            }

            Ok(Err(error)) => {
                tracing::warn!(%description, %error, "failed: {what}; trying again");
                break;
            }

            Err(_) => {
                tracing::warn!(
                    %description,
                    "did not finish in {CALL_LIMIT:?}: {what}; trying again"
                );
                break;
            }
        }
    }
}

/// Logs a duty that failed or ran out of time.
fn report(duty: &str, result: Result<Result<(), ConsensusError>, tokio::time::error::Elapsed>) {
    match result {
        Ok(Ok(())) => tracing::info!(duty, "leader duty done"),
        Ok(Err(error)) => tracing::warn!(duty, %error, "leader duty failed; trying again"),
        Err(_) => {
            tracing::warn!(
                duty,
                "leader duty did not finish in {CALL_LIMIT:?}; trying again"
            );
        }
    }
}

#[cfg(test)]
mod tests;
