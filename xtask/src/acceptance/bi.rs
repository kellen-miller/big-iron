//! The `bi` tool as the rig runs it: the way a person's script would, reading its JSON output.

use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// How often the rig asks for the status while it waits for a change.
const STATUS_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// The `bi mainframe status --json` output the rig reads. These mirror the JSON and not the
/// program's types.
#[derive(Debug, Deserialize)]
pub(super) struct StatusView {
    pub(super) machines: Vec<MachineView>,
    pub(super) voters: Vec<u64>,
    /// While a change of voters is under way, the set being replaced, whose majority is still
    /// needed as well as the newest set's; null once the change is over.
    pub(super) replaced_voters: Option<Vec<u64>>,
    pub(super) apps: Vec<AppView>,
    pub(super) leader: Option<String>,
    /// Whether the machine that answered was in contact with the mainframe.
    pub(super) connected: bool,
}

/// One app in [`StatusView`].
#[derive(Debug, Deserialize)]
pub(super) struct AppView {
    pub(super) name: String,
    pub(super) placed_on: Option<String>,
    /// The incarnation of the app's placement, which a deploy raises.
    pub(super) incarnation: Option<u64>,
}

/// One machine in [`StatusView`].
#[derive(Debug, Deserialize)]
pub(super) struct MachineView {
    pub(super) node: u64,
    pub(super) name: String,
    pub(super) arch: String,
    pub(super) status: String,
}

/// The `bi` binary run against one operator file, writing every invocation to `bi.log`.
pub(super) struct Bi {
    pub(super) program: PathBuf,
    pub(super) config: PathBuf,
    pub(super) log: PathBuf,
}

impl StatusView {
    /// The machine `app` is placed on, when it is.
    pub(super) fn placement(&self, app: &str) -> Option<&str> {
        self.apps
            .iter()
            .find(|line| line.name == app)
            .and_then(|line| line.placed_on.as_deref())
    }

    /// The incarnation of `app`'s placement, when it is placed.
    pub(super) fn incarnation(&self, app: &str) -> Option<u64> {
        self.apps
            .iter()
            .find(|line| line.name == app)
            .and_then(|line| line.incarnation)
    }
}

impl Bi {
    /// Runs `bi --config <operator file> <args>`, appends the command and its whole output to
    /// `bi.log`, and returns its standard output without surrounding white space.
    pub(super) fn run(&self, args: &[&str]) -> Result<String> {
        let output = Command::new(&self.program)
            .arg("--config")
            .arg(&self.config)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("cannot start {}", self.program.display()))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        let mut entry = format!(
            "$ {} --config {} {}\n",
            self.program.display(),
            self.config.display(),
            args.join(" ")
        );
        writeln!(
            entry,
            "{}\nstdout:\n{stdout}stderr:\n{stderr}",
            output.status
        )?;
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .and_then(|mut log| log.write_all(entry.as_bytes()))
            .with_context(|| format!("cannot write {}", self.log.display()))?;

        if !output.status.success() {
            bail!(
                "bi {} failed with {}: {}",
                args.join(" "),
                output.status,
                stderr.trim()
            );
        }

        Ok(stdout.trim().to_owned())
    }

    /// `args` followed by one `--endpoint` for each of `endpoints`, in order: the command reaching
    /// the mainframe at those machines and not at the ones the operator file stores, which is
    /// only the founder.
    pub(super) fn with_endpoints(args: &[&str], endpoints: &[SocketAddr]) -> Vec<String> {
        let mut words: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        for endpoint in endpoints {
            words.extend(["--endpoint".to_owned(), endpoint.to_string()]);
        }

        words
    }

    /// Runs `bi <args>` reaching the mainframe at `endpoints`, as [`Bi::run`] does.
    pub(super) fn run_at(&self, endpoints: &[SocketAddr], args: &[&str]) -> Result<String> {
        let words = Self::with_endpoints(args, endpoints);
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        self.run(&words)
    }

    /// `bi mainframe status --json`, reaching the mainframe at `endpoints`.
    pub(super) fn status(&self, endpoints: &[SocketAddr]) -> Result<StatusView> {
        let json = self.run_at(endpoints, &["mainframe", "status", "--json"])?;
        serde_json::from_str(&json).with_context(|| format!("unreadable status: {json}"))
    }

    /// Asks for the status every [`STATUS_POLL_INTERVAL`] until `reached` holds, failing once
    /// `limit` has passed since `started`. A failed request only means "not yet".
    pub(super) fn poll_status(
        &self,
        endpoints: &[SocketAddr],
        goal: &str,
        started: Instant,
        limit: Duration,
        reached: impl Fn(&StatusView) -> bool,
    ) -> Result<StatusView> {
        loop {
            let last = self.status(endpoints);
            if let Ok(status) = &last
                && reached(status)
            {
                return last;
            }

            if started.elapsed() >= limit {
                let last = match last {
                    Ok(status) => format!("{status:?}"),
                    Err(error) => format!("{error:#}"),
                };
                bail!(
                    "no {goal} after {} seconds; last status: {last}",
                    limit.as_secs()
                );
            }

            thread::sleep(STATUS_POLL_INTERVAL);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use super::Bi;

    fn endpoints(ports: &[u16]) -> Vec<SocketAddr> {
        ports
            .iter()
            .map(|port| SocketAddr::from(([127, 0, 0, 1], *port)))
            .collect()
    }

    #[test]
    fn a_command_is_given_every_endpoint_it_is_run_with_in_order() {
        let every_machine = endpoints(&[2001, 2002, 2003, 2004]);

        let words = Bi::with_endpoints(&["machine", "decommission", "machine-1"], &every_machine);

        assert_eq!(
            words,
            [
                "machine",
                "decommission",
                "machine-1",
                "--endpoint",
                "127.0.0.1:2001",
                "--endpoint",
                "127.0.0.1:2002",
                "--endpoint",
                "127.0.0.1:2003",
                "--endpoint",
                "127.0.0.1:2004",
            ]
        );
    }

    #[test]
    fn a_command_run_after_the_drain_is_given_only_the_survivors() {
        let mut machines = endpoints(&[2001, 2002, 2003, 2004]);
        machines.remove(0);

        let words = Bi::with_endpoints(&["app", "move", "counter", "machine-2"], &machines);

        assert_eq!(words.iter().filter(|word| *word == "--endpoint").count(), 3);
        assert!(!words.contains(&"127.0.0.1:2001".to_owned()), "{words:?}");
        assert_eq!(&words[..4], ["app", "move", "counter", "machine-2"]);
    }
}
