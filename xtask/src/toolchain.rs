//! Pinned cross-compiler tools. Static Linux binaries are built with `cargo-zigbuild`, which uses
//! the zig compiler for C code and linking. Both live under `target/tools`, so nothing installed
//! on the computer changes the result.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::image::download;
use crate::run;

const ZIG_VERSION: &str = "0.15.2";
const CARGO_ZIGBUILD_VERSION: &str = "0.24.1";

/// The pinned tools, installed under `target/tools`.
pub(crate) struct Tools {
    pub(crate) zig: PathBuf,
    pub(crate) cargo_zigbuild: PathBuf,
}

impl Tools {
    /// The `PATH` value with the pinned zig first, so `cargo-zigbuild` finds it before any other.
    ///
    /// # Errors
    ///
    /// Fails if the zig directory cannot be joined into a `PATH` value.
    pub(crate) fn path_with_zig(&self) -> Result<OsString> {
        let zig_dir = self.zig.parent().context("zig has no parent directory")?;
        let current = env::var_os("PATH").unwrap_or_default();
        let dirs = [zig_dir.to_path_buf()]
            .into_iter()
            .chain(env::split_paths(&current));
        env::join_paths(dirs).context("cannot put the zig directory on PATH")
    }
}

/// Makes the pinned zig and `cargo-zigbuild` available under `target/tools` and returns their
/// paths. Does nothing for a tool that is already there.
///
/// # Errors
///
/// Fails on a host with no pinned zig, when a download, checksum, unpack or install fails.
pub(crate) fn install(root: &Path) -> Result<Tools> {
    let tools_dir = root.join("target/tools");
    let zig_dir = tools_dir.join(format!("zig-{ZIG_VERSION}"));
    let zig = zig_dir.join("zig");
    if !zig.exists() {
        let (host, sha256) = match (env::consts::ARCH, env::consts::OS) {
            ("aarch64", "macos") => (
                "aarch64-macos",
                "3cc2bab367e185cdfb27501c4b30b1b0653c28d9f73df8dc91488e66ece5fa6b",
            ),
            ("x86_64", "linux") => (
                "x86_64-linux",
                "02aa270f183da276e5b5920b1dac44a63f1a49e55050ebde3aecc9eb82f93239",
            ),
            ("aarch64", "linux") => (
                "aarch64-linux",
                "958ed7d1e00d0ea76590d27666efbf7a932281b3d7ba0c6b01b0ff26498f667f",
            ),
            (arch, os) => bail!(
                "zig {ZIG_VERSION} is pinned only for the hosts aarch64-macos, x86_64-linux and \
                 aarch64-linux; this host is {arch}-{os}"
            ),
        };
        let archive_name = format!("zig-{host}-{ZIG_VERSION}.tar.xz");
        let archive = tools_dir.join(&archive_name);
        fs::create_dir_all(&tools_dir)
            .with_context(|| format!("cannot create {}", tools_dir.display()))?;
        download(
            &format!("https://ziglang.org/download/{ZIG_VERSION}/{archive_name}"),
            &archive,
            sha256,
        )?;

        // Unpack beside the final directory and rename, so a broken unpack never looks installed.
        let unpacking = tools_dir.join(format!("zig-{ZIG_VERSION}.unpacking"));
        if unpacking.exists() {
            fs::remove_dir_all(&unpacking)
                .with_context(|| format!("cannot remove {}", unpacking.display()))?;
        }

        fs::create_dir_all(&unpacking)
            .with_context(|| format!("cannot create {}", unpacking.display()))?;
        run(Command::new("tar")
            .arg("-xJf")
            .arg(&archive)
            .arg("-C")
            .arg(&unpacking)
            .args(["--strip-components", "1"]))?;
        fs::rename(&unpacking, &zig_dir).with_context(|| {
            format!(
                "cannot rename {} to {}",
                unpacking.display(),
                zig_dir.display()
            )
        })?;
    }

    let cargo_zigbuild = tools_dir.join("bin/cargo-zigbuild");
    if !cargo_zigbuild.exists() {
        run(Command::new("cargo")
            .args([
                "install",
                "cargo-zigbuild",
                "--locked",
                "--version",
                CARGO_ZIGBUILD_VERSION,
                "--root",
            ])
            .arg(&tools_dir)
            .current_dir(root))?;
    }

    Ok(Tools {
        zig,
        cargo_zigbuild,
    })
}
