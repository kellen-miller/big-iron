//! Builds the demo app in `apps/hello` as a WebAssembly component.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};

use crate::run;

/// Builds `apps/hello` for `wasm32-wasip2` and copies the component to `target/apps/hello.wasm`,
/// so its location does not depend on the app's own target directory.
///
/// # Errors
///
/// Fails if the build fails or the component cannot be copied.
pub(crate) fn build(root: &Path) -> Result<PathBuf> {
    let manifest = root.join("apps/hello/Cargo.toml");
    run(Command::new("cargo")
        .args([
            "build",
            "--release",
            "--locked",
            "--target",
            "wasm32-wasip2",
            "--manifest-path",
        ])
        .arg(&manifest)
        .current_dir(root))?;

    let built = root.join("apps/hello/target/wasm32-wasip2/release/hello.wasm");
    let out_dir = root.join("target/apps");
    fs::create_dir_all(&out_dir)
        .with_context(|| format!("failed to create {}", out_dir.display()))?;
    let out = out_dir.join("hello.wasm");
    let size = fs::copy(&built, &out)
        .with_context(|| format!("failed to copy {} to {}", built.display(), out.display()))?;
    println!("{} ({size} bytes)", out.display());
    Ok(out)
}
