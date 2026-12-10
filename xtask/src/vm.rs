//! One QEMU virtual machine booting the image directly from its kernel and initramfs. The guest
//! console goes to a log file the rig reads; a [`Vm`] kills its QEMU process when dropped, so no
//! virtual machine outlives the rig, even on panic.

use std::env;
use std::fs::{self, OpenOptions};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::image::{Arch, ImagePaths};

/// How often [`Vm::wait_for_line`] reads the console log again.
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// How many console lines a failed wait shows.
const CONSOLE_TAIL_LINES: usize = 40;

/// Everything needed to start one virtual machine.
pub(crate) struct VmSpec {
    pub(crate) name: String,
    pub(crate) arch: Arch,
    pub(crate) image: ImagePaths,
    /// The hardware address of the first network device, such as `52:54:00:00:01:01`.
    pub(crate) mac: String,
    /// Appended to the kernel command line after the console settings.
    pub(crate) kernel_arguments: Vec<String>,
    pub(crate) host_forwards: Vec<HostForward>,
    /// The guest console log. QEMU's own output goes to the same path with `.qemu` appended.
    pub(crate) log: PathBuf,
}

/// A TCP port on 127.0.0.1 that QEMU forwards to a port inside the guest.
pub(crate) struct HostForward {
    pub(crate) host_port: u16,
    pub(crate) guest_port: u16,
}

/// A running QEMU process.
pub(crate) struct Vm {
    name: String,
    child: Child,
    log: PathBuf,
    qemu_log: PathBuf,
    accelerated: bool,
}

impl Vm {
    /// Starts QEMU for `spec`, choosing hardware acceleration when the guest CPU type matches the
    /// host's and the host offers it, and prints the choice.
    ///
    /// # Errors
    ///
    /// Fails when the QEMU output file cannot be opened or QEMU cannot be started.
    pub(crate) fn start(spec: &VmSpec) -> Result<Vm> {
        let (program, machine, console) = match spec.arch {
            Arch::Aarch64 => ("qemu-system-aarch64", "virt", "ttyAMA0"),
            Arch::X86_64 => ("qemu-system-x86_64", "q35", "ttyS0"),
        };

        let host_accel = host_acceleration(spec.arch);
        let (accel, cpu) = match host_accel {
            Some(accel) => (accel, "host"),
            None => ("tcg", "max"),
        };
        println!(
            "vm: {} ({}) uses -accel {accel} -cpu {cpu}",
            spec.name,
            spec.arch.name()
        );

        let append = [format!("console={console}"), "panic=-1".to_owned()]
            .into_iter()
            .chain(spec.kernel_arguments.iter().cloned())
            .collect::<Vec<_>>()
            .join(" ");
        let mut netdev = "user,id=host".to_owned();
        for forward in &spec.host_forwards {
            netdev.push_str(&format!(
                ",hostfwd=tcp:127.0.0.1:{}-:{}",
                forward.host_port, forward.guest_port
            ));
        }

        let mut qemu_log_name = spec.log.as_os_str().to_owned();
        qemu_log_name.push(".qemu");
        let qemu_log = PathBuf::from(qemu_log_name);
        let qemu_output = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&qemu_log)
            .with_context(|| format!("cannot open {}", qemu_log.display()))?;
        let qemu_errors = qemu_output
            .try_clone()
            .with_context(|| format!("cannot reopen {}", qemu_log.display()))?;

        let child = Command::new(program)
            .args(["-machine", machine, "-accel", accel, "-cpu", cpu])
            .args(["-smp", "2", "-m", "1024"])
            .args(["-display", "none", "-monitor", "none", "-no-reboot"])
            .arg("-serial")
            .arg(format!("file:{}", spec.log.display()))
            .arg("-kernel")
            .arg(&spec.image.kernel)
            .arg("-initrd")
            .arg(&spec.image.initramfs)
            .args(["-append", &append])
            .args(["-netdev", &netdev])
            .arg("-device")
            .arg(format!("virtio-net-pci,netdev=host,mac={}", spec.mac))
            .stdin(Stdio::null())
            .stdout(qemu_output)
            .stderr(qemu_errors)
            .spawn()
            .with_context(|| format!("cannot start {program} for {}", spec.name))?;

        Ok(Vm {
            name: spec.name.clone(),
            child,
            log: spec.log.clone(),
            qemu_log,
            accelerated: host_accel.is_some(),
        })
    }

    /// Whether the machine runs with hardware acceleration rather than emulation.
    pub(crate) fn accelerated(&self) -> bool {
        self.accelerated
    }

    /// Waits for the guest console to show a line containing `needle` and returns that line.
    ///
    /// # Errors
    ///
    /// Fails when `limit` passes, when QEMU exits first, or when the log cannot be read. The
    /// error shows the last console lines.
    pub(crate) fn wait_for_line(&mut self, needle: &str, limit: Duration) -> Result<String> {
        let started = Instant::now();
        loop {
            // QEMU creates the log when it starts, so a missing file only means "not yet".
            let console = match fs::read(&self.log) {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("cannot read {}", self.log.display()));
                }
            };
            // Only whole lines count. The log is read while the machine is still writing it, so
            // its last line can be cut short, and a caller would get a line without its end.
            let whole_lines = console.rfind('\n').map_or("", |end| &console[..end]);
            if let Some(line) = whole_lines.lines().find(|line| line.contains(needle)) {
                return Ok(line.trim_end().to_owned());
            }

            let failure = if let Some(status) = self
                .child
                .try_wait()
                .with_context(|| format!("cannot check QEMU for {}", self.name))?
            {
                format!("QEMU exited with {status}")
            } else if started.elapsed() >= limit {
                format!("no such line after {} seconds", limit.as_secs())
            } else {
                thread::sleep(POLL_INTERVAL);
                continue;
            };

            let lines: Vec<&str> = console.lines().collect();
            let tail = lines[lines.len().saturating_sub(CONSOLE_TAIL_LINES)..].join("\n");
            bail!(
                "{} did not print {needle:?}: {failure}\nQEMU output: {}\nlast console lines of {}:\n{tail}",
                self.name,
                self.qemu_log.display(),
                self.log.display()
            );
        }
    }

    /// Stops the machine abruptly, like pulling the power, and reaps the QEMU process.
    ///
    /// # Errors
    ///
    /// Fails when the process cannot be signalled or reaped.
    pub(crate) fn kill(&mut self) -> Result<()> {
        if self
            .child
            .try_wait()
            .with_context(|| format!("cannot check QEMU for {}", self.name))?
            .is_none()
        {
            self.child
                .kill()
                .with_context(|| format!("cannot kill QEMU for {}", self.name))?;
        }

        self.child
            .wait()
            .with_context(|| format!("cannot reap QEMU for {}", self.name))?;
        Ok(())
    }
}

/// The hardware accelerator QEMU can use for a guest of this CPU type, if any. Acceleration only
/// works for a guest of the host's own CPU type.
fn host_acceleration(arch: Arch) -> Option<&'static str> {
    if env::consts::ARCH != arch.name() {
        return None;
    }

    match env::consts::OS {
        "macos" => Some("hvf"),
        "linux"
            if OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/kvm")
                .is_ok() =>
        {
            Some("kvm")
        }
        _ => None,
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        if let Err(error) = self.kill() {
            eprintln!("vm: {error:#}");
        }
    }
}
