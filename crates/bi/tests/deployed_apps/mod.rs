//! What the tests of machines that stop or are cut off share about three machines running apps:
//! deploying the demo app, reading where the status places things, and one plain HTTP/1.1 request
//! to an app's port.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::time::Duration;

use bi::Operator;
use big_iron_mainframe::api::MainframeStatus;
use big_iron_mainframe::{MachineStatus, NodeId};
use http_body_util::Empty;
use hyper::body::{Bytes, Incoming};
use hyper::header::HOST;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;

use crate::formation::{TestResult, free_port, hello_component, wait_status};

/// The longest one request may take, from connecting to the end of the body.
pub(crate) const REQUEST_LIMIT: Duration = Duration::from_secs(10);
/// The header that names the machine whose unit answered.
const MACHINE_HEADER: &str = "x-big-iron-machine";

/// Deploys the demo app as each of `apps`, one after another, on free ports. Returns their ports
/// once every app is placed, or after `limit`, which is an error.
pub(crate) async fn deploy_hello(
    operator: &Operator,
    limit: Duration,
    apps: &[&str],
) -> TestResult<Vec<u16>> {
    let hello = std::fs::read(hello_component()?)?;
    let mut ports = Vec::new();
    for app in apps {
        let port = free_port()?;
        operator.deploy(app, port, hello.clone()).await?;
        ports.push(port);
    }

    wait_status(operator, limit, "every app placed", |status| {
        apps.iter().all(|app| placement(status, app).is_some())
    })
    .await?;
    Ok(ports)
}

/// The machine the status places `app` on.
pub(crate) fn placement(status: &MainframeStatus, app: &str) -> Option<String> {
    status
        .status
        .apps
        .iter()
        .find(|line| line.name.as_str() == app)
        .and_then(|line| line.placed_on.clone())
}

/// The status of the machine `name`.
pub(crate) fn status_of(status: &MainframeStatus, name: &str) -> Option<MachineStatus> {
    status
        .status
        .machines
        .iter()
        .find(|line| line.name == name)
        .map(|line| line.status)
}

/// The voters, as a set.
pub(crate) fn voters(status: &MainframeStatus) -> BTreeSet<NodeId> {
    status.status.voters.iter().copied().collect()
}

/// `GET /` on the app port at `address`, on a fresh HTTP/1.1 connection, once its status and
/// headers have arrived.
pub(crate) async fn get_response(address: SocketAddr) -> TestResult<Response<Incoming>> {
    let tcp = TcpStream::connect(address).await?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tcp)).await?;
    // Drives the connection until the answer is read and the sender is dropped.
    tokio::spawn(connection);
    let request = Request::get("/")
        .header(HOST, "app.test")
        .body(Empty::<Bytes>::new())?;
    Ok(tokio::time::timeout(REQUEST_LIMIT, sender.send_request(request)).await??)
}

/// The machine whose unit answered, when the response names one.
pub(crate) fn answering_machine(response: &Response<Incoming>) -> TestResult<Option<String>> {
    match response.headers().get(MACHINE_HEADER) {
        Some(value) => Ok(Some(value.to_str()?.to_owned())),
        None => Ok(None),
    }
}
