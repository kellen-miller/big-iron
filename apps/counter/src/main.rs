//! The demo app that keeps state: a `wasi:http` handler built for `wasm32-wasip3`.
//!
//! Its state lives in a `static`, because one long-lived instance serves every request and a
//! `thread_local!` there lasts only one request. A panic traps the instance, so nothing here
//! panics on bad input.

use std::collections::VecDeque;
use std::hint::black_box;
use std::sync::{Mutex, MutexGuard, PoisonError};

use wstd::http::{Body, Error, Method, Request, Response, StatusCode, Uri};
use wstd::task;
use wstd::time::{Duration, Instant};

/// How many request paths `/history` answers with.
const HISTORY_LEN: usize = 16;

const MIB: usize = 1024 * 1024;

/// Everything the app remembers between requests.
struct State {
    count: u64,
    history: VecDeque<String>,
    held: Vec<Vec<u8>>,
}

static STATE: Mutex<State> = Mutex::new(State {
    count: 0,
    history: VecDeque::new(),
    held: Vec::new(),
});

/// Answers every `GET`: `/history` with the last 16 request paths, `/grow?mib=N` by holding N
/// more MiB, `/slow?ms=N` and `/spin?ms=N` by waiting or computing N ms before counting, and any
/// other path by counting. `POST /hold` counts once its body has ended.
#[wstd::http_server]
async fn main(request: Request<Body>) -> Result<Response<Body>, Error> {
    let (head, body) = request.into_parts();
    let uri = &head.uri;
    remember(uri.path());
    let (status, content) = match (&head.method, uri.path()) {
        (&Method::GET, "/history") => (StatusCode::OK, history()),
        (&Method::GET, "/grow") => grow(uri),
        (&Method::GET, "/slow") => slow(uri).await,
        (&Method::GET, "/spin") => spin(uri),
        (&Method::GET, _) => (StatusCode::OK, count()),
        (&Method::POST, "/hold") => hold(body).await,
        _ => (StatusCode::METHOD_NOT_ALLOWED, "only GET\n".to_owned()),
    };
    let response = Response::builder()
        .status(status)
        .header("content-type", "text/plain")
        .body(Body::from(content))?;
    Ok(response)
}

/// The app's state. A panic traps the whole instance, so a poisoned lock never outlives one; the
/// state behind it is still used rather than panicking again.
fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Records a request path, keeping only the last `HISTORY_LEN`.
fn remember(path: &str) {
    let mut state = state();
    if state.history.len() == HISTORY_LEN {
        state.history.pop_front();
    }

    state.history.push_back(path.to_owned());
}

/// Adds one to the count and answers with it.
fn count() -> String {
    let mut state = state();
    state.count += 1;
    format!("counter={}\n", state.count)
}

/// The last request paths, oldest first, one per line.
fn history() -> String {
    state()
        .history
        .iter()
        .map(|path| format!("{path}\n"))
        .collect()
}

/// `/grow?mib=N`: allocates N MiB and keeps it. Every byte is written, so every page is really
/// held.
fn grow(uri: &Uri) -> (StatusCode, String) {
    let Some(bytes) = query_number(uri, "mib")
        .and_then(|mib| usize::try_from(mib).ok())
        .and_then(|mib| mib.checked_mul(MIB))
    else {
        return bad_query("mib");
    };
    let mut state = state();
    state.held.push(vec![1; bytes]);
    let held: usize = state.held.iter().map(Vec::len).sum();
    (StatusCode::OK, format!("held={}\n", held / MIB))
}

/// `/slow?ms=N`: waits N ms, then counts.
async fn slow(uri: &Uri) -> (StatusCode, String) {
    let Some(ms) = query_number(uri, "ms") else {
        return bad_query("ms");
    };
    task::sleep(Duration::from_millis(ms)).await;
    (StatusCode::OK, count())
}

/// `POST /hold`: reads the request's body to its end, then counts, so the request stays in
/// flight for as long as its sender keeps the body open.
async fn hold(mut body: Body) -> (StatusCode, String) {
    match body.contents().await {
        Ok(_) => (StatusCode::OK, count()),
        Err(error) => (
            StatusCode::BAD_REQUEST,
            format!("cannot read the body: {error}\n"),
        ),
    }
}

/// `/spin?ms=N`: computes for N ms of wall time without yielding, then counts.
fn spin(uri: &Uri) -> (StatusCode, String) {
    let Some(ms) = query_number(uri, "ms") else {
        return bad_query("ms");
    };
    let until = Duration::from_millis(ms);
    let started = Instant::now();
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    while started.elapsed() < until {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        black_box(x);
    }

    (StatusCode::OK, count())
}

/// The number in the query parameter `name`, if it is there and is one.
fn query_number(uri: &Uri, name: &str) -> Option<u64> {
    uri.query()?
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == name)
        .and_then(|(_, value)| value.parse().ok())
}

fn bad_query(name: &str) -> (StatusCode, String) {
    (
        StatusCode::BAD_REQUEST,
        format!("expected a number in the query parameter {name}\n"),
    )
}
