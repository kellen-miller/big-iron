//! What this machine runs. [`decide`] is the whole rule: from the latest replicated state and the
//! units this machine has, it says what to do with one app's unit. It reads no clock, no timer
//! and no result of a call, so two machines that see the same state and have the same units do the
//! same thing, whatever each saw before.
//!
//! [`Reconciler`] is the one task that loads, adopts, resumes and unloads units. It applies the
//! rule to every app on every state change and on every change of its own (a load ended, a unit
//! was frozen for a move, a snapshot was restored) and tells the request router and the moves,
//! through [`Local::serving`], which unit of each app is running, under which incarnation.
//!
//! The reconciler's table and the engine agree: a unit can be reached by its app's name exactly
//! while the table records it as running. A load and a restore give the reconciler a unit that
//! nothing can reach. It installs a loaded unit in the same step in which it records it as
//! running; a restored unit it keeps, held, out of reach until [`Step::Adopt`] installs it and
//! records it as running, in one step. It unloads a unit by its id, so a step that comes late
//! never removes a newer unit.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use big_iron_mainframe::{AppName, Move, NodeId, Placement, State};
use big_iron_units::{Unit, UnitError, UnitId, Units};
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
    /// Unload whatever is running and load the deployed component fresh under the placement's
    /// incarnation.
    Load,
    /// The unit is not placed here: unload the running unit.
    Retire,
}

/// What the rule makes of one app: the step to take, and whether to drop the unit held for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Decision {
    pub(crate) step: Step,
    /// Drop the held unit, which stops it: it will never be adopted.
    pub(crate) drop_held: bool,
}

/// What `node` does with the unit of an app, given only the latest state's placement and move in
/// progress for it, and the units this machine has. An app that is gone has no placement. A held
/// unit is kept only to be adopted now, or while the move that carried it is still bringing the
/// app here.
pub(crate) fn decide(
    node: NodeId,
    placement: Option<&Placement>,
    moving: Option<&Move>,
    running: Option<&Running>,
    held: Option<&Held>,
) -> Decision {
    let (step, wanted) = match placement {
        Some(placement) if placement.node == node => {
            let step = placed_here(placement, moving, running, held);
            (step, step == Step::Adopt)
        }

        _ => {
            let step = running.map_or(Step::Keep, |_| Step::Retire);
            let coming = held.is_some_and(|held| {
                moving.is_some_and(|moving| moving.id == held.move_id && moving.to == node)
            });
            (step, coming)
        }
    };
    Decision {
        step,
        drop_held: held.is_some() && !wanted,
    }
}

/// The step [`decide`] takes for an app placed here.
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

/// A unit the reconciler records as running: which unit it is, and how it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Recorded {
    pub(crate) unit: UnitId,
    pub(crate) running: Running,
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

/// What the reconciler has made of the apps, as the request router and the moves read it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Serving {
    running: BTreeMap<AppName, Recorded>,
    failed: BTreeMap<AppName, FailedLoad>,
}

impl Serving {
    pub(crate) fn readiness(&self, app: &AppName, incarnation: u64) -> Readiness {
        if self
            .running
            .get(app)
            .map(|recorded| recorded.running.incarnation)
            == Some(incarnation)
        {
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

/// A unit frozen for a move, as the move's source tells the reconciler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Freeze {
    unit: UnitId,
    move_id: u64,
}

/// What the machine's other tasks tell the reconciler.
enum Change {
    /// A unit of the app was captured for a move: it is frozen.
    Frozen { app: AppName, freeze: Freeze },
    /// A snapshot received for the move was restored: the unit, frozen, is held for the app.
    Held {
        app: AppName,
        move_id: u64,
        unit: Unit,
    },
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

    /// Which unit of each app is running, under which incarnation, and which failed to load.
    pub(crate) fn serving(&self) -> watch::Receiver<Arc<Serving>> {
        self.serving.clone()
    }

    /// The unit of `app` that is running, if one is.
    pub(crate) fn running(&self, app: &AppName) -> Option<Recorded> {
        self.serving.borrow().running.get(app).copied()
    }

    /// The app and the incarnation of `unit`, while it is the running unit of its app.
    pub(crate) fn running_unit(&self, unit: UnitId) -> Option<(AppName, u64)> {
        self.serving
            .borrow()
            .running
            .iter()
            .find(|(_, recorded)| recorded.unit == unit)
            .map(|(app, recorded)| (app.clone(), recorded.running.incarnation))
    }

    /// Records that `unit`, of `app`, was captured, and so is frozen, for move `move_id`, of
    /// which this machine is the source. The unit serves again, or goes, when the state shows
    /// the move over. Call it before anything that depends on the freeze is sent.
    pub fn mark_frozen(&self, app: &AppName, unit: UnitId, move_id: u64) {
        let change = Change::Frozen {
            app: app.clone(),
            freeze: Freeze { unit, move_id },
        };
        if self.changes.send(change).is_err() {
            tracing::debug!(%app, move_id, "the reconciler has stopped");
        }
    }

    /// Hands the reconciler `unit`, restored, frozen, from a snapshot received for move
    /// `move_id` of `app`. It is adopted when the placement arrives carrying that move, and
    /// dropped, which stops it, when no move in progress is bringing it here. Call it before
    /// acknowledging the snapshot.
    pub fn hold(&self, app: &AppName, move_id: u64, unit: Unit) {
        let change = Change::Held {
            app: app.clone(),
            move_id,
            unit,
        };
        // A reconciler that has stopped drops the unit with the change.
        if self.changes.send(change).is_err() {
            tracing::debug!(%app, move_id, "the reconciler has stopped");
        }
    }
}

/// Whether the state places `app` on `node` under `incarnation`.
pub(crate) fn placed_under(state: &State, node: NodeId, app: &AppName, incarnation: u64) -> bool {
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

/// A unit restored here, held for the move that carried it, and out of anyone's reach.
struct Holding {
    held: Held,
    unit: Unit,
}

/// The task that owns the table of this machine's units. See the module's documentation.
pub(crate) struct Reconciler {
    node: NodeId,
    units: Arc<Units>,
    state: watch::Receiver<Arc<State>>,
    changes: mpsc::UnboundedReceiver<Change>,
    /// What [`Local::serving`] shows.
    shown: watch::Sender<Arc<Serving>>,
    running: BTreeMap<AppName, Recorded>,
    held: BTreeMap<AppName, Holding>,
    loads: BTreeMap<AppName, Load>,
    /// Aborts every load when dropped. Each ends with the app, the incarnation it loaded under
    /// and the unit, which nothing can reach yet.
    loading: JoinSet<(AppName, u64, Result<Unit, UnitError>)>,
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
            let state = self.take_notes();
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

    /// Takes every waiting note and gives the latest state, the one to apply the rule to.
    ///
    /// The rule must see no state without the notes queued before it, and no note without the
    /// state it depends on. A note is always queued before any state that depends on it can be
    /// published: `Receive` holds its unit before it answers, and the source proposes the move's
    /// completion only after that answer; the source notes a freeze before it sends the
    /// snapshot. The state is read before the notes are taken, so every note queued before it is
    /// taken with it. A note also depends on the state its sender saw, as a held unit depends on
    /// one that shows its move, and that may be newer than the state just read. So both are done
    /// again for as long as the watch changed across the taking: then every note taken was queued
    /// while the latest state was the one returned, or an older one.
    fn take_notes(&mut self) -> Arc<State> {
        loop {
            let state = Arc::clone(&self.state.borrow_and_update());
            while let Ok(change) = self.changes.try_recv() {
                self.note(change);
            }

            if !self.state.has_changed().unwrap_or(false) {
                return state;
            }
        }
    }

    fn note(&mut self, change: Change) {
        match change {
            Change::Frozen { app, freeze } => match self.running.get_mut(&app) {
                Some(recorded) if recorded.unit == freeze.unit => {
                    recorded.running.frozen_for = Some(freeze.move_id);
                }

                // The source takes the id of the unit it freezes from [`Local::running`], so a
                // unit that is not the running one now was replaced or unloaded since, and there
                // is nothing left for the note to apply to.
                _ => {
                    tracing::debug!(%app, unit = %freeze.unit, "the unit frozen for a move is gone")
                }
            },

            // A unit held before for the app is dropped, which stops it.
            Change::Held { app, move_id, unit } => {
                let held = Held { move_id };
                self.held.insert(app, Holding { held, unit });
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
            let decision = decide(
                node,
                placement,
                state.moving(&app),
                self.running.get(&app).map(|recorded| &recorded.running),
                self.held.get(&app).map(|holding| &holding.held),
            );
            let loading = placement
                .filter(|_| decision.step == Step::Load)
                .map(|placement| placement.incarnation);
            if let Some(load) = self.loads.get(&app)
                && Some(load.incarnation) != loading
            {
                load.task.abort();
                self.loads.remove(&app);
            }

            self.carry_out(state, &app, decision).await;
        }
    }

    /// Does what the rule decided to `app`'s units.
    async fn carry_out(&mut self, state: &State, app: &AppName, decision: Decision) {
        // Dropping the held unit stops it.
        if decision.drop_held
            && let Some(Holding { held, unit }) = self.held.remove(app)
        {
            let move_id = held.move_id;
            tracing::info!(%app, move_id, unit = %unit.id(), "dropped the unit held for a move");
        }

        match decision.step {
            Step::Keep => {}
            Step::Resume => {
                if let Some(recorded) = self.running.get_mut(app) {
                    recorded.running.frozen_for = None;
                }

                self.resume(app).await;
            }

            Step::Adopt => self.adopt(state, app).await,
            Step::Load => self.start_load(state, app),
            Step::Retire => {
                if let Some(recorded) = self.running.remove(app) {
                    self.units.unload(recorded.unit);
                }
            }
        }
    }

    /// Makes the unit held for `app` its running unit under the placement's incarnation: it is
    /// installed under the app's name, replacing any unit the table records as running, and
    /// recorded in the same step, and then serves.
    async fn adopt(&mut self, state: &State, app: &AppName) {
        let Some(placement) = state.placement(app) else {
            return;
        };
        let Some(holding) = self.held.remove(app) else {
            return;
        };
        let unit = holding.unit.id();
        tracing::info!(%app, incarnation = placement.incarnation, %unit, "adopted the unit a move carried");
        self.units.install(app.as_str(), holding.unit);
        let running = Running {
            incarnation: placement.incarnation,
            frozen_for: None,
        };
        self.running.insert(app.clone(), Recorded { unit, running });
        self.resume(app).await;
    }

    /// Unloads the running unit of `app` and starts loading its deployed component under the
    /// placement's incarnation, unless that load is under way or has failed.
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

        if let Some(recorded) = self.running.remove(app) {
            self.units.unload(recorded.unit);
        }

        // Compiling takes seconds on a slow machine, so it runs beside this loop and the request
        // handlers. The unit it gives is out of reach until it is recorded.
        let units = Arc::clone(&self.units);
        let name = app.clone();
        let component = record.component.clone();
        let task = self.loading.spawn(async move {
            let result = units.load(component.bytes()).await;
            (name, incarnation, result)
        });
        self.loads.insert(app.clone(), Load { incarnation, task });
    }

    /// Lets `app`'s running unit serve. A unit the engine no longer has cannot: it is forgotten,
    /// and the rule decides again at once.
    async fn resume(&mut self, app: &AppName) {
        let Some(recorded) = self.running.get(app) else {
            return;
        };
        if let Err(error) = self.units.resume(recorded.unit).await {
            tracing::warn!(%app, %error, "cannot resume the unit");
            self.running.remove(app);
            self.again = true;
        }
    }

    /// Records how the load of `app` under `incarnation` ended, once the latest state agrees the
    /// unit is still wanted. A unit that is wanted is installed under the app's name and recorded
    /// as running in the same step. A load that finished for an incarnation that is no longer
    /// placed here is thrown away, and so is one given up, which may still have finished: nothing
    /// could reach its unit, and dropping the unit stops it.
    fn loaded(&mut self, app: &AppName, incarnation: u64, result: Result<Unit, UnitError>) {
        let wanted = self
            .loads
            .get(app)
            .is_some_and(|load| load.incarnation == incarnation);
        if wanted {
            self.loads.remove(app);
        }

        let counts = wanted && placed_under(&self.state.borrow(), self.node, app, incarnation);
        match result {
            Ok(unit) if counts => {
                let id = unit.id();
                tracing::info!(%app, incarnation, kind = ?unit.kind(), unit = %id, "unit loaded");
                self.units.install(app.as_str(), unit);
                let running = Running {
                    incarnation,
                    frozen_for: None,
                };
                self.running
                    .insert(app.clone(), Recorded { unit: id, running });
            }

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

    /// Shows the router and the moves what is running and what failed to load, if that changed.
    fn publish(&self) {
        let next = Serving {
            running: self.running.clone(),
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
mod tests;
