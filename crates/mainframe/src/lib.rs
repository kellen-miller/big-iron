//! The replicated state and its rules. This crate hides the replicated data model: it defines the
//! commands that can change the state, applies them deterministically, and provides the storage
//! `openraft` needs. It contains the placement, drain, membership and failure policies as pure
//! functions, and does no networking. [`api`] holds the requests and answers that travel between
//! a machine and its callers, and the `wire` module converts them, and everything replicated, to
//! and from protobuf; its conversions are trait impls, so the module itself is private.

pub mod api;
mod app;
pub mod drain;
mod failure;
mod membership;
pub mod placement;
mod raft;
mod state;
mod wire;

pub use app::{AppName, Component, InvalidAppName};
pub use failure::{FAILURE_GRACE, SERVE_LEASE, suspects};
pub use membership::{MembershipChange, Observation, READY_LAG, RESPONSIVE_WITHIN, next_change};
pub use raft::{LogStore, RaftMessage, StateMachine, TypeConfig};
pub use state::{
    APPS_BUDGET, AppCommand, AppFate, AppRecord, AppStatusLine, COMPONENT_LIMIT, Claim, Command,
    DrainRecord, InvalidInfo, LastMove, LastMoveStatus, MAX_COMMISSIONS, MOVES_AT_ONCE,
    MachineCommand, MachineInfo, MachineRecord, MachineStatus, MachineStatusLine, Move,
    MoveCommand, MoveEnd, MoveFailure, MoveStatus, NodeId, OperatorGrant, Outcome, Placement,
    RestartReason, STALE_MOVE_ID, State, Status, StorageStatus, UnitRestart,
};
pub use wire::{WireError, WireFault};
