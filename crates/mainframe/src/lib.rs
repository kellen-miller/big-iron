//! The replicated state and its rules. This crate hides the replicated data model: it defines the
//! commands that can change the state, applies them deterministically, and provides the storage
//! `openraft` needs. It contains the placement, membership and failure policies as pure
//! functions, and does no networking. [`api`] holds the requests and answers that travel between
//! a machine and its callers, and [`wire`] converts them, and everything replicated, to and from
//! protobuf.

pub mod api;
mod app;
mod failure;
mod membership;
pub mod placement;
mod raft;
mod state;
pub mod wire;

pub use app::{AppName, Component, InvalidAppName};
pub use failure::{FAILURE_GRACE, SERVE_LEASE, suspects};
pub use membership::{MembershipChange, Observation, READY_LAG, RESPONSIVE_WITHIN, next_change};
pub use raft::{LogStore, RaftMessage, StateMachine, TypeConfig};
pub use state::{
    APPS_BUDGET, AppRecord, AppStatusLine, COMPONENT_LIMIT, Claim, Command, InvalidInfo,
    MAX_COMMISSIONS, MachineInfo, MachineRecord, MachineStatus, MachineStatusLine, NodeId,
    OperatorGrant, Outcome, State, Status, StorageStatus,
};
pub use wire::{WireError, WireFault};
