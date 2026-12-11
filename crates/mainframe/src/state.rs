//! The data every machine agrees on and the commands that change it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::SocketAddr;

use big_iron_identity::{Authority, JoinCode, KeyDigest, is_operator_name};
use serde::Serialize;

use crate::app::{AppName, Component};

mod moves;

pub use moves::{
    LastMove, LastMoveStatus, MOVES_AT_ONCE, Move, MoveEnd, MoveFailure, MoveStatus, STALE_MOVE_ID,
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
/// The port a machine serves the mainframe on, which no app may take.
const MAINFRAME_PORT: u16 = 7443;
/// Ports below this are not offered to apps.
const FIRST_APP_PORT: u16 = 1024;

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
/// Times are seconds since the Unix epoch, read by the machine that proposes the command.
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
    /// Marks a machine down for good, clears every placement on it and ends every move that has
    /// it as its target or its source. Marking one that is already down is applied and changes
    /// nothing.
    MarkMachineDown { node: NodeId },
    /// Deploys a new app, or replaces the component of a deployed one.
    DeployApp {
        name: AppName,
        port: u16,
        component: Component,
    },
    /// Places the unit of `app` on `node`, under a new incarnation.
    PlaceUnit { app: AppName, node: NodeId },
    /// Records that the machine running the unit of `app` restarted it. The unit ran under
    /// `incarnation`, and `at` is when the machine saw it restart. Applied only while the app's
    /// placement still has that incarnation.
    NoteUnitRestart {
        app: AppName,
        incarnation: u64,
        reason: RestartReason,
        at: u64,
    },
    /// Starts move number `id` of the unit of `app` to `to`. Applied only when `id` is the next
    /// one, so a proposer that read an older state is rejected and tries again.
    BeginMove {
        id: u64,
        app: AppName,
        to: NodeId,
        now: u64,
    },
    /// Ends move `id` of `app`: the unit is placed on the move's target, under a new
    /// incarnation. It was frozen for `frozen_millis`.
    CompleteMove {
        app: AppName,
        id: u64,
        frozen_millis: u32,
        now: u64,
    },
    /// Ends move `id` of `app` for `reason` and leaves the placement as it was.
    AbortMove {
        app: AppName,
        id: u64,
        reason: MoveFailure,
        now: u64,
    },
}

impl fmt::Display for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Command::Found { founder, .. } => write!(f, "found the mainframe on node {founder}"),
            Command::Commission { code, .. } => write!(f, "commission join code {code}"),
            Command::AdmitMachine { node, .. } => write!(f, "admit node {node}"),
            Command::MarkMachineDown { node } => write!(f, "mark node {node} down"),
            Command::DeployApp { name, port, .. } => write!(f, "deploy app {name} on port {port}"),
            Command::PlaceUnit { app, node } => write!(f, "place app {app} on node {node}"),
            Command::NoteUnitRestart {
                app, incarnation, ..
            } => write!(f, "note a restart of app {app} incarnation {incarnation}"),
            Command::BeginMove { id, app, to, .. } => {
                write!(f, "begin move {id} of app {app} to node {to}")
            }

            Command::CompleteMove { app, id, .. } => write!(f, "complete move {id} of app {app}"),
            Command::AbortMove { app, id, .. } => write!(f, "abort move {id} of app {app}"),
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

/// The last time a machine restarted an app's unit under its current placement.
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
    /// Sorted by name.
    pub apps: Vec<AppStatusLine>,
    pub storage: StorageStatus,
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
            Command::DeployApp {
                name,
                port,
                component,
            } => self.deploy(name, *port, component),
            Command::PlaceUnit { app, node } => self.place(app, *node),
            Command::NoteUnitRestart {
                app,
                incarnation,
                reason,
                at,
            } => self.note_unit_restart(app, *incarnation, *reason, *at),
            Command::BeginMove { id, app, to, now } => self.begin_move(*id, app, *to, *now),
            Command::CompleteMove {
                app,
                id,
                frozen_millis,
                now,
            } => self.end_move(
                app,
                *id,
                MoveEnd::Completed {
                    frozen_millis: *frozen_millis,
                },
                *now,
            ),

            Command::AbortMove {
                app,
                id,
                reason,
                now,
            } => self.end_move(app, *id, MoveEnd::Aborted(*reason), *now),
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

        if self
            .apps
            .iter()
            .any(|(other, record)| other != name && record.port == port)
        {
            return Outcome::rejected("another app already uses this port");
        }

        let replaced = match self.apps.get(name) {
            Some(record) if record.port != port => {
                return Outcome::rejected("an app cannot change its port");
            }

            Some(record) => record.component.bytes().len(),
            None => 0,
        };
        let used = self.apps_bytes();
        let after = used - replaced + size;
        if after > APPS_BUDGET {
            return Outcome::Rejected {
                reason: format!(
                    "{OVER_BUDGET}: {used} of {APPS_BUDGET} bytes are in use, and this deploy \
                     would make it {after}"
                ),
            };
        }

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
        if let Some(placement) = self.placements.get_mut(name) {
            self.last_incarnation += 1;
            placement.incarnation = self.last_incarnation;
            placement.carried = None;
            self.restarts.remove(name);
        }

        Outcome::Applied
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

        self.last_incarnation += 1;
        self.placements.insert(
            app.clone(),
            Placement {
                node,
                incarnation: self.last_incarnation,
                carried: None,
            },
        );
        self.restarts.remove(app);
        Outcome::Applied
    }

    /// Keeps `app`'s last restart, if the app is placed under `incarnation`. A restart of any
    /// other incarnation is about a unit that no longer exists.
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

    /// Bytes of all components together.
    fn apps_bytes(&self) -> usize {
        self.apps
            .values()
            .map(|record| record.component.bytes().len())
            .sum()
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
            apps,
            storage: StorageStatus {
                used: u64::try_from(self.apps_bytes()).unwrap_or(u64::MAX),
                budget: u64::try_from(APPS_BUDGET).unwrap_or(u64::MAX),
            },
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
