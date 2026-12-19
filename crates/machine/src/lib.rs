//! The `big-iron` program. Its top-level function reads as the life of a machine: get an
//! identity, start listening, take part in the mainframe, and keep local state in line with the
//! replicated state.

#[cfg(target_os = "linux")]
pub mod boot;
pub mod config;
pub mod consensus;
mod drain;
mod ingress;
mod join;
mod leader;
pub mod local;
pub mod machine;
mod moves;
mod operator;
pub mod transport;
#[cfg(test)]
mod two_machines;
mod unit_service;
