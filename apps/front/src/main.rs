//! The demo app that calls another: a `wasi:http` handler built for `wasm32-wasip3`. It calls
//! apps by name, with an ordinary HTTP request to `http://<app>.internal/`, and Big Iron delivers
//! it to wherever that app's unit runs.

use wstd::http::{Body, Client, Error, ErrorCode, HeaderValue, Request, Response, StatusCode};
use wstd::task;
use wstd::time::Duration;

/// The header that carries padding, to show how large a header can be on the way.
const PAD: &str = "x-pad";
/// How many calls deep a request is, which Big Iron sets on a call.
const HOPS: &str = "x-big-iron-hops";

/// Answers every request by what a call answered:
///
/// - `GET /` calls the counter and answers `front saw counter=<n>`.
/// - `GET /call/<app>/<path>` calls `<path>` of that app, with the query and the `x-pad` header
///   it has, and answers with the status, body and `x-pad` header it got. The path may name
///   another call, so `/call/b/call/a/seen` is a chain that goes from here to `b`, to `a`, and
///   ends at `a`'s `/seen`. A call that is refused ends the chain with 502 and the error.
/// - `GET /seen` answers how many calls deep it is and how long its `x-pad` header is, such as
///   `hops=3 pad=20480`. `?pad=<n>` has it answer with an `x-pad` header of n bytes.
/// - `GET /self` calls its own `/slow` and answers with the status it got.
/// - `GET /slow` answers after 200 ms.
/// - `GET /outside` calls a host on the internet, which is refused, and answers with the error.
#[wstd::http_server]
async fn main(request: Request<Body>) -> Result<Response<Body>, Error> {
    let path = request.uri().path();
    let (status, content) = match path {
        "/" => {
            let (status, content, _) = call("http://counter.internal/", None).await;
            (status, format!("front saw {content}"))
        }
        "/seen" => return seen(&request),
        "/self" => {
            let (status, _, _) = call("http://front.internal/slow", None).await;
            (StatusCode::OK, format!("status={}\n", status.as_u16()))
        }
        "/slow" => {
            task::sleep(Duration::from_millis(200)).await;
            (StatusCode::OK, "slow\n".to_owned())
        }
        "/outside" => {
            let (status, content, _) = call("http://example.com/", None).await;
            (status, content)
        }
        _ => {
            return match path.strip_prefix("/call/") {
                Some(target) => relayed(&request, target).await,
                None => answer(StatusCode::NOT_FOUND, "not found\n".to_owned(), None),
            };
        }
    };
    answer(status, content, None)
}

/// `/call/<app>/<path>`: the call to `<path>` of the app, as [`main`] says, and its answer.
async fn relayed(request: &Request<Body>, target: &str) -> Result<Response<Body>, Error> {
    let Some((app, path)) = target.split_once('/') else {
        return answer(StatusCode::NOT_FOUND, "not found\n".to_owned(), None);
    };
    let query = request
        .uri()
        .query()
        .map_or_else(String::new, |query| format!("?{query}"));
    let pad = request.headers().get(PAD).cloned();
    let (status, content, pad) = call(&format!("http://{app}.internal/{path}{query}"), pad).await;
    answer(status, content, pad)
}

/// `/seen`: how many calls deep the request is and how long its padding is, with padding of its
/// own when the query asks.
fn seen(request: &Request<Body>) -> Result<Response<Body>, Error> {
    let hops = request
        .headers()
        .get(HOPS)
        .and_then(|hops| hops.to_str().ok())
        .unwrap_or("0");
    let pad = request.headers().get(PAD).map_or(0, HeaderValue::len);
    let asked = request
        .uri()
        .query()
        .and_then(|query| query.strip_prefix("pad="))
        .and_then(|bytes| bytes.parse().ok())
        .map(|bytes: usize| HeaderValue::from_str(&"x".repeat(bytes)))
        .transpose()?;
    answer(StatusCode::OK, format!("hops={hops} pad={pad}\n"), asked)
}

/// A plain text answer with `status`, and the `x-pad` header `pad`, if there is one.
fn answer(
    status: StatusCode,
    content: String,
    pad: Option<HeaderValue>,
) -> Result<Response<Body>, Error> {
    let mut response = Response::builder()
        .status(status)
        .header("content-type", "text/plain");
    if let Some(pad) = pad {
        response = response.header(PAD, pad);
    }

    Ok(response.body(Body::from(content))?)
}

/// What a call answered: its status, body and `x-pad` header.
type Answered = (StatusCode, String, Option<HeaderValue>);

/// `GET url`, with the `x-pad` header `pad` if there is one, and what it answered, or 502 and
/// the error it ended with.
async fn call(url: &str, pad: Option<HeaderValue>) -> Answered {
    match exchange(url, pad).await {
        Ok(answered) => answered,
        Err(error) => {
            let (status, content) = failed(&error);
            (status, content, None)
        }
    }
}

/// The call [`call`] makes.
async fn exchange(url: &str, pad: Option<HeaderValue>) -> Result<Answered, Error> {
    let mut request = Request::get(url);
    if let Some(pad) = pad {
        request = request.header(PAD, pad);
    }

    let response = Client::new().send(request.body(Body::empty())?).await?;
    let status = response.status();
    let pad = response.headers().get(PAD).cloned();
    let mut body = response.into_body();
    let content = String::from_utf8_lossy(body.contents().await?).into_owned();
    Ok((status, content, pad))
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
