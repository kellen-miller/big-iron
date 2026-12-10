//! The one listener every machine serves on, the gate that decides who may call what, and the
//! client a machine uses to call another machine.
//!
//! Everything travels over TLS 1.3 and HTTP/2 with the settings from `big_iron_identity`. The
//! route table has two kinds of entries. A raw [`Route`] names a path, who may call it, how large
//! a body it accepts and which handler serves it; its requests and answers are JSON, or pass
//! through as they are for app requests one machine forwards to another with
//! [`Peers::forward`]. A [`GrpcMethod`] names the full path of a gRPC method of a service in
//! [`Services`], who may call it and how large a message it accepts. [`gate`] is the only place
//! that applies either.

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use big_iron_identity::{Identity, IdentityError, Role, SERVER_NAME, peer_role};
use big_iron_mainframe::NodeId;
use big_iron_proto::connect::bigiron::v1::ConsensusServiceClient;
use connectrpc::client::{ClientConfig, Http2Connection, SharedHttp2Connection};
use connectrpc::{ConnectRpcService, DeadlinePolicy, Limits, Protocol, Router, ServiceRegister};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http2::SendRequest;
use hyper::header::{
    CONNECTION, CONTENT_TYPE, HeaderName, TE, TRAILER, TRANSFER_ENCODING, UPGRADE,
};
use hyper::http::{HeaderMap, Uri};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tower::Service as _;

/// How long a client has to finish the TLS handshake after it connects, and how long this machine
/// waits for another to finish it.
const HANDSHAKE_LIMIT: Duration = Duration::from_secs(10);
/// How often a client checks an idle connection to another machine, and how long it waits for
/// the answer before it treats the connection as broken.
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(5);
const KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the listener pauses after a failed accept, such as when it is out of file handles.
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);
/// Every path under this prefix is a gRPC method, and only a listed one is reachable.
const GRPC_PREFIX: &str = "/bigiron.v1.";
/// The bytes gRPC puts before each message: a compression flag and a 4-byte length.
const GRPC_FRAME_PREFIX: usize = 5;
/// The time a gRPC call may take when the caller sends no time limit, which bounds a caller that
/// sends its headers and then stalls; and the most a caller may ask for. Both cover receiving the
/// request as well as handling it.
const DEFAULT_DEADLINE: Duration = Duration::from_secs(30);
const MAX_DEADLINE: Duration = Duration::from_secs(120);
/// How many calls to one machine may wait at once while its gRPC connection is being opened.
const CALLS_WAITING: usize = 64;

/// The message limit of every gRPC method that does not need more: 64 KiB.
pub const DEFAULT_MESSAGE_LIMIT: usize = 64 * 1024;

/// Who is calling, as the gate read it from the client's certificate. A gRPC handler finds it in
/// the request's extensions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Caller {
    /// No certificate, or one that names no machine or operator.
    Anonymous,
    Machine {
        node: u64,
    },
    Operator {
        name: String,
    },
}

/// Who may call a route or a gRPC method.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Anyone,
    MachineOnly,
    OperatorOnly,
}

impl Access {
    fn admits(self, caller: &Caller) -> bool {
        match self {
            Access::Anyone => true,
            Access::MachineOnly => matches!(caller, Caller::Machine { .. }),
            Access::OperatorOnly => matches!(caller, Caller::Operator { .. }),
        }
    }
}

/// A request body as a handler receives it: not read yet, and failing once more than the route's
/// limit has been read.
pub type RequestBody = Limited<Incoming>;

/// The error type of a response body.
pub type BodyError = Box<dyn std::error::Error + Send + Sync>;

/// A response body: a JSON document, a gRPC answer, or a stream a route passes through, such as a
/// unit's answer.
pub type ResponseBody = UnsyncBoxBody<Bytes, BodyError>;

/// A request body sent to another machine: a request passed through as it arrives.
type OutgoingBody = UnsyncBoxBody<Bytes, BodyError>;

type HandlerFuture = Pin<Box<dyn Future<Output = Response<ResponseBody>> + Send>>;
type Handler = Box<dyn Fn(Caller, Request<RequestBody>) -> HandlerFuture + Send + Sync>;

/// One raw entry of the route table.
pub struct Route {
    prefix: String,
    access: Access,
    limit: usize,
    handler: Handler,
}

impl Route {
    /// A route for `prefix`: the exact path, or every path below it when `prefix` ends with `/`.
    /// The gate admits only callers that satisfy `access`, and lets the handler read at most
    /// `limit` bytes of the body.
    pub fn new<F, Fut>(prefix: &str, access: Access, limit: usize, handler: F) -> Route
    where
        F: Fn(Caller, Request<RequestBody>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response<ResponseBody>> + Send + 'static,
    {
        Route {
            prefix: prefix.to_owned(),
            access,
            limit,
            handler: Box::new(move |caller, request| Box::pin(handler(caller, request))),
        }
    }

    #[must_use]
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    #[must_use]
    pub fn access(&self) -> Access {
        self.access
    }

    #[must_use]
    pub fn limit(&self) -> usize {
        self.limit
    }

    fn matches(&self, path: &str) -> bool {
        path == self.prefix || (self.prefix.ends_with('/') && path.starts_with(&self.prefix))
    }
}

/// The raw routes of the table. A path no entry matches is refused with 404.
pub type Routes = Vec<Route>;

/// One gRPC entry of the route table: a method's full path, such as
/// `/bigiron.v1.ConsensusService/Vote`, who may call it, and the largest message it accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GrpcMethod {
    path: &'static str,
    access: Access,
    limit: usize,
}

impl GrpcMethod {
    #[must_use]
    pub const fn new(path: &'static str, access: Access, limit: usize) -> GrpcMethod {
        GrpcMethod {
            path,
            access,
            limit,
        }
    }

    #[must_use]
    pub fn path(&self) -> &'static str {
        self.path
    }

    #[must_use]
    pub fn access(&self) -> Access {
        self.access
    }

    #[must_use]
    pub fn limit(&self) -> usize {
        self.limit
    }
}

/// The gRPC services a listener serves, and the methods of theirs the gate lists. A method a
/// service has but the list does not name is refused with 404 like any unknown path.
pub struct Services {
    router: Router,
    methods: Vec<GrpcMethod>,
}

impl Services {
    /// No services.
    #[must_use]
    pub fn new() -> Services {
        Services {
            router: Router::new(),
            methods: Vec::new(),
        }
    }

    /// Adds `service`, generated from `proto/`, and lists `methods` of it.
    #[must_use]
    pub fn add<S: ?Sized, Marker>(self, service: Arc<S>, methods: &[GrpcMethod]) -> Services
    where
        Arc<S>: ServiceRegister<Marker>,
    {
        let mut listed = self.methods;
        listed.extend_from_slice(methods);
        Services {
            router: self.router.add_service(service),
            methods: listed,
        }
    }

    /// The methods the gate lets through.
    #[must_use]
    pub fn methods(&self) -> &[GrpcMethod] {
        &self.methods
    }
}

impl Default for Services {
    fn default() -> Services {
        Services::new()
    }
}

/// Everything a listener serves: raw routes, and gRPC services with their listed methods.
pub struct RouteTable {
    pub routes: Routes,
    pub services: Services,
}

/// A table of raw routes only.
impl From<Routes> for RouteTable {
    fn from(routes: Routes) -> RouteTable {
        RouteTable {
            routes,
            services: Services::new(),
        }
    }
}

/// Why a transport operation failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TransportError {
    #[error("bind {address}: {source}")]
    Bind {
        address: SocketAddr,
        source: io::Error,
    },
    #[error("TLS settings: {0}")]
    Tls(#[from] IdentityError),
    /// The call could not connect, the connection broke, or no answer came in time.
    #[error("node {node} at {address} could not be reached: {reason}")]
    Unreachable {
        node: NodeId,
        address: SocketAddr,
        reason: String,
    },
    /// Another machine, or none of this mainframe's machines, answers at the address.
    #[error("the machine at {address} is not node {expected}: its certificate names {found:?}")]
    WrongMachine {
        expected: NodeId,
        address: SocketAddr,
        found: Option<Role>,
    },
    /// A listed gRPC method that no service has, or a path that is not a gRPC method's.
    #[error("the gRPC method {0} is not served")]
    NoSuchMethod(&'static str),
    #[error("encode the request: {0}")]
    Encode(String),
}

/// A bound socket that does not accept connections yet.
pub struct BoundListener {
    listener: TcpListener,
    address: SocketAddr,
}

/// What the gate decides with: the raw routes, the listed gRPC methods, and the one service that
/// answers them.
struct Gate {
    routes: Routes,
    methods: Vec<GrpcMethod>,
    grpc: ConnectRpcService<Router>,
}

impl BoundListener {
    /// Binds `listen`. Port 0 picks a free port; [`BoundListener::address`] tells which.
    ///
    /// # Errors
    ///
    /// Fails if the address cannot be bound.
    pub async fn bind(listen: SocketAddr) -> Result<BoundListener, TransportError> {
        let bind_error = |source| TransportError::Bind {
            address: listen,
            source,
        };
        let listener = TcpListener::bind(listen).await.map_err(bind_error)?;
        let address = listener.local_addr().map_err(bind_error)?;
        Ok(BoundListener { listener, address })
    }

    #[must_use]
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Starts the task that accepts connections, with `identity`'s server certificate, and
    /// serves `table` on them. The gRPC services are put behind one gRPC service here, with
    /// service-wide limits of [`DEFAULT_MESSAGE_LIMIT`], each listed method's own limit, and a
    /// time limit of 30 seconds for a call that names none and at most 120 seconds for any.
    /// Must be called within a Tokio runtime.
    ///
    /// # Errors
    ///
    /// Fails if the server TLS settings cannot be built from `identity`, or a listed method is
    /// not under `/bigiron.v1.` or no service has it.
    pub fn serve(
        self,
        identity: &Identity,
        table: impl Into<RouteTable>,
    ) -> Result<Listener, TransportError> {
        let acceptor = TlsAcceptor::from(identity.server_tls()?);
        let RouteTable { routes, services } = table.into();
        let Services {
            mut router,
            methods,
        } = services;
        for method in &methods {
            if !method.path.starts_with(GRPC_PREFIX) || !router.has_method(method.path) {
                return Err(TransportError::NoSuchMethod(method.path));
            }

            // gRPC counts the frame prefix in the body but not in the message.
            router = router.with_route_limits(
                method.path,
                Limits::default()
                    .with_max_message_size(method.limit)
                    .with_max_request_body_size(method.limit.saturating_add(GRPC_FRAME_PREFIX)),
            );
        }

        let grpc = ConnectRpcService::new(router)
            .with_limits(
                Limits::default()
                    .with_max_message_size(DEFAULT_MESSAGE_LIMIT)
                    .with_max_request_body_size(DEFAULT_MESSAGE_LIMIT),
            )
            .with_deadline_policy(
                DeadlinePolicy::new()
                    .with_default_timeout(DEFAULT_DEADLINE)
                    .with_max(MAX_DEADLINE),
            );
        let gate = Arc::new(Gate {
            routes,
            methods,
            grpc,
        });

        let listener = self.listener;
        let accepting = tokio::spawn(async move {
            // Dropping the set when this task is aborted aborts every connection with it.
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => match accepted {
                        Ok((tcp, _)) => {
                            connections.spawn(serve_connection(
                                tcp,
                                acceptor.clone(),
                                Arc::clone(&gate),
                            ));
                        }

                        Err(error) => {
                            tracing::warn!(%error, "accept failed");
                            tokio::time::sleep(ACCEPT_PAUSE).await;
                        }
                    },
                    Some(_finished) = connections.join_next(), if !connections.is_empty() => {}
                }
            }
        });
        Ok(Listener {
            address: self.address,
            accepting,
        })
    }
}

/// A listener that accepts connections until it is stopped.
pub struct Listener {
    address: SocketAddr,
    accepting: JoinHandle<()>,
}

impl Listener {
    #[must_use]
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Stops accepting and closes every open connection.
    pub async fn stop(self) {
        self.accepting.abort();
        if let Err(error) = self.accepting.await
            && !error.is_cancelled()
        {
            tracing::warn!(%error, "the listener task failed");
        }
    }
}

/// Completes the TLS handshake on one connection, reads who the client is from its certificate,
/// and serves HTTP/2 requests on it through the gate.
async fn serve_connection(tcp: TcpStream, acceptor: TlsAcceptor, gate_table: Arc<Gate>) {
    let tls = match tokio::time::timeout(HANDSHAKE_LIMIT, acceptor.accept(tcp)).await {
        Ok(Ok(tls)) => tls,
        Ok(Err(error)) => {
            tracing::debug!(%error, "TLS handshake refused");
            return;
        }

        Err(_) => {
            tracing::debug!("TLS handshake took too long");
            return;
        }
    };
    let caller = match tls.get_ref().1.peer_certificates().and_then(peer_role) {
        Some(Role::Machine { node }) => Caller::Machine { node },
        Some(Role::Operator { name }) => Caller::Operator { name },
        None => Caller::Anonymous,
    };
    let service = service_fn(move |request| {
        let gate_table = Arc::clone(&gate_table);
        let caller = caller.clone();
        async move { Ok::<_, Infallible>(gate(&gate_table, caller, request).await) }
    });
    if let Err(error) = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
        .serve_connection(TokioIo::new(tls), service)
        .await
    {
        tracing::debug!(%error, "connection ended");
    }
}

/// The one place that decides who may call what, before any of the body is read.
///
/// A path under `/bigiron.v1.` is a gRPC call. It goes to the gRPC service, with the caller in
/// its extensions, only when the path is exactly a listed method with no query (404 otherwise),
/// the method admits the caller (403), the request is a POST (405), and it is plain gRPC: a
/// `content-type` of `application/grpc` or `application/grpc+proto`, and no `grpc-encoding` but
/// `identity` (415). Every refusal has an empty body.
///
/// Any other path is a raw route: one that no route matches gets 404, a caller the route does not
/// admit gets 403, and otherwise the body is limited to the route's size and the request goes to
/// the route's handler.
async fn gate(
    gate_table: &Gate,
    caller: Caller,
    mut request: Request<Incoming>,
) -> Response<ResponseBody> {
    let path = request.uri().path();
    if path.starts_with(GRPC_PREFIX) {
        let listed = gate_table.methods.iter().find(|method| method.path == path);
        let Some(method) = listed.filter(|_| request.uri().query().is_none()) else {
            return empty_refusal(StatusCode::NOT_FOUND);
        };
        if !method.access.admits(&caller) {
            return empty_refusal(StatusCode::FORBIDDEN);
        }

        if request.method() != Method::POST {
            return empty_refusal(StatusCode::METHOD_NOT_ALLOWED);
        }

        let headers = request.headers();
        let mut content_types = headers.get_all(CONTENT_TYPE).iter();
        let plain_grpc = matches!(
            (content_types.next(), content_types.next()),
            (Some(only), None) if only == "application/grpc" || only == "application/grpc+proto"
        );
        let uncompressed = headers
            .get_all("grpc-encoding")
            .iter()
            .all(|encoding| encoding == "identity");
        if !(plain_grpc && uncompressed) {
            return empty_refusal(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        }

        request.extensions_mut().insert(caller);
        let response = match gate_table.grpc.clone().call(request).await {
            Ok(response) => response,
            Err(never) => match never {},
        };
        return response.map(|body| body.map_err(|never| match never {}).boxed_unsync());
    }

    let Some(route) = gate_table.routes.iter().find(|route| route.matches(path)) else {
        return refusal(StatusCode::NOT_FOUND, "no such route");
    };
    if !route.access.admits(&caller) {
        return refusal(StatusCode::FORBIDDEN, "this caller may not use this route");
    }

    let request = request.map(|body| Limited::new(body, route.limit));
    (route.handler)(caller, request).await
}

/// The gate's answer to a gRPC call it does not let through: the status alone.
fn empty_refusal(status: StatusCode) -> Response<ResponseBody> {
    let mut response = Response::new(full_body(Vec::new()));
    *response.status_mut() = status;
    response
}

/// Reads a JSON request body. The error is the response to send: 413 when the body is larger
/// than the route allows, 400 when it cannot be read or is not the expected JSON.
///
/// # Errors
///
/// Returns the refusal described above.
pub async fn read_json<T: DeserializeOwned>(
    request: Request<RequestBody>,
) -> Result<T, Response<ResponseBody>> {
    let bytes = match request.into_body().collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(error) if error.is::<LengthLimitError>() => {
            return Err(refusal(
                StatusCode::PAYLOAD_TOO_LARGE,
                "the request body is too large for this route",
            ));
        }

        Err(error) => {
            return Err(refusal(
                StatusCode::BAD_REQUEST,
                &format!("could not read the request body: {error}"),
            ));
        }
    };
    serde_json::from_slice(&bytes).map_err(|error| {
        refusal(
            StatusCode::BAD_REQUEST,
            &format!("the request body is not the expected JSON: {error}"),
        )
    })
}

/// A response carrying `value` as JSON.
pub fn json_response<T: Serialize>(status: StatusCode, value: &T) -> Response<ResponseBody> {
    match serde_json::to_vec(value) {
        Ok(bytes) => {
            let mut response = Response::new(full_body(bytes));
            *response.status_mut() = status;
            response.headers_mut().insert(
                CONTENT_TYPE,
                hyper::header::HeaderValue::from_static("application/json"),
            );
            response
        }

        Err(error) => refusal(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("could not encode the response: {error}"),
        ),
    }
}

/// A refusal with `status` and a message the caller can show.
#[must_use]
pub fn refusal(status: StatusCode, message: &str) -> Response<ResponseBody> {
    let body = serde_json::json!({ "error": message }).to_string();
    let mut response = Response::new(full_body(body.into_bytes()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("application/json"),
    );
    response
}

/// A body of `bytes`, sent whole.
pub(crate) fn full_body(bytes: Vec<u8>) -> UnsyncBoxBody<Bytes, BodyError> {
    Full::new(Bytes::from(bytes))
        .map_err(|never| match never {})
        .boxed_unsync()
}

/// Removes the headers that describe one connection rather than the message: those that the
/// message's own `connection` header names, then `connection`, `keep-alive`, `transfer-encoding`,
/// `upgrade`, `te`, `trailer` and every `proxy-*` header. A message passed from one connection to
/// another, here from HTTP/1.1 to HTTP/2 or back, must not carry them.
pub(crate) fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .collect();
    let proxy: Vec<HeaderName> = headers
        .keys()
        .filter(|name| name.as_str().starts_with("proxy-"))
        .cloned()
        .collect();
    let fixed = [CONNECTION, TRANSFER_ENCODING, UPGRADE, TE, TRAILER];
    for name in named.into_iter().chain(proxy).chain(fixed) {
        headers.remove(name);
    }

    headers.remove("keep-alive");
}

/// The machine a call is meant for, and where to dial it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer {
    pub node: NodeId,
    pub address: SocketAddr,
}

/// The client of another machine's `ConsensusService`, over a gRPC connection [`Peers`] opens.
pub type ConsensusClient = ConsensusServiceClient<SharedHttp2Connection>;

/// An open connection to a machine whose certificate was checked to name its node id, for
/// forwarding.
struct Connection {
    address: SocketAddr,
    sender: SendRequest<OutgoingBody>,
}

/// A gRPC client of one machine at one address. Its connection opens on the first call and opens
/// again after it breaks, each time through [`dial`].
struct GrpcClient {
    address: SocketAddr,
    consensus: ConsensusClient,
}

/// Calls other machines. Keeps per node id one HTTP/2 connection for forwarding and one gRPC
/// client, and replaces either when the node's address changed.
pub struct Peers {
    connector: TlsConnector,
    server_name: ServerName<'static>,
    authority: Uri,
    connections: Mutex<HashMap<NodeId, Connection>>,
    clients: Mutex<HashMap<NodeId, GrpcClient>>,
}

impl Peers {
    /// A client that presents `identity`'s certificate.
    ///
    /// # Errors
    ///
    /// Fails if the client TLS settings cannot be built from `identity`.
    pub fn new(identity: &Identity) -> Result<Peers, TransportError> {
        let server_name = ServerName::try_from(SERVER_NAME)
            .map_err(|error| TransportError::Encode(error.to_string()))?;
        let authority = format!("https://{SERVER_NAME}").parse().map_err(
            |error: hyper::http::uri::InvalidUri| TransportError::Encode(error.to_string()),
        )?;
        Ok(Peers {
            connector: TlsConnector::from(identity.client_tls()?),
            server_name,
            authority,
            connections: Mutex::new(HashMap::new()),
            clients: Mutex::new(HashMap::new()),
        })
    }

    /// The gRPC client of `to`'s `ConsensusService`, over a connection kept per node id and
    /// replaced when the node's address changed. Creating it does not connect: the first call
    /// does, as a forwarded request does: TCP, TLS with this machine's certificate, then the check
    /// that the certificate of the machine that answered names `to.node`. A call that fails there
    /// fails with a `ConnectError` whose source is that [`TransportError`], `Unreachable` or
    /// `WrongMachine`.
    pub fn consensus(&self, to: &Peer) -> ConsensusClient {
        let mut clients = lock(&self.clients);
        if let Some(open) = clients.get(&to.node)
            && open.address == to.address
        {
            return open.consensus.clone();
        }

        let connector = self.connector.clone();
        let server_name = self.server_name.clone();
        let peer = to.clone();
        let opener = tower::service_fn(move |_: Uri| {
            dial(connector.clone(), server_name.clone(), peer.clone())
        });
        let connection = Http2Connection::builder()
            .keep_alive_interval(KEEP_ALIVE_INTERVAL)
            .keep_alive_timeout(KEEP_ALIVE_TIMEOUT)
            .lazy_with_connector(opener, self.authority.clone())
            .shared(CALLS_WAITING);
        let consensus = ConsensusServiceClient::new(
            connection,
            ClientConfig::new(self.authority.clone()).with_protocol(Protocol::Grpc),
        );
        clients.insert(
            to.node,
            GrpcClient {
                address: to.address,
                consensus: consensus.clone(),
            },
        );
        consensus
    }

    /// Passes `request` on to `path` on the machine `to`, with its method, headers and body, and
    /// returns that machine's response as it arrives, whatever its status. Both bodies stream.
    /// The headers that belong to one connection are removed from the request before it is sent
    /// and from the response before it is returned. `limit` bounds the time until the response's
    /// status and headers arrive.
    ///
    /// # Errors
    ///
    /// `Unreachable` if it cannot connect, the connection breaks or `limit` passes before the
    /// response begins; `WrongMachine` if the machine at the address is not `to.node`; `Encode`
    /// if `path` does not make a URI.
    pub async fn forward(
        &self,
        to: &Peer,
        path: &str,
        request: Request<Incoming>,
        limit: Duration,
    ) -> Result<Response<ResponseBody>, TransportError> {
        let (mut parts, body) = request.into_parts();
        parts.uri = format!("https://{SERVER_NAME}{path}").parse().map_err(
            |error: hyper::http::uri::InvalidUri| TransportError::Encode(error.to_string()),
        )?;
        strip_hop_by_hop(&mut parts.headers);
        let request = Request::from_parts(parts, body.map_err(BodyError::from).boxed_unsync());
        let exchange = async {
            let mut sender = self.connection(to).await?;
            sender.send_request(request).await.map_err(|error| {
                // A request whose own body failed breaks only its stream, not the connection.
                if sender.is_closed() {
                    self.forget(to);
                }

                unreachable(to, &error)
            })
        };
        let response = tokio::time::timeout(limit, exchange)
            .await
            .unwrap_or_else(|_| {
                Err(TransportError::Unreachable {
                    node: to.node,
                    address: to.address,
                    reason: format!("no answer within {limit:?}"),
                })
            })?;
        let (mut parts, body) = response.into_parts();
        strip_hop_by_hop(&mut parts.headers);
        Ok(Response::from_parts(
            parts,
            body.map_err(BodyError::from).boxed_unsync(),
        ))
    }

    /// The open forwarding connection to `to`, or a new one opened through [`dial`].
    async fn connection(&self, to: &Peer) -> Result<SendRequest<OutgoingBody>, TransportError> {
        if let Some(open) = lock(&self.connections).get(&to.node)
            && open.address == to.address
            && !open.sender.is_closed()
        {
            return Ok(open.sender.clone());
        }

        let tls = dial(self.connector.clone(), self.server_name.clone(), to.clone()).await?;
        let (sender, connection) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
            .timer(TokioTimer::new())
            .keep_alive_interval(KEEP_ALIVE_INTERVAL)
            .keep_alive_timeout(KEEP_ALIVE_TIMEOUT)
            .handshake(tls)
            .await
            .map_err(|error| unreachable(to, &error))?;
        // Drives the connection until it breaks or every sender for it is dropped.
        let node = to.node;
        tokio::spawn(async move {
            if let Err(error) = connection.await {
                tracing::debug!(node, %error, "connection to another machine ended");
            }
        });
        lock(&self.connections).insert(
            to.node,
            Connection {
                address: to.address,
                sender: sender.clone(),
            },
        );
        Ok(sender)
    }

    /// Drops the forwarding connection to `to`, so the next call opens a new one.
    fn forget(&self, to: &Peer) {
        let mut connections = lock(&self.connections);
        if connections
            .get(&to.node)
            .is_some_and(|open| open.address == to.address)
        {
            connections.remove(&to.node);
        }
    }
}

/// Opens a connection to `to` for either kind of call: TCP, TLS with this machine's certificate
/// within [`HANDSHAKE_LIMIT`], then the check that the server's certificate names `to.node`. Every
/// machine's certificate carries the same server name, so the name alone does not tell which
/// machine answered.
async fn dial(
    connector: TlsConnector,
    server_name: ServerName<'static>,
    to: Peer,
) -> Result<TokioIo<TlsStream<TcpStream>>, TransportError> {
    let tcp = TcpStream::connect(to.address)
        .await
        .map_err(|error| unreachable(&to, &error))?;
    tcp.set_nodelay(true)
        .map_err(|error| unreachable(&to, &error))?;
    let tls = match tokio::time::timeout(HANDSHAKE_LIMIT, connector.connect(server_name, tcp)).await
    {
        Ok(Ok(tls)) => tls,
        Ok(Err(error)) => return Err(unreachable(&to, &error)),
        Err(_) => {
            return Err(unreachable(
                &to,
                &format!("no TLS handshake within {HANDSHAKE_LIMIT:?}"),
            ));
        }
    };
    let found = tls.get_ref().1.peer_certificates().and_then(peer_role);
    if found != Some(Role::Machine { node: to.node }) {
        return Err(TransportError::WrongMachine {
            expected: to.node,
            address: to.address,
            found,
        });
    }

    Ok(TokioIo::new(tls))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn unreachable(to: &Peer, error: &dyn std::fmt::Display) -> TransportError {
    TransportError::Unreachable {
        node: to.node,
        address: to.address,
        reason: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use hyper::http::{HeaderMap, HeaderValue};

    use super::strip_hop_by_hop;

    #[test]
    fn only_the_message_headers_are_passed_on() {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("connection", "x-hop, Keep-Alive"),
            ("connection", "x-other"),
            ("x-hop", "1"),
            ("x-other", "1"),
            ("keep-alive", "timeout=5"),
            ("transfer-encoding", "chunked"),
            ("upgrade", "h2c"),
            ("te", "trailers"),
            ("trailer", "x-sum"),
            ("proxy-authorization", "secret"),
            ("proxy-connection", "keep-alive"),
            ("host", "app.test"),
            ("content-length", "3"),
            ("x-ordinary", "yes"),
        ] {
            headers.append(name, HeaderValue::from_static(value));
        }

        strip_hop_by_hop(&mut headers);
        let mut left: Vec<&str> = headers.keys().map(|name| name.as_str()).collect();
        left.sort_unstable();
        assert_eq!(left, ["content-length", "host", "x-ordinary"]);
    }
}
