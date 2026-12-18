//! The demo app that calls another: a `wasi:http` handler built for `wasm32-wasip3`. It calls
//! apps by name, with an ordinary HTTP request to `http://<app>.internal/`, and Big Iron delivers
//! it to wherever that app's unit runs.

use wstd::http::{Body, Client, Error, ErrorCode, Request, Response, StatusCode};
use wstd::task;
use wstd::time::Duration;

/// Answers every request by what a call answered:
///
/// - `GET /` calls the counter and answers `front saw counter=<n>`.
/// - `GET /loop` calls its own `/loop`, which calls it again, until a call is refused for going
///   too deep, and answers with what it got.
/// - `GET /self` calls its own `/slow` and answers with the status it got.
/// - `GET /slow` answers after 200 ms.
/// - `GET /outside` calls a host on the internet, which is refused, and answers with the error.
#[wstd::http_server]
async fn main(request: Request<Body>) -> Result<Response<Body>, Error> {
    let (status, content) = match request.uri().path() {
        "/" => match call("http://counter.internal/").await {
            Ok((status, content)) => (status, format!("front saw {content}")),
            Err(error) => failed(&error),
        },
        "/loop" => relayed(call("http://front.internal/loop").await),
        "/self" => match call("http://front.internal/slow").await {
            Ok((status, _)) => (StatusCode::OK, format!("status={}\n", status.as_u16())),
            Err(error) => failed(&error),
        },
        "/slow" => {
            task::sleep(Duration::from_millis(200)).await;
            (StatusCode::OK, "slow\n".to_owned())
        }
        "/outside" => relayed(call("http://example.com/").await),
        _ => (StatusCode::NOT_FOUND, "not found\n".to_owned()),
    };
    let response = Response::builder()
        .status(status)
        .header("content-type", "text/plain")
        .body(Body::from(content))?;
    Ok(response)
}

/// `GET url`, and the status and body of its answer.
async fn call(url: &str) -> Result<(StatusCode, String), Error> {
    let request = Request::get(url).body(Body::empty())?;
    let response = Client::new().send(request).await?;
    let status = response.status();
    let mut body = response.into_body();
    let content = String::from_utf8_lossy(body.contents().await?).into_owned();
    Ok((status, content))
}

/// The status and body a call got, or 502 with its error.
fn relayed(answer: Result<(StatusCode, String), Error>) -> (StatusCode, String) {
    match answer {
        Ok(got) => got,
        Err(error) => failed(&error),
    }
}

/// 502 with the error a call ended with: the `wasi:http` error code the host gave, if it gave one.
fn failed(error: &Error) -> (StatusCode, String) {
    let reason = match error.downcast_ref::<ErrorCode>() {
        Some(code) => format!("{code:?}"),
        None => error.to_string(),
    };
    (
        StatusCode::BAD_GATEWAY,
        format!("front could not call: {reason}\n"),
    )
}
