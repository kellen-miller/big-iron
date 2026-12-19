//! The caller's side of a stateful unit: a request's [`Turn`], which hands the request to the
//! driver and waits for its answer, and the [`GuestBody`] the caller reads the response from.

use std::error::Error;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use bytes::Bytes;
use http_body::{Body, Frame};
use http_body_util::BodyExt;
use hyper::header::{HOST, HeaderValue};
use tokio::sync::oneshot;
use tokio::time::Instant;
use wasmtime_wasi_http::WasiBody;

use super::{Job, Unit};
use crate::calls::Origin;
use crate::{Caller, UnitBody, UnitError, request_body_error};

/// The guest's response body, shared by the caller's [`GuestBody`] and the request's flight record
/// so that the supervisor can drop it at the deadline. `None` once it has been dropped.
pub(super) type BodySlot = Arc<Mutex<Option<WasiBody>>>;

/// The guest's answer to a request: its head, and the body with the hold that keeps the request in
/// flight until the body has ended or been dropped.
pub(super) struct Answer {
    pub(super) response: hyper::Response<BodySlot>,
    pub(super) hold: BodyHold,
}

/// The response body's share in keeping a request in flight. Dropping it locks the unit's
/// `requests`, so it must not be dropped while any unit's `requests` lock is held.
pub(super) struct BodyHold {
    pub(super) unit: Arc<Unit>,
    pub(super) id: u64,
}

impl Drop for BodyHold {
    fn drop(&mut self) {
        // The flight record's share of the body goes once the lock is released.
        self.unit.update(self.id, |request| request.body.take());
    }
}

/// A turn given and not yet used. Dropping it unused gives the turn back.
pub(super) struct Registered {
    pub(super) unit: Arc<Unit>,
    pub(super) id: u64,
    pub(super) unused: bool,
}

impl Registered {
    /// Uses the turn: the request now belongs to the driver, which gives the turn back.
    fn use_turn(mut self) -> u64 {
        self.unused = false;
        self.id
    }
}

impl Drop for Registered {
    fn drop(&mut self) {
        if self.unused {
            self.unit.forget(self.id);
        }
    }
}

/// A request's turn on a stateful unit.
pub(crate) struct Turn {
    pub(super) registered: Registered,
    /// Receives the error that ends the request for its caller. Closed once the request has left
    /// flight, which it does only after the driver has answered.
    pub(super) fail: oneshot::Receiver<UnitError>,
    /// The app the unit is installed under, whose calls the request's are.
    pub(super) app: String,
    /// When the request's time runs out.
    pub(super) deadline: Instant,
}

impl Turn {
    /// Hands `request`, `hops` calls deep, to the instance. Returns once the guest has answered
    /// with status and headers, or the request has failed for its caller; the body follows as the
    /// guest writes it.
    pub(crate) async fn handle<B>(
        self,
        request: hyper::Request<B>,
        hops: u32,
    ) -> Result<hyper::Response<UnitBody>, UnitError>
    where
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<Box<dyn Error + Send + Sync>>,
    {
        let Turn {
            registered,
            mut fail,
            app,
            deadline,
        } = self;

        // The guest sees the host of the request, which a request built without a `Host` header
        // still has in its target.
        let (mut parts, body) = request.into_parts();
        if !parts.headers.contains_key(HOST)
            && let Some(authority) = parts.uri.authority()
        {
            let host = HeaderValue::from_str(authority.as_str())
                .map_err(|error| UnitError::InvalidRequest(error.to_string()))?;
            parts.headers.insert(HOST, host);
        }

        let request =
            hyper::Request::from_parts(parts, body.map_err(request_body_error).boxed_unsync());
        let unit = Arc::clone(&registered.unit);
        let (respond, mut answer) = oneshot::channel();
        let caller = Caller {
            app,
            hops: hops.saturating_add(1),
            deadline,
        };
        let job = Job {
            id: registered.use_turn(),
            origin: Origin::new(caller),
            request,
            respond,
        };
        if !unit.submit(job) {
            return Err(fail.await.unwrap_or(UnitError::Abandoned));
        }

        // The driver sends the answer. The supervisor sends a failure instead when the request
        // runs out of time or its instance ends, which a driver stuck in the guest cannot report.
        // The answer is taken first: a request that failed with its own error has also left
        // flight, which closes `fail`.
        let (answer, fail) = tokio::select! {
            biased;
            answer = &mut answer => (answer, Some(fail)),
            failed = &mut fail => match failed {
                Ok(error) => return Err(error),
                Err(_) => ((&mut answer).await, None),
            },
        };
        match answer {
            Ok(Ok(Answer { response, hold })) => Ok(response.map(|slot| {
                GuestBody {
                    slot,
                    fail,
                    hold: Some(hold),
                }
                .boxed_unsync()
            })),
            Ok(Err(error)) => Err(error),
            // The driver dropped the request: its instance ended. The supervisor says why.
            Err(_) => Err(match fail {
                Some(fail) => fail.await.unwrap_or(UnitError::Abandoned),
                None => UnitError::Abandoned,
            }),
        }
    }
}

/// The guest's response body, cut off with an error when the request fails for its caller. It
/// keeps the request in flight until the body ends or is dropped, or until the supervisor drops
/// the guest's body at the deadline.
struct GuestBody {
    slot: BodySlot,
    fail: Option<oneshot::Receiver<UnitError>>,
    /// `None` once the body has ended, cleanly or with an error.
    hold: Option<BodyHold>,
}

impl GuestBody {
    /// The error the request has been failed with, if it has been failed.
    fn poll_failure(&mut self, cx: &mut Context<'_>) -> Option<UnitError> {
        match Pin::new(self.fail.as_mut()?).poll(cx) {
            Poll::Ready(Ok(error)) => Some(error),
            // Nothing will fail the request any more.
            Poll::Ready(Err(_)) => {
                self.fail = None;
                None
            }
            Poll::Pending => None,
        }
    }

    /// The next frame of the guest's body. The slot is locked only during this call.
    fn poll_guest(&self, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, UnitError>>> {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(inner) = slot.as_mut() else {
            // The supervisor dropped the guest's body at the deadline, after this poll saw no
            // error.
            return Poll::Ready(Some(Err(UnitError::DeadlineExceeded)));
        };
        Pin::new(inner)
            .poll_frame(cx)
            .map_err(|error| UnitError::Failed(error.to_string()))
    }
}

impl Body for GuestBody {
    type Data = Bytes;
    type Error = UnitError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, UnitError>>> {
        let this = self.get_mut();
        if this.hold.is_none() {
            return Poll::Ready(None);
        }

        let polled = match this.poll_failure(cx) {
            Some(error) => Poll::Ready(Some(Err(error))),
            None => this.poll_guest(cx),
        };
        if matches!(polled, Poll::Ready(None | Some(Err(_)))) {
            // The slot is unlocked before the hold is dropped, which locks the unit's `requests`.
            this.hold = None;
            // The guest's body goes now, not when the caller drops this one: it can hold the
            // request's body, which the unit must not keep past the request. It goes once the
            // slot is unlocked, because it can be the answer to a call, whose drop takes locks.
            let rest = this
                .slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            drop(rest);
        }

        polled
    }
}
