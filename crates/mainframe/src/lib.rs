//! The replicated state and its rules. This crate hides the replicated data model: it defines the
//! commands that can change the state, applies them deterministically, and provides the storage
//! `openraft` needs. It contains the placement, membership and failure policies as pure
//! functions, and does no networking. [`api`] holds the requests and answers that travel between
//! a machine and its callers.

pub mod api;
mod membership;
mod raft;
mod state;

pub use membership::{MembershipChange, Observation, READY_LAG, RESPONSIVE_WITHIN, next_change};
pub use raft::{LogStore, StateMachine, TypeConfig};
pub use state::{
    Claim, Command, InvalidInfo, MAX_COMMISSIONS, MachineInfo, MachineRecord, MachineStatus,
    MachineStatusLine, NodeId, OperatorGrant, Outcome, State, Status,
};
