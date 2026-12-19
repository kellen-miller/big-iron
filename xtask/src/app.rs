//! The demo apps in `apps/`, and building one as a WebAssembly component.
//!
//! An app is its own Cargo package outside the workspace, with its own `Cargo.lock`, because it is
//! built for WebAssembly, not the host.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};

use crate::run;

/// A demo app in `apps/<name>`, built for the Rust target `target`.
#[derive(Clone, Copy)]
pub(crate) struct App {
    pub(crate) name: &'static str,
    pub(crate) target: &'static str,
}

/// The WASI 0.2 app the acceptance test deploys.
pub(crate) const HELLO: App = App {
    name: "hello",
    target: "wasm32-wasip2",
};

/// The WASI 0.3 app that keeps state between requests.
pub(crate) const COUNTER: App = App {
    name: "counter",
    target: "wasm32-wasip3",
};

/// The WASI 0.3 app that calls other apps by name.
pub(crate) const FRONT: App = App {
    name: "front",
    target: "wasm32-wasip3",
};

/// Every app, which `cargo xtask check` formats, lints and puts through the dependency gate.
pub(crate) const APPS: [App; 3] = [HELLO, COUNTER, FRONT];

impl App {
    /// The app's manifest, relative to the repository root.
    pub(crate) fn manifest(self) -> String {
        format!("apps/{}/Cargo.toml", self.name)
    }
}

/// Builds `app` for its target and copies the component to `target/apps/<name>.wasm`, so its
/// location does not depend on the app's own target directory.
///
/// # Errors
///
/// Fails if the build fails or the component cannot be copied.
pub(crate) fn build(root: &Path, app: App) -> Result<PathBuf> {
    run(Command::new("cargo")
        .args([
            "build",
            "--release",
            "--locked",
            "--target",
            app.target,
            "--manifest-path",
        ])
        .arg(root.join(app.manifest()))
        .current_dir(root))?;

    let built = root.join(format!(
        "apps/{}/target/{}/release/{}.wasm",
        app.name, app.target, app.name
    ));
    let out_dir = root.join("target/apps");
    fs::create_dir_all(&out_dir)
        .with_context(|| format!("failed to create {}", out_dir.display()))?;
    let out = out_dir.join(format!("{}.wasm", app.name));
    let size = fs::copy(&built, &out)
        .with_context(|| format!("failed to copy {} to {}", built.display(), out.display()))?;
    println!("{} ({size} bytes)", out.display());
    Ok(out)
}
