//! The guests that keep state, as components built once per test run.

use std::path::PathBuf;
use std::sync::OnceLock;

use crate::formation::{TestResult, build_component};

/// The Rust target of components that keep state: WASI 0.3.
const STATEFUL_TARGET: &str = "wasm32-wasip3";

/// The components of the guests that keep state.
pub(crate) struct Guests {
    /// The demo app that counts across requests.
    pub(crate) counter: PathBuf,
    /// The guest of the units tests that counts, and crashes on request.
    pub(crate) stateful: PathBuf,
}

/// The guests, built on first use.
pub(crate) fn guests() -> TestResult<&'static Guests> {
    static BUILT: OnceLock<Result<Guests, String>> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            Ok(Guests {
                counter: build_component("apps/counter", "counter", STATEFUL_TARGET)?,
                stateful: build_component(
                    "crates/units/tests/guests/stateful",
                    "stateful",
                    STATEFUL_TARGET,
                )?,
            })
        })
        .as_ref()
        .map_err(|error| error.clone().into())
}
