//! Runs the built `bi` binary the way a person does, for the tests that check what it prints.

use std::ffi::OsStr;
use std::path::Path;
use std::process::{Command, Output};

use crate::formation::TestResult;

/// Runs the built `bi` with `--config <config>` and `arguments`, off the async workers.
pub(crate) async fn bi(
    config: &Path,
    arguments: impl IntoIterator<Item = impl AsRef<OsStr>>,
) -> TestResult<Output> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_bi"));
    command.arg("--config").arg(config).args(arguments);
    Ok(tokio::task::spawn_blocking(move || command.output()).await??)
}
