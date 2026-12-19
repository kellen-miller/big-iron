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
//! A move that ran out of time, on the source's clock or on the target's, is aborted as timed
//! out; one whose target refuses it, cannot run the component included, cannot be reached or
//! fails otherwise, as failed by the target. A unit that cannot be captured here is aborted for
//! the reason the capture gives.
//!
//! What a move promises a request that waits for the unit. [`FROZEN_LIMIT`] covers from the start
//! of the capture to the target's acknowledgement of the snapshot, and nothing after it. What
//! follows is not bounded by it: the mainframe committing the end of the move, then the target
//! applying that and adopting the unit, or, for an abort, this machine applying it and resuming
//! its own. That is milliseconds on machines that keep up, and longer on one that lags; with no
//! leader nothing commits, and requests fail as they do for any app. A capture waits for the
//! requests in flight for at most [`CAPTURE_PATIENCE`], but its own work has no limit and cannot
//! be cut short: one that leaves less than [`SEND_FLOOR`] of the limit is not sent, and the move
//! is aborted, so a capture that outlasts the limit adds only what follows to its own length. The
//! frozen time a completed move reports is what the limit covers, from the start of the capture
//! to the acknowledgement: it is not how long a waiting request waited. The source never lets
//! its unit serve again on its own clock: its completion may already be committed, and the target
//! may already serve.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use big_iron_mainframe::{AppName, Command, MoveCommand, MoveFailure, NodeId, Outcome, State};
use big_iron_proto::generated::bigiron::v1 as proto;
use big_iron_units::{CaptureError, UnitId, Units};
use connectrpc::{ConnectError, ErrorCode};
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::consensus::{Consensus, call_options};
use crate::join::unix_now;
use crate::leader::MOVE_LIMIT;
use crate::local::Local;
use crate::transport::{DEFAULT_MESSAGE_LIMIT, MAX_DEADLINE, Peer, Peers};
use crate::unit_service::RECEIVE_LIMIT;

/// How long the target may take to prepare: it compiles the app's component and starts an
/// instance, with nothing cached, which on a machine starved of CPU (an emulated one whose host
/// is busy) took over 30 seconds. Preparing freezes nothing, so no request waits on it and a
/// longer limit costs only time. It, [`FROZEN_LIMIT`] and [`LEADER_ROOM`] fit inside the leader's
/// limit for a whole move, and it fits inside the largest time limit a machine's server accepts;
/// both are checked below.
const PREPARE_LIMIT: Duration = Duration::from_secs(60);
/// What the leader's limit for a whole move must leave, beyond [`PREPARE_LIMIT`] and
/// [`FROZEN_LIMIT`], for the move to begin and for its end to be proposed, with a leader that may
/// change in between.
const LEADER_ROOM: Duration = Duration::from_secs(30);

const _: () = assert!(
    PREPARE_LIMIT.as_secs() + FROZEN_LIMIT.as_secs() + LEADER_ROOM.as_secs()
        <= MOVE_LIMIT.as_secs(),
    "a move that prepares and freezes as long as its limits allow must end before the leader gives it up"
);
const _: () = assert!(
    PREPARE_LIMIT.as_secs() <= MAX_DEADLINE.as_secs(),
    "a machine's server must accept the time limit of a prepare"
);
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
                    tracing::warn!(%app, move_id = id, %command, %error, "cannot propose the end of the move; trying again");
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

/// Awaits a call to the target for at most `limit`. A call that runs out of time, here or on the
/// target, ends the move with [`MoveFailure::TimedOut`]; any refusal and a failure to reach the
/// target, with [`MoveFailure::TargetFailed`]. A `Prepare` the target refuses because it cannot
/// run the component is the target's failure too: a start that timed out on a loaded machine, or
/// a host error there, says nothing about whether the unit can move, and a drain tries it again.
async fn target_answers<T>(
    step: &'static str,
    limit: Duration,
    call: impl Future<Output = Result<T, ConnectError>>,
) -> Result<T, MoveFailure> {
    let Ok(answer) = tokio::time::timeout(limit, call).await else {
        tracing::warn!(step, "the target did not answer within {limit:?}");
        return Err(MoveFailure::TimedOut);
    };
    answer.map_err(|error| {
        tracing::warn!(step, %error, "the target refused the move or cannot be reached");
        if error.code == ErrorCode::DeadlineExceeded {
            MoveFailure::TimedOut
        } else {
            MoveFailure::TargetFailed
        }
    })
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};

    use big_iron_identity::{Authority, Identity, PendingIdentity, Role};

    use super::*;
    use crate::ingress::Calls;
    use crate::transport::{BoundListener, RouteTable, Services};
    use crate::two_machines::{NOW, OTHER, THIS, app, apply, placed_on};
    use crate::unit_service::{Handover, METHODS};

    /// A way a call to the target can end, and what the source then reports of the move.
    struct Ending {
        answer: ConnectError,
        reported: MoveFailure,
    }

    #[tokio::test]
    async fn a_call_that_runs_out_of_the_sources_time_is_timed_out() {
        let unanswered = pending::<Result<(), ConnectError>>();

        let ended = target_answers("receive", Duration::from_millis(10), unanswered).await;

        assert_eq!(ended, Err(MoveFailure::TimedOut));
    }

    #[tokio::test]
    async fn what_the_target_answers_decides_why_the_move_ends() {
        let endings = [
            Ending {
                answer: ConnectError::deadline_exceeded("did not restore web"),
                reported: MoveFailure::TimedOut,
            },
            // A target that cannot run the component fails the move, not the unit.
            Ending {
                answer: ConnectError::failed_precondition("this machine cannot run web: no"),
                reported: MoveFailure::TargetFailed,
            },
            Ending {
                answer: ConnectError::failed_precondition("the state does not show move 1"),
                reported: MoveFailure::TargetFailed,
            },
            Ending {
                answer: ConnectError::unavailable("connection refused"),
                reported: MoveFailure::TargetFailed,
            },
        ];
        for Ending { answer, reported } in endings {
            let call = ready(Err::<(), _>(answer));

            let ended = target_answers("prepare", Duration::from_secs(5), call).await;

            assert_eq!(ended, Err(reported));
        }
    }

    /// The identity of `node`, issued by `authority`.
    fn machine_identity(authority: &Authority, node: NodeId) -> Identity {
        let pending = PendingIdentity::generate().expect("a key");
        let role = Role::Machine { node };
        let issued = authority
            .issue(&pending.public_key(), &role)
            .expect("issued");
        let certificate = authority.certificate().clone();
        let fingerprint = certificate.fingerprint();
        pending
            .complete(issued, certificate, &fingerprint)
            .expect("an identity")
    }

    /// A `Prepare` goes from the machine the app is on to the target over real TLS, as the source
    /// sends it, and a target that refuses it ends the move as the target's failure, which a
    /// drain tries again: for a component that cannot be loaded there as for a `Prepare` of a
    /// move the target's state does not show.
    #[tokio::test]
    async fn a_prepare_the_target_refuses_ends_the_move_as_the_targets_failure() {
        let authority = Authority::create().expect("an authority");
        let mut state = placed_on(OTHER, b"not a component");
        let begin = MoveCommand::Begin {
            id: 1,
            app: app(),
            to: THIS,
            now: NOW,
        };
        apply(&mut state, &Command::Move(begin));
        let (_published, states) = tokio::sync::watch::channel(Arc::new(state));
        let units = Arc::new(Units::start(Arc::new(Calls::default())).expect("units"));
        let (local, _reconciler) = Local::new(THIS, Arc::clone(&units), states.clone());
        let handover = Arc::new(Handover::new(THIS, units, states, local));
        let services = Services::new().add(handover, &METHODS);
        let table = RouteTable {
            routes: Vec::new(),
            services,
        };
        let listener = BoundListener::bind("127.0.0.1:0".parse().expect("an address"))
            .await
            .expect("bound");
        let target = Peer {
            node: THIS,
            address: listener.address(),
        };
        let serving = listener
            .serve(&machine_identity(&authority, THIS), table)
            .expect("serving");
        let peers = Peers::new(&machine_identity(&authority, OTHER)).expect("peers");
        let unit = peers.unit(&target);

        // A move the target's state shows, of a component it cannot load; and a move it does not.
        for move_id in [1, 0] {
            let prepare = proto::PrepareRequest {
                app: app().to_string(),
                move_id,
                ..Default::default()
            };
            let call = unit
                .prepare_with_options(prepare, call_options(PREPARE_LIMIT, DEFAULT_MESSAGE_LIMIT));

            let ended = target_answers("prepare", PREPARE_LIMIT, call).await;

            assert_eq!(
                ended.map(|_| ()),
                Err(MoveFailure::TargetFailed),
                "move {move_id}"
            );
        }

        serving.stop().await;
    }
}
