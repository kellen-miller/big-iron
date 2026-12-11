//! A guest that misbehaves on purpose, for the units tests: it computes forever, grows past its
//! memory limit, crashes halfway through a body and tries to call out.

use std::convert::Infallible;
use std::hint::black_box;

use futures_lite::stream;
use wstd::http::body::Bytes;
use wstd::http::{Body, Client, Error, Method, Request, Response, StatusCode};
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
        (Method::GET, "/fetch") => fetch().await?,
        _ => {
            let response = Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Body::from("not found\n"))?;
            return Ok(response);
        }
    };
    Ok(Response::new(Body::from(content)))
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

/// Tries an outbound request, which the host must refuse.
async fn fetch() -> Result<String, Error> {
    let request = Request::get("https://outbound.invalid/").body(Body::empty())?;
    let answer = match Client::new().send(request).await {
        Ok(_) => "sent\n",
        Err(_) => "refused\n",
    };
    Ok(answer.to_owned())
}
