//! The listener, the gate and the peer client, over real TLS on loopback.

use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use big_iron::transport::{
    Access, BoundListener, Caller, Listener, Peer, Peers, Route, TransportError, json_response,
    read_json,
};
use big_iron_identity::{Authority, Identity, PendingIdentity, Role, SERVER_NAME, join_tls};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::client::conn::http2::SendRequest;
use hyper::{Request, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

const LIMIT: Duration = Duration::from_secs(10);
const SMALL_BODY: usize = 1024;

fn issue_identity(authority: &Authority, role: &Role) -> TestResult<Identity> {
    let pending = PendingIdentity::generate()?;
    let issued = authority.issue(&pending.public_key(), role)?;
    let certificate = authority.certificate().clone();
    let fingerprint = certificate.fingerprint();
    Ok(pending.complete(issued, certificate, &fingerprint)?)
}

/// A route that reads a JSON body and answers with how the gate saw the caller.
fn echo_route(path: &str, access: Access) -> Route {
    Route::new(path, access, SMALL_BODY, |caller, request| async move {
        let _body: serde_json::Value = match read_json(request).await {
            Ok(body) => body,
            Err(refused) => return refused,
        };
        json_response(StatusCode::OK, &format!("{caller:?}"))
    })
}

/// A fresh HTTP/2 connection made with `tls`.
async fn connect(
    tls: Arc<ClientConfig>,
    address: SocketAddr,
) -> TestResult<SendRequest<Full<Bytes>>> {
    let tcp = TcpStream::connect(address).await?;
    let tls = TlsConnector::from(tls)
        .connect(ServerName::try_from(SERVER_NAME)?, tcp)
        .await?;
    let (sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls)).await?;
    tokio::spawn(connection);
    Ok(sender)
}

/// One request on a fresh connection made with `tls`. Fails if the connection cannot be made
/// or the server drops it.
async fn call(
    tls: Arc<ClientConfig>,
    address: SocketAddr,
    path: &str,
    body: Vec<u8>,
) -> TestResult<(StatusCode, String)> {
    let exchange = async {
        let mut sender = connect(tls, address).await?;
        let request = Request::post(format!("https://{SERVER_NAME}{path}"))
            .body(Full::new(Bytes::from(body)))?;
        let response = sender.send_request(request).await?;
        let status = response.status();
        let bytes = response.into_body().collect().await?.to_bytes();
        Ok::<_, Box<dyn Error>>((status, String::from_utf8(bytes.to_vec())?))
    };
    tokio::time::timeout(LIMIT, exchange).await?
}

#[tokio::test(flavor = "multi_thread")]
async fn the_gate_admits_each_caller_only_to_its_routes() -> TestResult {
    let authority = Authority::create()?;
    let server = issue_identity(&authority, &Role::Machine { node: 1 })?;
    let machine = issue_identity(&authority, &Role::Machine { node: 7 })?;
    let operator = issue_identity(
        &authority,
        &Role::Operator {
            name: "ada".to_owned(),
        },
    )?;
    let stranger_authority = Authority::create()?;
    let stranger = issue_identity(&stranger_authority, &Role::Machine { node: 7 })?;

    let bound = BoundListener::bind("127.0.0.1:0".parse()?).await?;
    let address = bound.address();
    let listener = bound.serve(
        &server,
        vec![
            echo_route("/open", Access::Anyone),
            echo_route("/machine", Access::MachineOnly),
            echo_route("/operator", Access::OperatorOnly),
        ],
    )?;

    let anonymous = join_tls(&authority.certificate().fingerprint())?;
    let body = b"{}".to_vec();
    let expected = [
        (&anonymous, "/open", StatusCode::OK),
        (&anonymous, "/machine", StatusCode::FORBIDDEN),
        (&anonymous, "/operator", StatusCode::FORBIDDEN),
        (&anonymous, "/elsewhere", StatusCode::NOT_FOUND),
    ];
    for (tls, path, status) in expected {
        let (answered, text) = call(Arc::clone(tls), address, path, body.clone()).await?;
        assert_eq!(answered, status, "anonymous on {path}: {text}");
    }

    let (status, text) = call(anonymous, address, "/open", body.clone()).await?;
    assert_eq!((status, text.as_str()), (StatusCode::OK, "\"Anonymous\""));

    let machine_tls = machine.client_tls()?;
    let (status, text) = call(Arc::clone(&machine_tls), address, "/machine", body.clone()).await?;
    assert_eq!(
        (status, text.as_str()),
        (StatusCode::OK, "\"Machine { node: 7 }\"")
    );
    let (status, _) = call(Arc::clone(&machine_tls), address, "/operator", body.clone()).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(Arc::clone(&machine_tls), address, "/nothing", body.clone()).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let operator_tls = operator.client_tls()?;
    let (status, text) = call(
        Arc::clone(&operator_tls),
        address,
        "/operator",
        body.clone(),
    )
    .await?;
    assert_eq!(
        (status, text.as_str()),
        (StatusCode::OK, "\"Operator { name: \\\"ada\\\" }\"")
    );
    let (status, _) = call(Arc::clone(&operator_tls), address, "/machine", body.clone()).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // A body over the route's limit, and a body that is not JSON.
    let oversized = format!("\"{}\"", "x".repeat(SMALL_BODY * 4)).into_bytes();
    let (status, _) = call(Arc::clone(&machine_tls), address, "/machine", oversized).await?;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    let (status, _) = call(machine_tls, address, "/machine", b"not json".to_vec()).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // A certificate from another authority does not get a connection.
    let refused = call(stranger.client_tls()?, address, "/open", body).await;
    assert!(refused.is_err(), "a stranger connected: {refused:?}");

    listener.stop().await;
    Ok(())
}

/// A listener for `node` whose one route counts its calls.
async fn counting_listener(
    authority: &Authority,
    node: u64,
    calls: &Arc<AtomicUsize>,
) -> TestResult<Listener> {
    let identity = issue_identity(authority, &Role::Machine { node })?;
    let bound = BoundListener::bind("127.0.0.1:0".parse()?).await?;
    let calls = Arc::clone(calls);
    let route = Route::new(
        "/ping",
        Access::MachineOnly,
        SMALL_BODY,
        move |caller, request| {
            calls.fetch_add(1, Ordering::SeqCst);
            async move {
                let _body: serde_json::Value = match read_json(request).await {
                    Ok(body) => body,
                    Err(refused) => return refused,
                };
                let node = match caller {
                    Caller::Machine { node } => node,
                    _ => 0,
                };
                json_response(StatusCode::OK, &node)
            }
        },
    );
    Ok(bound.serve(&identity, vec![route])?)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_reaches_only_the_machine_it_names() -> TestResult {
    let authority = Authority::create()?;
    let first_calls = Arc::new(AtomicUsize::new(0));
    let second_calls = Arc::new(AtomicUsize::new(0));
    let first = counting_listener(&authority, 1, &first_calls).await?;
    let second = counting_listener(&authority, 2, &second_calls).await?;
    let peers = Peers::new(&issue_identity(&authority, &Role::Machine { node: 3 })?)?;

    let misdirected = Peer {
        node: 2,
        address: first.address(),
    };
    let result = peers
        .post::<_, u64>(&misdirected, "/ping", &(), LIMIT)
        .await;
    assert!(
        matches!(
            result,
            Err(TransportError::WrongMachine {
                expected: 2,
                found: Some(Role::Machine { node: 1 }),
                ..
            })
        ),
        "{result:?}"
    );
    assert_eq!(first_calls.load(Ordering::SeqCst), 0);
    assert_eq!(second_calls.load(Ordering::SeqCst), 0);

    let right = Peer {
        node: 1,
        address: first.address(),
    };
    let caller: u64 = peers.post(&right, "/ping", &(), LIMIT).await?;
    assert_eq!(caller, 3);
    assert_eq!(first_calls.load(Ordering::SeqCst), 1);

    // The same connection serves the next call.
    let caller: u64 = peers.post(&right, "/ping", &(), LIMIT).await?;
    assert_eq!(caller, 3);

    // A refusal comes back with its status and message.
    let refused = peers.post::<_, u64>(&right, "/missing", &(), LIMIT).await;
    assert!(
        matches!(&refused, Err(TransportError::Refused { status, .. }) if *status == StatusCode::NOT_FOUND),
        "{refused:?}"
    );

    first.stop().await;
    second.stop().await;

    // Nothing answers on a stopped listener.
    let gone = peers.post::<_, u64>(&right, "/ping", &(), LIMIT).await;
    assert!(
        matches!(gone, Err(TransportError::Unreachable { .. })),
        "{gone:?}"
    );
    Ok(())
}
