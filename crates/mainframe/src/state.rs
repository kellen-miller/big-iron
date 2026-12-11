//! The data every machine agrees on and the commands that change it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::SocketAddr;

use big_iron_identity::{Authority, JoinCode, KeyDigest, is_operator_name};
use serde::{Deserialize, Serialize};

/// A machine's id in the consensus group. It is never reused: a machine that boots again joins
/// under a fresh id.
pub type NodeId = u64;

/// The most commissions that may be live at once.
pub const MAX_COMMISSIONS: usize = 64;
const LONGEST_MACHINE_NAME: usize = 64;
const LONGEST_ARCH: usize = 16;

/// What a machine tells the mainframe about itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineInfo {
    pub name: String,
    /// Where the machine serves the mainframe.
    pub address: SocketAddr,
    /// The CPU type, such as `aarch64` or `x86_64`.
    pub arch: String,
}

impl MachineInfo {
    /// Checks the details a machine sends before they enter the replicated state: the name is 1
    /// to 64 ASCII letters, digits, `-` and `_`, and the CPU type 1 to 16 ASCII letters, digits
    /// and `_`.
    ///
    /// # Errors
    ///
    /// Names the first field outside its rule.
    pub fn validate(&self) -> Result<(), InvalidInfo> {
        let name_ok = (1..=LONGEST_MACHINE_NAME).contains(&self.name.len())
            && self
                .name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
        if !name_ok {
            return Err(InvalidInfo::Name);
        }

        let arch_ok = (1..=LONGEST_ARCH).contains(&self.arch.len())
            && self
                .arch
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
        if !arch_ok {
            return Err(InvalidInfo::Arch);
        }

        Ok(())
    }
}

/// Which part of a [`MachineInfo`] breaks its rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidInfo {
    Name,
    Arch,
}

impl fmt::Display for InvalidInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InvalidInfo::Name => {
                f.write_str("a machine name must be 1 to 64 ASCII letters, digits, '-' or '_'")
            }

            InvalidInfo::Arch => {
                f.write_str("a CPU type must be 1 to 16 ASCII letters, digits or '_'")
            }
        }
    }
}

impl std::error::Error for InvalidInfo {}

/// Where a machine stands in the mainframe.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MachineStatus {
    /// Registered, not yet a member of the consensus group.
    Joining,
    /// A member of the consensus group, voting or not.
    Up,
    /// Marked down. It never comes back; a machine that boots again joins under a new id.
    Down,
}

/// What a key asks to be admitted as, and what it was admitted as.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Claim {
    Machine { node: NodeId, info: MachineInfo },
    Operator { name: String },
}

/// The first operator, named when the mainframe is founded: their name and the fingerprint of
/// the key they made.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorGrant {
    pub name: String,
    pub key: KeyDigest,
}

/// A change to the replicated state. Every machine applies the same commands in the same order.
/// Times are seconds since the Unix epoch, read by the machine that proposes the command.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Command {
    /// Creates the mainframe: stores its authority, registers the founding machine and admits
    /// the first operator's key.
    Found {
        authority: Authority,
        founder: NodeId,
        info: MachineInfo,
        operator: OperatorGrant,
    },
    /// Lets one machine whose key has `code` join, once, until `expires_at`.
    Commission {
        code: JoinCode,
        issued_at: u64,
        expires_at: u64,
    },
    /// Admits the machine holding `key` as `node`, using the commission for the key's code.
    AdmitMachine {
        key: KeyDigest,
        node: NodeId,
        info: MachineInfo,
        now: u64,
    },
    /// Marks a machine down for good.
    MarkMachineDown { node: NodeId },
}

impl fmt::Display for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Command::Found { founder, .. } => write!(f, "found the mainframe on node {founder}"),
            Command::Commission { code, .. } => write!(f, "commission join code {code}"),
            Command::AdmitMachine { node, .. } => write!(f, "admit node {node}"),
            Command::MarkMachineDown { node } => write!(f, "mark node {node} down"),
        }
    }
}

/// What applying a command did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Applied,
    /// Nothing changed.
    Rejected {
        reason: String,
    },
}

impl Outcome {
    fn rejected(reason: &str) -> Outcome {
        Outcome::Rejected {
            reason: reason.to_owned(),
        }
    }
}

/// A registered machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineRecord {
    pub info: MachineInfo,
    pub status: MachineStatus,
}

/// What `bi mainframe status` shows. It never contains the authority key, a key fingerprint or a
/// join code.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// Sorted by name, then node id.
    pub machines: Vec<MachineStatusLine>,
    /// The newest voter set, in ascending order.
    pub voters: Vec<NodeId>,
}

/// One machine in [`Status`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineStatusLine {
    pub node: NodeId,
    pub name: String,
    pub address: SocketAddr,
    pub arch: String,
    pub status: MachineStatus,
    /// Whether the node is in the newest voter set.
    pub voter: bool,
}

/// The replicated state. Every machine holds an equal copy, changed only by [`State::apply`] and
/// [`State::set_membership`] as the log is applied in order.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct State {
    authority: Option<Authority>,
    /// The expiry of each commissioned code.
    commissions: BTreeMap<JoinCode, u64>,
    /// What each admitted key was admitted as. Never removed.
    admissions: BTreeMap<KeyDigest, Claim>,
    machines: BTreeMap<NodeId, MachineRecord>,
    voters: BTreeSet<NodeId>,
    replaced_voters: Option<BTreeSet<NodeId>>,
    learners: BTreeSet<NodeId>,
}

impl State {
    /// Applies one command. The result depends only on the state and the command: no clock, no
    /// randomness. A rejected command changes nothing.
    pub fn apply(&mut self, command: &Command) -> Outcome {
        match command {
            Command::Found {
                authority,
                founder,
                info,
                operator,
            } => {
                if self.authority.is_some() {
                    return Outcome::rejected("the mainframe is already founded");
                }

                if let Err(invalid) = info.validate() {
                    return Outcome::rejected(&invalid.to_string());
                }

                if !is_operator_name(&operator.name) {
                    return Outcome::rejected(
                        "an operator name must be 1 to 64 ASCII letters, digits, '-' or '_'",
                    );
                }

                self.authority = Some(authority.clone());
                self.register(*founder, info.clone());
                self.admissions.insert(
                    operator.key,
                    Claim::Operator {
                        name: operator.name.clone(),
                    },
                );
                Outcome::Applied
            }

            _ if self.authority.is_none() => Outcome::rejected("the mainframe is not founded yet"),
            Command::Commission {
                code,
                issued_at,
                expires_at,
            } => self.add_commission(*code, *issued_at, *expires_at),
            Command::AdmitMachine {
                key,
                node,
                info,
                now,
            } => self.admit_machine(key, *node, info, *now),
            Command::MarkMachineDown { node } => self.mark_down(*node),
        }
    }

    /// Marks a registered machine down. A machine that is unknown or already down is rejected.
    fn mark_down(&mut self, node: NodeId) -> Outcome {
        match self.machines.get_mut(&node) {
            None => Outcome::rejected("no such machine"),
            Some(record) if record.status == MachineStatus::Down => {
                Outcome::rejected("the machine is already down")
            }

            Some(record) => {
                record.status = MachineStatus::Down;
                Outcome::Applied
            }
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
    fn register(&mut self, node: NodeId, info: MachineInfo) {
        let status = if self.is_member(node) {
            MachineStatus::Up
        } else {
            MachineStatus::Joining
        };
        self.machines.insert(node, MachineRecord { info, status });
    }

    fn is_member(&self, node: NodeId) -> bool {
        self.voters.contains(&node)
            || self
                .replaced_voters
                .as_ref()
                .is_some_and(|voters| voters.contains(&node))
            || self.learners.contains(&node)
    }

    /// Records the membership of the consensus group, called when a membership entry is applied.
    /// `voter_sets` is one set, or two while a change of voters is half done: the set being
    /// replaced first, the new one last. A `Joining` machine named anywhere becomes `Up`; a `Down`
    /// machine stays down.
    pub fn set_membership(
        &mut self,
        mut voter_sets: Vec<BTreeSet<NodeId>>,
        learners: BTreeSet<NodeId>,
    ) {
        self.voters = voter_sets.pop().unwrap_or_default();
        self.replaced_voters = voter_sets.into_iter().next();
        self.learners = learners;

        let members = self
            .voters
            .iter()
            .chain(self.replaced_voters.iter().flatten())
            .chain(&self.learners);
        for node in members {
            if let Some(record) = self.machines.get_mut(node)
                && record.status == MachineStatus::Joining
            {
                record.status = MachineStatus::Up;
            }
        }
    }

    /// The newest voter set: who votes once any change in progress is finished.
    #[must_use]
    pub fn voters(&self) -> &BTreeSet<NodeId> {
        &self.voters
    }

    /// `Some` while a change of voters is half done: the old set, whose majority is still needed
    /// as well.
    #[must_use]
    pub fn replaced_voters(&self) -> Option<&BTreeSet<NodeId>> {
        self.replaced_voters.as_ref()
    }

    /// Members that do not vote.
    #[must_use]
    pub fn learners(&self) -> &BTreeSet<NodeId> {
        &self.learners
    }

    #[must_use]
    pub fn authority(&self) -> Option<&Authority> {
        self.authority.as_ref()
    }

    /// The expiry of the commission for `code`, in seconds since the Unix epoch, live or not.
    #[must_use]
    pub fn commission(&self, code: &JoinCode) -> Option<u64> {
        self.commissions.get(code).copied()
    }

    /// What `key` was admitted as.
    #[must_use]
    pub fn admission(&self, key: &KeyDigest) -> Option<&Claim> {
        self.admissions.get(key)
    }

    #[must_use]
    pub fn machine(&self, node: NodeId) -> Option<&MachineRecord> {
        self.machines.get(&node)
    }

    /// Every registered machine, in ascending node id order.
    pub fn machines(&self) -> impl Iterator<Item = (NodeId, &MachineRecord)> {
        self.machines.iter().map(|(node, record)| (*node, record))
    }

    /// The machines sorted by name then node id, and the newest voters in ascending order.
    #[must_use]
    pub fn status(&self) -> Status {
        let mut machines: Vec<MachineStatusLine> = self
            .machines()
            .map(|(node, record)| MachineStatusLine {
                node,
                name: record.info.name.clone(),
                address: record.info.address,
                arch: record.info.arch.clone(),
                status: record.status,
                voter: self.voters.contains(&node),
            })
            .collect();
        machines.sort_by(|a, b| a.name.cmp(&b.name).then(a.node.cmp(&b.node)));
        Status {
            machines,
            voters: self.voters.iter().copied().collect(),
        }
    }
}

#[cfg(test)]
mod tests;
