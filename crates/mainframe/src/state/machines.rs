//! The replicated rules for the machines in the mainframe: how one is commissioned, admitted,
//! drained and marked down.

use std::fmt;

use big_iron_identity::{JoinCode, KeyDigest};

use super::{
    AppFate, Claim, DrainRecord, MAX_COMMISSIONS, MachineInfo, MachineRecord, MachineStatus,
    MoveEnd, MoveFailure, NodeId, Outcome, State,
};
use crate::app::AppName;

/// A change to the machines of the mainframe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MachineCommand {
    /// Lets one machine whose key has `code` join, once, until `expires_at`.
    Commission {
        code: JoinCode,
        issued_at: u64,
        expires_at: u64,
    },
    /// Admits the machine holding `key` as `node`, using the commission for the key's code.
    Admit {
        key: KeyDigest,
        node: NodeId,
        info: MachineInfo,
        now: u64,
    },
    /// Marks a machine down for good, clears every placement on it and ends every move that has
    /// it as its target or its source. Marking one that is already down is applied and changes
    /// nothing. A draining machine keeps the record of its drain, which says of each app still on
    /// it that the machine went down with it.
    MarkDown { node: NodeId },
    /// Retires a machine, whatever the proposer last saw of it. An `Up` machine starts draining:
    /// it records the apps placed on it, and ends any move towards it as `Superseded`; it keeps
    /// serving its units and voting. Applied only if the voters keep a majority without it (see
    /// [`State::can_stop_voting`]). A `Joining` machine holds nothing, since placements and moves
    /// need `Up`, so it is marked down at once with no drain recorded. A machine that is draining
    /// or down already is left as it is, and the command is applied.
    Drain { node: NodeId },
    /// Marks a draining machine down as `MarkDown` does, applied only while nothing is placed on
    /// it, no move is in progress to or from it, and the voters keep a majority without it.
    /// Checked here, when it is applied, because a move that completed after the proposer looked
    /// may have put a unit on the machine, and a voter may have gone down since.
    FinishDrain { node: NodeId },
}

impl fmt::Display for MachineCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MachineCommand::Commission { code, .. } => write!(f, "commission join code {code}"),
            MachineCommand::Admit { node, .. } => write!(f, "admit node {node}"),
            MachineCommand::MarkDown { node } => write!(f, "mark node {node} down"),
            MachineCommand::Drain { node } => write!(f, "drain node {node}"),
            MachineCommand::FinishDrain { node } => write!(f, "finish draining node {node}"),
        }
    }
}

impl State {
    pub(super) fn apply_machine(&mut self, command: &MachineCommand) -> Outcome {
        match command {
            MachineCommand::Commission {
                code,
                issued_at,
                expires_at,
            } => self.add_commission(*code, *issued_at, *expires_at),
            MachineCommand::Admit {
                key,
                node,
                info,
                now,
            } => self.admit_machine(key, *node, info, *now),
            MachineCommand::MarkDown { node } => self.mark_down(*node),
            MachineCommand::Drain { node } => self.drain(*node),
            MachineCommand::FinishDrain { node } => self.finish_drain(*node),
        }
    }

    /// Records or renews the commission for `code`. A commission is live while its expiry is
    /// after `issued_at`; applying this drops every commission that is not.
    fn add_commission(&mut self, code: JoinCode, issued_at: u64, expires_at: u64) -> Outcome {
        if expires_at <= issued_at {
            return Outcome::rejected("a commission must expire after it is issued");
        }

        let live = self
            .commissions
            .values()
            .filter(|expiry| **expiry > issued_at)
            .count();
        if !self.commissions.contains_key(&code) && live >= MAX_COMMISSIONS {
            return Outcome::rejected("64 commissions are already live");
        }

        self.commissions.retain(|_, expiry| *expiry > issued_at);
        self.commissions.insert(code, expires_at);
        Outcome::Applied
    }

    /// Admits a machine's key, using up the commission for its code. The same key with an equal
    /// claim is applied again and changes nothing, so a joiner whose answer was lost can ask
    /// again.
    fn admit_machine(
        &mut self,
        key: &KeyDigest,
        node: NodeId,
        info: &MachineInfo,
        now: u64,
    ) -> Outcome {
        if let Err(invalid) = info.validate() {
            return Outcome::rejected(&invalid.to_string());
        }

        let claim = Claim::Machine {
            node,
            info: info.clone(),
        };
        if let Some(admitted) = self.admissions.get(key) {
            if *admitted == claim {
                return Outcome::Applied;
            }

            return Outcome::rejected("this key was already admitted as something else");
        }

        let code = key.code();
        if !self
            .commissions
            .get(&code)
            .is_some_and(|expiry| *expiry > now)
        {
            return Outcome::rejected("there is no live commission for this key's join code");
        }

        // A node id is never reused, whatever became of the machine that had it.
        if self.machines.contains_key(&node) {
            return Outcome::rejected("this node id is already registered");
        }

        self.commissions.remove(&code);
        self.register(node, info.clone());
        self.admissions.insert(*key, claim);
        Outcome::Applied
    }

    /// Registers a machine: `Up` if it is already a member of the consensus group, else `Joining`.
    pub(super) fn register(&mut self, node: NodeId, info: MachineInfo) {
        let status = if self.is_member(node) {
            MachineStatus::Up
        } else {
            MachineStatus::Joining
        };
        self.machines.insert(
            node,
            MachineRecord {
                info,
                status,
                drain: None,
            },
        );
    }

    /// Implements `MarkDown(m)` of `specs/Placement.tla`, the effect `Detect` and `Suspect`
    /// share: marks the machine down and clears every placement on it. Marking a machine that is
    /// already down changes nothing and is applied, because the failure detector and the leader
    /// can race to retire the same machine and both must see it done. A draining machine keeps
    /// the record of its drain, in which every app still staying is left behind, before a move of
    /// it is ended: the move was cut off by the machine going down.
    fn mark_down(&mut self, node: NodeId) -> Outcome {
        match self.machines.get_mut(&node) {
            None => Outcome::rejected("no such machine"),
            Some(record) if record.status == MachineStatus::Down => Outcome::Applied,

            Some(record) => {
                record.status = MachineStatus::Down;
                for fate in record
                    .drain
                    .iter_mut()
                    .flat_map(|drain| drain.apps.values_mut())
                {
                    if let AppFate::Staying { given_up } = *fate {
                        *fate = AppFate::Left { given_up };
                    }
                }

                self.end_moves(|placement, moving| {
                    if moving.to == node {
                        Some(MoveFailure::TargetFailed)
                    } else if placement.node == node {
                        Some(MoveFailure::Superseded)
                    } else {
                        None
                    }
                });
                self.placements.retain(|_, placed| placed.node != node);
                self.restarts
                    .retain(|app, _| self.placements.contains_key(app));
                Outcome::Applied
            }
        }
    }

    /// Implements `Drain(m)` of `specs/Placement.tla`, decided from the state the command meets
    /// rather than from what its proposer saw. An `Up` machine starts draining if the voters keep
    /// a majority without it: its record keeps the apps placed on it, and a move towards it ends
    /// as `Superseded`; moves away from it go on. A `Joining` machine is marked down. A draining
    /// or down machine is left as it is.
    fn drain(&mut self, node: NodeId) -> Outcome {
        match self.machines.get(&node).map(|record| record.status) {
            None => return Outcome::rejected("no such machine"),
            Some(MachineStatus::Joining) => return self.mark_down(node),
            Some(MachineStatus::Draining | MachineStatus::Down) => return Outcome::Applied,
            Some(MachineStatus::Up) => {}
        }

        if !self.can_stop_voting(node, |status| {
            matches!(status, MachineStatus::Up | MachineStatus::Joining)
        }) {
            return Outcome::rejected(
                "the voters would be left without a majority: add a machine, or wait until the \
                 voter retired before has been replaced",
            );
        }

        let apps = self
            .placements
            .iter()
            .filter(|(_, placement)| placement.node == node)
            .map(|(app, _)| (app.clone(), AppFate::Staying { given_up: None }))
            .collect();
        if let Some(record) = self.machines.get_mut(&node) {
            record.status = MachineStatus::Draining;
            record.drain = Some(DrainRecord { apps });
        }

        self.end_moves(|_, moving| (moving.to == node).then_some(MoveFailure::Superseded));
        Outcome::Applied
    }

    /// Writes in the drain of `from`, if it recorded `app` and the app is still staying, how a
    /// move of the app from `from` to `to` ended: it moved, or it stays and this is why the move
    /// was given up. Called whenever a move ends, by a command or by the state.
    pub(super) fn note_drained_move(
        &mut self,
        app: &AppName,
        from: NodeId,
        to: NodeId,
        end: MoveEnd,
    ) {
        let fate = self
            .machines
            .get_mut(&from)
            .and_then(|record| record.drain.as_mut())
            .and_then(|drain| drain.apps.get_mut(app));
        if let Some(fate) = fate
            && matches!(fate, AppFate::Staying { .. })
        {
            *fate = match end {
                MoveEnd::Completed { .. } => AppFate::Moved { to },
                MoveEnd::Aborted(failure) => AppFate::Staying {
                    given_up: Some(failure),
                },
            };
        }
    }

    /// Implements `FinishDrain(m)` of `specs/Placement.tla`: a draining machine that holds
    /// nothing goes down as by `MarkDown`, if the voters keep a majority without it. Both are
    /// decided here, from the state the command meets, not from the state its proposer read. A
    /// finish refused for the voters is proposed again by the machine every second, and applies
    /// once the voter that is down has been replaced.
    fn finish_drain(&mut self, node: NodeId) -> Outcome {
        let Some(record) = self.machines.get(&node) else {
            return Outcome::rejected("no such machine");
        };
        if record.status != MachineStatus::Draining {
            return Outcome::rejected("the machine is not draining");
        }

        let moving_here = self.moves.iter().any(|(app, moving)| {
            moving.to == node
                || self
                    .placements
                    .get(app)
                    .is_some_and(|placement| placement.node == node)
        });
        if moving_here {
            return Outcome::rejected("a move to or from the machine is in progress");
        }

        if self
            .placements
            .values()
            .any(|placement| placement.node == node)
        {
            return Outcome::rejected("a unit is still placed on the machine");
        }

        if !self.can_stop_voting(node, |status| status != MachineStatus::Down) {
            return Outcome::rejected(
                "the voters would be left without a majority: wait until the voter that is down \
                 has been replaced",
            );
        }

        self.mark_down(node)
    }
}
