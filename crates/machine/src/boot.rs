//! The duties of the first process on a machine booted from an initramfs: mount the kernel's
//! filesystems, load driver modules, read settings from the kernel command line, configure the
//! network, collect exited children and power off.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::time::Duration;

use futures::TryStreamExt;
use nix::errno::Errno as NixErrno;
use rtnetlink::packet_route::link::{LinkAttribute, LinkLayerType, LinkMessage};
use rtnetlink::{Handle, LinkUnspec, RouteMessageBuilder};
use rustix::io::Errno;
use rustix::mount::{MountFlags, mount};
use rustix::process::{WaitOptions, wait};
use rustix::system::{RebootCommand, reboot};
use tokio::signal::unix::{SignalKind, signal};
use tokio::time::Instant;

use crate::config::{ConfigError, InterfaceConfig, MachineConfig};

const MODULES_DIRECTORY: &str = "/modules";
const KERNEL_COMMAND_LINE: &str = "/proc/cmdline";
const LINK_WAIT: Duration = Duration::from_secs(5);
const LINK_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// A boot duty that failed.
#[derive(Debug, thiserror::Error)]
pub enum BootError {
    #[error("create {target}: {source}")]
    CreateMountPoint {
        target: &'static str,
        source: std::io::Error,
    },
    #[error("mount {filesystem} on {target}: {source}")]
    Mount {
        filesystem: &'static str,
        target: &'static str,
        source: Errno,
    },
    #[error("read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("load module {path}: {source}")]
    LoadModule { path: PathBuf, source: NixErrno },
    #[error("kernel command line: {0}")]
    Config(#[from] ConfigError),
    #[error("open a netlink connection: {0}")]
    NetlinkConnection(std::io::Error),
    #[error("{action}: {source}")]
    Netlink {
        action: &'static str,
        source: rtnetlink::Error,
    },
    #[error("no loopback link")]
    NoLoopback,
    #[error("no link with hardware address {hardware_address} appeared within {LINK_WAIT:?}")]
    LinkNotFound { hardware_address: String },
    #[error("power off: {0}")]
    PowerOff(Errno),
    #[error("power off returned without powering off")]
    PowerOffReturned,
}

/// Why the machine is shutting down.
#[derive(Debug)]
pub enum ShutdownReason {
    Terminated,
    Interrupted,
    SignalSetupFailed(std::io::Error),
}

impl fmt::Display for ShutdownReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ShutdownReason::Terminated => formatter.write_str("received SIGTERM"),
            ShutdownReason::Interrupted => formatter.write_str("received SIGINT"),
            ShutdownReason::SignalSetupFailed(error) => {
                write!(formatter, "could not listen for signals: {error}")
            }
        }
    }
}

/// Mounts the kernel filesystems, loads every module in `/modules`, reads the settings from the
/// kernel command line and configures the network. Returns once every configured interface is up.
///
/// # Errors
///
/// Returns the first duty that failed: a mount, a module load, reading or parsing the kernel
/// command line, or any netlink request, including a configured interface that never appears.
pub async fn prepare() -> Result<MachineConfig, BootError> {
    for (filesystem, target) in [("proc", "/proc"), ("sysfs", "/sys"), ("devtmpfs", "/dev")] {
        tokio::fs::create_dir_all(target)
            .await
            .map_err(|source| BootError::CreateMountPoint { target, source })?;
        match mount(filesystem, target, filesystem, MountFlags::empty(), None) {
            Ok(()) => tracing::info!(filesystem, target, "mounted"),
            Err(Errno::BUSY) => tracing::info!(filesystem, target, "already mounted"),
            Err(source) => {
                return Err(BootError::Mount {
                    filesystem,
                    target,
                    source,
                });
            }
        }
    }

    load_modules().await?;

    let command_line = tokio::fs::read_to_string(KERNEL_COMMAND_LINE)
        .await
        .map_err(|source| BootError::Read {
            path: KERNEL_COMMAND_LINE.into(),
            source,
        })?;
    let config = MachineConfig::from_kernel_command_line(&command_line)?;
    tracing::info!(name = %config.name, interfaces = config.interfaces.len(), "read the kernel command line");

    configure_network(&config.interfaces).await?;
    Ok(config)
}

/// Loads every file in `/modules` into the kernel, in file-name order so dependencies listed
/// first load first. A module that is already loaded is skipped.
async fn load_modules() -> Result<(), BootError> {
    let read_error = |source| BootError::Read {
        path: MODULES_DIRECTORY.into(),
        source,
    };
    let mut entries = tokio::fs::read_dir(MODULES_DIRECTORY)
        .await
        .map_err(read_error)?;
    let mut paths = Vec::new();
    while let Some(entry) = entries.next_entry().await.map_err(read_error)? {
        paths.push(entry.path());
    }

    paths.sort();

    for path in paths {
        let image = tokio::fs::read(&path)
            .await
            .map_err(|source| BootError::Read {
                path: path.clone(),
                source,
            })?;
        match nix::kmod::init_module(&image, c"") {
            Ok(()) => tracing::info!(module = %path.display(), "loaded module"),
            Err(NixErrno::EEXIST) => {
                tracing::info!(module = %path.display(), "module already loaded")
            }
            Err(source) => return Err(BootError::LoadModule { path, source }),
        }
    }

    Ok(())
}

/// Brings up loopback, then gives each configured interface its address, sets it up and adds
/// its default route, all over a fresh netlink connection.
async fn configure_network(interfaces: &[InterfaceConfig]) -> Result<(), BootError> {
    let (connection, handle, _) =
        rtnetlink::new_connection().map_err(BootError::NetlinkConnection)?;
    tokio::spawn(connection);

    let links: Vec<LinkMessage> =
        handle
            .link()
            .get()
            .execute()
            .try_collect()
            .await
            .map_err(|source| BootError::Netlink {
                action: "list links",
                source,
            })?;
    let loopback = links
        .iter()
        .find(|link| link.header.link_layer_type == LinkLayerType::Loopback)
        .ok_or(BootError::NoLoopback)?;
    handle
        .link()
        .set(
            LinkUnspec::new_with_index(loopback.header.index)
                .up()
                .build(),
        )
        .execute()
        .await
        .map_err(|source| BootError::Netlink {
            action: "set loopback up",
            source,
        })?;
    tracing::info!("loopback is up");

    for interface in interfaces {
        let index = wait_for_link(&handle, interface.hardware_address).await?;
        handle
            .address()
            .add(index, interface.address, interface.prefix_length)
            .execute()
            .await
            .map_err(|source| BootError::Netlink {
                action: "add address",
                source,
            })?;
        handle
            .link()
            .set(LinkUnspec::new_with_index(index).up().build())
            .execute()
            .await
            .map_err(|source| BootError::Netlink {
                action: "set link up",
                source,
            })?;
        if let Some(gateway) = interface.gateway {
            let route = match gateway {
                IpAddr::V4(gateway) => RouteMessageBuilder::<Ipv4Addr>::new()
                    .gateway(gateway)
                    .output_interface(index)
                    .build(),
                IpAddr::V6(gateway) => RouteMessageBuilder::<Ipv6Addr>::new()
                    .gateway(gateway)
                    .output_interface(index)
                    .build(),
            };
            handle
                .route()
                .add(route)
                .execute()
                .await
                .map_err(|source| BootError::Netlink {
                    action: "add default route",
                    source,
                })?;
        }

        tracing::info!(
            index,
            address = %interface.address,
            prefix_length = interface.prefix_length,
            gateway = ?interface.gateway,
            "interface is up"
        );
    }

    Ok(())
}

/// Polls the kernel's links until one has the hardware address, for up to five seconds, since
/// the driver that creates it was only just loaded. Returns the link's index.
async fn wait_for_link(handle: &Handle, hardware_address: [u8; 6]) -> Result<u32, BootError> {
    let deadline = Instant::now() + LINK_WAIT;
    loop {
        let links: Vec<LinkMessage> =
            handle
                .link()
                .get()
                .execute()
                .try_collect()
                .await
                .map_err(|source| BootError::Netlink {
                    action: "list links",
                    source,
                })?;
        let found = links.iter().find(|link| {
            link.attributes
                .iter()
                .any(|attribute| matches!(attribute, LinkAttribute::Address(bytes) if bytes[..] == hardware_address))
        });
        if let Some(link) = found {
            return Ok(link.header.index);
        }

        if Instant::now() >= deadline {
            let octets: Vec<String> = hardware_address
                .iter()
                .map(|octet| format!("{octet:02x}"))
                .collect();
            return Err(BootError::LinkNotFound {
                hardware_address: octets.join(":"),
            });
        }

        tokio::time::sleep(LINK_POLL_INTERVAL).await;
    }
}

/// Collects every child that exits, so none is left a zombie, until SIGTERM or SIGINT arrives.
pub async fn supervise_until_shutdown() -> ShutdownReason {
    let signals = (
        signal(SignalKind::child()),
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    );
    let (mut child, mut terminate, mut interrupt) = match signals {
        (Ok(child), Ok(terminate), Ok(interrupt)) => (child, terminate, interrupt),
        (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => {
            return ShutdownReason::SignalSetupFailed(error);
        }
    };

    loop {
        tokio::select! {
            _ = child.recv() => {
                while let Ok(Some((pid, status))) = wait(WaitOptions::NOHANG) {
                    tracing::debug!(pid = pid.as_raw_nonzero().get(), ?status, "collected exited child");
                }
            }
            _ = terminate.recv() => return ShutdownReason::Terminated,
            _ = interrupt.recv() => return ShutdownReason::Interrupted,
        }
    }
}

/// Flushes filesystems and powers the machine off. Returns only if powering off failed.
#[must_use]
pub fn power_off() -> BootError {
    rustix::fs::sync();
    match reboot(RebootCommand::PowerOff) {
        Ok(()) => BootError::PowerOffReturned,
        Err(error) => BootError::PowerOff(error),
    }
}
