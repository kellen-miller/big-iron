//! The replicated rules for the machines in the mainframe: how one is commissioned, admitted
//! and marked down.

use std::fmt;

use big_iron_identity::{JoinCode, KeyDigest};

use super::{
    Claim, MAX_COMMISSIONS, MachineInfo, MachineRecord, MachineStatus, NodeId, Outcome, State,
};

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
    /// nothing.
    MarkDown { node: NodeId },
}

impl fmt::Display for MachineCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MachineCommand::Commission { code, .. } => write!(f, "commission join code {code}"),
            MachineCommand::Admit { node, .. } => write!(f, "admit node {node}"),
            MachineCommand::MarkDown { node } => write!(f, "mark node {node} down"),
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
        self.machines.insert(node, MachineRecord { info, status });
    }

    /// Implements `MarkDown(m)` of `specs/Placement.tla`, the effect `Detect` and `Suspect`
    /// share: marks the machine down and clears every placement on it. Marking a machine that is
    /// already down changes nothing and is applied, because the failure detector and an operator
    /// can race to retire the same machine and both must see it done.
    fn mark_down(&mut self, node: NodeId) -> Outcome {
        match self.machines.get_mut(&node) {
            None => Outcome::rejected("no such machine"),
            Some(record) if record.status == MachineStatus::Down => Outcome::Applied,

            Some(record) => {
                record.status = MachineStatus::Down;
                self.end_moves_broken_by(node);
                self.placements.retain(|_, placed| placed.node != node);
                self.restarts
                    .retain(|app, _| self.placements.contains_key(app));
                Outcome::Applied
            }
        }
    }
}
