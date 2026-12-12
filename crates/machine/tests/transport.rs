//! The listener and the gate, over real TLS on loopback: raw routes, and gRPC methods with a
//! stand-in service that counts the calls that reach it.

use std::convert::Infallible;
use std::error::Error;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use big_iron::transport::{
    Access, BoundListener, DEFAULT_MESSAGE_LIMIT, GrpcMethod, Listener, ResponseBody, Route,
    RouteTable, Services,
};
use big_iron_identity::{Authority, Identity, PendingIdentity, Role, SERVER_NAME, join_tls};
use big_iron_proto::connect::bigiron::v1::OperatorService;
use big_iron_proto::generated::bigiron::v1::{
    CommissionRequest, CommissionResponse, DecommissionRequest, DecommissionResponse,
    DeployRequest, DeployResponse, GetStatusRequest, GetStatusResponse, MoveRequest, MoveResponse,
};
use buffa::Message as _;
use connectrpc::{Encodable, RequestContext, Response, ServiceRequest, ServiceResult};
use http_body_util::{BodyExt, Full, LengthLimitError};
use hyper::body::{Body, Bytes, Frame};
use hyper::header::CONTENT_TYPE;
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

const LIMIT: Duration = Duration::from_secs(10);
const SMALL_BODY: usize = 1024;
const GET_STATUS: &str = "/bigiron.v1.OperatorService/GetStatus";
const COMMISSION: &str = "/bigiron.v1.OperatorService/Commission";
const DEPLOY: &str = "/bigiron.v1.OperatorService/Deploy";
const DECOMMISSION: &str = "/bigiron.v1.OperatorService/Decommission";
/// The gRPC status codes the tests expect.
const GRPC_OK: &str = "0";
const GRPC_DEADLINE_EXCEEDED: &str = "4";
const GRPC_RESOURCE_EXHAUSTED: &str = "8";
/// The default time limit of a gRPC call that names none.
const DEFAULT_DEADLINE: Duration = Duration::from_secs(30);

fn issue_identity(authority: &Authority, role: &Role) -> TestResult<Identity> {
    let pending = PendingIdentity::generate()?;
    let issued = authority.issue(&pending.public_key(), role)?;
    let certificate = authority.certificate().clone();
    let fingerprint = certificate.fingerprint();
    Ok(pending.complete(issued, certificate, &fingerprint)?)
}

/// The identities one authority issues for a test: a machine to serve as (node 1), a machine to
/// call as (node 7), and the operator `ada`.
struct Identities {
    authority: Authority,
    server: Identity,
    machine: Identity,
    operator: Identity,
}

impl Identities {
    fn issue() -> TestResult<Identities> {
        let authority = Authority::create()?;
        let server = issue_identity(&authority, &Role::Machine { node: 1 })?;
        let machine = issue_identity(&authority, &Role::Machine { node: 7 })?;
        let operator = issue_identity(
            &authority,
            &Role::Operator {
                name: "ada".to_owned(),
            },
        )?;
        Ok(Identities {
            authority,
            server,
            machine,
            operator,
        })
    }
}

/// Serves `table` as `server` on a loopback port, and returns the address and the listener.
async fn serve(server: &Identity, table: RouteTable) -> TestResult<(SocketAddr, Listener)> {
    let bound = BoundListener::bind("127.0.0.1:0".parse()?).await?;
    let address = bound.address();
    Ok((address, bound.serve(server, table)?))
}

/// A response with `status` and `text`.
fn text(status: StatusCode, text: String) -> hyper::Response<ResponseBody> {
    let body = Full::new(Bytes::from(text))
        .map_err(|never| match never {})
        .boxed_unsync();
    let mut response = hyper::Response::new(body);
    *response.status_mut() = status;
    response
}

/// A route that reads the whole body and answers with how the gate saw the caller, or with 413
/// when the body is over the route's limit.
fn echo_route(path: &str, access: Access) -> Route {
    Route::new(path, access, SMALL_BODY, |caller, request| async move {
        match request.into_body().collect().await {
            Ok(_) => text(StatusCode::OK, format!("{caller:?}")),
            Err(error) if error.is::<LengthLimitError>() => {
                text(StatusCode::PAYLOAD_TOO_LARGE, String::new())
            }

            Err(error) => text(StatusCode::BAD_REQUEST, error.to_string()),
        }
    })
}

/// A fresh HTTP/2 connection made with `tls`.
async fn connect<B>(
    tls: Arc<ClientConfig>,
    address: SocketAddr,
) -> TestResult<hyper::client::conn::http2::SendRequest<B>>
where
    B: Body + Send + Unpin + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let tcp = TcpStream::connect(address).await?;
    let tls = TlsConnector::from(tls)
        .connect(ServerName::try_from(SERVER_NAME)?, tcp)
        .await?;
    let (sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls)).await?;
    tokio::spawn(connection);
    Ok(sender)
}

/// One request to a raw route on a fresh connection made with `tls`. Fails if the connection cannot be made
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
    let Identities {
        authority,
        server,
        machine,
        operator,
    } = Identities::issue()?;
    let stranger_authority = Authority::create()?;
    let stranger = issue_identity(&stranger_authority, &Role::Machine { node: 7 })?;

    let (address, listener) = serve(
        &server,
        RouteTable {
            routes: vec![
                echo_route("/open", Access::Anyone),
                echo_route("/machine", Access::MachineOnly),
                echo_route("/operator", Access::OperatorOnly),
            ],
            services: Services::new(),
        },
    )
    .await?;

    let anonymous = join_tls(&authority.certificate().fingerprint())?;
    let body = b"hello".to_vec();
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

    // The gate's own refusals carry nothing but their status.
    let (status, text) = call(Arc::clone(&anonymous), address, "/machine", body.clone()).await?;
    assert_eq!((status, text.as_str()), (StatusCode::FORBIDDEN, ""));
    let (status, text) = call(Arc::clone(&anonymous), address, "/elsewhere", body.clone()).await?;
    assert_eq!((status, text.as_str()), (StatusCode::NOT_FOUND, ""));

    let (status, text) = call(anonymous, address, "/open", body.clone()).await?;
    assert_eq!((status, text.as_str()), (StatusCode::OK, "Anonymous"));

    let machine_tls = machine.client_tls()?;
    let (status, text) = call(Arc::clone(&machine_tls), address, "/machine", body.clone()).await?;
    assert_eq!(
        (status, text.as_str()),
        (StatusCode::OK, "Machine { node: 7 }")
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
        (StatusCode::OK, "Operator { name: \"ada\" }")
    );
    let (status, _) = call(Arc::clone(&operator_tls), address, "/machine", body.clone()).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // A body over the route's limit fails as the handler reads it.
    let oversized = vec![b'x'; SMALL_BODY * 4];
    let (status, _) = call(machine_tls, address, "/machine", oversized).await?;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

    // A certificate from another authority does not get a connection.
    let refused = call(stranger.client_tls()?, address, "/open", body).await;
    assert!(refused.is_err(), "a stranger connected: {refused:?}");

    listener.stop().await;
    Ok(())
}

/// The most connections from callers without a certificate that the listener serves at once.
const ANONYMOUS_CONNECTIONS: usize = 64;

#[tokio::test(flavor = "multi_thread")]
async fn anonymous_connections_are_capped_and_machines_are_not_counted() -> TestResult {
    let Identities {
        authority,
        server,
        machine,
        ..
    } = Identities::issue()?;

    let (address, listener) = serve(
        &server,
        RouteTable {
            routes: vec![
                echo_route("/open", Access::Anyone),
                echo_route("/machine", Access::MachineOnly),
            ],
            services: Services::new(),
        },
    )
    .await?;
    let anonymous = join_tls(&authority.certificate().fingerprint())?;

    // Each connection is proven live by an answer and then held open.
    let mut held = Vec::new();
    for _ in 0..ANONYMOUS_CONNECTIONS {
        let mut sender = connect::<Full<Bytes>>(Arc::clone(&anonymous), address).await?;
        let request = Request::post(format!("https://{SERVER_NAME}/open"))
            .body(Full::new(Bytes::from_static(b"hello")))?;
        let response = tokio::time::timeout(LIMIT, sender.send_request(request)).await??;
        assert_eq!(response.status(), StatusCode::OK);
        response.into_body().collect().await?;
        held.push(sender);
    }

    let refused = call(Arc::clone(&anonymous), address, "/open", b"hello".to_vec()).await;
    assert!(
        refused.is_err(),
        "an anonymous caller was served past the cap: {refused:?}"
    );

    let (status, _) = call(
        machine.client_tls()?,
        address,
        "/machine",
        b"hello".to_vec(),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);

    // A connection that closes gives its place to the next caller; the server learns of the
    // close a moment later.
    drop(held.pop());
    let deadline = Instant::now() + LIMIT;
    loop {
        match call(Arc::clone(&anonymous), address, "/open", b"hello".to_vec()).await {
            Ok((status, _)) => {
                assert_eq!(status, StatusCode::OK);
                break;
            }

            Err(error) if Instant::now() >= deadline => {
                return Err(format!("no place freed up: {error}").into());
            }

            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }

    drop(held);
    listener.stop().await;
    Ok(())
}

/// A stand-in `OperatorService` that counts the calls that reach it. `GetStatus` answers with how
/// the gate saw the caller, as the leader's name.
struct Counting {
    calls: Arc<AtomicUsize>,
}

impl OperatorService for Counting {
    async fn get_status<'a>(
        &'a self,
        ctx: RequestContext,
        _request: ServiceRequest<'_, GetStatusRequest>,
    ) -> ServiceResult<impl Encodable<GetStatusResponse> + Send + use<'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let caller = ctx.extensions().get::<big_iron::transport::Caller>();
        Response::ok(GetStatusResponse {
            leader: Some(format!("{caller:?}")),
            ..Default::default()
        })
    }

    async fn commission<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, CommissionRequest>,
    ) -> ServiceResult<impl Encodable<CommissionResponse> + Send + use<'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Response::ok(CommissionResponse::default())
    }

    async fn deploy<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, DeployRequest>,
    ) -> ServiceResult<impl Encodable<DeployResponse> + Send + use<'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Response::ok(DeployResponse::default())
    }

    async fn decommission<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, DecommissionRequest>,
    ) -> ServiceResult<impl Encodable<DecommissionResponse> + Send + use<'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Response::ok(DecommissionResponse::default())
    }

    async fn r#move<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, MoveRequest>,
    ) -> ServiceResult<impl Encodable<MoveResponse> + Send + use<'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Response::ok(MoveResponse::default())
    }
}

/// A listener for machine 1 whose only entries are three methods of the counting service, one
/// per kind of access. `Deploy` takes at most `SMALL_BODY` bytes; `Decommission` is not listed.
fn counting_services(calls: &Arc<AtomicUsize>) -> Services {
    let service = Arc::new(Counting {
        calls: Arc::clone(calls),
    });
    Services::new().add(
        service,
        &[
            GrpcMethod::new(GET_STATUS, Access::Anyone, DEFAULT_MESSAGE_LIMIT),
            GrpcMethod::new(COMMISSION, Access::MachineOnly, DEFAULT_MESSAGE_LIMIT),
            GrpcMethod::new(DEPLOY, Access::OperatorOnly, SMALL_BODY),
        ],
    )
}

/// A gRPC answer as it arrives: the HTTP status and the gRPC status, from the headers or the
/// trailers.
#[derive(Debug)]
struct Answer {
    status: StatusCode,
    grpc_status: Option<String>,
}

/// `message` framed as one gRPC message.
fn grpc_frame(message: &[u8]) -> TestResult<Vec<u8>> {
    let mut framed = vec![0];
    framed.extend_from_slice(&u32::try_from(message.len())?.to_be_bytes());
    framed.extend_from_slice(message);
    Ok(framed)
}

/// One request of any shape to `path` on a fresh connection made with `tls`.
async fn raw_call(
    tls: Arc<ClientConfig>,
    address: SocketAddr,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> TestResult<Answer> {
    let exchange = async {
        let mut sender = connect(tls, address).await?;
        let mut request = Request::builder()
            .method(method)
            .uri(format!("https://{SERVER_NAME}{path}"));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }

        let response = sender
            .send_request(request.body(Full::new(Bytes::from(body)))?)
            .await?;
        let (parts, body) = response.into_parts();
        let collected = body.collect().await?;
        let grpc_status = parts
            .headers
            .get("grpc-status")
            .or_else(|| collected.trailers().and_then(|t| t.get("grpc-status")))
            .map(|value| value.to_str().map(str::to_owned))
            .transpose()?;
        Ok::<_, Box<dyn Error>>(Answer {
            status: parts.status,
            grpc_status,
        })
    };
    tokio::time::timeout(LIMIT, exchange).await?
}

/// A plain gRPC call of `path` with `message`.
async fn grpc_call(
    tls: Arc<ClientConfig>,
    address: SocketAddr,
    path: &str,
    message: &[u8],
) -> TestResult<Answer> {
    let headers = [
        ("content-type", "application/grpc+proto"),
        ("te", "trailers"),
    ];
    raw_call(
        tls,
        address,
        Method::POST,
        path,
        &headers,
        grpc_frame(message)?,
    )
    .await
}

/// One caller, one listed method, and whether the gate lets it through.
struct AccessCase {
    caller: &'static str,
    path: &'static str,
    admitted: bool,
}

#[tokio::test(flavor = "multi_thread")]
async fn each_caller_reaches_only_the_methods_its_role_may_call() -> TestResult {
    let Identities {
        authority,
        server,
        machine,
        operator,
    } = Identities::issue()?;
    let calls = Arc::new(AtomicUsize::new(0));
    let (address, listener) = serve(
        &server,
        RouteTable {
            routes: Vec::new(),
            services: counting_services(&calls),
        },
    )
    .await?;

    let tls_of = |caller: &str| -> TestResult<Arc<ClientConfig>> {
        match caller {
            "anonymous" => Ok(join_tls(&authority.certificate().fingerprint())?),
            "machine" => Ok(machine.client_tls()?),
            _ => Ok(operator.client_tls()?),
        }
    };
    let cases = [
        ("anonymous", GET_STATUS, true),
        ("anonymous", COMMISSION, false),
        ("anonymous", DEPLOY, false),
        ("machine", GET_STATUS, true),
        ("machine", COMMISSION, true),
        ("machine", DEPLOY, false),
        ("operator", GET_STATUS, true),
        ("operator", COMMISSION, false),
        ("operator", DEPLOY, true),
    ]
    .map(|(caller, path, admitted)| AccessCase {
        caller,
        path,
        admitted,
    });
    for case in cases {
        let before = calls.load(Ordering::SeqCst);
        let answer = grpc_call(tls_of(case.caller)?, address, case.path, &[]).await?;
        let reached = calls.load(Ordering::SeqCst) - before;
        if case.admitted {
            assert_eq!(
                (answer.status, answer.grpc_status.as_deref(), reached),
                (StatusCode::OK, Some(GRPC_OK), 1),
                "{} on {}",
                case.caller,
                case.path
            );
        } else {
            assert_eq!(
                (answer.status, answer.grpc_status, reached),
                (StatusCode::FORBIDDEN, None, 0),
                "{} on {}",
                case.caller,
                case.path
            );
        }
    }

    listener.stop().await;
    Ok(())
}

/// A request shape the gate refuses before any handler runs, and the status it refuses it with.
struct Refused {
    label: &'static str,
    method: Method,
    path: &'static str,
    headers: &'static [(&'static str, &'static str)],
    status: StatusCode,
}

#[tokio::test(flavor = "multi_thread")]
async fn the_gate_refuses_every_other_shape_of_call_itself() -> TestResult {
    let Identities {
        server, machine, ..
    } = Identities::issue()?;
    let calls = Arc::new(AtomicUsize::new(0));
    let (address, listener) = serve(
        &server,
        RouteTable {
            routes: Vec::new(),
            services: counting_services(&calls),
        },
    )
    .await?;

    const GRPC: &[(&str, &str)] = &[("content-type", "application/grpc+proto")];
    let cases = [
        Refused {
            label: "an unlisted method under a listed service",
            method: Method::POST,
            path: DECOMMISSION,
            headers: GRPC,
            status: StatusCode::NOT_FOUND,
        },
        Refused {
            label: "a listed path with a query string",
            method: Method::POST,
            path: "/bigiron.v1.OperatorService/Commission?connect=v1",
            headers: GRPC,
            status: StatusCode::NOT_FOUND,
        },
        Refused {
            label: "GET",
            method: Method::GET,
            path: COMMISSION,
            headers: GRPC,
            status: StatusCode::METHOD_NOT_ALLOWED,
        },
        Refused {
            label: "Connect's protobuf",
            method: Method::POST,
            path: COMMISSION,
            headers: &[("content-type", "application/proto")],
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
        },
        Refused {
            label: "JSON",
            method: Method::POST,
            path: COMMISSION,
            headers: &[("content-type", "application/json")],
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
        },
        Refused {
            label: "Connect streaming",
            method: Method::POST,
            path: COMMISSION,
            headers: &[("content-type", "application/connect+proto")],
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
        },
        Refused {
            label: "gRPC-Web",
            method: Method::POST,
            path: COMMISSION,
            headers: &[("content-type", "application/grpc-web")],
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
        },
        Refused {
            label: "a compressed gRPC message",
            method: Method::POST,
            path: COMMISSION,
            headers: &[
                ("content-type", "application/grpc+proto"),
                ("grpc-encoding", "gzip"),
            ],
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
        },
    ];
    for case in cases {
        let answer = raw_call(
            machine.client_tls()?,
            address,
            case.method,
            case.path,
            case.headers,
            grpc_frame(&[])?,
        )
        .await?;
        assert_eq!(answer.status, case.status, "{}", case.label);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "{} reached the handler",
            case.label
        );
    }

    // The same call in plain gRPC gets in.
    let answer = grpc_call(machine.client_tls()?, address, COMMISSION, &[]).await?;
    assert_eq!(answer.grpc_status.as_deref(), Some(GRPC_OK));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    listener.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_over_its_method_limit_is_refused() -> TestResult {
    let Identities {
        server, operator, ..
    } = Identities::issue()?;
    let calls = Arc::new(AtomicUsize::new(0));
    let (address, listener) = serve(
        &server,
        RouteTable {
            routes: Vec::new(),
            services: counting_services(&calls),
        },
    )
    .await?;

    let fits = DeployRequest {
        component: vec![7; SMALL_BODY / 2],
        ..Default::default()
    };
    let answer = grpc_call(
        operator.client_tls()?,
        address,
        DEPLOY,
        &fits.encode_to_vec(),
    )
    .await?;
    assert_eq!(answer.grpc_status.as_deref(), Some(GRPC_OK));

    let over = DeployRequest {
        component: vec![7; SMALL_BODY * 2],
        ..Default::default()
    };
    let answer = grpc_call(
        operator.client_tls()?,
        address,
        DEPLOY,
        &over.encode_to_vec(),
    )
    .await?;
    assert_eq!(
        answer.grpc_status.as_deref(),
        Some(GRPC_RESOURCE_EXHAUSTED),
        "{answer:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    listener.stop().await;
    Ok(())
}

/// A request body that sends the start of a gRPC frame and then nothing more, without ending.
struct Stalled {
    sent: bool,
}

impl Body for Stalled {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        if self.sent {
            return Poll::Pending;
        }

        self.sent = true;
        Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(&[0, 0, 0, 0, 16])))))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caller_that_stalls_is_cut_off_by_the_default_deadline() -> TestResult {
    let Identities {
        authority, server, ..
    } = Identities::issue()?;
    let calls = Arc::new(AtomicUsize::new(0));
    let (address, listener) = serve(
        &server,
        RouteTable {
            routes: Vec::new(),
            services: counting_services(&calls),
        },
    )
    .await?;

    // Anonymous, on the method anyone may call, with no time limit of its own.
    let anonymous = join_tls(&authority.certificate().fingerprint())?;
    let mut sender = connect::<Stalled>(anonymous, address).await?;
    let request = Request::post(format!("https://{SERVER_NAME}{GET_STATUS}"))
        .header(CONTENT_TYPE, "application/grpc+proto")
        .header("te", "trailers")
        .body(Stalled { sent: false })?;
    let started = Instant::now();
    let response =
        tokio::time::timeout(DEFAULT_DEADLINE + LIMIT, sender.send_request(request)).await??;
    let elapsed = started.elapsed();
    let grpc_status = response
        .headers()
        .get("grpc-status")
        .map(|value| value.to_str().map(str::to_owned))
        .transpose()?;
    assert_eq!(grpc_status.as_deref(), Some(GRPC_DEADLINE_EXCEEDED));
    assert!(
        elapsed >= DEFAULT_DEADLINE - Duration::from_secs(1),
        "{elapsed:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    listener.stop().await;
    Ok(())
}
