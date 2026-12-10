//! The one listener every machine serves on, the gate that decides who may call what, and the
//! client a machine uses to call another machine.
//!
//! Everything travels over TLS 1.3 and HTTP/2 with the settings from `big_iron_identity`. A route
//! table names, per path, who may call it, how large a body it accepts and which handler serves
//! it; [`gate`] is the only place that applies it. Requests and answers are JSON, and a refusal is
//! a JSON [`Refusal`] with a non-2xx status, except for app requests that one machine forwards to
//! another with [`Peers::forward`], which pass through as they are.

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use big_iron_identity::{Identity, IdentityError, Role, SERVER_NAME, peer_role};
use big_iron_mainframe::NodeId;
use big_iron_mainframe::api::Refusal;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http2::SendRequest;
use hyper::header::{
    CONNECTION, CONTENT_TYPE, HeaderName, TE, TRAILER, TRANSFER_ENCODING, UPGRADE,
};
use hyper::http::HeaderMap;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::{TlsAcceptor, TlsConnector};

/// How long a client has to finish the TLS handshake after it connects.
const HANDSHAKE_LIMIT: Duration = Duration::from_secs(10);
/// How often a client checks an idle connection to another machine, and how long it waits for
/// the answer before it treats the connection as broken.
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(5);
const KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the listener pauses after a failed accept, such as when it is out of file handles.
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);

/// Who is calling, as the gate read it from the client's certificate.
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

/// Who may call a route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Anyone,
    MachineOnly,
    OperatorOnly,
}

/// A request body as a handler receives it: not read yet, and failing once more than the route's
/// limit has been read.
pub type RequestBody = Limited<Incoming>;

/// The error type of a response body.
pub type BodyError = Box<dyn std::error::Error + Send + Sync>;

/// A response body: a JSON document, or a stream a route passes through, such as a unit's answer.
pub type ResponseBody = UnsyncBoxBody<Bytes, BodyError>;

/// A request body sent to another machine: a JSON document, or a request passed through as it
/// arrives.
type OutgoingBody = UnsyncBoxBody<Bytes, BodyError>;

type HandlerFuture = Pin<Box<dyn Future<Output = Response<ResponseBody>> + Send>>;
type Handler = Box<dyn Fn(Caller, Request<RequestBody>) -> HandlerFuture + Send + Sync>;

/// One entry of the route table.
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

/// The route table: everything a listener serves. A path no entry matches is refused with 404.
pub type Routes = Vec<Route>;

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
    /// The other machine answered with a refusal.
    #[error("refused with {status}: {message}")]
    Refused { status: StatusCode, message: String },
    #[error("bad response: {0}")]
    BadResponse(String),
    #[error("encode the request: {0}")]
    Encode(String),
}

/// A bound socket that does not accept connections yet.
pub struct BoundListener {
    listener: TcpListener,
    address: SocketAddr,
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
    /// serves `routes` on them. Must be called within a Tokio runtime.
    ///
    /// # Errors
    ///
    /// Fails if the server TLS settings cannot be built from `identity`.
    pub fn serve(self, identity: &Identity, routes: Routes) -> Result<Listener, TransportError> {
        let acceptor = TlsAcceptor::from(identity.server_tls()?);
        let routes = Arc::new(routes);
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
                                Arc::clone(&routes),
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
async fn serve_connection(tcp: TcpStream, acceptor: TlsAcceptor, routes: Arc<Routes>) {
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
        let routes = Arc::clone(&routes);
        let caller = caller.clone();
        async move { Ok::<_, Infallible>(gate(&routes, caller, request).await) }
    });
    if let Err(error) = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
        .serve_connection(TokioIo::new(tls), service)
        .await
    {
        tracing::debug!(%error, "connection ended");
    }
}

/// The one place that decides who may call what. A path that no route matches gets 404, a caller
/// the route does not admit gets 403, both before any of the body is read. Otherwise the body is
/// limited to the route's size and the request goes to the route's handler.
async fn gate(
    routes: &[Route],
    caller: Caller,
    request: Request<Incoming>,
) -> Response<ResponseBody> {
    let Some(route) = routes
        .iter()
        .find(|route| route.matches(request.uri().path()))
    else {
        return refusal(StatusCode::NOT_FOUND, "no such route");
    };
    let admitted = match route.access {
        Access::Anyone => true,
        Access::MachineOnly => matches!(caller, Caller::Machine { .. }),
        Access::OperatorOnly => matches!(caller, Caller::Operator { .. }),
    };
    if !admitted {
        return refusal(StatusCode::FORBIDDEN, "this caller may not use this route");
    }

    let request = request.map(|body| Limited::new(body, route.limit));
    (route.handler)(caller, request).await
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

/// An open connection to a machine whose certificate was checked to name its node id.
struct Connection {
    address: SocketAddr,
    sender: SendRequest<OutgoingBody>,
}

/// Calls other machines. Keeps one HTTP/2 connection per node id and opens a new one when the
/// old one is broken or the node's address changed.
pub struct Peers {
    connector: TlsConnector,
    server_name: ServerName<'static>,
    connections: Mutex<HashMap<NodeId, Connection>>,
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
        Ok(Peers {
            connector: TlsConnector::from(identity.client_tls()?),
            server_name,
            connections: Mutex::new(HashMap::new()),
        })
    }

    /// Sends `request` as JSON to `path` on the machine `to` and reads the JSON answer, all
    /// within `limit`.
    ///
    /// # Errors
    ///
    /// `Unreachable` if it cannot connect, the connection breaks or `limit` passes;
    /// `WrongMachine` if the machine at the address is not `to.node`; `Refused` for a non-2xx
    /// answer; `BadResponse` for an answer that is not the expected JSON.
    pub async fn post<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        to: &Peer,
        path: &str,
        request: &Req,
        limit: Duration,
    ) -> Result<Resp, TransportError> {
        let body = serde_json::to_vec(request)
            .map_err(|error| TransportError::Encode(error.to_string()))?;
        let request = Request::post(format!("https://{SERVER_NAME}{path}"))
            .header(CONTENT_TYPE, "application/json")
            .body(full_body(body))
            .map_err(|error| TransportError::Encode(error.to_string()))?;
        let exchange = async {
            let mut sender = self.connection(to).await?;
            let response = match sender.send_request(request).await {
                Ok(response) => response,
                Err(error) => {
                    self.forget(to);
                    return Err(unreachable(to, &error));
                }
            };
            let status = response.status();
            let bytes = response
                .into_body()
                .collect()
                .await
                .map_err(|error| unreachable(to, &error))?
                .to_bytes();
            if !status.is_success() {
                let message = serde_json::from_slice::<Refusal>(&bytes).map_or_else(
                    |_| String::from_utf8_lossy(&bytes).into_owned(),
                    |refusal| refusal.error,
                );
                return Err(TransportError::Refused { status, message });
            }

            serde_json::from_slice(&bytes)
                .map_err(|error| TransportError::BadResponse(error.to_string()))
        };
        tokio::time::timeout(limit, exchange)
            .await
            .unwrap_or_else(|_| {
                Err(TransportError::Unreachable {
                    node: to.node,
                    address: to.address,
                    reason: format!("no answer within {limit:?}"),
                })
            })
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

    /// The open connection to `to`, or a new one. A new connection is used only after the
    /// server's certificate proved to name `to.node`: every machine's certificate carries the same
    /// server name, so the name alone does not tell which machine answered.
    async fn connection(&self, to: &Peer) -> Result<SendRequest<OutgoingBody>, TransportError> {
        if let Some(open) = self.lock().get(&to.node)
            && open.address == to.address
            && !open.sender.is_closed()
        {
            return Ok(open.sender.clone());
        }

        let tcp = TcpStream::connect(to.address)
            .await
            .map_err(|error| unreachable(to, &error))?;
        tcp.set_nodelay(true)
            .map_err(|error| unreachable(to, &error))?;
        let tls = self
            .connector
            .connect(self.server_name.clone(), tcp)
            .await
            .map_err(|error| unreachable(to, &error))?;
        let found = tls.get_ref().1.peer_certificates().and_then(peer_role);
        if found != Some(Role::Machine { node: to.node }) {
            return Err(TransportError::WrongMachine {
                expected: to.node,
                address: to.address,
                found,
            });
        }

        let (sender, connection) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
            .timer(TokioTimer::new())
            .keep_alive_interval(KEEP_ALIVE_INTERVAL)
            .keep_alive_timeout(KEEP_ALIVE_TIMEOUT)
            .handshake(TokioIo::new(tls))
            .await
            .map_err(|error| unreachable(to, &error))?;
        // Drives the connection until it breaks or every sender for it is dropped.
        let node = to.node;
        tokio::spawn(async move {
            if let Err(error) = connection.await {
                tracing::debug!(node, %error, "connection to another machine ended");
            }
        });
        self.lock().insert(
            to.node,
            Connection {
                address: to.address,
                sender: sender.clone(),
            },
        );
        Ok(sender)
    }

    /// Drops the connection to `to`, so the next call opens a new one.
    fn forget(&self, to: &Peer) {
        let mut connections = self.lock();
        if connections
            .get(&to.node)
            .is_some_and(|open| open.address == to.address)
        {
            connections.remove(&to.node);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<NodeId, Connection>> {
        self.connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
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
