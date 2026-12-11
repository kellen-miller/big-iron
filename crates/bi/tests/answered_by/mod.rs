//! Which machine's unit answered a request to an app.

use hyper::Response;
use hyper::body::Incoming;

use crate::formation::TestResult;

/// The header that names the machine whose unit answered.
const MACHINE_HEADER: &str = "x-big-iron-machine";

/// The machine whose unit answered, when the response names one.
pub(crate) fn machine(response: &Response<Incoming>) -> TestResult<Option<String>> {
    match response.headers().get(MACHINE_HEADER) {
        Some(value) => Ok(Some(value.to_str()?.to_owned())),
        None => Ok(None),
    }
}
