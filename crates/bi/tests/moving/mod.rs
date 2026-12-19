//! What the tests of moves share: three machines in this process, one app deployed on them, and
//! the steps of a move as an operator sees them: ask for it through [`Operator::move_app`] and
//! read the status until it has ended.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use bi::Operator;
use big_iron::machine::Machine;
use big_iron_mainframe::{AppStatusLine, LastMoveStatus};

use crate::app_reply::Reply;
use crate::app_requests::{get, wait_ok};
use crate::entrances::{entrances, loopbacks};
use crate::formation::{Formation, TestResult, form_on, free_port, wait_status};

/// The names `form_on` gives its machines, in the order of its addresses.
pub(crate) const NAMES: [&str; 3] = ["first", "second", "third"];
/// How long a deployed app may take to be placed.
const PLACED_WITHIN: Duration = Duration::from_secs(30);
/// How long a move may take to end, whatever way it ends: the longest a unit may be busy, a
/// capture's patience, and the time to propose and to see the outcome.
const ENDED_WITHIN: Duration = Duration::from_secs(90);

/// Checks that `GET /` of the counter app at `entrance` is answered by `machine` with the count
/// `count`, and returns the reply.
pub(crate) async fn counted_by(
    entrance: SocketAddr,
    count: u32,
    machine: &str,
) -> TestResult<Reply> {
    let reply = get(entrance, "/").await?;
    assert_eq!(
        reply.body,
        format!("counter={count}\n"),
        "through {entrance}: {reply:?}"
    );
    assert_eq!(reply.machine.as_deref(), Some(machine), "{reply:?}");
    Ok(reply)
}

/// Three machines and an app on them.
pub(crate) struct Counting {
    pub(crate) path: PathBuf,
    pub(crate) operator: Operator,
    /// The machines still running, by name.
    pub(crate) machines: BTreeMap<String, Machine>,
    ips: [Ipv4Addr; 3],
    pub(crate) app: &'static str,
    pub(crate) port: u16,
}

impl Counting {
    /// Forms three machines on the addresses of [`loopbacks`], deploys `component` as `app`, and
    /// waits until it is placed and answers `GET ready`, a path that does not count.
    pub(crate) async fn start(
        test: &str,
        app: &'static str,
        component: &Path,
        ready: &str,
    ) -> TestResult<Counting> {
        let ips = loopbacks();
        let formation = form_on(test, ips).await?;
        Counting::deploy(formation, ips, app, component, ready).await
    }

    /// Deploys `component` as `app` on the machines of `formation`, which listen on `ips`, and
    /// waits until it is placed and answers `GET ready`.
    pub(crate) async fn deploy(
        formation: Formation,
        ips: [Ipv4Addr; 3],
        app: &'static str,
        component: &Path,
        ready: &str,
    ) -> TestResult<Counting> {
        let port = free_port()?;
        formation
            .operator
            .deploy(app, port, std::fs::read(component)?)
            .await?;
        Counting::deployed(formation, ips, app, port, ready).await
    }

    /// The machines of `formation`, on `ips`, with `app` already deployed on `port`, once it is
    /// placed and answers `GET ready`.
    pub(crate) async fn deployed(
        formation: Formation,
        ips: [Ipv4Addr; 3],
        app: &'static str,
        port: u16,
        ready: &str,
    ) -> TestResult<Counting> {
        let counting = Counting {
            path: formation.path,
            operator: formation.operator,
            machines: NAMES
                .into_iter()
                .map(str::to_owned)
                .zip(formation.machines)
                .collect(),
            ips,
            app,
            port,
        };
        counting.placed_on().await?;
        wait_ok(counting.entrance("first")?, ready).await?;
        Ok(counting)
    }

    /// Where the app's port is reached through the machine `name`. On macOS every machine has the
    /// same address, and whichever machine won the port answers.
    pub(crate) fn entrance(&self, name: &str) -> TestResult<SocketAddr> {
        let at = NAMES
            .iter()
            .position(|known| *known == name)
            .ok_or_else(|| format!("{name} is not a machine of the test"))?;
        Ok(SocketAddr::from((self.ips[at], self.port)))
    }

    /// Every distinct address at which the app's port is reached.
    pub(crate) fn entrances(&self) -> Vec<SocketAddr> {
        entrances(self.ips, self.port)
    }

    /// The line the status has for the app.
    pub(crate) async fn line(&self) -> TestResult<AppStatusLine> {
        let status = self.operator.status().await?;
        status
            .status
            .apps
            .into_iter()
            .find(|line| line.name.as_str() == self.app)
            .ok_or_else(|| format!("the status has no line for {}", self.app).into())
    }

    /// The machine the app is placed on, once it is.
    pub(crate) async fn placed_on(&self) -> TestResult<String> {
        wait_status(&self.operator, PLACED_WITHIN, "the app placed", |status| {
            status
                .status
                .apps
                .iter()
                .any(|line| line.name.as_str() == self.app && line.placed_on.is_some())
        })
        .await?;
        self.line()
            .await?
            .placed_on
            .ok_or_else(|| "the app is placed".into())
    }

    /// The machine after `machine` in [`NAMES`] and the one after that.
    pub(crate) fn others(machine: &str) -> TestResult<(String, String)> {
        let at = NAMES
            .iter()
            .position(|known| *known == machine)
            .ok_or_else(|| format!("{machine} is not a machine of the test"))?;
        Ok((
            NAMES[(at + 1) % 3].to_owned(),
            NAMES[(at + 2) % 3].to_owned(),
        ))
    }

    /// Asks for the move of the app to `machine` and returns its id.
    pub(crate) async fn begin(&self, machine: &str) -> TestResult<u64> {
        Ok(self.operator.move_app(self.app, machine).await?)
    }

    /// Waits until the move `id` is no longer in progress and returns how it ended.
    pub(crate) async fn ended(&self, id: u64) -> TestResult<LastMoveStatus> {
        wait_status(&self.operator, ENDED_WITHIN, "the move to end", |status| {
            status.status.apps.iter().any(|line| {
                line.name.as_str() == self.app
                    && line.moving.is_none()
                    && line.last_move.as_ref().is_some_and(|last| last.id == id)
            })
        })
        .await?;
        self.line()
            .await?
            .last_move
            .ok_or_else(|| "the move has ended".into())
    }

    /// Moves the app to `machine` and waits for the move to end.
    pub(crate) async fn moved_to(&self, machine: &str) -> TestResult<LastMoveStatus> {
        let id = self.begin(machine).await?;
        self.ended(id).await
    }

    /// Stops the machine `name`, and asks only the machines left from then on.
    pub(crate) async fn stop(&mut self, name: &str) -> TestResult {
        self.machines
            .remove(name)
            .ok_or_else(|| format!("{name} is not running"))?
            .stop()
            .await;
        let endpoints = self.machines.values().map(Machine::address).collect();
        self.operator = Operator::load(&self.path)?.with_endpoints(endpoints);
        Ok(())
    }

    /// Stops every machine still running.
    pub(crate) async fn stop_all(self) {
        for machine in self.machines.into_values() {
            machine.stop().await;
        }
    }
}
