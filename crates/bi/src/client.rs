//! The small HTTP/2 client `bi` talks to machines with: one request on a fresh TLS connection,
//! tried on each endpoint in order until a machine answers. The TLS settings always come from
//! `big_iron_identity`.

use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use big_iron_identity::SERVER_NAME;
use big_iron_mainframe::api::Refusal;
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::header::CONTENT_TYPE;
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

    Err(match unavailable {
        Some(message) => OperatorError::Unavailable(message),
        None => OperatorError::Unreached {
            tried: endpoints
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", "),
            reason: unreached,
        },
    })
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
