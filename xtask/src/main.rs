//! Checks, image build, virtual machine rig and acceptance test. `cargo xtask check` runs every
//! check the way CI does.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(about = "Project tasks for big-iron")]
struct Cli {
    #[command(subcommand)]
    task: Task,
}

#[derive(Subcommand)]
enum Task {
    /// Run formatting, lint, tests, the TLA+ specs and the dependency gate, as CI does.
    Check,
}

fn main() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .context("xtask has no parent directory")?;
    match Cli::parse().task {
        Task::Check => check(root),
    }
}

/// Runs each check in order and stops at the first failure.
fn check(root: &Path) -> Result<()> {
    run(root, "cargo", &["fmt", "--all", "--", "--check"])?;
    run(
        root,
        "cargo",
        &[
            "clippy",
            "--locked",
            "--workspace",
            "--all-targets",
            "--all-features",
            "--",
            "-D",
            "warnings",
        ],
    )?;
    run(
        root,
        "cargo",
        &["test", "--locked", "--workspace", "--all-targets"],
    )?;
    run(root, "specs/check", &[])?;

    // The dependency gate: cargo tree lists every package some build of the workspace includes,
    // unlike Cargo.lock, which also names optional dependencies that are never built.
    let tree_args = [
        "tree",
        "--locked",
        "--workspace",
        "--all-features",
        "--target",
        "all",
        "--prefix",
        "none",
        "--format",
        "{p} {f}",
    ];
    println!("+ cargo {}", tree_args.join(" "));
    let output = Command::new("cargo")
        .args(tree_args)
        .current_dir(root)
        .output()
        .context("failed to start cargo tree")?;
    if !output.status.success() {
        bail!(
            "cargo tree failed with {}:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let tree = String::from_utf8(output.stdout).context("cargo tree printed invalid UTF-8")?;
    for line in tree.lines() {
        if is_classical_crypto(line) {
            bail!("dependency gate: classical-only cryptography is not allowed: {line}");
        }
    }

    Ok(())
}

/// Prints a command, runs it in the workspace root, and fails unless it exits successfully.
fn run(root: &Path, program: &str, args: &[&str]) -> Result<()> {
    println!("+ {program} {}", args.join(" "));
    let status = Command::new(program)
        .args(args)
        .current_dir(root)
        .status()
        .with_context(|| format!("failed to start {program}"))?;
    if !status.success() {
        bail!("{program} {} failed with {status}", args.join(" "));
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
    use super::is_classical_crypto;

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
}
