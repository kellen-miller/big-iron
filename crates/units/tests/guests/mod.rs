//! The guests the tests run, built on first use, and the requests the tests send them.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use big_iron_units::{
    Caller, Outbound, OutboundRefusal, OutboundReply, Queue, UnitBody, UnitError, UnitId, Units,
};
use bytes::Bytes;
use http_body::Body;
use http_body_util::{BodyExt, Empty};

/// Refuses every call, as a machine refuses a call to an app it does not know.
struct Refuse;

impl Outbound for Refuse {
    fn call(&self, _from: &Caller, _request: hyper::Request<UnitBody>) -> OutboundReply {
        Box::pin(async { Err(OutboundRefusal::Denied) })
    }
}

/// Units whose calls are refused, for the tests that make none.
pub(crate) fn start_units() -> Units {
    Units::start(Arc::new(Refuse)).unwrap_or_else(|error| panic!("starting units: {error}"))
}

/// A guest, and how to build it.
struct Guest {
    name: &'static str,
    /// The guest's package, relative to this crate.
    package: &'static str,
    /// The Rust target the guest is built for: the WASI version it speaks.
    target: &'static str,
    /// Bytes the guest's linear memory declares as its largest size, if it declares one.
    max_memory: Option<u32>,
}

const GUESTS: [Guest; 5] = [
    // The demo app, which keeps no state.
    Guest {
        name: "hello",
        package: "../../apps/hello",
        target: "wasm32-wasip2",
        max_memory: None,
    },
    // Computes forever, grows past its memory limit, crashes halfway through a body and tries to
    // call out.
    Guest {
        name: "misbehave",
        package: "tests/guests/misbehave",
        target: "wasm32-wasip2",
        max_memory: None,
    },
    // The demo app that counts across requests.
    Guest {
        name: "counter",
        package: "../../apps/counter",
        target: "wasm32-wasip3",
        max_memory: None,
    },
    // Counts, and crashes, hangs, computes, grows and holds a handle on request.
    Guest {
        name: "stateful",
        package: "tests/guests/stateful",
        target: "wasm32-wasip3",
        max_memory: None,
    },
    // The same guest, linked with a 16 MiB maximum for its memory.
    Guest {
        name: "bounded",
        package: "tests/guests/stateful",
        target: "wasm32-wasip3",
        max_memory: Some(16 * 1024 * 1024),
    },
];

/// Compiled components, by guest name.
type Components = HashMap<&'static str, Arc<[u8]>>;

/// The components built so far.
static BUILT: LazyLock<Mutex<Components>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// The component of the guest called `name`, building it the first time.
pub(crate) fn component(name: &str) -> Arc<[u8]> {
    let guest = GUESTS
        .iter()
        .find(|guest| guest.name == name)
        .unwrap_or_else(|| panic!("no guest is called {name}"));
    let mut built = BUILT.lock().unwrap_or_else(PoisonError::into_inner);
    Arc::clone(
        built
            .entry(guest.name)
            .or_insert_with(|| build(guest).into()),
    )
}

/// Builds a guest package for its target and reads its component.
fn build(guest: &Guest) -> Vec<u8> {
    let name = guest.name;
    let package = Path::new(env!("CARGO_MANIFEST_DIR")).join(guest.package);
    let target = guest.target;
    // A guest linked with a memory maximum builds on its own, in a directory of its own.
    let target_dir = package.join(format!("target/{name}"));
    let mut cargo = Command::new("cargo");
    cargo
        .args(["build", "--release", "--locked", "--target", target])
        .arg("--manifest-path")
        .arg(package.join("Cargo.toml"));
    if let Some(max_memory) = guest.max_memory {
        cargo
            .arg("--target-dir")
            .arg(&target_dir)
            .arg("--config")
            .arg(format!(
                "target.{target}.rustflags=[\"-C\", \"link-arg=--max-memory={max_memory}\"]"
            ));
    }

    // The outer build's flags and target directory must not leak into the guest's build.
    let status = cargo
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_TARGET_DIR")
        .status()
        .unwrap_or_else(|error| panic!("starting cargo to build {name}: {error}"));
    assert!(status.success(), "building {name} failed with {status}");
    let output = if guest.max_memory.is_some() {
        target_dir
    } else {
        package.join("target")
    };
    // The package's directory is named after its binary.
    let binary = package
        .file_name()
        .and_then(|binary| binary.to_str())
        .unwrap_or(name);
    let wasm = output.join(format!("{target}/release/{binary}.wasm"));
    std::fs::read(&wasm).unwrap_or_else(|error| panic!("reading {}: {error}", wasm.display()))
}

/// Loads `component` and installs its unit under `app`, as a machine does once it records the
/// unit as running. Returns the unit's id.
pub(crate) async fn install(
    units: &Units,
    app: &str,
    component: &[u8],
) -> Result<UnitId, UnitError> {
    let unit = units.load(component).await?;
    let id = unit.id();
    units.install(app, unit);
    Ok(id)
}

/// A `GET` request for `path` with an empty body.
pub(crate) fn get(path: &str) -> hyper::Request<Empty<Bytes>> {
    hyper::Request::get(format!("http://unit.test{path}"))
        .body(Empty::new())
        .unwrap_or_else(|error| panic!("a request for {path}: {error}"))
}

/// Waits for a turn at the unit loaded under `app`, as a request from outside does, and hands it
/// `request`.
pub(crate) async fn send<B>(
    units: &Units,
    app: &str,
    request: hyper::Request<B>,
) -> Result<hyper::Response<UnitBody>, UnitError>
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    units.admit(app, Queue::Wait).await?.handle(request).await
}

/// Reads a whole response body as text.
pub(crate) async fn text(body: UnitBody) -> String {
    let collected = body
        .collect()
        .await
        .unwrap_or_else(|error| panic!("the body ended early: {error}"));
    String::from_utf8(collected.to_bytes().to_vec())
        .unwrap_or_else(|error| panic!("the body is not UTF-8: {error}"))
}
