//! The bootable image: a pinned Alpine kernel plus an initramfs holding the `big-iron` program
//! as `/init` and the five kernel modules it loads. Two builds of the same inputs give
//! byte-identical output.

use std::fmt::Write as _;
use std::fs;
use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use flate2::read::GzDecoder;
use flate2::{Compression, GzBuilder};
use sha2::{Digest, Sha256};

use crate::run;
use crate::toolchain::Tools;

const KERNEL_RELEASE: &str = "7.3.7-1-virt";

/// Modules inside Alpine's `initramfs-virt`, in the order `/init` loads them.
/// `virtio-rng` needs `rng-core`, which provides `hwrng_register`.
const MODULES: [&str; 5] = [
    "kernel/net/core/failover.ko",
    "kernel/drivers/net/net_failover.ko",
    "kernel/drivers/net/virtio_net.ko",
    "kernel/drivers/char/hw_random/rng-core.ko",
    "kernel/drivers/char/hw_random/virtio-rng.ko",
];

const S_IFDIR: u32 = 0o040_000;
const S_IFCHR: u32 = 0o020_000;
const S_IFREG: u32 = 0o100_000;
const S_IFMT: u32 = 0o170_000;

const NEWC_MAGIC: &[u8; 6] = b"070701";
const NEWC_HEADER_LEN: usize = 110;
const NEWC_TRAILER: &str = "TRAILER!!!";

/// A CPU type the image is built for.
#[derive(Clone, Copy)]
pub(crate) enum Arch {
    Aarch64,
    X86_64,
}

impl Arch {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Aarch64 => "aarch64",
            Self::X86_64 => "x86_64",
        }
    }
}

/// The files `cargo xtask image` produces for one CPU type.
#[derive(Clone)]
pub(crate) struct ImagePaths {
    pub(crate) kernel: PathBuf,
    pub(crate) initramfs: PathBuf,
}

/// One entry of a "newc" cpio archive. Owner, group and modification time are always 0.
#[derive(Debug, PartialEq, Eq)]
struct CpioEntry {
    name: String,
    mode: u32,
    rdev_major: u32,
    rdev_minor: u32,
    data: Vec<u8>,
}

/// Builds `target/image/<arch>/vmlinuz` and `target/image/<arch>/initramfs.cpio.gz`.
///
/// # Errors
///
/// Fails when a download or checksum fails, a module is missing from Alpine's initramfs, the
/// program does not build, or an output cannot be written.
pub(crate) fn build(root: &Path, tools: &Tools, arch: Arch) -> Result<ImagePaths> {
    let arch_name = arch.name();
    let (kernel_sha256, initramfs_sha256) = match arch {
        Arch::Aarch64 => (
            "fac19d8a244a8bf921081ff993c299220f9eafe2410343cc9c217a745eeeaa43",
            "65ae5fdda5e87a355b0f7636aca3d0ca386e43947a64c8dd37230ac28e16f819",
        ),
        Arch::X86_64 => (
            "ee88f39627bb4bf684f1e8bce063070385929f1a82ae2158a513e0f680fe2d14",
            "981585eee21fa1ba4175ebf2ec0df7423127fd5300370942cf390f0181f7e8d9",
        ),
    };

    // 1. Fetch the pinned kernel and Alpine's initramfs, which carries the modules.
    let cache = root.join("target/image/cache").join(arch_name);
    fs::create_dir_all(&cache).with_context(|| format!("cannot create {}", cache.display()))?;
    let base =
        format!("https://dl-cdn.alpinelinux.org/alpine/v3.25/releases/{arch_name}/netboot-3.25.0");
    let alpine_kernel = cache.join("vmlinuz-virt");
    let alpine_initramfs = cache.join("initramfs-virt");
    download(
        &format!("{base}/vmlinuz-virt"),
        &alpine_kernel,
        kernel_sha256,
    )?;
    download(
        &format!("{base}/initramfs-virt"),
        &alpine_initramfs,
        initramfs_sha256,
    )?;

    // 2. Read the modules out of Alpine's initramfs.
    let compressed = fs::read(&alpine_initramfs)
        .with_context(|| format!("cannot read {}", alpine_initramfs.display()))?;
    let mut alpine_archive = Vec::new();
    GzDecoder::new(compressed.as_slice())
        .read_to_end(&mut alpine_archive)
        .with_context(|| format!("cannot decompress {}", alpine_initramfs.display()))?;
    let mut alpine_entries = read_newc(&alpine_archive)
        .with_context(|| format!("cannot read {}", alpine_initramfs.display()))?;
    let mut modules = Vec::new();
    for (index, module) in MODULES.iter().enumerate() {
        let path = format!("usr/lib/modules/{KERNEL_RELEASE}/{module}");
        let position = alpine_entries
            .iter()
            .position(|entry| entry.name == path)
            .with_context(|| format!("{} has no module {path}", alpine_initramfs.display()))?;
        let file_name = Path::new(module)
            .file_name()
            .context("module path has no file name")?
            .to_string_lossy();
        modules.push(CpioEntry {
            name: format!("modules/{index}-{file_name}"),
            mode: S_IFREG | 0o644,
            rdev_major: 0,
            rdev_minor: 0,
            data: alpine_entries.swap_remove(position).data,
        });
    }

    // 3. Build the program as a static musl binary with the pinned tools.
    let target = format!("{arch_name}-unknown-linux-musl");
    run(Command::new(&tools.cargo_zigbuild)
        .args([
            "zigbuild",
            "--release",
            "--locked",
            "--package",
            "big-iron",
            "--target",
            &target,
        ])
        .env("PATH", tools.path_with_zig()?)
        .current_dir(root))?;
    let program_path = root.join("target").join(&target).join("release/big-iron");
    let program = fs::read(&program_path)
        .with_context(|| format!("cannot read {}", program_path.display()))?;

    // 4. Write the initramfs: the layout that booted in research/experiments/pid1.
    let mut entries: Vec<CpioEntry> = ["dev", "proc", "sys", "modules"]
        .into_iter()
        .map(|name| CpioEntry {
            name: name.to_owned(),
            mode: S_IFDIR | 0o755,
            rdev_major: 0,
            rdev_minor: 0,
            data: Vec::new(),
        })
        .collect();
    entries.push(CpioEntry {
        name: "dev/console".to_owned(),
        mode: S_IFCHR | 0o600,
        rdev_major: 5,
        rdev_minor: 1,
        data: Vec::new(),
    });
    entries.push(CpioEntry {
        name: "init".to_owned(),
        mode: S_IFREG | 0o755,
        rdev_major: 0,
        rdev_minor: 0,
        data: program,
    });
    entries.extend(modules);

    let out_dir = root.join("target/image").join(arch_name);
    fs::create_dir_all(&out_dir).with_context(|| format!("cannot create {}", out_dir.display()))?;
    let mut gzip = GzBuilder::new()
        .mtime(0)
        .write(Vec::new(), Compression::best());
    gzip.write_all(&write_newc(&entries)?)?;
    let initramfs = out_dir.join("initramfs.cpio.gz");
    fs::write(&initramfs, gzip.finish()?)
        .with_context(|| format!("cannot write {}", initramfs.display()))?;

    // 5. Copy the kernel next to it.
    let kernel = out_dir.join("vmlinuz");
    fs::copy(&alpine_kernel, &kernel).with_context(|| {
        format!(
            "cannot copy {} to {}",
            alpine_kernel.display(),
            kernel.display()
        )
    })?;

    Ok(ImagePaths { kernel, initramfs })
}

/// Downloads `url` to `dest` unless `dest` already has the expected SHA-256. The download goes
/// to a temporary name and is renamed only after its checksum matches.
///
/// # Errors
///
/// Fails when `curl` fails, the checksum does not match, or a file operation fails.
pub(crate) fn download(url: &str, dest: &Path, sha256: &str) -> Result<()> {
    if dest.exists() && file_sha256(dest)? == sha256 {
        return Ok(());
    }

    let mut partial_name = dest.as_os_str().to_owned();
    partial_name.push(".partial");
    let partial = PathBuf::from(partial_name);
    run(Command::new("curl")
        .args([
            "--fail",
            "--location",
            "--silent",
            "--show-error",
            "--output",
        ])
        .arg(&partial)
        .arg(url))?;
    verify_sha256(&partial, sha256)?;
    fs::rename(&partial, dest)
        .with_context(|| format!("cannot rename {} to {}", partial.display(), dest.display()))
}

/// Checks a file's SHA-256 and deletes the file when it does not match.
fn verify_sha256(path: &Path, expected: &str) -> Result<()> {
    let actual = file_sha256(path)?;
    if actual != expected {
        fs::remove_file(path).with_context(|| format!("cannot delete {}", path.display()))?;
        bail!(
            "SHA-256 mismatch for {}: expected {expected}, got {actual}; the file was deleted",
            path.display()
        );
    }

    Ok(())
}

fn file_sha256(path: &Path) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(&bytes) {
        write!(hex, "{byte:02x}")?;
    }

    Ok(hex)
}

/// Writes a "newc" cpio archive: per entry a 110-byte ASCII header, the name with a zero byte,
/// padding to 4, the data, padding to 4; then a `TRAILER!!!` entry. Inode numbers count up from
/// 1; owner, group and modification time are 0.
fn write_newc(entries: &[CpioEntry]) -> Result<Vec<u8>> {
    let trailer = CpioEntry {
        name: NEWC_TRAILER.to_owned(),
        mode: 0,
        rdev_major: 0,
        rdev_minor: 0,
        data: Vec::new(),
    };
    let mut archive = Vec::new();
    for (inode, entry) in (1u32..).zip(entries.iter().chain([&trailer])) {
        let nlink = if entry.mode & S_IFMT == S_IFDIR { 2 } else { 1 };
        let name_size = entry.name.len() + 1;
        let fields = [
            inode,
            entry.mode,
            0, // uid
            0, // gid
            nlink,
            0, // mtime
            u32::try_from(entry.data.len()).context("cpio entry is larger than 4 GiB")?,
            0, // device major
            0, // device minor
            entry.rdev_major,
            entry.rdev_minor,
            u32::try_from(name_size).context("cpio name is too long")?,
            0, // check
        ];
        archive.extend_from_slice(NEWC_MAGIC);
        for field in fields {
            archive.extend_from_slice(format!("{field:08X}").as_bytes());
        }

        archive.extend_from_slice(entry.name.as_bytes());
        archive.push(0);
        archive.resize(archive.len().next_multiple_of(4), 0);
        archive.extend_from_slice(&entry.data);
        archive.resize(archive.len().next_multiple_of(4), 0);
    }

    Ok(archive)
}

/// Reads the entries of a "newc" cpio archive up to its `TRAILER!!!` entry.
fn read_newc(archive: &[u8]) -> Result<Vec<CpioEntry>> {
    let mut entries = Vec::new();
    let mut offset = 0;
    loop {
        let header = archive
            .get(offset..offset + NEWC_HEADER_LEN)
            .with_context(|| format!("cpio archive ends inside the header at byte {offset}"))?;
        if !header.starts_with(NEWC_MAGIC) {
            bail!("no newc cpio header at byte {offset}");
        }

        let field = |index: usize| -> Result<u32> {
            let start = NEWC_MAGIC.len() + index * 8;
            let text = std::str::from_utf8(&header[start..start + 8])?;
            u32::from_str_radix(text, 16)
                .with_context(|| format!("bad cpio header field {text:?} at byte {offset}"))
        };
        let mode = field(1)?;
        let file_size = usize::try_from(field(6)?)?;
        let rdev_major = field(9)?;
        let rdev_minor = field(10)?;
        let name_size = usize::try_from(field(11)?)?;

        let name_start = offset + NEWC_HEADER_LEN;
        let name = archive
            .get(name_start..name_start + name_size)
            .and_then(|bytes| bytes.strip_suffix(&[0]))
            .with_context(|| format!("bad cpio name at byte {name_start}"))?;
        let name = String::from_utf8(name.to_vec()).context("cpio name is not UTF-8")?;
        let data_start = (name_start + name_size).next_multiple_of(4);
        let data = archive
            .get(data_start..data_start + file_size)
            .with_context(|| format!("cpio archive ends inside the data of {name}"))?;
        offset = (data_start + file_size).next_multiple_of(4);
        if name == NEWC_TRAILER {
            return Ok(entries);
        }

        entries.push(CpioEntry {
            name,
            mode,
            rdev_major,
            rdev_minor,
            data: data.to_vec(),
        });
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{CpioEntry, S_IFCHR, S_IFDIR, S_IFREG, read_newc, verify_sha256, write_newc};

    #[test]
    fn reads_back_what_it_writes() {
        let entries = vec![
            CpioEntry {
                name: "dev".to_owned(),
                mode: S_IFDIR | 0o755,
                rdev_major: 0,
                rdev_minor: 0,
                data: Vec::new(),
            },
            CpioEntry {
                name: "dev/console".to_owned(),
                mode: S_IFCHR | 0o600,
                rdev_major: 5,
                rdev_minor: 1,
                data: Vec::new(),
            },
            CpioEntry {
                name: "init".to_owned(),
                mode: S_IFREG | 0o755,
                rdev_major: 0,
                rdev_minor: 0,
                data: b"odd length!".to_vec(),
            },
        ];

        let archive = write_newc(&entries).expect("write");
        assert_eq!(archive.len() % 4, 0);
        assert_eq!(&archive[..14], b"07070100000001");
        assert_eq!(read_newc(&archive).expect("read"), entries);
    }

    #[test]
    fn refuses_a_wrong_checksum() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../target/xtask-tests")
            .join(format!("checksum-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("create dir");
        let file = dir.join("download");
        fs::write(&file, b"hello\n").expect("write file");

        let error = verify_sha256(&file, &"0".repeat(64)).expect_err("mismatch accepted");
        let message = error.to_string();
        assert!(message.contains(&"0".repeat(64)), "{message}");
        assert!(
            message.contains("5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"),
            "{message}"
        );
        assert!(!file.exists(), "the bad file was kept");

        fs::write(&file, b"hello\n").expect("write file");
        verify_sha256(
            &file,
            "5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03",
        )
        .expect("matching checksum refused");
        fs::remove_dir_all(&dir).expect("remove dir");
    }
}
