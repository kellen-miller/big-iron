//! An app's answer to a plain HTTP/1.1 request, as the tests of apps read it: the status, the
//! machine whose unit answered, whether it asks for a retry, and the body.

use std::time::Duration;

use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::header::RETRY_AFTER;
use hyper::{Response, StatusCode};

use crate::answered_by;
use crate::formation::TestResult;

/// An app's answer, read whole.
#[derive(Debug)]
pub(crate) struct Reply {
    pub(crate) status: StatusCode,
    /// The `x-big-iron-machine` header.
    pub(crate) machine: Option<String>,
    /// Whether it says `retry-after: 1`.
    pub(crate) retry_after: bool,
    pub(crate) body: String,
}

impl Reply {
    /// Reads the rest of `response`, its body within `limit`.
    pub(crate) async fn read(response: Response<Incoming>, limit: Duration) -> TestResult<Reply> {
        let status = response.status();
        let machine = answered_by::machine(&response)?;
        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .is_some_and(|value| value == "1");
        let body = tokio::time::timeout(limit, response.into_body().collect())
            .await??
            .to_bytes();
        Ok(Reply {
            status,
            machine,
            retry_after,
            body: String::from_utf8(body.to_vec())?,
        })
    }
}
