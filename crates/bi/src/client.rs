//! The small clients `bi` talks to machines with, each tried on each endpoint in order until a
//! machine answers: one HTTP/2 request on a fresh TLS connection, or one gRPC call of
//! `JoinService/Join` on a connection of its own. The TLS settings always come from
//! `big_iron_identity`.

use std::error::Error;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use big_iron_identity::SERVER_NAME;
use big_iron_mainframe::api::{JoinRequest, JoinResponse, Refusal};
use big_iron_proto::connect::bigiron::v1::JoinServiceClient;
use big_iron_proto::generated::bigiron::v1 as proto;
use connectrpc::client::{
    CallOptions, ClientConfig as GrpcConfig, Http2Connection, SharedHttp2Connection,
};
use connectrpc::{ConnectError, ErrorCode, Protocol};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::header::CONTENT_TYPE;
use hyper::http::Uri;
use hyper::{Request, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use serde::de::DeserializeOwned;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;

use crate::OperatorError;

/// How long one attempt at one endpoint may take, from connecting to reading the answer. Longer
/// than the 10 seconds a machine looks for a leader before it answers 503.
const ATTEMPT_LIMIT: Duration = Duration::from_secs(15);

/// A machine's answer to one request.
pub(crate) struct Answer {
    pub(crate) endpoint: SocketAddr,
    pub(crate) status: StatusCode,
    body: Bytes,
}

impl Answer {
    /// The text of a refusal, or the raw body when it is not a [`Refusal`].
    pub(crate) fn message(&self) -> String {
        serde_json::from_slice::<Refusal>(&self.body).map_or_else(
            |_| String::from_utf8_lossy(&self.body).into_owned(),
            |refusal| refusal.error,
        )
    }

    pub(crate) fn json<T: DeserializeOwned>(&self) -> Result<T, OperatorError> {
        serde_json::from_slice(&self.body).map_err(|error| OperatorError::Answer {
            endpoint: self.endpoint,
            reason: error.to_string(),
        })
    }
}

/// Sends one request with `tls` to each of `endpoints` in order, a POST with `body` or a GET
/// without one, and returns the first answer that is not a server error (5xx other than 507). An endpoint that
/// cannot be reached, or does not answer in time, is skipped.
///
/// The error is `Unavailable` when some machine answered with a server error, else `Unreached`.
pub(crate) async fn send(
    tls: &Arc<ClientConfig>,
    endpoints: &[SocketAddr],
    path: &str,
    body: Option<Vec<u8>>,
) -> Result<Answer, OperatorError> {
    if endpoints.is_empty() {
        return Err(OperatorError::NoEndpoint);
    }

    let connector = TlsConnector::from(Arc::clone(tls));
    let body = body.map(Bytes::from);
    // The 5xx message of the last machine that answered so, and why the last endpoint failed.
    let mut unavailable = None;
    let mut unreached = String::new();
    for endpoint in endpoints {
        let attempt = tokio::time::timeout(
            ATTEMPT_LIMIT,
            exchange(&connector, *endpoint, path, body.clone()),
        )
        .await;
        let (status, body) = match attempt {
            Ok(Ok(answered)) => answered,
            Ok(Err(error)) => {
                unreached = error.to_string();
                continue;
            }

            Err(_) => {
                unreached = format!("no answer within {} seconds", ATTEMPT_LIMIT.as_secs());
                continue;
            }
        };

        let answer = Answer {
            endpoint: *endpoint,
            status,
            body,
        };
        // 507 is the mainframe's final word on a deploy over the storage budget, which every
        // other machine would repeat.
        if status.is_server_error() && status != StatusCode::INSUFFICIENT_STORAGE {
            unavailable = Some(answer.message());
            continue;
        }

        return Ok(answer);
    }

    Err(unanswered(endpoints, unavailable, unreached))
}

/// Asks each of `endpoints` in order, with `tls`, to admit `request`, and returns the first
/// machine's answer: the converted response, or the error the machine refused with. Each endpoint
/// gets a gRPC connection of its own, opened by the call. An endpoint that cannot be reached, does
/// not answer in time or answers `Unavailable` is skipped.
///
/// The error is `Unavailable` when some machine answered `Unavailable`, else `Unreached`; `Answer`
/// when the answer does not convert.
pub(crate) async fn join(
    tls: &Arc<ClientConfig>,
    endpoints: &[SocketAddr],
    request: JoinRequest,
) -> Result<Result<JoinResponse, ConnectError>, OperatorError> {
    if endpoints.is_empty() {
        return Err(OperatorError::NoEndpoint);
    }

    let encode = |error: &dyn std::fmt::Display| OperatorError::Encode {
        what: "the join request",
        reason: error.to_string(),
    };
    let connector = TlsConnector::from(Arc::clone(tls));
    let server_name = ServerName::try_from(SERVER_NAME).map_err(|error| encode(&error))?;
    let authority: Uri = format!("https://{SERVER_NAME}")
        .parse()
        .map_err(|error| encode(&error))?;
    let request = proto::JoinRequest::from(request);
    let options = CallOptions::default().with_timeout(ATTEMPT_LIMIT);
    let no_answer = format!("no answer within {} seconds", ATTEMPT_LIMIT.as_secs());
    // The message of the last machine that answered `Unavailable`, and why the last endpoint
    // failed.
    let mut unavailable = None;
    let mut unreached = String::new();
    for endpoint in endpoints {
        let client = join_client(&connector, &server_name, &authority, *endpoint);
        let call = client.join_with_options(request.clone(), options.clone());
        let answer = match tokio::time::timeout(ATTEMPT_LIMIT, call).await {
            Ok(Ok(answer)) => answer.into_owned(),
            // A failure on this side, such as a connection that could not be opened, carries its
            // cause; an error a machine sent never does.
            Ok(Err(error)) if error.source_arc().is_some() => {
                unreached = error.to_string();
                continue;
            }

            Ok(Err(error)) if error.code == ErrorCode::DeadlineExceeded => {
                unreached.clone_from(&no_answer);
                continue;
            }

            Ok(Err(error)) if error.code == ErrorCode::Unavailable => {
                unavailable = Some(error.message.unwrap_or_default());
                continue;
            }

            Ok(Err(refused)) => return Ok(Err(refused)),
            Err(_) => {
                unreached.clone_from(&no_answer);
                continue;
            }
        };

        return JoinResponse::try_from(answer)
            .map(Ok)
            .map_err(|error| OperatorError::Answer {
                endpoint: *endpoint,
                reason: error.to_string(),
            });
    }

    Err(unanswered(endpoints, unavailable, unreached))
}

/// The `JoinService` client of the machine at `endpoint`, over one connection that the first call
/// opens: TCP, then TLS with `connector`.
fn join_client(
    connector: &TlsConnector,
    server_name: &ServerName<'static>,
    authority: &Uri,
    endpoint: SocketAddr,
) -> JoinServiceClient<SharedHttp2Connection> {
    let connector = connector.clone();
    let server_name = server_name.clone();
    let opener = tower::service_fn(move |_: Uri| {
        let connector = connector.clone();
        let server_name = server_name.clone();
        async move {
            let tcp = TcpStream::connect(endpoint).await?;
            let tls = connector.connect(server_name, tcp).await?;
            Ok::<_, io::Error>(TokioIo::new(tls))
        }
    });
    // One call at a time on the connection.
    let connection = Http2Connection::lazy_with_connector(opener, authority.clone()).shared(1);
    JoinServiceClient::new(
        connection,
        GrpcConfig::new(authority.clone()).with_protocol(Protocol::Grpc),
    )
}

/// The error when no machine gave an answer: `Unavailable` with the message of the last machine
/// that answered so, else `Unreached` with every endpoint and why the last one failed.
fn unanswered(
    endpoints: &[SocketAddr],
    unavailable: Option<String>,
    unreached: String,
) -> OperatorError {
    match unavailable {
        Some(message) => OperatorError::Unavailable(message),
        None => OperatorError::Unreached {
            tried: endpoints
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", "),
            reason: unreached,
        },
    }
}

/// One request on a new connection to `endpoint`, with the whole answer read.
async fn exchange(
    connector: &TlsConnector,
    endpoint: SocketAddr,
    path: &str,
    body: Option<Bytes>,
) -> Result<(StatusCode, Bytes), Box<dyn Error + Send + Sync>> {
    let tcp = TcpStream::connect(endpoint).await?;
    let tls = connector
        .connect(ServerName::try_from(SERVER_NAME)?, tcp)
        .await?;
    let (mut sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls)).await?;
    // Drives the connection until the answer is read and the sender is dropped.
    tokio::spawn(connection);
    let uri = format!("https://{SERVER_NAME}{path}");
    let request = match body {
        Some(body) => Request::post(uri)
            .header(CONTENT_TYPE, "application/json")
            .body(Full::new(body))?,
        None => Request::get(uri).body(Full::new(Bytes::new()))?,
    };
    let response = sender.send_request(request).await?;
    let status = response.status();
    let answer = response.into_body().collect().await?.to_bytes();
    Ok((status, answer))
}
