//! The reconciler with real units and no machines. Each test publishes the states machines would,
//! in an order machines can produce, and asks the units what serves.

use std::path::Path;
use std::process::Command as Cargo;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use big_iron_mainframe::{AppCommand, Command, MachineCommand, MoveCommand, NodeId, State};
use big_iron_units::{Queue, Snapshot, Unit, UnitError, Units};
use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use tokio::sync::watch;

use super::{OTHER, THIS};
use crate::ingress::Calls;
use crate::local::{Local, Readiness, Reconciler};
use crate::two_machines::{APP, NOW, app, apply, deploy, placed_on};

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
        let response = units.admit(APP, Queue::Wait).await?.handle(request).await?;
        Ok::<_, UnitError>(response.into_body().collect().await?.to_bytes())
    })
    .await
    .expect("an answer in time")
    .expect("an answer");
    String::from_utf8(answered.to_vec()).expect("text")
}

/// The counter, on a machine of its own, after `count` requests, captured as the source of a move
/// sends it.
async fn captured_counter(count: u32) -> Snapshot {
    let units = Units::start(Arc::new(Calls::default())).expect("units");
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
        let units = Arc::new(Units::start(Arc::new(Calls::default())).expect("units"));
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
        let mut state = placed_on(OTHER, counter());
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

/// How many tasks the runtime has. A stateful unit runs tasks of its own, which end once it is
/// dropped, and nothing else shows what became of a unit that was never installed.
fn alive_tasks() -> usize {
    tokio::runtime::Handle::current()
        .metrics()
        .num_alive_tasks()
}

/// Waits until the runtime has no more than `most` tasks.
async fn tasks_fall_to(most: usize) {
    let fallen = tokio::time::timeout(ANSWER_WITHIN, async {
        while alive_tasks() > most {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(fallen.is_ok(), "{} tasks, not {most}", alive_tasks());
}

/// Move 1 was bringing the counter here when its source was marked down, which aborted the move,
/// and the app, with `component` deployed, was placed here afresh.
fn placed_afresh(component: &[u8]) -> State {
    let mut state = placed_on(OTHER, counter());
    begin(&mut state, 1, THIS);
    let down = MachineCommand::MarkDown { node: OTHER };
    apply(&mut state, &Command::Machine(down));
    deploy(&mut state, component);
    let place = AppCommand::Place {
        app: app(),
        node: THIS,
    };
    apply(&mut state, &Command::App(place));
    state
}

/// The handoff of move 1 arrives late: its restored unit is held, and must be dropped.
async fn hold_late_and_see_it_dropped(units: &Units, local: &Local, snapshot: &Snapshot) {
    let tasks = alive_tasks();
    let unit = units.restore(snapshot, counter()).await.expect("restored");
    assert!(alive_tasks() > tasks, "a restored counter runs tasks");
    local.hold(&app(), 1, unit);
    tasks_fall_to(tasks).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_unit_held_for_an_aborted_move_is_dropped_beside_the_fresh_running_unit() {
    let snapshot = captured_counter(3).await;
    tasks_fall_to(0).await;
    let state = placed_afresh(counter());
    let ThisMachine {
        units,
        local,
        reconciler,
        publish: _publish,
    } = ThisMachine::new(&state);
    let reconciling = tokio::spawn(reconciler.run());
    ready(&local, incarnation(&state)).await;

    hold_late_and_see_it_dropped(&units, &local, &snapshot).await;
    assert_eq!(ask(&units, "/").await, "counter=1\n");
    reconciling.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_unit_held_for_an_aborted_move_is_dropped_after_the_fresh_load_failed() {
    let snapshot = captured_counter(3).await;
    tasks_fall_to(0).await;
    let state = placed_afresh(b"not a component");
    let ThisMachine {
        units,
        local,
        reconciler,
        publish: _publish,
    } = ThisMachine::new(&state);
    let reconciling = tokio::spawn(reconciler.run());
    let wanted = incarnation(&state);
    let mut serving = local.serving();
    let failed = serving
        .wait_for(|serving| matches!(serving.readiness(&app(), wanted), Readiness::Failed(_)));
    // What the wait gives holds the channel's lock, so it is not kept: the reconciler could not
    // publish again.
    assert!(
        matches!(tokio::time::timeout(READY_WITHIN, failed).await, Ok(Ok(_))),
        "the load did not fail"
    );

    hold_late_and_see_it_dropped(&units, &local, &snapshot).await;
    reconciling.abort();
}

/// What [`redeployed`] leaves for [`Reconciler::loaded`].
struct Redeployed {
    machine: ThisMachine,
    older: u64,
    newer: u64,
    /// The load of the newer incarnation, ended and not yet recorded.
    wanted: Result<Unit, UnitError>,
}

/// This machine after the counter was redeployed as the demo app that keeps no state, with the
/// reconciler, which is not running, expecting the load of the newer incarnation.
async fn redeployed() -> Redeployed {
    let mut state = placed_on(THIS, counter());
    let older = incarnation(&state);
    deploy(&mut state, hello());
    let mut machine = ThisMachine::new(&state);
    machine.reconciler.reconcile(&state).await;
    let (_, newer, wanted) = machine
        .reconciler
        .loading
        .join_next()
        .await
        .expect("a load is under way")
        .expect("the load ends");
    assert_eq!(newer, incarnation(&state));
    Redeployed {
        machine,
        older,
        newer,
        wanted,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_loaded_unit_of_an_older_incarnation_is_unloaded_and_the_newer_still_awaited() {
    let Redeployed {
        mut machine,
        older,
        newer,
        wanted,
    } = redeployed().await;
    let tasks = alive_tasks();
    let superseded = machine
        .units
        .load(counter())
        .await
        .expect("the counter loads");
    assert!(alive_tasks() > tasks, "the counter runs tasks");

    machine.reconciler.loaded(&app(), older, Ok(superseded));
    let installed = machine.units.admit(APP, Queue::Wait).await;
    assert!(matches!(installed, Err(UnitError::NotLoaded)));
    assert!(machine.reconciler.running.is_empty());
    tasks_fall_to(tasks).await;

    machine.reconciler.loaded(&app(), newer, wanted);
    assert_eq!(ask(&machine.units, "/").await, "hello from big iron\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_loaded_unit_of_the_wanted_incarnation_is_installed_and_recorded() {
    let Redeployed {
        mut machine,
        newer,
        wanted,
        ..
    } = redeployed().await;
    let unit = wanted.as_ref().expect("hello loads").id();

    machine.reconciler.loaded(&app(), newer, wanted);
    machine.reconciler.publish();

    let recorded = machine.local.running(&app()).expect("it is recorded");
    assert_eq!((recorded.unit, recorded.running.incarnation), (unit, newer));
    assert_eq!(ask(&machine.units, "/").await, "hello from big iron\n");
}
