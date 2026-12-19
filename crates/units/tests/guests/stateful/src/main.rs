//! A WASI 0.3 guest that keeps state and misbehaves on purpose, for the units tests. One instance
//! serves every request, so its state lives in statics. Each route is described at its function.

use std::hint::black_box;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use wasip3::http::types::Fields;
use wstd::http::body::util::BodyExt;
use wstd::http::{Body, Client, Error, ErrorCode, Method, Request, Response, Uri};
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
/// What `/hoard` holds on to.
static HOARD: Mutex<Vec<Fields>> = Mutex::new(Vec::new());
/// What `/keep` holds on to: the bodies of its requests.
static KEPT: Mutex<Vec<Body>> = Mutex::new(Vec::new());
/// What `/keep-call` holds on to: the answers to its calls.
static KEPT_CALLS: Mutex<Vec<Response<Body>>> = Mutex::new(Vec::new());
/// What the last `/call` answered, for `/last-call`.
static LAST_CALL: Mutex<String> = Mutex::new(String::new());
/// What `/leave-call` leaves for `/take-call`.
static LEFT: Mutex<Option<Left>> = Mutex::new(None);

/// A call one request leaves for another to make.
enum Left {
    /// The call to make, as the path `/call` takes.
    Call(String),
    /// What the call answered.
    Answered(String),
}

/// Answers `/` by counting; every other route misbehaves:
///
/// - `/peek` answers with the count without changing it.
/// - `/trap?ms=N` crashes the guest after N ms.
/// - `/hang` waits forever.
/// - `/spin` computes forever without a pause.
/// - `/compute?ms=N` computes for N ms without a pause, then counts.
/// - `/late?ms=N` counts after N ms, whether or not its caller is still there.
/// - `/fail?ms=N` answers with a `wasi:http` error after N ms.
/// - `/after?ms=N` answers at once, and counts N ms later, after its body has ended.
/// - `/linger` answers at once, and its task never ends.
/// - `/big?mib=N` answers at once with a body of N MiB, written in chunks as its reader takes them.
/// - `/grow?mib=N` or `/grow?kib=N` holds N more MiB or KiB, every byte nonzero, or with
///   `&every=E` only every E-th byte, which leaves the memory in many small pieces.
/// - `/pages` answers with the size of the guest's linear memory in 64 KiB pages.
/// - `/pin` holds a `wasi:http` `Fields` handle in a static; `/usepin` uses it later.
/// - `/pad?kib=N` appends a value of N KiB to the header map `/pin` holds.
/// - `/hoard?fields=N` creates N more header maps and keeps them; with `&later=MS` it answers at
///   once and creates them MS ms later.
/// - `/streams?n=N` creates N streams and never drops them.
/// - `/echo` answers with the request's body, as it comes.
/// - `/read` reads the request's whole body and answers with its length.
/// - `/first` reads the first piece of the request's body, answers and drops the rest.
/// - `/keep` reads the first piece of the request's body and keeps the body after its answer,
///   which an app may not do.
/// - `/try-grow?pages=N` asks for N more pages of memory and carries on if it is refused.
/// - `/call/<host>/<path>` calls `http://<host>/<path>`, trying to set headers that are the
///   machine's, and answers with the status and body it got, or the error.
/// - `/keep-call/<host>/<path>` makes the same call and keeps its answer, body and all, after its
///   own answer, which an app may not do.
/// - `/upload/<host>/<path>` posts 1 MiB to `http://<host>/<path>` and answers as `/call` does.
/// - `/leave-call/<host>/<path>` leaves a call to `http://<host>/<path>` for another request to
///   make, as a runtime does that runs work one request started in the task of another, which
///   woke it; and answers with what the call answered, as `/call` does.
/// - `/take-call?ms=N` makes the call a `/leave-call` left, hands over its answer and answers
///   `made` N ms later; or answers `nothing left` at once when no call is left yet.
/// - `/last-call` answers with what the last `/call` answered, or with nothing before one has.
/// - `/drop-call/<host>/<path>?times=N&ms=M` calls `http://<host>/<path>` N times, at least once,
///   drops each answer unread, works on M ms and answers with the status of the last.
/// - `/hold-call/<host>/<path>?times=N&ms=M` makes the same calls but keeps their answers unread
///   while it works on, and drops them only then.
#[wstd::http_server]
async fn main(request: Request<Body>) -> Result<Response<Body>, Error> {
    let path = request.uri().path();
    // Routed by the first segment of the path; the calls take the rest as their target.
    let content = match path.split('/').nth(1).unwrap_or_default() {
        "echo" | "read" | "first" | "keep" => return receiving(request).await,
        "big" => return big(request.uri()),
        "call" | "keep-call" | "upload" => calling(path).await?,
        "leave-call" => leaving_call(path).await,
        "drop-call" | "hold-call" => dropping(request.uri()).await?,
        _ => text(request.uri()).await?,
    };
    Ok(Response::new(Body::from(content)))
}

/// `/call/<host>/<path>`, `/keep-call/<host>/<path>` and `/upload/<host>/<path>`.
async fn calling(path: &str) -> Result<String, Error> {
    let (keep, target, method, body) = if let Some(target) = path.strip_prefix("/keep-call/") {
        (true, target, Method::GET, Body::empty())
    } else if let Some(target) = path.strip_prefix("/upload/") {
        (false, target, Method::POST, Body::from(vec![b'x'; MIB]))
    } else {
        let target = path.strip_prefix("/call/").unwrap_or_default();
        (false, target, Method::GET, Body::empty())
    };
    let request = Request::builder()
        .method(method)
        .uri(format!("http://{target}"))
        .header("x-big-iron-hops", "0")
        .header("x-big-iron-caller", "forged")
        .body(body)?;
    let answer = match Client::new().send(request).await {
        Ok(response) if keep => {
            lock(&KEPT_CALLS).push(response);
            "kept\n".to_owned()
        }
        Ok(response) => {
            let status = response.status().as_u16();
            let mut body = response.into_body();
            let content = String::from_utf8_lossy(body.contents().await?).into_owned();
            format!("status={status} {content}")
        }
        Err(error) => match error.downcast_ref::<ErrorCode>() {
            Some(code) => format!("error={code:?}\n"),
            None => format!("error={error}\n"),
        },
    };
    lock(&LAST_CALL).clone_from(&answer);
    Ok(answer)
}

/// `/leave-call/<host>/<path>`.
async fn leaving_call(path: &str) -> String {
    let call = format!(
        "/call/{}",
        path.strip_prefix("/leave-call/").unwrap_or_default()
    );
    *lock(&LEFT) = Some(Left::Call(call));
    // Looks again every few milliseconds, rather than waiting to be woken from another request's
    // task.
    loop {
        if let Some(Left::Answered(answer)) =
            lock(&LEFT).take_if(|left| matches!(left, Left::Answered(_)))
        {
            return answer;
        }

        task::sleep(Duration::from_millis(10)).await;
    }
}

/// `/take-call?ms=N`.
async fn taking_call(uri: &Uri) -> Result<String, Error> {
    let Some(Left::Call(call)) = lock(&LEFT).take_if(|left| matches!(left, Left::Call(_))) else {
        return Ok("nothing left\n".to_owned());
    };

    let answer = calling(&call).await?;
    *lock(&LEFT) = Some(Left::Answered(answer));
    task::sleep(Duration::from_millis(number(uri, "ms"))).await;
    Ok("made\n".to_owned())
}

/// `/drop-call/<host>/<path>` and `/hold-call/<host>/<path>`.
async fn dropping(uri: &Uri) -> Result<String, Error> {
    let path = uri.path();
    let (target, keep) = match path.strip_prefix("/hold-call/") {
        Some(target) => (target, true),
        None => (path.strip_prefix("/drop-call/").unwrap_or_default(), false),
    };
    let mut kept = Vec::new();
    let mut status = 0;
    for _ in 0..number(uri, "times").max(1) {
        let request = Request::get(format!("http://{target}")).body(Body::empty())?;
        let answer = Client::new().send(request).await?;
        status = answer.status().as_u16();
        // An answer not kept is dropped here, unread.
        if keep {
            kept.push(answer);
        }
    }

    task::sleep(Duration::from_millis(number(uri, "ms"))).await;
    drop(kept);
    Ok(format!("status={status}\n"))
}

/// `/big`: an answer whose body is written as its reader takes it.
fn big(uri: &Uri) -> Result<Response<Body>, Error> {
    let chunks = usize::try_from(number(uri, "mib"))? * MIB / CHUNK;
    let body = futures_lite::stream::iter((0..chunks).map(|_| vec![b'x'; CHUNK]));
    Ok(Response::new(Body::from_stream(body)))
}

/// The routes that answer with a line of text.
async fn text(uri: &Uri) -> Result<String, Error> {
    let content = match uri.path() {
        "/peek" => format!("counter={}\n", COUNT.load(Ordering::SeqCst)),
        "/pages" => format!("pages={}\n", core::arch::wasm32::memory_size::<0>()),
        "/spin" => spin_forever(),
        "/compute" => {
            compute(number(uri, "ms"));
            count()
        }

        "/trap" | "/hang" | "/late" | "/fail" => waiting(uri).await?,
        "/take-call" => taking_call(uri).await?,
        "/after" | "/linger" => working_on(uri),
        "/grow" | "/pin" | "/usepin" | "/last-call" => holding(uri)?,
        "/pad" | "/hoard" | "/streams" | "/try-grow" => taking(uri)?,
        _ => count(),
    };
    Ok(content)
}

/// The routes that take the request's body.
async fn receiving(request: Request<Body>) -> Result<Response<Body>, Error> {
    let path = request.uri().path().to_owned();
    let mut body = request.into_body();
    let content = match path.as_str() {
        "/echo" => return Ok(Response::new(body)),
        "/read" => format!("read={}\n", body.contents().await?.len()),
        _ => {
            let mut body = body.into_boxed_body();
            let first = body.frame().await.transpose()?;
            if path == "/keep" {
                lock(&KEPT).push(Body::from_http_body(body));
            }

            format!("first={}\n", first.is_some())
        }
    };
    Ok(Response::new(Body::from(content)))
}

/// The routes that wait on a timer.
async fn waiting(uri: &Uri) -> Result<String, Error> {
    let answer = match uri.path() {
        "/trap" => {
            task::sleep(Duration::from_millis(number(uri, "ms"))).await;
            panic!("the guest crashes on purpose");
        }

        // A future with nothing to wake it traps the guest's runtime, so wait on a timer.
        "/hang" => {
            task::sleep(Duration::from_secs(24 * 60 * 60)).await;
            count()
        }

        "/fail" => {
            task::sleep(Duration::from_millis(number(uri, "ms"))).await;
            return Err(Error::msg("the guest fails on purpose"));
        }

        _ => {
            task::sleep(Duration::from_millis(number(uri, "ms"))).await;
            count()
        }
    };
    Ok(answer)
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

        "/last-call" => lock(&LAST_CALL).clone(),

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

/// The routes that take as much as they can of what the host holds for the guest.
fn taking(uri: &Uri) -> Result<String, Error> {
    let answer = match uri.path() {
        "/pad" => {
            let value = vec![b'x'; usize::try_from(number(uri, "kib"))? * 1024];
            match lock(&PINNED).as_ref() {
                Some(fields) => match fields.append("x-pad", &value) {
                    Ok(()) => "padded\n".to_owned(),
                    Err(error) => format!("refused: {error:?}\n"),
                },
                None => "nothing pinned\n".to_owned(),
            }
        }

        "/hoard" => hoard(number(uri, "fields"), number(uri, "later")),
        "/streams" => {
            for _ in 0..number(uri, "n") {
                std::mem::forget(wasip3::wit_stream::new::<u8>());
            }

            "opened\n".to_owned()
        }

        _ => {
            let pages = usize::try_from(number(uri, "pages"))?;
            match core::arch::wasm32::memory_grow::<0>(pages) {
                usize::MAX => "refused\n".to_owned(),
                _ => "grew\n".to_owned(),
            }
        }
    };
    Ok(answer)
}

/// Keeps `count` more header maps: now, or `later` ms after the answer.
fn hoard(count: u64, later: u64) -> String {
    let take = move || {
        let mut held = lock(&HOARD);
        for _ in 0..count {
            held.push(Fields::new());
        }

        format!("held={}\n", held.len())
    };
    if later == 0 {
        return take();
    }

    // Dropping the handle leaves the work running.
    drop(wasip3::spawn_local(async move {
        task::sleep(Duration::from_millis(later)).await;
        take();
    }));
    "hoarding\n".to_owned()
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
