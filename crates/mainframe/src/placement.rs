//! The placement policy: which machine runs each app's unit. A pure function of the state; the
//! leader proposes what it returns.

use std::collections::BTreeMap;

use crate::state::{AppCommand, Command, MachineStatus, NodeId, State};

/// Chooses, for `Place(a, m)` of `specs/Placement.tla`, a machine for every app that has no
/// placement, in name order: the `Up` machine with the fewest placements, counting the ones
/// chosen earlier in this call, ties going to the lowest node id. An app is left unplaced when no
/// machine is `Up`. The same state always gives the same commands.
#[must_use]
pub fn decide(state: &State) -> Vec<Command> {
    let mut load = loads(state);
    let mut commands = Vec::new();
    for (app, _) in state.apps() {
        if state.placement(app).is_some() {
            continue;
        }

        let Some((&node, count)) = load
            .iter_mut()
            .min_by_key(|(node, count)| (**count, **node))
        else {
            break;
        };
        *count += 1;
        commands.push(Command::App(AppCommand::Place {
            app: app.clone(),
            node,
        }));
    }

    commands
}

/// The machine [`decide`] would choose for one more unit now: the `Up` machine with the fewest
/// placements, ties going to the lowest node id. `None` when no machine is `Up`.
pub(crate) fn choose(state: &State) -> Option<NodeId> {
    loads(state)
        .into_iter()
        .min_by_key(|(node, count)| (*count, *node))
        .map(|(node, _)| node)
}

/// How many units are placed on each `Up` machine.
fn loads(state: &State) -> BTreeMap<NodeId, usize> {
    let mut load: BTreeMap<NodeId, usize> = state
        .machines()
        .filter(|(_, record)| record.status == MachineStatus::Up)
        .map(|(node, _)| (node, 0))
        .collect();
    for (app, _) in state.apps() {
        if let Some(placement) = state.placement(app)
            && let Some(count) = load.get_mut(&placement.node)
        {
            *count += 1;
        }
    }

    load
}

#[cfg(test)]
mod tests;
