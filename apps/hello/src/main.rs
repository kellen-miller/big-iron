//! The demo app the acceptance test deploys: a `wasi:http` handler built for `wasm32-wasip2`.

use wstd::http::{Body, Error, Method, Request, Response, StatusCode};

/// Answers `GET /` with a greeting, `GET /echo?<query>` with the query string, and anything else
/// with 404.
#[wstd::http_server]
async fn main(request: Request<Body>) -> Result<Response<Body>, Error> {
    let uri = request.uri();
    let (status, content) = match (request.method(), uri.path()) {
        (&Method::GET, "/") => (StatusCode::OK, "hello from big iron\n"),
        (&Method::GET, "/echo") => (StatusCode::OK, uri.query().unwrap_or("")),
        _ => (StatusCode::NOT_FOUND, "not found\n"),
    };
    let response = Response::builder()
        .status(status)
        .header("content-type", "text/plain")
        .body(Body::from(content))?;
    Ok(response)
}
