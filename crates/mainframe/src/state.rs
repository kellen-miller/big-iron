//! The data every machine agrees on and the commands that change it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::SocketAddr;

use big_iron_identity::{Authority, JoinCode, KeyDigest, is_operator_name};
use serde::Serialize;

use crate::app::{AppName, Component};

mod apps;
mod consistency;
mod machines;
mod moves;

pub use apps::AppCommand;
pub use machines::MachineCommand;
pub use moves::{
    LastMove, LastMoveStatus, MOVES_AT_ONCE, Move, MoveCommand, MoveEnd, MoveFailure, MoveStatus,
    STALE_MOVE_ID,
};

/// A machine's id in the consensus group. It is never reused: a machine that boots again joins
/// under a fresh id.
pub type NodeId = u64;

/// The most commissions that may be live at once.
pub const MAX_COMMISSIONS: usize = 64;
const LONGEST_MACHINE_NAME: usize = 64;
const LONGEST_ARCH: usize = 16;
/// The largest component one app may have, in bytes.
pub const COMPONENT_LIMIT: usize = 16 * 1024 * 1024;
/// The most bytes the components of all apps may take together. Every machine holds the whole
/// state in memory and every deploy travels to every machine, so the total is bounded.
pub const APPS_BUDGET: usize = 32 * 1024 * 1024;
/// How the reason of a deploy rejected for [`APPS_BUDGET`] begins.
pub(crate) const OVER_BUDGET: &str = "over the storage budget for apps";

/// What a machine tells the mainframe about itself.
#[derive(Clone, Debug, PartialEq, Eq)]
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum MachineStatus {
    /// Registered, not yet a member of the consensus group.
    Joining,
    /// A member of the consensus group, voting or not.
    Up,
    /// Marked down. It never comes back; a machine that boots again joins under a new id.
    Down,
    /// Up and giving up its units before it goes down: it still serves them and still votes, but
    /// nothing is placed on it or moved to it.
    Draining,
}

/// What a machine held when its drain began, and what became of each of those apps, kept while
/// it drains and after it went down from draining. No time is recorded: the leader counts a
/// drain's limit on its own clock.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DrainRecord {
    /// The apps placed on the machine when the drain began, each with what became of it.
    pub apps: BTreeMap<AppName, AppFate>,
}

/// What became of one app a drain recorded, written when it happened: when a move of the app
/// away from the draining machine ended, and when the machine went down with the app still on
/// it. A move that was already under way when the drain began counts. `Moved` and `Left` are
/// final: nothing that happens to the app later, a move elsewhere or a deploy, changes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum AppFate {
    /// The unit is still on the draining machine. `given_up` is why the last move of it away
    /// from the machine was given up, if one was.
    Staying { given_up: Option<MoveFailure> },
    /// The unit moved to `to` with its state.
    Moved { to: NodeId },
    /// The machine went down with the unit on it, so the unit starts fresh wherever the app is
    /// placed next. `given_up` is as it was while the unit was staying.
    Left { given_up: Option<MoveFailure> },
}

/// What a key asks to be admitted as, and what it was admitted as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Claim {
    Machine { node: NodeId, info: MachineInfo },
    Operator { name: String },
}

/// The first operator, named when the mainframe is founded: their name and the fingerprint of
/// the key they made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperatorGrant {
    pub name: String,
    pub key: KeyDigest,
}

/// A change to the replicated state. Every machine applies the same commands in the same order.
/// Times are seconds since the Unix epoch, read by the machine that proposes the command. Apart
/// from founding, each command belongs to the group of what it changes.
#[derive(Clone, Debug)]
pub enum Command {
    /// Creates the mainframe: stores its authority, registers the founding machine and admits
    /// the first operator's key.
    Found {
        authority: Authority,
        founder: NodeId,
        info: MachineInfo,
        operator: OperatorGrant,
    },
    /// Which machines are in the mainframe.
    Machine(MachineCommand),
    /// Which apps are deployed, and their units.
    App(AppCommand),
    /// The move of a unit from one machine to another.
    Move(MoveCommand),
}

impl fmt::Display for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Command::Found { founder, .. } => write!(f, "found the mainframe on node {founder}"),
            Command::Machine(command) => command.fmt(f),
            Command::App(command) => command.fmt(f),
            Command::Move(command) => command.fmt(f),
        }
    }
}

/// What applying a command did.
#[derive(Clone, Debug, PartialEq, Eq)]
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineRecord {
    pub info: MachineInfo,
    pub status: MachineStatus,
    /// Present while the machine drains, and after it went down from draining.
    pub drain: Option<DrainRecord>,
}

/// A deployed app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppRecord {
    pub port: u16,
    pub component: Component,
}

/// Where an app's unit is placed, and the incarnation it runs under. A machine runs a unit under
/// one incarnation and replaces the unit, with its state, when the incarnation changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    pub node: NodeId,
    /// Every placement, every completed move and every deploy of a placed app takes a new one,
    /// higher than any before.
    pub incarnation: u64,
    /// The id of the move that put the unit where it is, or none for a fresh placement.
    pub carried: Option<u64>,
}

/// Why a machine restarted a unit, as the mainframe records it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum RestartReason {
    /// The unit crashed.
    Trapped,
    /// The unit was refused memory beyond its limit.
    OutOfMemory,
    /// A request ran well past its deadline.
    Stuck,
}

/// The last time a machine restarted an app's unit under its current placement, by the times the
/// machine reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct UnitRestart {
    /// The incarnation the unit ran under.
    pub incarnation: u64,
    pub reason: RestartReason,
    /// Seconds since the Unix epoch.
    pub at: u64,
}

/// What `bi mainframe status` shows. It never contains the authority key, a key fingerprint, a
/// join code or component bytes. It describes what the mainframe intends: whether a unit has
/// actually loaded on its machine is not part of it. `bi mainframe status --json` prints it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Status {
    /// Sorted by name, then node id.
    pub machines: Vec<MachineStatusLine>,
    /// The newest voter set, in ascending order.
    pub voters: Vec<NodeId>,
    /// While a change of voters is under way, the set being replaced, in ascending order: its
    /// majority is still needed as well as the newest set's. `None` once the change is over.
    pub replaced_voters: Option<Vec<NodeId>>,
    /// Sorted by name.
    pub apps: Vec<AppStatusLine>,
    pub storage: StorageStatus,
    /// The id of the last move begun; zero before the first. A status where this is at least a
    /// move's id was read after that move began, so it says what became of it. It is for `bi`
    /// to follow a move by, and is not part of the JSON.
    #[serde(skip)]
    pub last_move_id: u64,
}

/// One app in [`Status`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AppStatusLine {
    pub name: AppName,
    pub port: u16,
    /// The name of the machine the app's unit is placed on.
    pub placed_on: Option<String>,
    /// The SHA-256 digest of the component, as hex.
    pub digest: String,
    /// The last restart of the unit under its current placement. A new placement or a deploy
    /// clears it.
    pub last_restart: Option<UnitRestart>,
    /// The incarnation of the app's placement, so a tool can tell that a machine has seen a
    /// redeploy or a move.
    pub incarnation: Option<u64>,
    /// The move in progress.
    pub moving: Option<MoveStatus>,
    /// The last move that ended, until the app is deployed again.
    pub last_move: Option<LastMoveStatus>,
}

/// How much of [`APPS_BUDGET`] the components use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct StorageStatus {
    /// Bytes of all components together.
    pub used: u64,
    pub budget: u64,
}

/// One machine in [`Status`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MachineStatusLine {
    pub node: NodeId,
    pub name: String,
    pub address: SocketAddr,
    pub arch: String,
    pub status: MachineStatus,
    /// Whether the node is in the newest voter set.
    pub voter: bool,
    /// What the machine held when its drain began and what became of it, while it drains and
    /// after it went down from draining.
    pub drain: Option<DrainRecord>,
}

/// The replicated state. Every machine holds an equal copy, changed only by [`State::apply`] and
/// [`State::set_membership`] as the log is applied in order. The fields are visible to the crate
/// only so `wire` can rebuild exactly what a snapshot held.
#[derive(Clone, Debug, Default)]
pub struct State {
    pub(crate) authority: Option<Authority>,
    /// The expiry of each commissioned code.
    pub(crate) commissions: BTreeMap<JoinCode, u64>,
    /// What each admitted key was admitted as. Never removed.
    pub(crate) admissions: BTreeMap<KeyDigest, Claim>,
    pub(crate) machines: BTreeMap<NodeId, MachineRecord>,
    pub(crate) voters: BTreeSet<NodeId>,
    pub(crate) replaced_voters: Option<BTreeSet<NodeId>>,
    pub(crate) learners: BTreeSet<NodeId>,
    pub(crate) apps: BTreeMap<AppName, AppRecord>,
    /// Where each placed app's unit is placed. An app that is not here has no placement.
    pub(crate) placements: BTreeMap<AppName, Placement>,
    /// The last incarnation given to a placement; zero before the first.
    pub(crate) last_incarnation: u64,
    /// The last restart of each placed app's unit, only while it is under the placement's
    /// incarnation.
    pub(crate) restarts: BTreeMap<AppName, UnitRestart>,
    /// The move in progress of each app, at most [`MOVES_AT_ONCE`] in all. An app that has one is
    /// placed.
    pub(crate) moves: BTreeMap<AppName, Move>,
    /// The last move of each app, for people to read. No rule depends on it.
    pub(crate) last_moves: BTreeMap<AppName, LastMove>,
    /// The id of the last move begun; zero before the first.
    pub(crate) last_move_id: u64,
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
            } => self.found(authority, *founder, info, operator),

            _ if self.authority.is_none() => Outcome::rejected("the mainframe is not founded yet"),
            Command::Machine(command) => self.apply_machine(command),
            Command::App(command) => self.apply_app(command),
            Command::Move(command) => self.apply_move(command),
        }
    }

    /// Founds the mainframe: records its authority, registers the founder and admits the
    /// operator's key. Rejected when the mainframe is already founded or a name is invalid.
    fn found(
        &mut self,
        authority: &Authority,
        founder: NodeId,
        info: &MachineInfo,
        operator: &OperatorGrant,
    ) -> Outcome {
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
        self.register(founder, info.clone());
        self.admissions.insert(
            operator.key,
            Claim::Operator {
                name: operator.name.clone(),
            },
        );
        Outcome::Applied
    }

    /// Bytes of all components together.
    fn apps_bytes(&self) -> usize {
        self.apps
            .values()
            .map(|record| record.component.bytes().len())
            .sum()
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

    /// Whether `node` can stop being counted on as a voter: in every voter set in force that has
    /// it (the voters, and the replaced voters while a change of voters is half done), the other
    /// members whose status `counted` accepts are a majority of that set. A machine in no set
    /// always can. A down voter is replaced only once a spare is ready, and the replacement
    /// itself needs a majority of the old set, so a mainframe that let its voters fall below a
    /// majority could never commit again. `Drain` asks it counting members neither down nor
    /// draining, `FinishDrain` members not down.
    #[must_use]
    pub fn can_stop_voting(&self, node: NodeId, counted: impl Fn(MachineStatus) -> bool) -> bool {
        [Some(&self.voters), self.replaced_voters.as_ref()]
            .into_iter()
            .flatten()
            .filter(|set| set.contains(&node))
            .all(|set| {
                let others = set
                    .iter()
                    .filter(|other| {
                        **other != node
                            && self
                                .machines
                                .get(other)
                                .is_some_and(|record| counted(record.status))
                    })
                    .count();
                2 * others > set.len()
            })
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

    #[must_use]
    pub fn app(&self, name: &AppName) -> Option<&AppRecord> {
        self.apps.get(name)
    }

    /// Every deployed app, in name order.
    pub fn apps(&self) -> impl Iterator<Item = (&AppName, &AppRecord)> {
        self.apps.iter()
    }

    /// Where the app's unit is placed and the incarnation it runs under.
    #[must_use]
    pub fn placement(&self, app: &AppName) -> Option<&Placement> {
        self.placements.get(app)
    }

    /// The machines sorted by name then node id, the newest voters in ascending order, the apps
    /// in name order and the bytes their components use.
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
                drain: record.drain.clone(),
            })
            .collect();
        machines.sort_by(|a, b| a.name.cmp(&b.name).then(a.node.cmp(&b.node)));
        let apps = self
            .apps()
            .map(|(name, record)| {
                let (moving, last_move) = self.move_lines(name);
                AppStatusLine {
                    name: name.clone(),
                    port: record.port,
                    placed_on: self
                        .placement(name)
                        .and_then(|placement| self.machine(placement.node))
                        .map(|machine| machine.info.name.clone()),
                    digest: record.component.digest_hex(),
                    last_restart: self.restarts.get(name).copied(),
                    incarnation: self.placement(name).map(|placement| placement.incarnation),
                    moving,
                    last_move,
                }
            })
            .collect();
        Status {
            machines,
            voters: self.voters.iter().copied().collect(),
            replaced_voters: self
                .replaced_voters
                .as_ref()
                .map(|voters| voters.iter().copied().collect()),
            apps,
            storage: StorageStatus {
                used: u64::try_from(self.apps_bytes()).unwrap_or(u64::MAX),
                budget: u64::try_from(APPS_BUDGET).unwrap_or(u64::MAX),
            },
            last_move_id: self.last_move_id,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
