//! `cargo xtask generate`: the Rust code in `crates/proto/src/generated`, made from the schema in
//! `proto/` by the pinned `buf` and plugins, then formatted. With `--check` it is made again under
//! `target/` and compared with the checked-in copy, which must be equal.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::{run, toolchain};

/// Where the generated code lives, relative to the repository root, as `buf.gen.yaml` names it.
const GENERATED: &str = "crates/proto/src/generated";
/// Where `--check` generates: `buf` puts the code in `CHECK_ROOT/GENERATED`.
const CHECK_ROOT: &str = "target/generate-check";
/// What a generated file starts with.
const GENERATED_MARKER: &str = "// @generated";

/// Lints the schema, generates the code and formats the generated `mod.rs` files, into the
/// checked-in directory, or with `check` under `target/` and then compares the two.
///
/// # Errors
///
/// Fails when a tool cannot be installed, `buf lint`, `buf generate` or `rustfmt` fails, a
/// generated file cannot be read, or with `check` when the checked-in code differs; the message
/// lists every file that differs.
pub(crate) fn generate(root: &Path, check: bool) -> Result<()> {
    let buf = toolchain::install_protobuf(root)?;
    // buf keeps a cache, which stays inside target/ like everything else it touches.
    let cache = root.join("target/buf-cache");
    run(Command::new(&buf)
        .arg("lint")
        .env("BUF_CACHE_DIR", &cache)
        .current_dir(root))?;

    let output_root = if check {
        root.join(CHECK_ROOT)
    } else {
        root.to_path_buf()
    };
    run(Command::new(&buf)
        .arg("generate")
        .arg("--output")
        .arg(&output_root)
        .env("BUF_CACHE_DIR", &cache)
        .current_dir(root))?;

    // Code analysis tools skip a file that starts with this comment. One plugin writes it and
    // the other does not, so the files without it get it as their first line.
    let generated_dir = output_root.join(GENERATED);
    let generated = read_tree(&generated_dir)?;
    for (path, content) in &generated {
        if content.starts_with(GENERATED_MARKER.as_bytes()) {
            continue;
        }

        let mut marked = format!("{GENERATED_MARKER}\n").into_bytes();
        marked.extend_from_slice(content);
        let path = generated_dir.join(path);
        fs::write(&path, marked).with_context(|| format!("cannot write {}", path.display()))?;
    }

    // The other generated files are pulled in with `include!`, which neither rustfmt nor
    // `cargo fmt` follows, so only the mod.rs files are formatted.
    let mod_files: Vec<PathBuf> = generated
        .keys()
        .filter(|path| path.file_name().is_some_and(|name| name == "mod.rs"))
        .map(|path| generated_dir.join(path))
        .collect();
    run(Command::new("rustfmt")
        .args(["--edition", "2024"])
        .args(&mod_files)
        .current_dir(root))?;
    if !check {
        return Ok(());
    }

    let differing = differences(
        &read_tree(&root.join(GENERATED))?,
        &read_tree(&generated_dir)?,
    );
    if !differing.is_empty() {
        let list: Vec<String> = differing
            .iter()
            .map(|difference| format!("  {difference}"))
            .collect();
        bail!(
            "the generated code is not what the schema makes; run `cargo xtask generate`. \
             Differing files:\n{}",
            list.join("\n")
        );
    }

    println!("the generated code in {GENERATED} is current");
    Ok(())
}

/// Every file under `dir`, by its path relative to `dir`, with its content. A missing `dir` has
/// no files.
fn read_tree(dir: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
    let mut files = BTreeMap::new();
    if !dir.exists() {
        return Ok(files);
    }

    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        let entries =
            fs::read_dir(&current).with_context(|| format!("cannot read {}", current.display()))?;
        for entry in entries {
            let path = entry
                .with_context(|| format!("cannot read {}", current.display()))?
                .path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }

            let content =
                fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
            let relative = path
                .strip_prefix(dir)
                .with_context(|| format!("{} is not under {}", path.display(), dir.display()))?
                .to_path_buf();
            files.insert(relative, content);
        }
    }

    Ok(files)
}

/// One way the checked-in generated code differs from freshly generated code. Paths are relative
/// to the generated directory.
#[derive(Debug, PartialEq, Eq)]
enum Difference {
    /// In both, with different content.
    Changed(PathBuf),
    /// Checked in, but no longer generated.
    NotGenerated(PathBuf),
    /// Generated, but not checked in.
    NotCheckedIn(PathBuf),
}

impl fmt::Display for Difference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (what, path) = match self {
            Difference::Changed(path) => ("changed", path),
            Difference::NotGenerated(path) => ("no longer generated", path),
            Difference::NotCheckedIn(path) => ("not checked in", path),
        };
        write!(f, "{what}: {}", Path::new(GENERATED).join(path).display())
    }
}

/// How `checked_in` differs from `generated`, in path order.
fn differences(
    checked_in: &BTreeMap<PathBuf, Vec<u8>>,
    generated: &BTreeMap<PathBuf, Vec<u8>>,
) -> Vec<Difference> {
    let paths: BTreeSet<&PathBuf> = checked_in.keys().chain(generated.keys()).collect();
    paths
        .into_iter()
        .filter_map(|path| match (checked_in.get(path), generated.get(path)) {
            (Some(old), Some(new)) if old == new => None,
            (Some(_), Some(_)) => Some(Difference::Changed(path.clone())),
            (Some(_), None) => Some(Difference::NotGenerated(path.clone())),
            (None, _) => Some(Difference::NotCheckedIn(path.clone())),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use super::{Difference, differences};

    fn tree(files: &[(&str, &str)]) -> BTreeMap<PathBuf, Vec<u8>> {
        files
            .iter()
            .map(|(path, content)| (PathBuf::from(path), content.as_bytes().to_vec()))
            .collect()
    }

    #[test]
    fn equal_trees_do_not_differ() {
        let files = tree(&[("mod.rs", "a"), ("connect/mod.rs", "b")]);
        assert_eq!(differences(&files, &files), Vec::new());
        assert_eq!(differences(&tree(&[]), &tree(&[])), Vec::new());
    }

    #[test]
    fn finds_every_kind_of_difference_in_path_order() {
        let checked_in = tree(&[("a.rs", "same"), ("b.rs", "old"), ("connect/c.rs", "gone")]);
        let generated = tree(&[("a.rs", "same"), ("b.rs", "new"), ("connect/b.rs", "added")]);
        assert_eq!(
            differences(&checked_in, &generated),
            vec![
                Difference::Changed(PathBuf::from("b.rs")),
                Difference::NotCheckedIn(PathBuf::from("connect/b.rs")),
                Difference::NotGenerated(PathBuf::from("connect/c.rs")),
            ]
        );
    }

    #[test]
    fn a_difference_names_the_file_in_the_repository() {
        let difference = Difference::Changed(PathBuf::from("bigiron.v1.state.rs"));
        assert_eq!(
            difference.to_string(),
            "changed: crates/proto/src/generated/bigiron.v1.state.rs"
        );
    }
}
