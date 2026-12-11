//! What this machine runs. [`decide`] is the whole rule: from the latest replicated state and the
//! units this machine has, it says what to do with one app's unit. It reads no clock, no timer
//! and no result of a call, so two machines that see the same state and have the same units do the
//! same thing, whatever each saw before.
//!
//! [`Reconciler`] is the one task that loads, adopts, resumes and unloads units. It applies the
//! rule to every app on every state change and on every change of its own (a load ended, a unit
//! was frozen for a move, a snapshot was restored) and tells the request router, through
//! [`Local::serving`], which incarnation of each app is running.
//!
//! The engine keeps one unit per app name, so an app has either a running unit or a held one in
//! it, never both. A held unit is the one restored from a snapshot; [`Step::Adopt`] turns it into
//! the running unit without touching the engine's slot.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use big_iron_mainframe::{AppName, Move, NodeId, Placement, State};
use big_iron_units::{UnitError, UnitKind, Units};
use tokio::sync::{mpsc, watch};
use tokio::task::{AbortHandle, JoinSet};

/// A unit that is loaded here and serves, or would serve if it were not frozen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Running {
    /// The incarnation of the placement it was loaded under.
    pub(crate) incarnation: u64,
    /// The move this machine, as the source, froze it for.
    pub(crate) frozen_for: Option<u64>,
}

/// A unit restored here from the snapshot a move carried, frozen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Held {
    pub(crate) move_id: u64,
}

/// What to do with one app's unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Nothing.
    Keep,
    /// Let the running unit serve again: the move it was frozen for is over.
    Resume,
    /// The held unit becomes the running unit under the placement's incarnation, and serves.
    Adopt,
    /// Unload whatever is running, drop whatever is held, and load the deployed component fresh
    /// under the placement's incarnation.
    Load,
    /// The unit is not placed here. Unload the running unit, and drop the held one when no move
    /// in progress is bringing it here.
    Retire { unload: bool, drop_held: bool },
}

/// What `node` does with the unit of an app, given only the latest state's placement and move in
/// progress for it, and the units this machine has. An app that is gone has no placement.
pub(crate) fn decide(
    node: NodeId,
    placement: Option<&Placement>,
    moving: Option<&Move>,
    running: Option<&Running>,
    held: Option<&Held>,
) -> Step {
    match placement {
        Some(placement) if placement.node == node => placed_here(placement, moving, running, held),
        _ => {
            let unload = running.is_some();
            let wanted = held.is_some_and(|held| {
                moving.is_some_and(|moving| moving.id == held.move_id && moving.to == node)
            });
            let drop_held = held.is_some() && !wanted;
            if unload || drop_held {
                Step::Retire { unload, drop_held }
            } else {
                Step::Keep
            }
        }
    }
}

/// [`decide`] for an app placed here.
fn placed_here(
    placement: &Placement,
    moving: Option<&Move>,
    running: Option<&Running>,
    held: Option<&Held>,
) -> Step {
    if let Some(running) = running.filter(|running| running.incarnation == placement.incarnation) {
        return match running.frozen_for {
            Some(id) if moving.map(|moving| moving.id) != Some(id) => Step::Resume,
            _ => Step::Keep,
        };
    }

    match (placement.carried, held) {
        (Some(carried), Some(held)) if held.move_id == carried => Step::Adopt,
        _ => Step::Load,
    }
}

/// Why a component could not be loaded, for as long as the placement has the same incarnation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FailedLoad {
    incarnation: u64,
    reason: String,
}

/// How an incarnation of an app stands on this machine.
pub(crate) enum Readiness {
    /// Loaded, or adopted, and serving or ready to serve.
    Running,
    /// Its component could not be loaded, for this reason.
    Failed(String),
    /// Not yet: a load or an adoption may be under way.
    Pending,
}

/// What the reconciler has made of the apps, as the request router reads it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Serving {
    running: BTreeMap<AppName, u64>,
    failed: BTreeMap<AppName, FailedLoad>,
}

impl Serving {
    pub(crate) fn readiness(&self, app: &AppName, incarnation: u64) -> Readiness {
        if self.running.get(app) == Some(&incarnation) {
            return Readiness::Running;
        }

        match self.failed.get(app) {
            Some(failed) if failed.incarnation == incarnation => {
                Readiness::Failed(failed.reason.clone())
            }

            _ => Readiness::Pending,
        }
    }
}

/// What the machine's other tasks tell the reconciler.
enum Change {
    /// The running unit of the app was captured for the move: it is frozen.
    Frozen { app: AppName, move_id: u64 },
    /// A snapshot received for the move was restored under the app: a frozen unit is held.
    Held { app: AppName, move_id: u64 },
}

/// The reconciler as the rest of the machine uses it.
#[derive(Clone)]
pub struct Local {
    changes: mpsc::UnboundedSender<Change>,
    serving: watch::Receiver<Arc<Serving>>,
}

impl Local {
    /// The handle and the task that serves it. Nothing happens until the task runs.
    pub(crate) fn new(
        node: NodeId,
        units: Arc<Units>,
        state: watch::Receiver<Arc<State>>,
    ) -> (Local, Reconciler) {
        let (changes, incoming) = mpsc::unbounded_channel();
        let (shown, serving) = watch::channel(Arc::new(Serving::default()));
        let reconciler = Reconciler {
            node,
            units,
            state,
            changes: incoming,
            shown,
            running: BTreeMap::new(),
            held: BTreeMap::new(),
            loads: BTreeMap::new(),
            loading: JoinSet::new(),
            failed: BTreeMap::new(),
            again: false,
        };
        (Local { changes, serving }, reconciler)
    }

    /// Which incarnation of each app is running, or has failed to load.
    pub(crate) fn serving(&self) -> watch::Receiver<Arc<Serving>> {
        self.serving.clone()
    }

    /// The incarnation `app`'s running unit has, if one is running.
    pub(crate) fn incarnation(&self, app: &AppName) -> Option<u64> {
        self.serving.borrow().running.get(app).copied()
    }

    /// Records that the running unit of `app` was captured, and so is frozen, for move
    /// `move_id`, of which this machine is the source. The unit serves again, or goes, when the
    /// state shows the move over.
    pub fn mark_frozen(&self, app: &AppName, move_id: u64) {
        let change = Change::Frozen {
            app: app.clone(),
            move_id,
        };
        if self.changes.send(change).is_err() {
            tracing::debug!(%app, move_id, "the reconciler has stopped");
        }
    }

    /// Records that a snapshot received for move `move_id` was restored under `app`, and the
    /// unit is frozen. It is adopted when the placement arrives carrying that move, and dropped
    /// when no move in progress is bringing it here.
    pub fn hold(&self, app: &AppName, move_id: u64) {
        let change = Change::Held {
            app: app.clone(),
            move_id,
        };
        if self.changes.send(change).is_err() {
            tracing::debug!(%app, move_id, "the reconciler has stopped");
        }
    }
}

/// Whether the state places `app` on `node` under `incarnation`.
fn placed_under(state: &State, node: NodeId, app: &AppName, incarnation: u64) -> bool {
    state
        .app(app)
        .and_then(|_| state.placement(app))
        .is_some_and(|placement| placement.node == node && placement.incarnation == incarnation)
}

/// A load under way.
struct Load {
    incarnation: u64,
    task: AbortHandle,
}

/// The task that owns the table of this machine's units. See the module's documentation.
pub(crate) struct Reconciler {
    node: NodeId,
    units: Arc<Units>,
    state: watch::Receiver<Arc<State>>,
    changes: mpsc::UnboundedReceiver<Change>,
    /// What [`Local::serving`] shows.
    shown: watch::Sender<Arc<Serving>>,
    running: BTreeMap<AppName, Running>,
    held: BTreeMap<AppName, Held>,
    loads: BTreeMap<AppName, Load>,
    /// Aborts every load when dropped. Each ends with the app, the incarnation it loaded under
    /// and how.
    loading: JoinSet<(AppName, u64, Result<UnitKind, UnitError>)>,
    /// The load that failed, by app, kept while the placement has the same incarnation.
    failed: BTreeMap<AppName, FailedLoad>,
    /// Set when a step found the table out of line with the engine: reconcile again at once.
    again: bool,
}

impl Reconciler {
    /// Runs until the state stops changing or every handle is gone: on every state change,
    /// every change a handle reports and every load that ends, it applies [`decide`] to every
    /// app and publishes what is running.
    pub(crate) async fn run(mut self) {
        loop {
            let state = Arc::clone(&self.state.borrow_and_update());
            self.reconcile(&state).await;
            self.publish();
            if self.again {
                self.again = false;
                continue;
            }

            tokio::select! {
                changed = self.state.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                change = self.changes.recv() => {
                    match change {
                        Some(change) => self.note(change),
                        None => return,
                    }
                }
                Some(ended) = self.loading.join_next(), if !self.loading.is_empty() => {
                    // A load that was given up ends cancelled; there is nothing to record.
                    if let Ok((app, incarnation, result)) = ended {
                        self.loaded(&app, incarnation, result);
                    }
                }
            }
        }
    }

    fn note(&mut self, change: Change) {
        match change {
            Change::Frozen { app, move_id } => {
                if let Some(running) = self.running.get_mut(&app) {
                    running.frozen_for = Some(move_id);
                }
            }

            Change::Held { app, move_id } => {
                self.held.insert(app, Held { move_id });
            }
        }
    }

    /// Applies [`decide`] to every app the state or the table knows. A load under way survives
    /// only a [`Step::Load`] of its own incarnation. A failure is forgotten once the placement
    /// has another incarnation, or is elsewhere.
    ///
    /// The incarnation makes a comparison of components redundant: the state gives a placed app
    /// a new one whenever its component is replaced, and gives one for the same bytes as well.
    async fn reconcile(&mut self, state: &State) {
        let node = self.node;
        self.failed
            .retain(|app, failed| placed_under(state, node, app, failed.incarnation));
        let apps: BTreeSet<AppName> = state
            .apps()
            .map(|(app, _)| app.clone())
            .chain(self.running.keys().cloned())
            .chain(self.held.keys().cloned())
            .chain(self.loads.keys().cloned())
            .collect();
        for app in apps {
            let placement = state.app(&app).and_then(|_| state.placement(&app));
            let step = decide(
                node,
                placement,
                state.moving(&app),
                self.running.get(&app),
                self.held.get(&app),
            );
            let loading = placement
                .filter(|_| step == Step::Load)
                .map(|placement| placement.incarnation);
            if let Some(load) = self.loads.get(&app)
                && Some(load.incarnation) != loading
            {
                load.task.abort();
                self.loads.remove(&app);
            }

            self.carry_out(state, &app, step).await;
        }
    }

    /// Does `step` to `app`'s unit.
    async fn carry_out(&mut self, state: &State, app: &AppName, step: Step) {
        match step {
            Step::Keep => {}
            Step::Resume => {
                if let Some(running) = self.running.get_mut(app) {
                    running.frozen_for = None;
                }

                self.resume(app).await;
            }

            Step::Adopt => {
                let Some(placement) = state.placement(app) else {
                    return;
                };
                tracing::info!(%app, incarnation = placement.incarnation, "adopted the unit a move carried");
                self.held.remove(app);
                self.running.insert(
                    app.clone(),
                    Running {
                        incarnation: placement.incarnation,
                        frozen_for: None,
                    },
                );
                self.resume(app).await;
            }

            Step::Load => self.start_load(state, app),
            Step::Retire { unload, drop_held } => {
                if unload {
                    self.running.remove(app);
                }

                if drop_held {
                    self.held.remove(app);
                }

                self.units.unload(app.as_str());
            }
        }
    }

    /// Unloads whatever `app` has and starts loading its deployed component under the placement's
    /// incarnation, unless that load is under way or has failed.
    fn start_load(&mut self, state: &State, app: &AppName) {
        let (Some(record), Some(placement)) = (state.app(app), state.placement(app)) else {
            return;
        };
        let incarnation = placement.incarnation;
        let loading = self.loads.get(app).map(|load| load.incarnation);
        let failed = self.failed.get(app).map(|failed| failed.incarnation);
        if [loading, failed].contains(&Some(incarnation)) {
            return;
        }

        self.running.remove(app);
        self.held.remove(app);
        self.units.unload(app.as_str());

        // Compiling takes seconds on a slow machine, so it runs beside this loop and the request
        // handlers.
        let units = Arc::clone(&self.units);
        let name = app.clone();
        let component = record.component.clone();
        let task = self.loading.spawn(async move {
            let result = units.load(name.as_str(), component.bytes()).await;
            (name, incarnation, result)
        });
        self.loads.insert(app.clone(), Load { incarnation, task });
    }

    /// Lets `app`'s unit serve. A unit the engine no longer has cannot: it is forgotten, and the
    /// rule decides again at once.
    async fn resume(&mut self, app: &AppName) {
        if let Err(error) = self.units.resume(app.as_str()).await {
            tracing::warn!(%app, %error, "cannot resume the unit");
            self.running.remove(app);
            self.again = true;
        }
    }

    /// Records how the load of `app` under `incarnation` ended, once the latest state agrees the
    /// unit is still wanted: a load that finished for an incarnation that is no longer placed
    /// here is thrown away, and so is one given up, which may still have finished. What either
    /// left in the engine is unloaded unless the app has another unit loading, running or held.
    fn loaded(&mut self, app: &AppName, incarnation: u64, result: Result<UnitKind, UnitError>) {
        let wanted = self
            .loads
            .get(app)
            .is_some_and(|load| load.incarnation == incarnation);
        if wanted {
            self.loads.remove(app);
        }

        let counts = wanted && placed_under(&self.state.borrow(), self.node, app, incarnation);
        match result {
            Ok(kind) if counts => {
                tracing::info!(%app, incarnation, ?kind, "unit loaded");
                self.running.insert(
                    app.clone(),
                    Running {
                        incarnation,
                        frozen_for: None,
                    },
                );
            }

            Ok(_) if !self.occupied(app) => self.units.unload(app.as_str()),
            Err(error) if counts => {
                let reason = error.to_string().replace('\n', " ");
                tracing::warn!(%app, incarnation, %reason, "unit failed to load; it is not tried again");
                self.failed.insert(
                    app.clone(),
                    FailedLoad {
                        incarnation,
                        reason,
                    },
                );
            }

            Ok(_) | Err(_) => {}
        }
    }

    /// Whether `app` has a unit loading, running or held.
    fn occupied(&self, app: &AppName) -> bool {
        self.loads.contains_key(app)
            || self.running.contains_key(app)
            || self.held.contains_key(app)
    }

    /// Shows the router what is running and what failed to load, if that changed.
    fn publish(&self) {
        let next = Serving {
            running: self
                .running
                .iter()
                .map(|(app, running)| (app.clone(), running.incarnation))
                .collect(),
            failed: self.failed.clone(),
        };
        self.shown.send_if_modified(|current| {
            if **current == next {
                return false;
            }

            *current = Arc::new(next);
            true
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const THIS: NodeId = 1;
    const OTHER: NodeId = 2;
    const THIRD: NodeId = 3;
    const UNLOAD: Step = Step::Retire {
        unload: true,
        drop_held: false,
    };
    const DROP: Step = Step::Retire {
        unload: false,
        drop_held: true,
    };

    /// One situation of one app on this machine (node 1) and what the rule makes of it.
    struct Case {
        name: &'static str,
        placement: Option<Placement>,
        moving: Option<Move>,
        running: Option<Running>,
        held: Option<Held>,
        expected: Step,
    }

    fn placed(node: NodeId, incarnation: u64, carried: Option<u64>) -> Option<Placement> {
        Some(Placement {
            node,
            incarnation,
            carried,
        })
    }

    fn moving(id: u64, to: NodeId) -> Option<Move> {
        Some(Move {
            id,
            to,
            started_at: 0,
        })
    }

    fn running(incarnation: u64, frozen_for: Option<u64>) -> Option<Running> {
        Some(Running {
            incarnation,
            frozen_for,
        })
    }

    fn held(move_id: u64) -> Option<Held> {
        Some(Held { move_id })
    }

    fn case(
        name: &'static str,
        (placement, moving): (Option<Placement>, Option<Move>),
        (running, held): (Option<Running>, Option<Held>),
        expected: Step,
    ) -> Case {
        Case {
            name,
            placement,
            moving,
            running,
            held,
            expected,
        }
    }

    #[test]
    fn the_rule_decides_from_the_latest_state_and_the_units_alone() {
        let cases = [
            case(
                "a fresh placement loads",
                (placed(THIS, 1, None), None),
                (None, None),
                Step::Load,
            ),
            case(
                "the unit of the placement's incarnation stays",
                (placed(THIS, 1, None), None),
                (running(1, None), None),
                Step::Keep,
            ),
            case(
                "a redeploy, the same node under a new incarnation, reloads",
                (placed(THIS, 2, None), None),
                (running(1, None), None),
                Step::Load,
            ),
            case(
                "a placement that moved away unloads",
                (placed(OTHER, 2, Some(1)), None),
                (running(1, None), None),
                UNLOAD,
            ),
            case(
                "an app that is gone unloads",
                (None, None),
                (running(1, None), None),
                UNLOAD,
            ),
            case(
                "an app that is gone and has nothing here has nothing to do",
                (None, None),
                (None, None),
                Step::Keep,
            ),
            case(
                "a frozen source resumes when its move is gone",
                (placed(THIS, 1, None), None),
                (running(1, Some(3)), None),
                Step::Resume,
            ),
            case(
                "a frozen source stays frozen while its move is in progress",
                (placed(THIS, 1, None), moving(3, OTHER)),
                (running(1, Some(3)), None),
                Step::Keep,
            ),
            case(
                "a frozen source resumes when another move is in progress",
                (placed(THIS, 1, None), moving(4, OTHER)),
                (running(1, Some(3)), None),
                Step::Resume,
            ),
            case(
                "a frozen source unloads when the placement left",
                (placed(OTHER, 2, Some(3)), None),
                (running(1, Some(3)), None),
                UNLOAD,
            ),
            case(
                "a target keeps its held unit while the move is in progress",
                (placed(OTHER, 1, None), moving(3, THIS)),
                (None, held(3)),
                Step::Keep,
            ),
            case(
                "a target adopts its held unit when the placement carries the move",
                (placed(THIS, 2, Some(3)), None),
                (None, held(3)),
                Step::Adopt,
            ),
            case(
                "a target drops its held unit when the move is gone",
                (placed(OTHER, 1, None), None),
                (None, held(3)),
                DROP,
            ),
            case(
                "a target drops its held unit when the move in progress is another's",
                (placed(OTHER, 1, None), moving(4, THIS)),
                (None, held(3)),
                DROP,
            ),
            case(
                "a target drops its held unit when the move goes to another machine",
                (placed(OTHER, 1, None), moving(3, THIRD)),
                (None, held(3)),
                DROP,
            ),
            case(
                "an app that is gone drops its held unit",
                (None, None),
                (None, held(3)),
                DROP,
            ),
            case(
                "B adopts a unit when its move to B completed and B's move to C began",
                (placed(THIS, 2, Some(1)), moving(2, THIRD)),
                (None, held(1)),
                Step::Adopt,
            ),
            case(
                "B is then the source of the move that began",
                (placed(THIS, 2, Some(1)), moving(2, THIRD)),
                (running(2, None), None),
                Step::Keep,
            ),
            case(
                "a move there and back adopts the returning snapshot, not the stale frozen unit",
                (placed(THIS, 3, Some(2)), None),
                (running(1, Some(1)), held(2)),
                Step::Adopt,
            ),
            case(
                "a held unit of an older move does not serve a newer one",
                (placed(THIS, 5, Some(4)), None),
                (None, held(2)),
                Step::Load,
            ),
            case(
                "a held unit does not serve a placement that carried nothing",
                (placed(THIS, 2, None), None),
                (None, held(2)),
                Step::Load,
            ),
            case(
                "a placement that carries a move with no unit held loads",
                (placed(THIS, 2, Some(1)), None),
                (None, None),
                Step::Load,
            ),
        ];
        for case in cases {
            let step = decide(
                THIS,
                case.placement.as_ref(),
                case.moving.as_ref(),
                case.running.as_ref(),
                case.held.as_ref(),
            );
            assert_eq!(step, case.expected, "{}", case.name);
        }
    }
}
