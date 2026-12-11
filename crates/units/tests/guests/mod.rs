//! The guests the tests run, built once per test binary, and the requests the tests send them.

use std::path::Path;
use std::process::Command;
use std::sync::LazyLock;

use big_iron_units::UnitBody;
use bytes::Bytes;
use http_body_util::{BodyExt, Empty};

/// The compiled components.
pub(crate) struct Guests {
    /// The demo app, `apps/hello`.
    pub(crate) hello: Vec<u8>,
    /// `tests/guests/misbehave`.
    pub(crate) misbehave: Vec<u8>,
}

pub(crate) static GUESTS: LazyLock<Guests> = LazyLock::new(|| {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    Guests {
        hello: build(&crate_dir.join("../../apps/hello"), "hello"),
        misbehave: build(&crate_dir.join("tests/guests/misbehave"), "misbehave"),
    }
});

/// Builds a guest package for `wasm32-wasip2` and reads its component.
fn build(package: &Path, name: &str) -> Vec<u8> {
    // The outer build's flags and target directory must not leak into the guest's build.
    let status = Command::new("cargo")
        .args([
            "build",
            "--release",
            "--locked",
            "--target",
            "wasm32-wasip2",
        ])
        .arg("--manifest-path")
        .arg(package.join("Cargo.toml"))
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_TARGET_DIR")
        .status()
        .unwrap_or_else(|error| panic!("starting cargo to build {name}: {error}"));
    assert!(status.success(), "building {name} failed with {status}");
    let wasm = package.join(format!("target/wasm32-wasip2/release/{name}.wasm"));
    std::fs::read(&wasm).unwrap_or_else(|error| panic!("reading {}: {error}", wasm.display()))
}

/// A `GET` request for `path` with an empty body.
pub(crate) fn get(path: &str) -> hyper::Request<Empty<Bytes>> {
    hyper::Request::get(format!("http://unit.test{path}"))
        .body(Empty::new())
        .unwrap_or_else(|error| panic!("a request for {path}: {error}"))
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
