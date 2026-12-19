//! A machine that only takes what is sent to it, for the test of what one machine passes on to the
//! next. It is admitted like any machine, answers `UnitService` so that a move to it completes,
//! and keeps the headers of every request passed to its `/unit/` route. It runs no consensus, so
//! the leader marks it down 15 s after it is admitted: a test has that long.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use bi::Operator;
use big_iron::transport::{
    Access, BoundListener, DEFAULT_MESSAGE_LIMIT, GrpcMethod, Listener, ResponseBody, Route,
    RouteTable, Services,
};
use big_iron_identity::AuthorityFingerprint;
use big_iron_mainframe::{MachineInfo, NodeId};
use big_iron_proto::connect::bigiron::v1::{
    UNIT_SERVICE_PREPARE_SPEC, UNIT_SERVICE_RECEIVE_SPEC, UnitService,
};
use big_iron_proto::generated::bigiron::v1 as proto;
use connectrpc::{Encodable, RequestContext, Response, ServiceRequest, ServiceResult};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::http::HeaderMap;
use tokio::sync::mpsc;

use crate::formation::TestResult;
use crate::machine_identity::admitted;

/// The name the machine joins under.
pub(crate) const NAME: &str = "next";
/// The node it joins as.
const NODE: NodeId = 9_000_003;
/// What it answers a request passed on to it with.
pub(crate) const ANSWER: &str = "taken\n";

/// The `UnitService` that takes every unit and keeps none.
struct Takes;

impl UnitService for Takes {
    async fn prepare<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, proto::PrepareRequest>,
    ) -> ServiceResult<impl Encodable<proto::PrepareResponse> + Send + use<'a>> {
        Response::ok(proto::PrepareResponse::default())
    }

    async fn receive<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, proto::ReceiveRequest>,
    ) -> ServiceResult<impl Encodable<proto::ReceiveResponse> + Send + use<'a>> {
        Response::ok(proto::ReceiveResponse::default())
    }
}

/// The machine, listening.
pub(crate) struct NextMachine {
    pub(crate) listener: Listener,
    /// The headers of each request passed on to it, in the order they arrived.
    pub(crate) passed_on: mpsc::UnboundedReceiver<HeaderMap>,
}

impl NextMachine {
    /// Listens on loopback, is commissioned by `operator` and admitted by the machine at `at` of
    /// the mainframe of `authority` under the name [`NAME`], and serves.
    pub(crate) async fn join(
        operator: &Operator,
        authority: &AuthorityFingerprint,
        at: SocketAddr,
    ) -> TestResult<NextMachine> {
        let bound = BoundListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
        let info = MachineInfo {
            name: NAME.to_owned(),
            address: bound.address(),
            arch: "test".to_owned(),
        };
        let identity = admitted(operator, authority, at, NODE, info).await?;

        let (keep, passed_on) = mpsc::unbounded_channel();
        let unit_route = Route::new(
            "/unit/",
            Access::MachineOnly,
            DEFAULT_MESSAGE_LIMIT,
            move |_caller, request| {
                let sent = keep.send(request.headers().clone()).is_ok();
                async move {
                    let body = Full::new(Bytes::from(if sent { ANSWER } else { "" }));
                    hyper::Response::new(ResponseBody::new(body.map_err(|never| match never {})))
                }
            },
        );
        let services = Services::new().add(
            Arc::new(Takes),
            &[
                GrpcMethod::new(
                    UNIT_SERVICE_PREPARE_SPEC.procedure,
                    Access::MachineOnly,
                    DEFAULT_MESSAGE_LIMIT,
                ),
                GrpcMethod::new(
                    UNIT_SERVICE_RECEIVE_SPEC.procedure,
                    Access::MachineOnly,
                    DEFAULT_MESSAGE_LIMIT,
                ),
            ],
        );
        let table = RouteTable {
            routes: vec![unit_route],
            services,
        };
        Ok(NextMachine {
            listener: bound.serve(&identity, table)?,
            passed_on,
        })
    }
}
