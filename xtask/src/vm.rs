//! One QEMU virtual machine booting the image directly from its kernel and initramfs. The guest
//! console goes to a log file the rig reads; a [`Vm`] kills its QEMU process when dropped, so no
//! virtual machine outlives the rig, even on panic.

use std::env;
use std::fs::{self, OpenOptions};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::image::{Arch, ImagePaths};

/// How often [`Vm::wait_for_line`] reads the console log again.
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// How many console lines a failed wait shows.
const CONSOLE_TAIL_LINES: usize = 40;

/// The longest `-append` value the rig passes. The kernel cuts its command line at about 2000
/// characters, which would silently drop the last settings.
const MAX_KERNEL_COMMAND_LINE: usize = 1_900;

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
    /// A second network device on the segment the virtual machines share, when present.
    pub(crate) peer_network: Option<PeerNetwork>,
    /// The guest console log. QEMU's own output goes to the same path with `.qemu` appended.
    pub(crate) log: PathBuf,
}

/// A machine's place on the shared segment: the hub it connects to and its index N, which gives
/// it the hardware address `52:54:00:10:00:<N in hex>` and the address `10.10.0.<N>/24`.
pub(crate) struct PeerNetwork {
    pub(crate) hub_socket: PathBuf,
    /// 1 to 254.
    pub(crate) index: u8,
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

        let mut kernel_arguments = vec![format!("console={console}"), "panic=-1".to_owned()];
        kernel_arguments.extend(spec.kernel_arguments.iter().cloned());
        let mut netdev = "user,id=host".to_owned();
        for forward in &spec.host_forwards {
            netdev.push_str(&format!(
                ",hostfwd=tcp:127.0.0.1:{}-:{}",
                forward.host_port, forward.guest_port
            ));
        }

        // The host-facing device comes first, so the guest sees it first; the peer device second.
        let mut network_arguments = vec![
            "-netdev".to_owned(),
            netdev,
            "-device".to_owned(),
            format!("virtio-net-pci,netdev=host,mac={}", spec.mac),
        ];
        if let Some(peer) = &spec.peer_network {
            if !(1..=254).contains(&peer.index) {
                bail!(
                    "{}: peer network index {} is outside 1 to 254",
                    spec.name,
                    peer.index
                );
            }

            let mac = format!("52:54:00:10:00:{:02x}", peer.index);
            network_arguments.extend([
                "-netdev".to_owned(),
                format!(
                    "stream,id=peers,server=off,addr.type=unix,addr.path={}",
                    peer.hub_socket.display()
                ),
                "-device".to_owned(),
                format!("virtio-net-pci,netdev=peers,mac={mac}"),
            ]);
            kernel_arguments.push(format!("bi.net={mac},10.10.0.{}/24", peer.index));
            kernel_arguments.push(format!("bi.advertise=10.10.0.{}", peer.index));
        }

        let append = kernel_arguments.join(" ");
        if append.len() > MAX_KERNEL_COMMAND_LINE {
            bail!(
                "{}: the kernel command line is {} characters, more than the {MAX_KERNEL_COMMAND_LINE} the rig allows: {append}",
                spec.name,
                append.len()
            );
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
            .args(&network_arguments)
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
        })
    }

    /// The QEMU process id.
    pub(crate) fn process_id(&self) -> u32 {
        self.child.id()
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
            if let Some(line) = first_whole_line(&console, needle) {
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

    /// Waits for the QEMU process to exit by itself, as it does when the program in the guest
    /// stops and the guest does not reboot, and returns how it exited. Unlike [`Vm::kill`] it
    /// never stops the process, so it tells a machine that stopped from one that was killed.
    ///
    /// # Errors
    ///
    /// Fails when the process is still running after `limit`, or cannot be checked.
    pub(crate) fn wait_for_exit(&mut self, limit: Duration) -> Result<ExitStatus> {
        let started = Instant::now();
        loop {
            if let Some(status) = self
                .child
                .try_wait()
                .with_context(|| format!("cannot check QEMU for {}", self.name))?
            {
                return Ok(status);
            }

            if started.elapsed() >= limit {
                bail!(
                    "QEMU for {} was still running {} seconds after it was expected to exit by itself",
                    self.name,
                    limit.as_secs()
                );
            }

            thread::sleep(POLL_INTERVAL);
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

/// The first line of `console` that contains `needle` and has its newline. The log is read while
/// the machine is still writing it, so the last line can be cut short, and a caller would get a
/// line without its end.
fn first_whole_line<'a>(console: &'a str, needle: &str) -> Option<&'a str> {
    let whole_lines = console.rfind('\n').map_or("", |end| &console[..end]);
    whole_lines.lines().find(|line| line.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::first_whole_line;

    #[test]
    fn skips_a_matching_line_until_it_is_terminated() {
        assert_eq!(
            first_whole_line("boot\nbig-iron: rea", "big-iron: rea"),
            None
        );
        assert_eq!(
            first_whole_line("boot\nbig-iron: ready node=1", "big-iron: ready"),
            None
        );
        assert_eq!(
            first_whole_line("boot\nbig-iron: ready node=1\n", "big-iron: ready"),
            Some("big-iron: ready node=1")
        );
    }

    #[test]
    fn prefers_an_earlier_whole_line() {
        let console = "x ready one\ny ready two\nz ready thr";
        assert_eq!(first_whole_line(console, "ready"), Some("x ready one"));
    }

    #[test]
    fn finds_nothing_without_a_newline() {
        assert_eq!(first_whole_line("big-iron: ready", "ready"), None);
        assert_eq!(first_whole_line("", "ready"), None);
    }
}
