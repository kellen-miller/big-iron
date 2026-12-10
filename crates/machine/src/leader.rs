//! Leader duties: one loop that, while this machine is the leader, carries out what the
//! mainframe's policies decide. The policies live in `big_iron_mainframe`; this loop only acts on
//! them. On each wake it detects failed machines, changes the membership, and places units, in
//! that order. Later slices add their steps to the same loop.

use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::Duration;

use big_iron_mainframe::{
    Command, MembershipChange, NodeId, Outcome, State, next_change, placement, suspects,
};

use crate::consensus::{Consensus, ConsensusError};

/// The loop wakes at least this often, as well as whenever the replicated state changes.
const WAKE_EVERY: Duration = Duration::from_secs(1);
/// How long one membership call or proposal may take before the loop gives up on it.
const CALL_LIMIT: Duration = Duration::from_secs(5);

/// Runs the leader duties of machine `node` until the consensus stops. Every command goes through
/// [`Consensus::propose`] or a membership call that works only on the leader, so a machine that
/// has just lost leadership cannot push a decision into the next leader's term.
pub(crate) async fn run(consensus: Arc<Consensus>, node: NodeId) {
    let mut changes = consensus.state();
    loop {
        let state = Arc::clone(&changes.borrow_and_update());
        // Detect first. A machine that turns out not to be the leader any more ends this wake.
        if consensus.is_leader()
            && mark_down_suspects(&consensus, node, &state)
                .await
                .is_continue()
        {
            // Membership: the one change the policy names, if any. A failure is logged and
            // nothing is remembered: the next wake asks again from the state as it then is,
            // which also finishes a change of voters that was cut off half done.
            match next_change(&state, node, &consensus.followers()) {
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
                    let dropped =
                        tokio::time::timeout(CALL_LIMIT, consensus.drop_learner(learner)).await;
                    report("drop a non-voting member that is down", dropped);
                }

                Some(MembershipChange::SetVoters(voters)) => {
                    let set = tokio::time::timeout(CALL_LIMIT, consensus.set_voters(voters)).await;
                    report("change the voters", set);
                }

                None => {}
            }

            // Placement: one command per unplaced app, including the apps of a machine just
            // marked down. The state may move on while they are proposed, so a rejection is
            // expected now and then; the next wake decides again.
            for command in placement::decide(&state) {
                let description = command.to_string();
                match tokio::time::timeout(CALL_LIMIT, consensus.propose(command)).await {
                    Ok(Ok(Outcome::Applied)) => tracing::info!(%description, "placed a unit"),
                    Ok(Ok(Outcome::Rejected { reason })) => {
                        tracing::debug!(%description, %reason, "placement rejected");
                    }

                    Ok(Err(error)) => {
                        tracing::warn!(%description, %error, "placement failed; trying again");
                        break;
                    }

                    Err(_) => {
                        tracing::warn!(
                            %description,
                            "placement did not finish in {CALL_LIMIT:?}; trying again"
                        );
                        break;
                    }
                }
            }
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

/// The detect step: proposes `MarkMachineDown` for every machine [`suspects`] names, one at a
/// time, each awaited for at most [`CALL_LIMIT`], so no proposal is left queued behind the loop.
/// The other steps see the result on the next wake, which the change itself causes. Breaks when
/// this machine is no longer the leader; any other failure ends the step and the next wake tries
/// again.
async fn mark_down_suspects(consensus: &Consensus, node: NodeId, state: &State) -> ControlFlow<()> {
    for suspect in suspects(state, node, &consensus.followers()) {
        let marked = tokio::time::timeout(
            CALL_LIMIT,
            consensus.propose(Command::MarkMachineDown { node: suspect }),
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
