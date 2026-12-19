//! The replicated rules for apps: how one is deployed, where its unit is placed and what is
//! kept of the unit's restarts.

use std::fmt;

use super::{
    APPS_BUDGET, AppRecord, COMPONENT_LIMIT, MachineStatus, NodeId, OVER_BUDGET, Outcome,
    Placement, RestartReason, State, UnitRestart,
};
use crate::app::{AppName, Component};

/// The port a machine serves the mainframe on, which no app may take.
const MAINFRAME_PORT: u16 = 7443;
/// Ports below this are not offered to apps.
const FIRST_APP_PORT: u16 = 1024;
/// The reason of a command that needs a new incarnation when the counter is at its largest.
pub(super) const NO_INCARNATION_LEFT: &str = "no incarnation is left";

/// A change to an app or to its unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppCommand {
    /// Deploys a new app, or replaces the component of a deployed one.
    Deploy {
        name: AppName,
        port: u16,
        component: Component,
    },
    /// Places the unit of `app` on `node`, under a new incarnation.
    Place { app: AppName, node: NodeId },
    /// Records that the machine running the unit of `app` restarted it. The unit ran under
    /// `incarnation`, and `at` is when the machine saw it restart. Applied only while the app's
    /// placement still has that incarnation, and no later restart of it is noted.
    NoteRestart {
        app: AppName,
        incarnation: u64,
        reason: RestartReason,
        at: u64,
    },
}

impl fmt::Display for AppCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AppCommand::Deploy { name, port, .. } => write!(f, "deploy app {name} on port {port}"),
            AppCommand::Place { app, node } => write!(f, "place app {app} on node {node}"),
            AppCommand::NoteRestart {
                app, incarnation, ..
            } => write!(f, "note a restart of app {app} incarnation {incarnation}"),
        }
    }
}

/// Checks what a deploy asks for without the state: the port is one apps may take and the
/// component of `size` bytes is neither empty nor over [`COMPONENT_LIMIT`].
fn check_app_request(port: u16, size: usize) -> Result<(), &'static str> {
    if port < FIRST_APP_PORT || port == MAINFRAME_PORT {
        return Err("an app port must be 1024 or above and not 7443");
    }

    if size == 0 {
        return Err("the component is empty");
    }

    if size > COMPONENT_LIMIT {
        return Err("the component is larger than 16 MiB");
    }

    Ok(())
}

impl State {
    pub(super) fn apply_app(&mut self, command: &AppCommand) -> Outcome {
        match command {
            AppCommand::Deploy {
                name,
                port,
                component,
            } => self.deploy(name, *port, component),
            AppCommand::Place { app, node } => self.place(app, *node),
            AppCommand::NoteRestart {
                app,
                incarnation,
                reason,
                at,
            } => self.note_unit_restart(app, *incarnation, *reason, *at),
        }
    }

    /// Implements `Deploy(a)` of `specs/Placement.tla`: a new app is recorded with no placement.
    /// Deploying an app again on the same port replaces its component and keeps its machine, but
    /// gives the placement a new incarnation, so the machine starts the unit empty even when the
    /// component is the same; changing its port is not supported. The components of all apps, as
    /// they would be after this deploy, must fit in [`APPS_BUDGET`].
    fn deploy(&mut self, name: &AppName, port: u16, component: &Component) -> Outcome {
        let size = component.bytes().len();
        if let Err(reason) = check_app_request(port, size) {
            return Outcome::rejected(reason);
        }

        if let Err(reason) = self.check_fit(name, port, size) {
            return Outcome::Rejected { reason };
        }

        let renewed = if self.placements.contains_key(name) {
            let Some(incarnation) = self.last_incarnation.checked_add(1) else {
                return Outcome::rejected(NO_INCARNATION_LEFT);
            };
            Some(incarnation)
        } else {
            None
        };

        self.apps.insert(
            name.clone(),
            AppRecord {
                port,
                component: component.clone(),
            },
        );
        // A deploy supersedes a move in progress, and nothing is left to say about it or about
        // the move before.
        self.moves.remove(name);
        self.last_moves.remove(name);
        if let Some(incarnation) = renewed
            && let Some(placement) = self.placements.get_mut(name)
        {
            self.last_incarnation = incarnation;
            placement.incarnation = incarnation;
            placement.carried = None;
            self.restarts.remove(name);
        }

        Outcome::Applied
    }

    /// Checks that `name`, on `port` and with a component of `size` bytes, fits beside the other
    /// apps: the port is free, a deployed app keeps its own and all components stay within
    /// [`APPS_BUDGET`].
    fn check_fit(&self, name: &AppName, port: u16, size: usize) -> Result<(), String> {
        if self
            .apps
            .iter()
            .any(|(other, record)| other != name && record.port == port)
        {
            return Err("another app already uses this port".to_owned());
        }

        let replaced = match self.apps.get(name) {
            Some(record) if record.port != port => {
                return Err("an app cannot change its port".to_owned());
            }

            Some(record) => record.component.bytes().len(),
            None => 0,
        };
        let used = self.apps_bytes();
        let after = used - replaced + size;
        if after > APPS_BUDGET {
            return Err(format!(
                "{OVER_BUDGET}: {used} of {APPS_BUDGET} bytes are in use, and this deploy would \
                 make it {after}"
            ));
        }

        Ok(())
    }

    /// Implements `Place(a, m)` of `specs/Placement.tla`: the app is deployed and has no
    /// placement. The spec asks only that the machine is not marked down; here it must also be
    /// `Up`, so a machine still joining is not chosen.
    fn place(&mut self, app: &AppName, node: NodeId) -> Outcome {
        if !self.apps.contains_key(app) {
            return Outcome::rejected("no such app");
        }

        if self.placements.contains_key(app) {
            return Outcome::rejected("the app is already placed");
        }

        if self.machines.get(&node).map(|record| record.status) != Some(MachineStatus::Up) {
            return Outcome::rejected("the machine is not up");
        }

        let Some(incarnation) = self.last_incarnation.checked_add(1) else {
            return Outcome::rejected(NO_INCARNATION_LEFT);
        };
        self.last_incarnation = incarnation;
        self.placements.insert(
            app.clone(),
            Placement {
                node,
                incarnation,
                carried: None,
            },
        );
        self.restarts.remove(app);
        Outcome::Applied
    }

    /// Keeps `app`'s last restart, if the app is placed under `incarnation`. A restart of any
    /// other incarnation is about a unit that no longer exists. A note older than the one kept
    /// arrived late and is rejected; of two with equal times, the one applied later stays.
    fn note_unit_restart(
        &mut self,
        app: &AppName,
        incarnation: u64,
        reason: RestartReason,
        at: u64,
    ) -> Outcome {
        if self
            .placements
            .get(app)
            .is_none_or(|placement| placement.incarnation != incarnation)
        {
            return Outcome::rejected("the app has no unit under this incarnation");
        }

        // Every new incarnation drops the restart kept, so the one here is of this incarnation.
        if self.restarts.get(app).is_some_and(|kept| kept.at > at) {
            return Outcome::rejected("a later restart of this unit is already noted");
        }

        self.restarts.insert(
            app.clone(),
            UnitRestart {
                incarnation,
                reason,
                at,
            },
        );
        Outcome::Applied
    }
}
