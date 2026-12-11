//! The guests the tests run, built on first use, and the requests the tests send them.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use big_iron_units::{UnitBody, UnitError, Units};
use bytes::Bytes;
use http_body::Body;
use http_body_util::{BodyExt, Empty};

/// A guest, and how to build it.
struct Guest {
    name: &'static str,
    /// The guest's package, relative to this crate.
    package: &'static str,
    /// The Rust target the guest is built for: the WASI version it speaks.
    target: &'static str,
}

const GUESTS: [Guest; 4] = [
    // The demo app, which keeps no state.
    Guest {
        name: "hello",
        package: "../../apps/hello",
        target: "wasm32-wasip2",
    },
    // Computes forever, grows past its memory limit, crashes halfway through a body and tries to
    // call out.
    Guest {
        name: "misbehave",
        package: "tests/guests/misbehave",
        target: "wasm32-wasip2",
    },
    // The demo app that counts across requests.
    Guest {
        name: "counter",
        package: "../../apps/counter",
        target: "wasm32-wasip3",
    },
    // Counts, and crashes, hangs, computes, grows and holds a handle on request.
    Guest {
        name: "stateful",
        package: "tests/guests/stateful",
        target: "wasm32-wasip3",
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
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    Arc::clone(
        built.entry(guest.name).or_insert_with(|| {
            build(&crate_dir.join(guest.package), guest.name, guest.target).into()
        }),
    )
}

/// Builds a guest package for `target` and reads its component.
fn build(package: &Path, name: &str, target: &str) -> Vec<u8> {
    // The outer build's flags and target directory must not leak into the guest's build.
    let status = Command::new("cargo")
        .args(["build", "--release", "--locked", "--target", target])
        .arg("--manifest-path")
        .arg(package.join("Cargo.toml"))
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_TARGET_DIR")
        .status()
        .unwrap_or_else(|error| panic!("starting cargo to build {name}: {error}"));
    assert!(status.success(), "building {name} failed with {status}");
    let wasm = package.join(format!("target/{target}/release/{name}.wasm"));
    std::fs::read(&wasm).unwrap_or_else(|error| panic!("reading {}: {error}", wasm.display()))
}

/// A `GET` request for `path` with an empty body.
pub(crate) fn get(path: &str) -> hyper::Request<Empty<Bytes>> {
    hyper::Request::get(format!("http://unit.test{path}"))
        .body(Empty::new())
        .unwrap_or_else(|error| panic!("a request for {path}: {error}"))
}

/// Waits for a turn at the unit loaded under `app` and hands it `request`.
pub(crate) async fn send<B>(
    units: &Units,
    app: &str,
    request: hyper::Request<B>,
) -> Result<hyper::Response<UnitBody>, UnitError>
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    units.admit(app).await?.handle(request).await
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
