//! A WASI 0.3 guest that keeps state and misbehaves on purpose, for the units tests. One instance
//! serves every request, so its state lives in statics. Each route is described at its function.

use std::hint::black_box;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use wasip3::http::types::Fields;
use wstd::http::{Body, Error, Request, Response, Uri};
use wstd::task;
use wstd::time::{Duration, Instant};

const MIB: usize = 1024 * 1024;
/// The size of one chunk of `/big`.
const CHUNK: usize = 64 * 1024;

/// What `/` counts.
static COUNT: AtomicU64 = AtomicU64::new(0);
/// What `/grow` holds on to.
static HELD: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
/// What `/pin` holds on to: a handle to a resource of the host.
static PINNED: Mutex<Option<Fields>> = Mutex::new(None);

/// Answers `/` by counting; every other route misbehaves:
///
/// - `/peek` answers with the count without changing it.
/// - `/trap?ms=N` crashes the guest after N ms.
/// - `/hang` waits forever.
/// - `/spin` computes forever without a pause.
/// - `/compute?ms=N` computes for N ms without a pause, then counts.
/// - `/late?ms=N` counts after N ms, whether or not its caller is still there.
/// - `/after?ms=N` answers at once, and counts N ms later, after its body has ended.
/// - `/linger` answers at once, and its task never ends.
/// - `/big?mib=N` answers at once with a body of N MiB, written in chunks as its reader takes them.
/// - `/grow?mib=N` or `/grow?kib=N` holds N more MiB or KiB, every byte nonzero, or with
///   `&every=E` only every E-th byte, which leaves the memory in many small pieces.
/// - `/pages` answers with the size of the guest's linear memory in 64 KiB pages.
/// - `/pin` holds a `wasi:http` `Fields` handle in a static; `/usepin` uses it later.
#[wstd::http_server]
async fn main(request: Request<Body>) -> Result<Response<Body>, Error> {
    let uri = request.uri();
    if uri.path() == "/big" {
        let chunks = usize::try_from(number(uri, "mib"))? * MIB / CHUNK;
        let body = futures_lite::stream::iter((0..chunks).map(|_| vec![b'x'; CHUNK]));
        return Ok(Response::new(Body::from_stream(body)));
    }

    let content = match uri.path() {
        "/peek" => format!("counter={}\n", COUNT.load(Ordering::SeqCst)),
        "/pages" => format!("pages={}\n", core::arch::wasm32::memory_size::<0>()),
        "/spin" => spin_forever(),
        "/compute" => {
            compute(number(uri, "ms"));
            count()
        }

        "/trap" | "/hang" | "/late" => waiting(uri).await,
        "/after" | "/linger" => working_on(uri),
        "/grow" | "/pin" | "/usepin" => holding(uri)?,
        _ => count(),
    };
    Ok(Response::new(Body::from(content)))
}

/// The routes that wait on a timer.
async fn waiting(uri: &Uri) -> String {
    match uri.path() {
        "/trap" => {
            task::sleep(Duration::from_millis(number(uri, "ms"))).await;
            panic!("the guest crashes on purpose");
        }

        // A future with nothing to wake it traps the guest's runtime, so wait on a timer.
        "/hang" => {
            task::sleep(Duration::from_secs(24 * 60 * 60)).await;
            count()
        }

        _ => {
            task::sleep(Duration::from_millis(number(uri, "ms"))).await;
            count()
        }
    }
}

/// The routes that go on working after they have answered. The work is spawned into the request's
/// own task, which returns the answer at once and exits only when the work is done.
fn working_on(uri: &Uri) -> String {
    let wait = match uri.path() {
        "/after" => Duration::from_millis(number(uri, "ms")),
        _ => Duration::from_secs(24 * 60 * 60),
    };
    // Dropping the handle leaves the work running.
    drop(wasip3::spawn_local(async move {
        task::sleep(wait).await;
        count();
    }));
    "answered\n".to_owned()
}

/// The routes that hold state beyond the count.
fn holding(uri: &Uri) -> Result<String, Error> {
    let answer = match uri.path() {
        "/grow" => {
            let mut held = lock(&HELD);
            let bytes = usize::try_from(number(uri, "mib"))? * MIB
                + usize::try_from(number(uri, "kib"))? * 1024;
            let every = usize::try_from(number(uri, "every"))?.max(1);
            held.push((0..bytes).map(|at| u8::from(at % every == 0)).collect());
            format!("held={}\n", held.iter().map(Vec::len).sum::<usize>() / MIB)
        }

        "/pin" => {
            *lock(&PINNED) = Some(Fields::new());
            "pinned\n".to_owned()
        }

        _ => match lock(&PINNED).as_ref() {
            Some(fields) => match fields.append("x-pinned", b"yes") {
                Ok(()) => format!("pinned, {} value\n", fields.get("x-pinned").len()),
                Err(error) => format!("the pinned handle failed: {error:?}\n"),
            },
            None => "nothing pinned\n".to_owned(),
        },
    };
    Ok(answer)
}

/// Adds one to the count and answers with it.
fn count() -> String {
    format!("counter={}\n", COUNT.fetch_add(1, Ordering::SeqCst) + 1)
}

/// The number in the query parameter `name`, or zero.
fn number(uri: &Uri, name: &str) -> u64 {
    let prefix = format!("{name}=");
    uri.query()
        .and_then(|query| {
            query
                .split('&')
                .find_map(|pair| pair.strip_prefix(prefix.as_str())?.parse().ok())
        })
        .unwrap_or(0)
}

fn lock<T>(state: &Mutex<T>) -> MutexGuard<'_, T> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Computes for `ms` milliseconds of wall time, without yielding.
fn compute(ms: u64) {
    let until = Duration::from_millis(ms);
    let started = Instant::now();
    let mut turns: u64 = 0;
    while started.elapsed() < until {
        turns = black_box(turns.wrapping_add(1));
    }
}

/// Computes forever, calling nothing of the host.
fn spin_forever() -> ! {
    let mut turns: u64 = 0;
    loop {
        turns = black_box(turns.wrapping_add(1));
    }
}
