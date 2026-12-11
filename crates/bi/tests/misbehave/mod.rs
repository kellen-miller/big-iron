//! The guest that misbehaves on purpose, from the units tests, as a second component for tests
//! that deploy one app twice.

use std::path::PathBuf;
use std::sync::OnceLock;

use crate::formation::{TestResult, build_component};

/// What the guest answers `GET /` with.
pub(crate) const MISBEHAVE: &str = "misbehave\n";

/// The guest, built once per test run.
pub(crate) fn misbehave_component() -> TestResult<PathBuf> {
    static BUILT: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    Ok(BUILT
        .get_or_init(|| {
            build_component(
                "crates/units/tests/guests/misbehave",
                "misbehave",
                "wasm32-wasip2",
            )
        })
        .clone()?)
}
