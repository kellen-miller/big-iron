//! Pinned tools. Static Linux binaries are built with `cargo-zigbuild`, which uses the zig
//! compiler for C code and linking; protobuf code is generated with `buf` and three plugins. All
//! live under `target/tools`, so nothing installed on the computer changes the result.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::image::download;
use crate::run;

const ZIG_VERSION: &str = "0.15.2";
const CARGO_ZIGBUILD_VERSION: &str = "0.24.1";
const BUF_VERSION: &str = "1.76.0";
const BUFFA_VERSION: &str = "0.9.2";
const CONNECT_RUST_VERSION: &str = "0.10.0";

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

/// The release asset names and pinned SHA-256 values of the protobuf tools for one host.
struct ProtobufHost {
    /// How `buf`'s release names the host, such as `Darwin-arm64`.
    buf_host: &'static str,
    /// How the plugins' releases name the host, such as `darwin-aarch64`.
    plugin_host: &'static str,
    buf: &'static str,
    buffa: &'static str,
    buffa_packaging: &'static str,
    connect_rust: &'static str,
}

/// Makes the pinned `buf` and its three plugins available as `target/tools/buf`,
/// `target/tools/protoc-gen-buffa`, `target/tools/protoc-gen-buffa-packaging` and
/// `target/tools/protoc-gen-connect-rust`, the paths `buf.gen.yaml` names, and returns the path
/// of `buf`. A tool already there with the pinned SHA-256 is kept; any other is downloaded again.
///
/// # Errors
///
/// Fails on a host with no pinned tools, or when a download, checksum or permission change fails.
pub(crate) fn install_protobuf(root: &Path) -> Result<PathBuf> {
    // From the releases' published `sha256.txt` (buf) and `checksums-sha256.txt` (the plugins).
    let host = match (env::consts::ARCH, env::consts::OS) {
        ("aarch64", "macos") => ProtobufHost {
            buf_host: "Darwin-arm64",
            plugin_host: "darwin-aarch64",
            buf: "e911a56bc976944429e4435e754a7bcd2431354e797be622eeed891611f2664c",
            buffa: "654f4a5d58212afbdb3dec7475d99d6bc6cba2c10807c3751652cd3806cf5a5d",
            buffa_packaging: "7f2213ebb3de60361b5ef9c91aa76e092f61c70bd9b0cb631302fecf677f78ec",
            connect_rust: "96df0318f8fe1fd45264968f1449ff847f404c8c65dfcc55964ad5418d6b7be7",
        },
        ("x86_64", "linux") => ProtobufHost {
            buf_host: "Linux-x86_64",
            plugin_host: "linux-x86_64",
            buf: "a5207dc47826c273d84ce310b803e802c44d5de7d00e999ab3f240905696a0b8",
            buffa: "e8d87b0cc34beb5524835888da694901deeeccaefd834fd5c03300375b629688",
            buffa_packaging: "965e5b7b2ef6847f6597d32565468a093d70ab82ee74c326ff5397b04d419161",
            connect_rust: "7172fa9b0056309a3b45f78bdae65be3285f168895c18cc7b1c29197acf0bed3",
        },
        ("aarch64", "linux") => ProtobufHost {
            buf_host: "Linux-aarch64",
            plugin_host: "linux-aarch64",
            buf: "fdb1d5ab6aedbc5b87974e6266ac45c34335fc68675682809871185d0df8ed49",
            buffa: "14f8285cc558f136aaa8a401e802f0e9e7a655e86dbf85ded7841f35fdf62b42",
            buffa_packaging: "37a51a9dc9d62db6070f202f12e9a0bd9a8bf37cfa4adbfeb603cfabe0f9ff58",
            connect_rust: "ac2a4e58b98bfaaa273365ec8a901218a489a286b3a8c3296d237e6ce6e55342",
        },
        (arch, os) => bail!(
            "the protobuf tools are pinned only for the hosts aarch64-macos, x86_64-linux and \
             aarch64-linux; this host is {arch}-{os}"
        ),
    };
    let buffa_release =
        format!("https://github.com/anthropics/buffa/releases/download/v{BUFFA_VERSION}");
    let connect_release = format!(
        "https://github.com/connectrpc/connect-rust/releases/download/v{CONNECT_RUST_VERSION}"
    );
    let tools = [
        (
            "buf",
            format!(
                "https://github.com/bufbuild/buf/releases/download/v{BUF_VERSION}/buf-{}",
                host.buf_host
            ),
            host.buf,
        ),
        (
            "protoc-gen-buffa",
            format!(
                "{buffa_release}/protoc-gen-buffa-v{BUFFA_VERSION}-{}",
                host.plugin_host
            ),
            host.buffa,
        ),
        (
            "protoc-gen-buffa-packaging",
            format!(
                "{buffa_release}/protoc-gen-buffa-packaging-v{BUFFA_VERSION}-{}",
                host.plugin_host
            ),
            host.buffa_packaging,
        ),
        (
            "protoc-gen-connect-rust",
            format!(
                "{connect_release}/protoc-gen-connect-rust-v{CONNECT_RUST_VERSION}-{}",
                host.plugin_host
            ),
            host.connect_rust,
        ),
    ];

    let tools_dir = root.join("target/tools");
    fs::create_dir_all(&tools_dir)
        .with_context(|| format!("cannot create {}", tools_dir.display()))?;
    for (name, url, sha256) in tools {
        let path = tools_dir.join(name);
        download(&url, &path, sha256)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
            .with_context(|| format!("cannot make {} executable", path.display()))?;
    }

    Ok(tools_dir.join("buf"))
}
