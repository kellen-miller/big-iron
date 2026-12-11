//! Redeploys do not pile up, and a machine that joins after them still catches up. Alone in its
//! own test program, because it measures the memory of the whole process.

mod formation;

use std::net::Ipv4Addr;
use std::time::Duration;

use bi::Operator;
use big_iron_mainframe::{COMPONENT_LIMIT, Component};
use formation::{TestResult, form, free_port, hello_component, join, wait_status};

/// How long a machine that joins late may take to show the newest component.
const CAUGHT_UP_WITHIN: Duration = Duration::from_secs(120);
/// How much the process may grow from before the first deploy.
const GROWTH_LIMIT: u64 = 1024 * 1024 * 1024;
/// The eight bytes every WebAssembly component begins with.
const COMPONENT_HEADER: [u8; 8] = [0x00, 0x61, 0x73, 0x6d, 0x0d, 0x00, 0x01, 0x00];

/// This process's resident size in bytes, as the operating system reports it; `None` where it
/// cannot be read.
fn resident_bytes() -> Option<u64> {
    if cfg!(target_os = "linux") {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = status.lines().find(|line| line.starts_with("VmRSS:"))?;
        let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
        return Some(kib * 1024);
    }

    if cfg!(target_os = "macos") {
        let output = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &std::process::id().to_string()])
            .output()
            .ok()?;
        let kib: u64 = String::from_utf8(output.stdout).ok()?.trim().parse().ok()?;
        return Some(kib * 1024);
    }

    None
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_machine_catches_up_after_four_large_redeploys() -> TestResult {
    // The demo app beside the large one, so the late machine has two apps to catch up with.
    let hello = std::fs::read(hello_component()?)?;
    let formation = form("catch-up").await?;
    let operator = &formation.operator;
    operator.deploy("hello", free_port()?, hello).await?;
    let before = resident_bytes();
    let mut largest = before;

    // Four different files of 16 MiB under one name: the header, then filler that differs.
    let port = free_port()?;
    let mut last = None;
    for filler in 1..=4 {
        let mut bytes = vec![filler; COMPONENT_LIMIT];
        bytes[..COMPONENT_HEADER.len()].copy_from_slice(&COMPONENT_HEADER);
        last = Some(Component::new(bytes.clone()).digest_hex());
        operator.deploy("big", port, bytes).await?;
        largest = largest.max(resident_bytes());
    }

    let digest = last.ok_or("four deploys")?;

    // A fourth machine joins and is asked itself.
    let fourth = join(operator, "fourth", Ipv4Addr::LOCALHOST).await?;
    let asked = Operator::load(&formation.path)?.with_endpoints(vec![fourth.address()]);
    wait_status(
        &asked,
        CAUGHT_UP_WITHIN,
        "the fourth machine to show the last component",
        |status| {
            let apps = &status.status.apps;
            apps.iter().any(|line| line.name.as_str() == "hello")
                && apps
                    .iter()
                    .any(|line| line.name.as_str() == "big" && line.digest == digest)
        },
    )
    .await?;
    largest = largest.max(resident_bytes());

    match (before, largest) {
        (Some(before), Some(largest)) => assert!(
            largest.saturating_sub(before) <= GROWTH_LIMIT,
            "the process grew from {before} to {largest} bytes"
        ),
        _ => eprintln!("the resident size cannot be read here; growth is not checked"),
    }

    fourth.stop().await;
    for machine in formation.machines {
        machine.stop().await;
    }

    Ok(())
}
