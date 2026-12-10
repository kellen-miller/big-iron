//! The data every machine agrees on and the commands that change it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::SocketAddr;

use big_iron_identity::{Authority, EnrollmentId, EnrollmentKind, KeyDigest, SecretDigest};
use serde::{Deserialize, Serialize};

/// A machine's id in the consensus group. It is never reused: a machine that boots again joins
/// under a fresh id.
pub type NodeId = u64;

/// What a machine tells the mainframe about itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineInfo {
    pub name: String,
    /// Where the machine serves the mainframe.
    pub address: SocketAddr,
    /// The CPU type, such as `aarch64` or `x86_64`.
    pub arch: String,
}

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

/// Who redeems an enrollment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Claim {
    Machine { node: NodeId, info: MachineInfo },
    Operator { name: String },
}

/// A change to the replicated state. Every machine applies the same commands in the same order.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Command {
    /// Creates the mainframe: stores its authority and registers the founding machine.
    Found {
        authority: Authority,
        founder: NodeId,
        info: MachineInfo,
    },
    /// Records a one-time enrollment. Only the digest of its secret is stored.
    IssueEnrollment {
        id: EnrollmentId,
        digest: SecretDigest,
        kind: EnrollmentKind,
        /// Seconds since the Unix epoch. The caller checks it; `State::apply` reads no clock.
        expires_at: u64,
    },
    /// Uses an enrollment for the holder of `key`, in one step.
    RedeemEnrollment {
        id: EnrollmentId,
        key: KeyDigest,
        claim: Claim,
    },
    /// Marks a machine down for good.
    MarkMachineDown { node: NodeId },
}

impl fmt::Display for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Command::Found { founder, .. } => write!(f, "found the mainframe on node {founder}"),
            Command::IssueEnrollment { id, kind, .. } => {
                write!(f, "issue {kind:?} enrollment {id}")
            }

            Command::RedeemEnrollment { id, .. } => write!(f, "redeem enrollment {id}"),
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

/// A one-time enrollment and, once used, who used it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollmentRecord {
    pub digest: SecretDigest,
    pub kind: EnrollmentKind,
    /// Seconds since the Unix epoch.
    pub expires_at: u64,
    pub redeemed: Option<Redemption>,
}

/// The key and the claim an enrollment was redeemed with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Redemption {
    pub key: KeyDigest,
    pub claim: Claim,
}

/// A registered machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineRecord {
    pub info: MachineInfo,
    pub status: MachineStatus,
}

/// What `bi mainframe status` shows. It never contains the authority key or any digest.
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
    enrollments: BTreeMap<EnrollmentId, EnrollmentRecord>,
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
            } => {
                if self.authority.is_some() {
                    return Outcome::rejected("the mainframe is already founded");
                }

                self.authority = Some(authority.clone());
                self.register(*founder, info.clone());
                Outcome::Applied
            }

            _ if self.authority.is_none() => Outcome::rejected("the mainframe is not founded yet"),
            Command::IssueEnrollment {
                id,
                digest,
                kind,
                expires_at,
            } => {
                if self.enrollments.contains_key(id) {
                    return Outcome::rejected("an enrollment with this id already exists");
                }

                self.enrollments.insert(
                    *id,
                    EnrollmentRecord {
                        digest: digest.clone(),
                        kind: *kind,
                        expires_at: *expires_at,
                        redeemed: None,
                    },
                );
                Outcome::Applied
            }

            Command::RedeemEnrollment { id, key, claim } => self.redeem(id, key, claim),
            Command::MarkMachineDown { node } => match self.machines.get_mut(node) {
                None => Outcome::rejected("no such machine"),
                Some(record) if record.status == MachineStatus::Down => {
                    Outcome::rejected("the machine is already down")
                }

                Some(record) => {
                    record.status = MachineStatus::Down;
                    Outcome::Applied
                }
            },
        }
    }

    /// Uses a one-time enrollment. Asking again with the same key and claim is applied again and
    /// changes nothing, so a claimant whose answer was lost can ask again.
    fn redeem(&mut self, id: &EnrollmentId, key: &KeyDigest, claim: &Claim) -> Outcome {
        let Some(record) = self.enrollments.get(id) else {
            return Outcome::rejected("no such enrollment");
        };
        let claimed_kind = match claim {
            Claim::Machine { .. } => EnrollmentKind::Machine,
            Claim::Operator { .. } => EnrollmentKind::Operator,
        };
        if claimed_kind != record.kind {
            return Outcome::rejected("the claim does not match the enrollment's kind");
        }

        if let Some(redemption) = &record.redeemed {
            if redemption.key == *key && redemption.claim == *claim {
                return Outcome::Applied;
            }

            return Outcome::rejected("the enrollment was already used");
        }

        if let Claim::Machine { node, info } = claim {
            // A node id is never reused, whatever became of the machine that had it.
            if self.machines.contains_key(node) {
                return Outcome::rejected("this node id is already registered");
            }

            self.register(*node, info.clone());
        }

        if let Some(record) = self.enrollments.get_mut(id) {
            record.redeemed = Some(Redemption {
                key: *key,
                claim: claim.clone(),
            });
        }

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

    #[must_use]
    pub fn enrollment(&self, id: &EnrollmentId) -> Option<&EnrollmentRecord> {
        self.enrollments.get(id)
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
