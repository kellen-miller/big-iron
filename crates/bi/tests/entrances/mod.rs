//! Where a request can enter: the address of each machine's app ports. On Linux every `127.x.y.z`
//! address is usable, so the machines get `127.0.0.1`, `127.0.0.2` and `127.0.0.3` and each binds
//! every app port; macOS has only `127.0.0.1`, where one machine wins each port.

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, SocketAddr};

/// The addresses of the machines in the tests that run everywhere: three on Linux, and the one
/// loopback address elsewhere.
pub(crate) fn loopbacks() -> [Ipv4Addr; 3] {
    if cfg!(target_os = "linux") {
        [
            Ipv4Addr::new(127, 0, 0, 1),
            Ipv4Addr::new(127, 0, 0, 2),
            Ipv4Addr::new(127, 0, 0, 3),
        ]
    } else {
        [Ipv4Addr::LOCALHOST; 3]
    }
}

/// Every distinct address at which `port` is reached through the machines on `ips`.
pub(crate) fn entrances(ips: [Ipv4Addr; 3], port: u16) -> Vec<SocketAddr> {
    let distinct: BTreeSet<Ipv4Addr> = ips.into_iter().collect();
    distinct
        .into_iter()
        .map(|ip| SocketAddr::from((ip, port)))
        .collect()
}
