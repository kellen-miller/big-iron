//! Checks, image build, virtual machine rig and acceptance test. `cargo xtask check` runs every
//! check the way CI does.

mod acceptance;
mod app;
mod generate;
mod hub;
mod image;
mod toolchain;
mod vm;

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};

use crate::app::APPS;
use crate::image::Arch;

#[derive(Parser)]
#[command(about = "Project tasks for big-iron")]
struct Cli {
    #[command(subcommand)]
    task: Task,
}

#[derive(Subcommand)]
enum Task {
    /// Run formatting, the generated-code check, lint, tests, the TLA+ specs and then the
    /// dependency gate (`dependencies`), as CI does.
    Check,
    /// Fail when classical-only cryptography (ring, openssl-sys, native-tls, rustls with tls12) is
    /// in any build of the workspace or of an app. The last step of `check`.
    Dependencies,
    /// Generate the protobuf code in crates/proto/src/generated from the schema in proto/.
    Generate {
        /// Generate under target/ instead, and fail, listing the files, when the checked-in code
        /// differs.
        #[arg(long)]
        check: bool,
    },
    /// Build the pinned kernel and the initramfs into target/image/<arch>/.
    Image {
        /// The CPU type to build for.
        #[arg(long, value_enum, default_value_t = ImageArch::All)]
        arch: ImageArch,
    },
    /// Build both images and `bi`, form a mainframe of three virtual machines of two CPU types,
    /// deploy the demo app, kill the machine running it, and check that it answers again.
    Acceptance {
        /// After a pass, keep the surviving machines running, print how to reach them, and wait
        /// for Ctrl-C or SIGTERM before stopping them.
        #[arg(long)]
        keep: bool,
    },
    /// Build every demo app in apps/ as a WebAssembly component into target/apps/<name>.wasm.
    App,
}

#[derive(Clone, Copy, ValueEnum)]
enum ImageArch {
    Aarch64,
    #[value(name = "x86_64")]
    X86_64,
    All,
}

fn main() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .context("xtask has no parent directory")?;
    match Cli::parse().task {
        Task::Check => check(root),
        Task::Dependencies => dependencies(root),
        Task::Generate { check } => generate::generate(root, check),
        Task::Image { arch } => images(root, arch),
        Task::Acceptance { keep } => acceptance::run(root, keep),
        Task::App => {
            for app in APPS {
                app::build(root, app)?;
            }

            Ok(())
        }
    }
}

/// Builds the kernel and initramfs of each CPU type `arch` names, and prints where they are.
fn images(root: &Path, arch: ImageArch) -> Result<()> {
    let arches = match arch {
        ImageArch::Aarch64 => vec![Arch::Aarch64],
        ImageArch::X86_64 => vec![Arch::X86_64],
        ImageArch::All => vec![Arch::Aarch64, Arch::X86_64],
    };
    let tools = toolchain::install(root)?;
    for arch in arches {
        let paths = image::build(root, &tools, arch)?;
        println!(
            "{}: {} {}",
            arch.name(),
            paths.kernel.display(),
            paths.initramfs.display()
        );
    }

    Ok(())
}

/// Runs each check in order and stops at the first failure.
fn check(root: &Path) -> Result<()> {
    run(Command::new("cargo")
        .args(["fmt", "--all", "--", "--check"])
        .current_dir(root))?;
    generate::generate(root, true)?;
    run(Command::new("cargo")
        .args([
            "clippy",
            "--locked",
            "--workspace",
            "--all-targets",
            "--all-features",
            "--",
            "-D",
            "warnings",
        ])
        .current_dir(root))?;

    // The demo apps are outside the workspace because they are built for WebAssembly, not the host.
    for app in APPS {
        let manifest = app.manifest();
        run(Command::new("cargo")
            .args(["fmt", "--manifest-path", &manifest, "--", "--check"])
            .current_dir(root))?;
        run(Command::new("cargo")
            .args([
                "clippy",
                "--locked",
                "--manifest-path",
                &manifest,
                "--target",
                app.target,
                "--",
                "-D",
                "warnings",
            ])
            .current_dir(root))?;
    }

    // Lint the Linux-only code too, which the host Clippy above never compiles on a Mac.
    let tools = toolchain::install(root)?;
    run(Command::new(&tools.cargo_zigbuild)
        .args([
            "clippy",
            "--locked",
            "--workspace",
            "--all-targets",
            "--all-features",
            "--target",
            "aarch64-unknown-linux-musl",
            "--",
            "-D",
            "warnings",
        ])
        .env("PATH", tools.path_with_zig()?)
        .current_dir(root))?;
    run(Command::new("cargo")
        .args(["test", "--locked", "--workspace", "--all-targets"])
        .current_dir(root))?;
    run(Command::new("specs/check").current_dir(root))?;

    dependencies(root)
}

/// The dependency gate: fails when classical-only cryptography is in any build of the workspace
/// or of an app. `cargo tree` lists every package some build includes, unlike Cargo.lock, which
/// also names optional dependencies that are never built.
fn dependencies(root: &Path) -> Result<()> {
    for tree in trees() {
        println!("+ cargo {}", tree.args.join(" "));
        let output = Command::new("cargo")
            .args(&tree.args)
            .current_dir(root)
            .output()
            .context("failed to start cargo tree")?;
        if !output.status.success() {
            bail!(
                "cargo tree of {} failed with {}:\n{}",
                tree.name,
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let printed =
            String::from_utf8(output.stdout).context("cargo tree printed invalid UTF-8")?;
        for line in printed.lines() {
            if is_classical_crypto(line) {
                bail!(
                    "dependency gate: classical-only cryptography is not allowed in {}: {line}",
                    tree.name
                );
            }
        }
    }

    Ok(())
}

/// One dependency tree the gate reads: what it is, and the `cargo` arguments that print it.
struct Tree {
    name: String,
    args: Vec<String>,
}

/// The trees the dependency gate reads: the whole workspace for every target, then each app,
/// which has its own lockfile outside the workspace, for its own target.
fn trees() -> Vec<Tree> {
    let format = ["--prefix", "none", "--format", "{p} {f}"];
    let workspace = [
        "tree",
        "--locked",
        "--workspace",
        "--all-features",
        "--target",
        "all",
    ];
    let mut trees = vec![Tree {
        name: "the workspace".to_owned(),
        args: workspace
            .iter()
            .chain(&format)
            .map(ToString::to_string)
            .collect(),
    }];
    for app in APPS {
        let manifest = app.manifest();
        let args = [
            "tree",
            "--locked",
            "--manifest-path",
            &manifest,
            "--all-features",
            "--target",
            app.target,
        ];
        trees.push(Tree {
            name: format!("app {}", app.name),
            args: args
                .iter()
                .chain(&format)
                .map(ToString::to_string)
                .collect(),
        });
    }

    trees
}

/// Prints a command, runs it, and fails unless it exits successfully.
fn run(command: &mut Command) -> Result<()> {
    let program = command.get_program().to_string_lossy().into_owned();
    let args: Vec<_> = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let shown = format!("{program} {}", args.join(" "));
    println!("+ {shown}");
    let status = command
        .status()
        .with_context(|| format!("failed to start {program}"))?;
    if !status.success() {
        bail!("{shown} failed with {status}");
    }

    Ok(())
}

/// Tells whether a `cargo tree --format "{p} {f}"` line names a package that offers only
/// classical cryptography. Everything this project does must be post-quantum.
///
/// A line is the package name, its version, then the enabled features separated by commas, with
/// markers in parentheses such as `(proc-macro)`, a local path or `(*)` mixed in.
fn is_classical_crypto(line: &str) -> bool {
    let mut words = line.split_whitespace();
    let Some(name) = words.next() else {
        return false;
    };
    match name {
        "ring" | "openssl-sys" | "native-tls" => true,
        "rustls" => words
            .skip(1)
            .filter(|word| !word.contains(['(', ')']))
            .flat_map(|features| features.split(','))
            .any(|feature| feature == "tls12"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::{is_classical_crypto, trees};
    use crate::app::APPS;

    #[test]
    fn rejects_classical_only_cryptography() {
        assert!(is_classical_crypto("ring v0.17.14"));
        assert!(is_classical_crypto("openssl-sys v0.9.0 vendored"));
        assert!(is_classical_crypto("rustls v0.23.48 aws_lc_rs,std,tls12"));
        assert!(is_classical_crypto(
            "rustls v0.23.48 (/src/rustls) std,tls12 (*)"
        ));
    }

    #[test]
    fn accepts_other_packages() {
        assert!(!is_classical_crypto("rustls v0.23.48 aws_lc_rs,std"));
        assert!(!is_classical_crypto("spring v1.0.0"));
        assert!(!is_classical_crypto("rustls v0.23.48 aws_lc_rs,std (*)"));
        assert!(!is_classical_crypto(""));
    }

    #[test]
    fn gate_reads_every_app_for_its_target() {
        let trees = trees();
        for app in APPS {
            let manifest = ["--manifest-path".to_owned(), app.manifest()];
            let target = ["--target".to_owned(), app.target.to_owned()];
            assert!(
                trees.iter().any(|tree| {
                    tree.args.windows(2).any(|pair| pair == manifest)
                        && tree.args.windows(2).any(|pair| pair == target)
                }),
                "the dependency gate does not read app {}",
                app.name
            );
        }
    }
}
