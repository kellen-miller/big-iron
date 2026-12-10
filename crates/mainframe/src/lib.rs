//! The replicated state and its rules. This crate hides the replicated data model: it defines the
//! commands that can change the state, applies them deterministically, and provides the storage
//! `openraft` needs. It contains the placement, membership and failure policies as pure
//! functions, and does no networking.
