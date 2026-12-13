//! Carrying a move out, on the machine that has the unit. [`run`] is the one task: whenever the
//! replicated state shows a move of an app placed here, whose unit is running under the
//! placement's incarnation and is not frozen, it starts [`Source::carry_out`] for it, once.
//!
//! The sequence asks the target to prepare, captures that unit, by its id, sends the snapshot,
//! and proposes the outcome: the move completed when the target acknowledged the snapshot,
//! otherwise aborted with the reason. It never resumes, unloads or drops anything. A unit it
//! captured is frozen, and [`Local::mark_frozen`] tells the reconciler, which lets it serve again,
//! or unloads it, when the state shows how the move ended. Only the replicated state says who
//! serves. A unit that is frozen already, for a move that ended and that the reconciler has not
//! let serve yet, is not captured again: that move is aborted as busy, so a second move never
//! rides on the first one's freeze.
//!
//! A sequence is never cancelled: a capture that is dropped leaves its unit frozen with nobody
//! told. The calls to the target have time limits, and a move the state no longer shows ends the
//! proposal.
//!
//! What a move promises a request that waits for the unit: the unit answers nothing for at most
//! [`FROZEN_LIMIT`] plus the time the mainframe takes to commit the end of the move. With no
//! leader nothing commits, and requests fail as they do for any app. The limit covers the capture
//! and the transfer. A capture waits for the requests in flight for at most [`CAPTURE_PATIENCE`],
//! but its own work has no limit and cannot be cut short: one that leaves less than
//! [`SEND_FLOOR`] of the limit is not sent, and the move is aborted, so a capture that outlasts
//! the limit adds only the commit to its own length. The source never lets its unit serve again on
//! its own clock: its completion may already be committed, and the target may already serve.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use big_iron_mainframe::{AppName, Command, MoveCommand, MoveFailure, NodeId, Outcome, State};
use big_iron_proto::generated::bigiron::v1 as proto;
use big_iron_units::{CaptureError, UnitId, Units};
use connectrpc::ConnectError;
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::consensus::{Consensus, call_options};
use crate::join::unix_now;
use crate::local::Local;
use crate::transport::{DEFAULT_MESSAGE_LIMIT, Peer, Peers};
use crate::unit_service::RECEIVE_LIMIT;

/// How long the target may take to prepare: it compiles the app's component.
const PREPARE_LIMIT: Duration = Duration::from_secs(30);
/// How long a capture waits for the requests in flight to finish before it gives up and the unit
/// serves again.
const CAPTURE_PATIENCE: Duration = Duration::from_secs(8);
/// How long the capture and the transfer of a unit may take together, from the start of the
/// capture to the target's acknowledgement of the snapshot, before the move is given up. This is
/// the limit that ends a move, and the source counts it. The target gives up a restore after as
/// long, only to release its lock on restores: no source waits for one longer. See the module's
/// documentation for what a waiting request may rely on.
pub(crate) const FROZEN_LIMIT: Duration = Duration::from_secs(20);
/// The least of [`FROZEN_LIMIT`] that must be left after a capture for its snapshot to be sent:
/// the target cannot be expected to receive and restore it in less.
const SEND_FLOOR: Duration = Duration::from_secs(5);
/// The pause between two attempts to propose the outcome of a move.
const PROPOSE_PAUSE: Duration = Duration::from_secs(1);

/// What the sequences of a move share: the machine's parts they call.
pub(crate) struct Source {
    pub(crate) node: NodeId,
    pub(crate) consensus: Arc<Consensus>,
    pub(crate) peers: Arc<Peers>,
    pub(crate) units: Arc<Units>,
    pub(crate) local: Local,
}

/// Starts the sequence of every move this machine must carry out, once each, until the state
/// stops changing. A move is carried out when its app is placed here and the unit running here
/// is the placement's incarnation: on every change of the state and of what is running.
pub(crate) async fn run(source: Arc<Source>) {
    let mut states = source.consensus.state();
    let mut serving = source.local.serving();
    // The move each app's running sequence carries out, until the state stops showing the move.
    let mut carrying: BTreeMap<AppName, u64> = BTreeMap::new();
    let mut sequences = JoinSet::new();
    loop {
        let state = Arc::clone(&states.borrow_and_update());
        serving.mark_unchanged();
        carrying.retain(|app, id| state.moving(app).is_some_and(|moving| moving.id == *id));
        for duty in source.due(&state) {
            if carrying.insert(duty.app.clone(), duty.id) != Some(duty.id) {
                tracing::info!(app = %duty.app, move_id = duty.id, to = duty.target.node, "carrying out a move");
                sequences.spawn(Arc::clone(&source).carry_out(duty));
            }
        }

        tokio::select! {
            changed = states.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            changed = serving.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            Some(ended) = sequences.join_next(), if !sequences.is_empty() => {
                if let Err(error) = ended {
                    tracing::warn!(%error, "a move's sequence failed");
                }
            }
        }
    }
}

/// A move this machine carries out: move `id` of `app`'s `unit` to `target`.
struct Duty {
    app: AppName,
    id: u64,
    unit: UnitId,
    target: Peer,
}

impl Source {
    /// The moves in `state` of apps placed here whose unit is running under the placement's
    /// incarnation and is not frozen, each with the unit and the target to reach.
    fn due(&self, state: &State) -> Vec<Duty> {
        let mut due = Vec::new();
        for (app, _) in state.apps() {
            let (Some(moving), Some(placement)) = (state.moving(app), state.placement(app)) else {
                continue;
            };
            let Some(recorded) = self.local.running(app).filter(|recorded| {
                recorded.running.incarnation == placement.incarnation
                    && recorded.running.frozen_for.is_none()
            }) else {
                continue;
            };
            if placement.node != self.node {
                continue;
            }

            if let Some(machine) = state.machine(moving.to) {
                let target = Peer {
                    node: moving.to,
                    address: machine.info.address,
                };
                due.push(Duty {
                    app: app.clone(),
                    id: moving.id,
                    unit: recorded.unit,
                    target,
                });
            }
        }

        due
    }

    /// One move, start to finish: [`Source::transfer`], then the proposal of how it ended. The
    /// proposal is made again every [`PROPOSE_PAUSE`] while it fails and the state still shows
    /// the move in progress; one the state rejects ends the sequence, as the move is over.
    async fn carry_out(self: Arc<Self>, duty: Duty) {
        let (app, id) = (duty.app.clone(), duty.id);
        let command = match self.transfer(&duty).await {
            Ok(frozen_millis) => Command::Move(MoveCommand::Complete {
                app: app.clone(),
                id,
                frozen_millis,
                now: unix_now(),
            }),
            Err(reason) => {
                tracing::warn!(%app, move_id = id, ?reason, "the move is given up");
                Command::Move(MoveCommand::Abort {
                    app: app.clone(),
                    id,
                    reason,
                    now: unix_now(),
                })
            }
        };

        let states = self.consensus.state();
        loop {
            match self.consensus.propose_through_leader(command.clone()).await {
                Ok(Outcome::Applied) => {
                    tracing::info!(%app, move_id = id, %command, "proposed the end of the move");
                    return;
                }

                Ok(Outcome::Rejected { reason }) => {
                    tracing::debug!(%app, move_id = id, %reason, "the move was over already");
                    return;
                }

                Err(error) => {
                    tracing::warn!(%app, move_id = id, %error, "cannot propose the end of the move; trying again");
                }
            }

            let still_moving = states
                .borrow()
                .moving(&app)
                .is_some_and(|moving| moving.id == id);
            if !still_moving {
                return;
            }

            tokio::time::sleep(PROPOSE_PAUSE).await;
        }
    }

    /// Asks the target to prepare, captures the unit, tells the reconciler it is frozen and sends
    /// the snapshot. Returns how long the unit answered nothing, in milliseconds, from the start
    /// of its capture to the target's acknowledgement.
    async fn transfer(&self, duty: &Duty) -> Result<u32, MoveFailure> {
        let Duty {
            app,
            id,
            unit: captured,
            target,
        } = duty;
        let (id, captured) = (*id, *captured);
        let unit = self.peers.unit(target);
        let prepare = proto::PrepareRequest {
            app: app.to_string(),
            move_id: id,
            ..Default::default()
        };
        target_answers(
            "prepare",
            PREPARE_LIMIT,
            unit.prepare_with_options(prepare, call_options(PREPARE_LIMIT, DEFAULT_MESSAGE_LIMIT)),
        )
        .await?;

        let frozen_at = Instant::now();
        let snapshot = self
            .units
            .capture(captured, CAPTURE_PATIENCE)
            .await
            .map_err(|error| capture_failure(&error))?;
        self.local.mark_frozen(app, captured, id);

        let receive = proto::ReceiveRequest {
            app: app.to_string(),
            move_id: id,
            snapshot: snapshot.to_bytes(),
            ..Default::default()
        };
        let left = FROZEN_LIMIT.saturating_sub(frozen_at.elapsed());
        if left < SEND_FLOOR {
            tracing::warn!(%app, move_id = id, ?left, "too little time is left to send the unit");
            return Err(MoveFailure::TimedOut);
        }

        target_answers(
            "receive",
            left,
            unit.receive_with_options(receive, call_options(left, RECEIVE_LIMIT)),
        )
        .await?;
        Ok(u32::try_from(frozen_at.elapsed().as_millis()).unwrap_or(u32::MAX))
    }
}

/// Why a capture that failed makes the move end: the reasons the units give, busy for a unit
/// frozen already, which cannot be captured now, and for a unit that is gone or a host that
/// failed, that the unit cannot be moved now.
fn capture_failure(error: &CaptureError) -> MoveFailure {
    tracing::warn!(%error, "cannot capture the unit");
    match error {
        CaptureError::Busy | CaptureError::Frozen => MoveFailure::Busy,
        CaptureError::HoldsHandles => MoveFailure::HoldsHandles,
        CaptureError::Full => MoveFailure::Full,
        _ => MoveFailure::NotMovable,
    }
}

/// Awaits a call to the target for at most `limit`. A refusal, a failure to reach it and a call
/// that runs out of time all end the move with [`MoveFailure::TargetFailed`].
async fn target_answers<T>(
    step: &'static str,
    limit: Duration,
    call: impl Future<Output = Result<T, ConnectError>>,
) -> Result<T, MoveFailure> {
    match tokio::time::timeout(limit, call).await {
        Ok(Ok(answer)) => Ok(answer),
        Ok(Err(error)) => {
            tracing::warn!(step, %error, "the target refused the move or cannot be reached");
            Err(MoveFailure::TargetFailed)
        }

        Err(_) => {
            tracing::warn!(step, "the target did not answer within {limit:?}");
            Err(MoveFailure::TargetFailed)
        }
    }
}
