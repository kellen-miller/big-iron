//! The reconciler with real units and no machines. Each test publishes the states machines would,
//! in an order machines can produce, and asks the units what serves.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command as Cargo;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use big_iron_identity::{Authority, KeyDigest, PendingIdentity};
use big_iron_mainframe::{
    AppCommand, AppName, Command, Component, MachineCommand, MachineInfo, MoveCommand, NodeId,
    OperatorGrant, Outcome, State,
};
use big_iron_units::{Snapshot, Units};
use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use tokio::sync::watch;

use super::{OTHER, THIS};
use crate::local::{Local, Readiness, Reconciler};

/// The app every test runs.
const APP: &str = "counter";
const PORT: u16 = 8080;
/// Seconds since the Unix epoch at which the other machine is admitted.
const NOW: u64 = 1_800_000_000;
/// How long a unit may take to be loaded or adopted.
const READY_WITHIN: Duration = Duration::from_secs(60);
/// How long a request may take: far less than a frozen unit makes it wait.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);
/// How long a capture waits for the requests in flight.
const PATIENCE: Duration = Duration::from_secs(5);

/// The component of the package at `package`, relative to the repository, built once for
/// `target` in the package's own directory, with none of the flags of this build.
fn component(package: &str, target: &str) -> Vec<u8> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(package);
    let built = Cargo::new(env!("CARGO"))
        .args(["build", "--release", "--locked", "--target", target])
        .arg("--manifest-path")
        .arg(directory.join("Cargo.toml"))
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_TARGET_DIR")
        .status()
        .expect("cargo starts");
    assert!(built.success(), "building {package} failed with {built}");
    let name = directory
        .file_name()
        .and_then(|name| name.to_str())
        .expect("a package name");
    std::fs::read(directory.join(format!("target/{target}/release/{name}.wasm")))
        .expect("the component")
}

/// The demo app that counts across requests.
fn counter() -> &'static [u8] {
    static BUILT: OnceLock<Vec<u8>> = OnceLock::new();
    BUILT.get_or_init(|| component("apps/counter", "wasm32-wasip3"))
}

/// The demo app that keeps no state.
fn hello() -> &'static [u8] {
    static BUILT: OnceLock<Vec<u8>> = OnceLock::new();
    BUILT.get_or_init(|| component("apps/hello", "wasm32-wasip2"))
}

fn app() -> AppName {
    APP.parse().expect("an app name")
}

fn apply(state: &mut State, command: &Command) {
    assert_eq!(state.apply(command), Outcome::Applied, "{command}");
}

fn key() -> KeyDigest {
    PendingIdentity::generate()
        .expect("key")
        .public_key()
        .digest()
}

fn info(name: &str) -> MachineInfo {
    MachineInfo {
        name: name.to_owned(),
        address: "192.0.2.1:7443".parse().expect("address"),
        arch: "aarch64".to_owned(),
    }
}

/// Deploys `component` as the app, for the first time or again.
fn deploy(state: &mut State, component: &[u8]) {
    let deploy = AppCommand::Deploy {
        name: app(),
        port: PORT,
        component: Component::new(component.to_vec()),
    };
    apply(state, &Command::App(deploy));
}

/// A mainframe of this machine and another, both up, with the counter deployed and placed on
/// `node`.
fn placed_on(node: NodeId) -> State {
    let mut state = State::default();
    state.set_membership(vec![BTreeSet::from([THIS, OTHER])], BTreeSet::new());
    let found = Command::Found {
        authority: Authority::create().expect("authority"),
        founder: THIS,
        info: info("this"),
        operator: OperatorGrant {
            name: "ada".to_owned(),
            key: key(),
        },
    };
    apply(&mut state, &found);
    let other = key();
    let commission = MachineCommand::Commission {
        code: other.code(),
        issued_at: NOW,
        expires_at: NOW + 900,
    };
    apply(&mut state, &Command::Machine(commission));
    let admit = MachineCommand::Admit {
        key: other,
        node: OTHER,
        info: info("other"),
        now: NOW,
    };
    apply(&mut state, &Command::Machine(admit));
    deploy(&mut state, counter());
    apply(
        &mut state,
        &Command::App(AppCommand::Place { app: app(), node }),
    );
    state
}

fn begin(state: &mut State, id: u64, to: NodeId) {
    let begin = MoveCommand::Begin {
        id,
        app: app(),
        to,
        now: NOW,
    };
    apply(state, &Command::Move(begin));
}

/// The incarnation the state places the app under.
fn incarnation(state: &State) -> u64 {
    state
        .placement(&app())
        .expect("the app is placed")
        .incarnation
}

/// Waits until the reconciler shows the app running under `incarnation`.
async fn ready(local: &Local, incarnation: u64) {
    let mut serving = local.serving();
    let shown = serving
        .wait_for(|serving| matches!(serving.readiness(&app(), incarnation), Readiness::Running));
    let shown = tokio::time::timeout(READY_WITHIN, shown).await;
    assert!(
        matches!(shown, Ok(Ok(_))),
        "incarnation {incarnation} is not running"
    );
}

/// `GET path` of the unit installed under the app, and its answer.
async fn ask(units: &Units, path: &str) -> String {
    let request = hyper::Request::get(format!("http://unit.test{path}"))
        .body(Empty::<Bytes>::new())
        .expect("a request");
    let answered = tokio::time::timeout(ANSWER_WITHIN, async {
        let response = units.admit(APP).await?.handle(request).await?;
        Ok::<_, big_iron_units::UnitError>(response.into_body().collect().await?.to_bytes())
    })
    .await
    .expect("an answer in time")
    .expect("an answer");
    String::from_utf8(answered.to_vec()).expect("text")
}

/// The counter, on a machine of its own, after `count` requests, captured as the source of a move
/// sends it.
async fn captured_counter(count: u32) -> Snapshot {
    let units = Units::start().expect("units");
    let unit = units.load(counter()).await.expect("the counter loads");
    let id = unit.id();
    units.install(APP, unit);
    for _ in 0..count {
        ask(&units, "/").await;
    }

    units
        .capture(id, PATIENCE)
        .await
        .expect("the counter is captured")
}

/// This machine's units and reconciler, and where the test publishes its states.
struct ThisMachine {
    units: Arc<Units>,
    local: Local,
    reconciler: Reconciler,
    publish: watch::Sender<Arc<State>>,
}

impl ThisMachine {
    /// A machine whose latest state is `state`, with its reconciler not yet running.
    fn new(state: &State) -> ThisMachine {
        let (publish, states) = watch::channel(Arc::new(state.clone()));
        let units = Arc::new(Units::start().expect("units"));
        let (local, reconciler) = Local::new(THIS, Arc::clone(&units), states);
        ThisMachine {
            units,
            local,
            reconciler,
            publish,
        }
    }
}

/// `Receive` holds the restored unit and then answers, and the source then completes the move. A
/// reconciler that has not run in between sees the completed placement and the held unit at once,
/// and must adopt the unit, whichever it takes first. The old reconciler did not, every time.
#[tokio::test(flavor = "multi_thread")]
async fn a_unit_held_before_the_completed_move_is_published_is_adopted_with_its_count() {
    let snapshot = captured_counter(3).await;
    for round in 0..3 {
        let mut state = placed_on(OTHER);
        begin(&mut state, 1, THIS);
        let ThisMachine {
            units,
            local,
            reconciler,
            publish,
        } = ThisMachine::new(&state);

        let unit = units.restore(&snapshot, counter()).await.expect("restored");
        local.hold(&app(), 1, unit);
        let complete = MoveCommand::Complete {
            app: app(),
            id: 1,
            frozen_millis: 10,
            now: NOW,
        };
        apply(&mut state, &Command::Move(complete));
        publish.send_replace(Arc::new(state.clone()));
        let reconciling = tokio::spawn(reconciler.run());

        ready(&local, incarnation(&state)).await;
        assert_eq!(ask(&units, "/").await, "counter=4\n", "round {round}");
        reconciling.abort();
    }
}

/// A redeploy while the first incarnation still loads: the counter, which Wizer instruments and
/// which keeps state, loads more slowly than the demo app that keeps none, so the load that was
/// given up ends after the one that is wanted.
#[tokio::test(flavor = "multi_thread")]
async fn the_unit_of_the_newer_incarnation_serves_when_two_loads_end_in_the_wrong_order() {
    let mut state = placed_on(THIS);
    let ThisMachine {
        units,
        local,
        reconciler,
        publish,
    } = ThisMachine::new(&state);
    let reconciling = tokio::spawn(reconciler.run());
    tokio::time::sleep(Duration::from_millis(100)).await;

    deploy(&mut state, hello());
    publish.send_replace(Arc::new(state.clone()));
    ready(&local, incarnation(&state)).await;
    // Another load of the counter, begun after the first, ends after it.
    drop(units.load(counter()).await.expect("the counter loads"));

    assert_eq!(ask(&units, "/").await, "hello from big iron\n");
    let serving = local.serving();
    let shown = serving.borrow().readiness(&app(), incarnation(&state));
    assert!(matches!(shown, Readiness::Running));
    reconciling.abort();
}

/// The source of a move captured the unit, a redeploy ended the move, and the freeze is noted
/// while the new incarnation loads. The note is of a unit that is gone; the new unit serves.
#[tokio::test(flavor = "multi_thread")]
async fn a_freeze_noted_while_a_redeploy_loads_leaves_the_new_unit_serving() {
    let mut state = placed_on(THIS);
    let ThisMachine {
        units,
        local,
        reconciler,
        publish,
    } = ThisMachine::new(&state);
    let reconciling = tokio::spawn(reconciler.run());
    ready(&local, incarnation(&state)).await;
    assert_eq!(ask(&units, "/").await, "counter=1\n");
    let captured = local.running(&app()).expect("the counter runs").unit;

    begin(&mut state, 1, OTHER);
    publish.send_replace(Arc::new(state.clone()));
    units
        .capture(captured, PATIENCE)
        .await
        .expect("the counter is captured");
    deploy(&mut state, counter());
    publish.send_replace(Arc::new(state.clone()));
    local.mark_frozen(&app(), captured, 1);

    ready(&local, incarnation(&state)).await;
    assert_eq!(ask(&units, "/").await, "counter=1\n");
    assert_eq!(ask(&units, "/").await, "counter=2\n");
    reconciling.abort();
}
