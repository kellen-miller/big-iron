//! A guest that misbehaves on purpose, for the units tests: it computes forever, grows past its
//! memory limit, crashes halfway through a body and tries to call out. It also calls other apps,
//! as a WASI 0.2 guest.

use std::convert::Infallible;
use std::hint::black_box;

use futures_lite::stream;
use wstd::http::body::Bytes;
use wstd::http::{
    Body, Client, Error, ErrorCode, HeaderValue, Method, Request, Response, StatusCode,
};
use wstd::time::Duration;

/// Answers `GET /` with `misbehave`; see each function for the other paths.
#[wstd::http_server]
async fn main(request: Request<Body>) -> Result<Response<Body>, Error> {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let content = match (method, path.as_str()) {
        (Method::GET, "/") => "misbehave\n".to_owned(),
        (Method::GET, "/spin") => spin(),
        (Method::GET, "/grow") => grow(),
        (Method::GET, "/cut") => return Ok(Response::new(cut())),
        (Method::POST, "/count") => request.into_body().contents().await?.len().to_string(),
        (Method::GET, "/headers") => request
            .headers()
            .keys()
            .map(|name| format!("{name}\n"))
            .collect(),
        (Method::GET, path) => match waiting(path).await? {
            Some(response) => return Ok(response),
            None => return not_found(),
        },
        _ => return not_found(),
    };
    Ok(Response::new(Body::from(content)))
}

fn not_found() -> Result<Response<Body>, Error> {
    let response = Response::builder()
        .status(StatusCode::NOT_FOUND)
        .body(Body::from("not found\n"))?;
    Ok(response)
}

/// Bytes `/upload` sends.
const UPLOAD: usize = 1024 * 1024;

/// The paths that wait for something: `/slow` answers `slow` after 200 ms, `/fetch` tries a host
/// outside, `/call/<host>/<path>` calls `http://<host>/<path>`, `/upload/<host>/<path>` posts
/// [`UPLOAD`] bytes to it, and `/held-call/<host>/<path>` calls it as [`holding_call`] says.
/// `None` for any other path.
async fn waiting(path: &str) -> Result<Option<Response<Body>>, Error> {
    let content = match path {
        "/slow" => {
            wstd::task::sleep(Duration::from_millis(200)).await;
            "slow\n".to_owned()
        }

        "/fetch" => fetch().await?,
        _ => {
            if let Some(target) = path.strip_prefix("/held-call/") {
                return holding_call(target).await.map(Some);
            }

            let request = if let Some(target) = path.strip_prefix("/upload/") {
                Request::post(format!("http://{target}")).body(Body::from(vec![b'x'; UPLOAD]))?
            } else if let Some(target) = path.strip_prefix("/call/") {
                Request::get(format!("http://{target}")).body(Body::empty())?
            } else {
                return Ok(None);
            };
            calling(request).await?
        }
    };
    Ok(Some(Response::new(Body::from(content))))
}

/// Computes forever without any input or output.
fn spin() -> ! {
    let mut turns: u64 = 0;
    loop {
        turns = black_box(turns.wrapping_add(1));
    }
}

/// Allocates and writes 128 MiB, four times what a unit may hold, then answers.
fn grow() -> String {
    let mut memory = vec![0_u8; 128 * 1024 * 1024];
    memory.fill(1);
    format!("grew {}\n", black_box(memory).len())
}

/// A body that sends `partial` and then crashes the guest.
fn cut() -> Body {
    Body::from_try_stream(stream::unfold(true, |first| async move {
        if first {
            return Some((Ok::<_, Infallible>(Bytes::from_static(b"partial\n")), false));
        }

        // The first part is already in the host's hands: writing it hands it over. Wait a moment
        // so the host sees it before the crash.
        wstd::task::sleep(Duration::from_millis(100)).await;
        unreachable!("the guest crashes after the first part of the body")
    }))
}

/// Sends `request`, trying to set a header that is the machine's, and answers with the status
/// and body it got, or the `wasi:http` error code.
async fn calling(mut request: Request<Body>) -> Result<String, Error> {
    request
        .headers_mut()
        .insert("x-big-iron-hops", HeaderValue::from_static("0"));
    let mut response = match Client::new().send(request).await {
        Ok(response) => response,
        Err(error) => {
            let reason = error
                .downcast_ref::<ErrorCode>()
                .map_or_else(|| error.to_string(), |code| format!("{code:?}"));
            return Ok(format!("error={reason}\n"));
        }
    };
    let status = response.status().as_u16();
    let content = response.body_mut().contents().await?;
    Ok(format!(
        "status={status} {}",
        String::from_utf8_lossy(content)
    ))
}

/// `/held-call/<host>/<path>`: calls `http://<host>/<path>`, keeps its answer unread in a task of
/// its own, and answers with a body that never ends, so the guest holds the call for as long as it
/// runs.
async fn holding_call(target: &str) -> Result<Response<Body>, Error> {
    const DAY: u64 = 24 * 60 * 60;
    let request = Request::get(format!("http://{target}")).body(Body::empty())?;
    let answer = Client::new().send(request).await?;
    wstd::runtime::spawn(async move {
        let _kept = answer;
        wstd::task::sleep(Duration::from_secs(DAY)).await;
    })
    .detach();
    let endless = stream::unfold((), |()| async {
        wstd::task::sleep(Duration::from_secs(DAY)).await;
        None::<(Result<Bytes, Infallible>, ())>
    });
    Ok(Response::new(Body::from_try_stream(endless)))
}

/// Tries an outbound request, which the host must refuse.
async fn fetch() -> Result<String, Error> {
    let request = Request::get("https://outbound.invalid/").body(Body::empty())?;
    let answer = match Client::new().send(request).await {
        Ok(_) => "sent\n",
        Err(_) => "refused\n",
    };
    Ok(answer.to_owned())
}
