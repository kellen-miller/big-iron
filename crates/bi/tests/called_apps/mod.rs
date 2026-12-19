//! Three machines in this process with apps deployed on them that call each other, and where each
//! app is: what the tests of calls share.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use bi::Operator;
use big_iron::machine::Machine;
use http_body_util::Empty;
use hyper::Request;
use hyper::body::Bytes;
use hyper::header::{HOST, HeaderValue};

use crate::app_reply::Reply;
use crate::app_requests::{REQUEST_LIMIT, send, wait_ok};
use crate::command_line::bi;
use crate::entrances::loopbacks;
use crate::formation::{Formation, TestResult, build_component, form_on, free_port, wait_status};

/// The names `form_on` gives its machines, in the order of its addresses.
pub(crate) const MACHINES: [&str; 3] = ["first", "second", "third"];
/// How long an app may take to be placed, or a move to end.
const SETTLES_WITHIN: Duration = Duration::from_secs(90);

/// Three machines and apps deployed on them, each on a port of its own.
pub(crate) struct Apps {
    /// The operator file, and the operator it describes.
    pub(crate) path: PathBuf,
    pub(crate) operator: Operator,
    machines: Vec<Machine>,
    pub(crate) ips: [Ipv4Addr; 3],
    ports: BTreeMap<&'static str, u16>,
}

impl Apps {
    /// Deploys each of `apps`, as `(name, component, path)`, on the machines of `formation`,
    /// which listen on `ips`, and waits until it is placed and answers `GET path` with 200.
    pub(crate) async fn deploy(
        formation: Formation,
        ips: [Ipv4Addr; 3],
        apps: [(&'static str, PathBuf, &str); 2],
    ) -> TestResult<Apps> {
        let mut deployed = Apps {
            path: formation.path,
            operator: formation.operator,
            machines: formation.machines,
            ips,
            ports: BTreeMap::new(),
        };
        for (app, component, _) in &apps {
            let port = free_port()?;
            let bytes = std::fs::read(component)?;
            deployed.operator.deploy(app, port, bytes).await?;
            deployed.ports.insert(app, port);
        }

        for (app, _, ready) in &apps {
            let machine = deployed.placed_on(app).await?;
            wait_ok(deployed.entrance(app, &machine)?, ready).await?;
        }

        Ok(deployed)
    }

    /// The port of `app`.
    pub(crate) fn port(&self, app: &str) -> TestResult<u16> {
        let port = self
            .ports
            .get(app)
            .ok_or_else(|| format!("{app} is not deployed"))?;
        Ok(*port)
    }

    /// Where `app` is reached through the machine `name`. On macOS every machine has the same
    /// address, and whichever machine won the port answers.
    pub(crate) fn entrance(&self, app: &str, name: &str) -> TestResult<SocketAddr> {
        let at = MACHINES
            .iter()
            .position(|known| *known == name)
            .ok_or_else(|| format!("{name} is not a machine of the test"))?;
        Ok(SocketAddr::from((self.ips[at], self.port(app)?)))
    }

    /// The machine `app` is placed on, once it is placed and not moving.
    pub(crate) async fn placed_on(&self, app: &str) -> TestResult<String> {
        let status = wait_status(
            &self.operator,
            SETTLES_WITHIN,
            &format!("{app} placed"),
            |status| {
                status.status.apps.iter().any(|line| {
                    line.name.as_str() == app && line.placed_on.is_some() && line.moving.is_none()
                })
            },
        )
        .await?;
        status
            .status
            .apps
            .into_iter()
            .find(|line| line.name.as_str() == app)
            .and_then(|line| line.placed_on)
            .ok_or_else(|| format!("{app} is placed").into())
    }

    /// Moves `app` to `machine` with `bi app move`, as a person does, and requires the move to
    /// complete.
    pub(crate) async fn moved(&self, app: &str, machine: &str) -> TestResult {
        let output = bi(&self.path, ["app", "move", app, machine]).await?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        if output.status.success() && stdout.starts_with(&format!("moved {app} to {machine}")) {
            return Ok(());
        }

        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!("{app} was not moved to {machine}: {stdout}{stderr}").into())
    }

    /// Has `app` on `machine`: moves it there unless it is there already.
    pub(crate) async fn placed_at(&self, app: &str, machine: &str) -> TestResult {
        if self.placed_on(app).await? == machine {
            return Ok(());
        }

        self.moved(app, machine).await?;
        let moved_to = self.placed_on(app).await?;
        if moved_to != machine {
            return Err(format!("{app} is on {moved_to}, not {machine}").into());
        }

        Ok(())
    }

    pub(crate) async fn stop(self) {
        for machine in self.machines {
            machine.stop().await;
        }
    }
}

/// The demo components of the tests of calls, built once per test run: the tests run at the same
/// time, and a build replaces the file another is reading.
fn components() -> TestResult<&'static Components> {
    static BUILT: OnceLock<Result<Components, String>> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            Ok(Components {
                front: build_component("apps/front", "front", "wasm32-wasip3")?,
                counter: build_component("apps/counter", "counter", "wasm32-wasip3")?,
            })
        })
        .as_ref()
        .map_err(|error| error.clone().into())
}

/// The paths of the components of the apps that call and that are called.
struct Components {
    front: PathBuf,
    counter: PathBuf,
}

/// `front` and `counter` on three machines, on different machines, and the machine that has
/// neither.
pub(crate) async fn front_and_counter(test: &str) -> TestResult<(Apps, String)> {
    let ips = loopbacks();
    let formation = form_on(test, ips).await?;
    let Components { front, counter } = components()?;
    let apps = [
        ("counter", counter.clone(), "/history"),
        ("front", front.clone(), "/slow"),
    ];
    let apps = Apps::deploy(formation, ips, apps).await?;

    let counter_on = apps.placed_on("counter").await?;
    let others: Vec<_> = MACHINES
        .into_iter()
        .filter(|name| *name != counter_on)
        .collect();
    if apps.placed_on("front").await? == counter_on {
        apps.moved("front", others[0]).await?;
    }

    let front_on = apps.placed_on("front").await?;
    let third = others
        .into_iter()
        .find(|name| *name != front_on)
        .ok_or("a machine with neither app")?;
    Ok((apps, third.to_owned()))
}

/// The demo app `front` deployed twice, as `front` and as `back`, so that each can call the
/// other.
pub(crate) async fn two_fronts(test: &str) -> TestResult<Apps> {
    let ips = loopbacks();
    let formation = form_on(test, ips).await?;
    let front = components()?.front.clone();
    let apps = [("front", front.clone(), "/slow"), ("back", front, "/slow")];
    Apps::deploy(formation, ips, apps).await
}

/// An answer of `front`, read whole, with how long its `x-pad` header is.
#[derive(Debug)]
pub(crate) struct Padded {
    pub(crate) reply: Reply,
    /// The bytes of the `x-pad` header of the answer: 0 when it has none.
    pub(crate) pad: usize,
}

/// `GET path` at `entrance` with an `x-pad` request header of `pad` bytes, unless it is 0.
pub(crate) async fn get_padded(entrance: SocketAddr, path: &str, pad: usize) -> TestResult<Padded> {
    let mut request = Request::get(path).header(HOST, "app.test");
    if pad > 0 {
        request = request.header("x-pad", "x".repeat(pad));
    }

    let response = send(entrance, request.body(Empty::<Bytes>::new())?).await?;
    let pad = response.headers().get("x-pad").map_or(0, HeaderValue::len);
    let reply = Reply::read(response, REQUEST_LIMIT).await?;
    Ok(Padded { reply, pad })
}
