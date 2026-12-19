//! The one listener every machine serves on, the gate that decides who may call what, and the
//! client a machine uses to call another machine.
//!
//! Everything travels over TLS 1.3 and HTTP/2 with the settings from `big_iron_identity`. The
//! route table has two kinds of entries. A raw [`Route`] names a path, who may call it, how large
//! a body it accepts and which handler serves it; its requests and answers pass through as they
//! are, as app requests one machine forwards to another with [`Peers::forward`] do. A
//! [`GrpcMethod`] names the full path of a gRPC method of a service in [`Services`], who may call
//! it and how large a message it accepts. [`gate`] is the only place that applies either.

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
use big_iron_proto::connect::bigiron::v1::{ConsensusServiceClient, UnitServiceClient};
use connectrpc::client::{ClientConfig, Http2Connection, SharedHttp2Connection};
use connectrpc::{ConnectRpcService, DeadlinePolicy, Limits, Protocol, Router, ServiceRegister};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Body, Bytes, Incoming};
use hyper::client::conn::http2::SendRequest;
use hyper::header::{
    CONNECTION, CONTENT_TYPE, HeaderName, TE, TRAILER, TRANSFER_ENCODING, UPGRADE,
};
use hyper::http::{HeaderMap, Uri};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::{JoinHandle, JoinSet};
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tower::Service as _;

/// How long a client has to finish the TLS handshake after it connects, and how long this machine
/// waits for another to finish it.
const HANDSHAKE_LIMIT: Duration = Duration::from_secs(10);
/// How often either end of a connection checks it while idle, and how long it waits for the
/// answer before it treats the connection as broken, so a connection whose peer died is closed
/// and does not hold a file handle for ever.
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(5);
const KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(10);
/// How many connections from callers without a certificate are served at once. Such a caller can
/// only ask to join, and must not be able to use up the file handles machines and operators need.
const ANONYMOUS_CONNECTIONS: usize = 64;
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
pub(crate) const MAX_DEADLINE: Duration = Duration::from_secs(120);
/// How many calls to one machine may wait at once while its gRPC connection is being opened.
const CALLS_WAITING: usize = 64;
/// The bytes of header names and values a guest may set on one message: `UNIT_FIELD_BYTES` in
/// `crates/units/src/limits.rs`.
const GUEST_FIELD_BYTES: u32 = 32 * 1024;
/// The most header names a guest may set on one message, which `wasmtime-wasi-http` allows.
const GUEST_FIELD_NAMES: u32 = 4096;
/// What HTTP/2 counts for each header besides its name and value.
const FIELD_OVERHEAD: u32 = 32;
/// Room above a guest's headers for the ones the machines add to a message they pass on: routing,
/// hops, caller and machine, and the pseudo-headers of HTTP/2, which come to under 1 KiB.
const ADDED_HEADERS: u32 = 4 * 1024;
/// What HTTP/2 counts for the headers of one message between machines, at most, in both
/// directions and on every path an app's request or answer takes there: an outside request passed
/// on, a call, and the answer to either. Both ends of every connection between machines are set
/// to it, so a header that a guest can set, or that a client can send to an app's port, is carried
/// whichever machine the unit is on.
const MAX_HEADER_LIST: u32 = GUEST_FIELD_BYTES + GUEST_FIELD_NAMES * FIELD_OVERHEAD + ADDED_HEADERS;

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

/// A response body: a gRPC answer, a stream a route passes through, such as a unit's answer, or
/// a short text.
pub type ResponseBody = UnsyncBoxBody<Bytes, BodyError>;

/// A request body sent to another machine: a request passed through as it arrives.
type OutgoingBody = UnsyncBoxBody<Bytes, BodyError>;

type HandlerFuture = Pin<Box<dyn Future<Output = Response<ResponseBody>> + Send>>;
type Handler = Box<dyn Fn(Caller, Request<RequestBody>) -> HandlerFuture + Send + Sync>;

/// One raw entry of the route table.
pub struct Route {
    pub(crate) prefix: String,
    pub(crate) access: Access,
    pub(crate) limit: usize,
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
    pub(crate) path: &'static str,
    pub(crate) access: Access,
    pub(crate) limit: usize,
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
}

/// The gRPC services a listener serves, and the methods of theirs the gate lists. A method a
/// service has but the list does not name is refused with 404 like any unknown path.
pub struct Services {
    router: Router,
    pub(crate) methods: Vec<GrpcMethod>,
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
    pub fn serve(self, identity: &Identity, table: RouteTable) -> Result<Listener, TransportError> {
        let acceptor = TlsAcceptor::from(identity.server_tls()?);
        let RouteTable { routes, services } = table;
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

        let anonymous = Arc::new(Semaphore::new(ANONYMOUS_CONNECTIONS));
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
                                Arc::clone(&anonymous),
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
/// and serves HTTP/2 requests on it through the gate. A caller without a certificate holds one of
/// the `anonymous` permits for as long as its connection lives; with none free it is closed at
/// once. Machines and operators are not counted.
async fn serve_connection(
    tcp: TcpStream,
    acceptor: TlsAcceptor,
    gate_table: Arc<Gate>,
    anonymous: Arc<Semaphore>,
) {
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
    let _permit = if caller == Caller::Anonymous {
        let Ok(permit) = anonymous.try_acquire_owned() else {
            tracing::debug!("too many anonymous connections; closing one");
            return;
        };
        Some(permit)
    } else {
        None
    };
    let service = service_fn(move |request| {
        let gate_table = Arc::clone(&gate_table);
        let caller = caller.clone();
        async move { Ok::<_, Infallible>(gate(&gate_table, caller, request).await) }
    });
    if let Err(error) = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
        .timer(TokioTimer::new())
        .keep_alive_interval(KEEP_ALIVE_INTERVAL)
        .keep_alive_timeout(KEEP_ALIVE_TIMEOUT)
        .max_header_list_size(MAX_HEADER_LIST)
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
/// `identity` (415).
///
/// Any other path is a raw route: one that no route matches gets 404, a caller the route does not
/// admit gets 403, and otherwise the body is limited to the route's size and the request goes to
/// the route's handler. Every refusal of the gate has an empty body.
async fn gate(
    gate_table: &Gate,
    caller: Caller,
    request: Request<Incoming>,
) -> Response<ResponseBody> {
    if request.uri().path().starts_with(GRPC_PREFIX) {
        return gate_grpc(gate_table, caller, request).await;
    }

    gate_route(gate_table, caller, request).await
}

/// The gate for a call under `/bigiron.v1.`: the checks listed on [`gate`], then the gRPC
/// service with the caller in the request's extensions.
async fn gate_grpc(
    gate_table: &Gate,
    caller: Caller,
    mut request: Request<Incoming>,
) -> Response<ResponseBody> {
    let path = request.uri().path();
    let listed = gate_table.methods.iter().find(|method| method.path == path);
    let Some(method) = listed.filter(|_| request.uri().query().is_none()) else {
        return refusal(StatusCode::NOT_FOUND);
    };
    if !method.access.admits(&caller) {
        return refusal(StatusCode::FORBIDDEN);
    }

    if request.method() != Method::POST {
        return refusal(StatusCode::METHOD_NOT_ALLOWED);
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
        return refusal(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }

    request.extensions_mut().insert(caller);
    let response = match gate_table.grpc.clone().call(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    };
    response.map(|body| body.map_err(|never| match never {}).boxed_unsync())
}

/// The gate for any other path: a raw route.
async fn gate_route(
    gate_table: &Gate,
    caller: Caller,
    request: Request<Incoming>,
) -> Response<ResponseBody> {
    let path = request.uri().path();
    let Some(route) = gate_table.routes.iter().find(|route| route.matches(path)) else {
        return refusal(StatusCode::NOT_FOUND);
    };
    if !route.access.admits(&caller) {
        return refusal(StatusCode::FORBIDDEN);
    }

    let request = request.map(|body| Limited::new(body, route.limit));
    (route.handler)(caller, request).await
}

/// The gate's answer to a request it does not let through: the status alone.
fn refusal(status: StatusCode) -> Response<ResponseBody> {
    let mut response = Response::new(full_body(Vec::new()));
    *response.status_mut() = status;
    response
}

/// A body of `bytes`, sent whole.
pub(crate) fn full_body(bytes: Vec<u8>) -> UnsyncBoxBody<Bytes, BodyError> {
    Full::new(Bytes::from(bytes))
        .map_err(|never| match never {})
        .boxed_unsync()
}

/// Whether the headers of a request that arrived on an app's port, counted as HTTP/2 counts them,
/// leave the room [`ADDED_HEADERS`] for what the machines add: if they do, the request can be
/// passed on to another machine, whatever its unit's machine is.
pub(crate) fn fit_between_machines(headers: &HeaderMap) -> bool {
    let counted: usize = headers
        .iter()
        .map(|(name, value)| name.as_str().len() + value.len() + FIELD_OVERHEAD as usize)
        .sum();
    counted <= (MAX_HEADER_LIST - ADDED_HEADERS) as usize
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

/// The client of another machine's `UnitService`, over the same kind of connection.
pub type UnitClient = UnitServiceClient<SharedHttp2Connection>;

/// An open connection to a machine whose certificate was checked to name its node id, for
/// forwarding.
struct Connection {
    address: SocketAddr,
    sender: SendRequest<OutgoingBody>,
}

/// Where a peer's forwarding connection is kept: empty until the first request dials it. Held
/// while a dial is under way.
type Place = Arc<tokio::sync::Mutex<Option<Connection>>>;

/// The gRPC clients of one machine at one address, which share one connection. It opens on the
/// first call and opens again after it breaks, each time through [`dial`].
#[derive(Clone)]
struct GrpcClient {
    address: SocketAddr,
    consensus: ConsensusClient,
    unit: UnitClient,
}

/// Calls other machines. Keeps per node id one HTTP/2 connection for forwarding and one gRPC
/// client, and replaces either when the node's address changed.
pub struct Peers {
    connector: TlsConnector,
    server_name: ServerName<'static>,
    authority: Uri,
    connections: Mutex<HashMap<NodeId, Place>>,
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
        self.grpc(to).consensus
    }

    /// The gRPC client of `to`'s `UnitService`, over the connection [`Peers::consensus`] uses,
    /// and failing the same ways.
    pub fn unit(&self, to: &Peer) -> UnitClient {
        self.grpc(to).unit
    }

    /// The gRPC clients of `to`, made once per node id and address.
    fn grpc(&self, to: &Peer) -> GrpcClient {
        let mut clients = lock(&self.clients);
        if let Some(open) = clients.get(&to.node)
            && open.address == to.address
        {
            return open.clone();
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
        let config = ClientConfig::new(self.authority.clone()).with_protocol(Protocol::Grpc);
        let open = GrpcClient {
            address: to.address,
            consensus: ConsensusServiceClient::new(connection.clone(), config.clone()),
            unit: UnitServiceClient::new(connection, config),
        };
        clients.insert(to.node, open.clone());
        open
    }

    /// Passes `request` on to `path` on the machine `to`, with its method, headers and body, and
    /// returns that machine's response as it arrives, whatever its status. Both bodies stream.
    /// The request's headers are sent as they are: the caller removes those that belong to the
    /// connection the request came on before it adds any of its own, which that connection's
    /// `connection` header could otherwise name. Those of the response are removed before it is
    /// returned. `limit` bounds the time until the response's status and headers arrive.
    ///
    /// # Errors
    ///
    /// `Unreachable` if it cannot connect, the connection breaks or `limit` passes before the
    /// response begins; `WrongMachine` if the machine at the address is not `to.node`; `Encode`
    /// if `path` does not make a URI.
    pub async fn forward<B>(
        &self,
        to: &Peer,
        path: &str,
        request: Request<B>,
        limit: Duration,
    ) -> Result<Response<ResponseBody>, TransportError>
    where
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<BodyError>,
    {
        let (mut parts, body) = request.into_parts();
        parts.uri = format!("https://{SERVER_NAME}{path}").parse().map_err(
            |error: hyper::http::uri::InvalidUri| TransportError::Encode(error.to_string()),
        )?;
        let request = Request::from_parts(parts, body.map_err(Into::into).boxed_unsync());
        let exchange = async {
            let mut sender = self.connection(to).await?;
            // A request whose own body failed breaks only its stream, not the connection; one on
            // a connection that broke finds it closed, and the next request opens another.
            sender
                .send_request(request)
                .await
                .map_err(|error| unreachable(to, &error))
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

    /// The forwarding connection to `to`: the open one, or a new one opened through [`dial`]. A
    /// peer has one place for its connection, and a request that finds it empty, or holding a
    /// connection that closed or leads to another address, holds the place while it dials, so the
    /// requests that come meanwhile wait for that connection and use it. Only requests for the
    /// same peer wait. A connection that has closed is replaced here, by the next request.
    async fn connection(&self, to: &Peer) -> Result<SendRequest<OutgoingBody>, TransportError> {
        let place = Arc::clone(lock(&self.connections).entry(to.node).or_default());
        let mut held = place.lock().await;
        if let Some(open) = held.as_ref()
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
            .max_header_list_size(MAX_HEADER_LIST)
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
        *held = Some(Connection {
            address: to.address,
            sender: sender.clone(),
        });
        Ok(sender)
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
