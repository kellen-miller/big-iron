//! How `bi` talks to machines: one way to make a call on each endpoint in order until a machine
//! answers. The clients, one per endpoint over one connection that its first call opens, and their
//! TLS settings come from `big_iron_identity`. Requests carry keys and components, so no message
//! is ever formatted.

use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

use connectrpc::client::CallOptions;
use connectrpc::{ConnectError, ErrorCode};
use tokio::time::error::Elapsed;

use crate::OperatorError;

/// How long one attempt at one endpoint may take, from connecting to reading the answer. Longer
/// than the 10 seconds a machine looks for a leader before it answers `Unavailable`.
const ATTEMPT_LIMIT: Duration = Duration::from_secs(15);

/// Makes one call with `call` on each of `clients` in order and returns the first machine that
/// answered, with its answer: what it sent, or the error it refused with. A client that cannot
/// connect, does not answer within 15 seconds or answers `Unavailable` is skipped.
///
/// # Errors
///
/// `NoEndpoint` without clients; when no machine answered, `Unavailable` with the message of the
/// last machine that answered so, else `Unreached` with every endpoint and why the last failed.
pub(crate) async fn first_answer<C, T, Fut>(
    clients: &[(SocketAddr, C)],
    call: impl Fn(C, CallOptions) -> Fut,
) -> Result<(SocketAddr, Result<T, ConnectError>), OperatorError>
where
    C: Clone,
    Fut: Future<Output = Result<T, ConnectError>>,
{
    if clients.is_empty() {
        return Err(OperatorError::NoEndpoint);
    }

    let options = CallOptions::default().with_timeout(ATTEMPT_LIMIT);
    let no_answer = format!("no answer within {} seconds", ATTEMPT_LIMIT.as_secs());
    // The message of the last machine that answered `Unavailable`, and why the last endpoint
    // failed.
    let mut unavailable = None;
    let mut unreached = String::new();
    for (endpoint, client) in clients {
        let attempt = call(client.clone(), options.clone());
        match classify(
            tokio::time::timeout(ATTEMPT_LIMIT, attempt).await,
            &no_answer,
        ) {
            Attempt::Answered(answer) => return Ok((*endpoint, answer)),
            Attempt::Unavailable(message) => unavailable = Some(message),
            Attempt::Unreached(reason) => unreached = reason,
        }
    }

    Err(match unavailable {
        Some(message) => OperatorError::Unavailable(message),
        None => OperatorError::Unreached {
            tried: clients
                .iter()
                .map(|(endpoint, _)| endpoint.to_string())
                .collect::<Vec<_>>()
                .join(", "),
            reason: unreached,
        },
    })
}

/// How one attempt at one endpoint ended.
enum Attempt<T> {
    /// A machine answered, or refused with an error that ends the search.
    Answered(Result<T, ConnectError>),
    /// A machine answered `Unavailable` with this message: the next endpoint.
    Unavailable(String),
    /// No machine was reached, for this reason: the next endpoint.
    Unreached(String),
}

/// Sorts the end of one attempt, which ran for at most [`ATTEMPT_LIMIT`], into an [`Attempt`].
/// `no_answer` is the reason for an attempt that ran out of time.
fn classify<T>(outcome: Result<Result<T, ConnectError>, Elapsed>, no_answer: &str) -> Attempt<T> {
    match outcome {
        Ok(Ok(answer)) => Attempt::Answered(Ok(answer)),
        // A failure on this side, such as a connection that could not be opened, carries its
        // cause; an error a machine sent never does.
        Ok(Err(error)) if error.source_arc().is_some() => Attempt::Unreached(error.to_string()),
        Ok(Err(error)) if error.code == ErrorCode::DeadlineExceeded => {
            Attempt::Unreached(no_answer.to_owned())
        }

        Ok(Err(error)) if error.code == ErrorCode::Unavailable => {
            Attempt::Unavailable(error.message.unwrap_or_default())
        }

        Ok(Err(refused)) => Attempt::Answered(Err(refused)),
        Err(_) => Attempt::Unreached(no_answer.to_owned()),
    }
}
