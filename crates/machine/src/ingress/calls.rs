//! The calls this machine's units make. A unit calls another app with an ordinary HTTP request to
//! `http://<app>.internal/...`, and the units hand the request to [`Calls`], which routes it with
//! [`Ingress::answer`] like any request for the app, wherever its unit runs. Every other outbound
//! request is refused.
//!
//! A call differs from a request from outside in three ways. It does not wait for a turn at its
//! callee unless the callee is frozen for a move: when no turn is free it is answered 503, the app
//! is busy, so requests that call their own app cannot hold every turn waiting for one. It is
//! refused beyond [`MAX_HOPS`] calls deep, so calls cannot loop without end. And it waits no
//! longer than its caller's deadline, which the units also hold the call to: the caller then gets
//! a timeout, while the callee's unit runs the request under its own limit and finishes on its
//! own. The callee sees how deep the call is in `x-big-iron-hops` and the calling app in
//! `x-big-iron-caller`; both go with the request when it is passed to another machine.

use std::sync::{Arc, OnceLock, Weak};

use big_iron_mainframe::AppName;
use big_iron_units::{
    Caller, Outbound, OutboundRefusal, OutboundReply, Queue, UnitBody, UnitError,
};
use http_body_util::BodyExt;
use hyper::header::HeaderValue;
use hyper::http::uri::PathAndQuery;
use hyper::{Request, Response, Uri};
use tokio::time::Instant;

use super::{DRAINING, Hop, Ingress, WAIT_LIMIT, unavailable};

/// How many calls deep a call may be: the request from outside is 0, its call 1.
pub(crate) const MAX_HOPS: u32 = 8;
/// How many calls deep the request is.
const HOPS_HEADER: &str = "x-big-iron-hops";
/// The app whose unit made the call.
const CALLER_HEADER: &str = "x-big-iron-caller";
/// What the host of a call's target ends with, after the name of the app it calls.
const INTERNAL_DOMAIN: &str = ".internal";

/// Where this machine's units send their calls: to the ingress, which needs the units, so the
/// units start first and the ingress is connected once it is made, before any unit loads.
#[derive(Default)]
pub(crate) struct Calls {
    ingress: OnceLock<Weak<Ingress>>,
}

impl Calls {
    /// Sends every call from now on to `ingress`. Only the first connection counts.
    pub(crate) fn connect(&self, ingress: &Arc<Ingress>) {
        // A second connection would be a mistake of the machine's start; the first stays.
        drop(self.ingress.set(Arc::downgrade(ingress)));
    }
}

impl Outbound for Calls {
    fn call(&self, from: &Caller, request: Request<UnitBody>) -> OutboundReply {
        let ingress = self.ingress.get().and_then(Weak::upgrade);
        let from = from.clone();
        Box::pin(async move {
            // The machine is stopping, or was never started.
            let ingress = ingress.ok_or(OutboundRefusal::Unreachable)?;
            ingress.call(&from, request).await
        })
    }
}

impl Ingress {
    /// Routes `request`, a call `from` a unit, to the app its target names, if that is
    /// `http://<app>.internal` of a deployed app and the call is no deeper than [`MAX_HOPS`]. It
    /// waits for a turn only while the callee is frozen, and no later than the caller's deadline.
    /// Once this machine has closed admission the call is answered 503, as any request is.
    async fn call(
        &self,
        from: &Caller,
        mut request: Request<UnitBody>,
    ) -> Result<Response<UnitBody>, OutboundRefusal> {
        let app = callee(request.uri()).ok_or(OutboundRefusal::Denied)?;
        let deployed = self.state.borrow().app(&app).is_some();
        if !deployed || from.hops > MAX_HOPS {
            return Err(OutboundRefusal::Denied);
        }

        let caller = HeaderValue::from_str(&from.app).map_err(|_| OutboundRefusal::Denied)?;
        let target = request
            .uri()
            .path_and_query()
            .map_or("/", PathAndQuery::as_str)
            .parse::<Uri>()
            .map_err(|_| OutboundRefusal::Denied)?;
        *request.uri_mut() = target;
        let headers = request.headers_mut();
        headers.insert(HOPS_HEADER, HeaderValue::from(from.hops));
        headers.insert(CALLER_HEADER, caller);

        let hop = Hop {
            incarnation: None,
            forwards: 0,
            deadline: (Instant::now() + WAIT_LIMIT).min(from.deadline),
            queue: Queue::OnlyWhileFrozen,
        };
        let response = match self.traffic.begin() {
            Some(passing) => self.answer(&app, hop, request, passing).await,
            None => unavailable(DRAINING),
        };
        Ok(response.map(|body| {
            body.map_err(|error| UnitError::Failed(error.to_string()))
                .boxed_unsync()
        }))
    }
}

/// The app a call's target names: `http://<app>.internal`, with no port.
fn callee(target: &Uri) -> Option<AppName> {
    if target.scheme_str() != Some("http") || target.port().is_some() {
        return None;
    }

    target.host()?.strip_suffix(INTERNAL_DOMAIN)?.parse().ok()
}
