//! A stand-in for a machine of a mainframe, on loopback, for the tests that choose what the
//! mainframe says: it gives an operator key its certificate on `JoinService/Join` and answers
//! `OperatorService/GetStatus` with the status a test gives it. It runs no consensus.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use big_iron::transport::{
    Access, BoundListener, DEFAULT_MESSAGE_LIMIT, GrpcMethod, Listener, RouteTable, Services,
};
use big_iron_identity::{Authority, PendingIdentity, Role};
use big_iron_mainframe::api::{JoinRequest, JoinResponse, Joined, MainframeStatus};
use big_iron_mainframe::{Claim, NodeId, Status};
use big_iron_proto::connect::bigiron::v1::{
    JOIN_SERVICE_JOIN_SPEC, JoinService, OPERATOR_SERVICE_GET_STATUS_SPEC, OperatorService,
};
use big_iron_proto::generated::bigiron::v1 as proto;
use connectrpc::{
    ConnectError, Encodable, RequestContext, Response, ServiceRequest, ServiceResult,
};

use crate::formation::TestResult;

/// What a stand-in answers a method it does not list, which the gate never lets through.
const NOT_LISTED: &str = "the stand-in serves only GetStatus";

/// The stand-in's `JoinService`: it gives every operator key its certificate.
struct StandInJoin {
    authority: Arc<Authority>,
}

impl JoinService for StandInJoin {
    async fn join<'a>(
        &'a self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, proto::JoinRequest>,
    ) -> ServiceResult<impl Encodable<proto::JoinResponse> + Send + use<'a>> {
        let JoinRequest { key, claim } = JoinRequest::try_from(request.to_owned_message())
            .map_err(|error| ConnectError::invalid_argument(error.to_string()))?;
        let Claim::Operator { name } = claim else {
            return Err(ConnectError::invalid_argument("only operators"));
        };
        let certificate = self
            .authority
            .issue(&key, &Role::Operator { name })
            .map_err(|error| ConnectError::internal(error.to_string()))?;
        let joined = Joined {
            certificate,
            authority: self.authority.certificate().clone(),
        };
        Response::ok(proto::JoinResponse::from(JoinResponse::Joined(joined)))
    }
}

/// The stand-in's `OperatorService`: `GetStatus` answers with `answer`. It is the only method
/// listed, so the gate never lets the others through.
struct StandInStatus {
    answer: proto::GetStatusResponse,
}

impl OperatorService for StandInStatus {
    async fn get_status<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, proto::GetStatusRequest>,
    ) -> ServiceResult<impl Encodable<proto::GetStatusResponse> + Send + use<'a>> {
        Response::ok(self.answer.clone())
    }

    async fn commission<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, proto::CommissionRequest>,
    ) -> ServiceResult<impl Encodable<proto::CommissionResponse> + Send + use<'a>> {
        Err::<Response<proto::CommissionResponse>, _>(ConnectError::unimplemented(NOT_LISTED))
    }

    async fn deploy<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, proto::DeployRequest>,
    ) -> ServiceResult<impl Encodable<proto::DeployResponse> + Send + use<'a>> {
        Err::<Response<proto::DeployResponse>, _>(ConnectError::unimplemented(NOT_LISTED))
    }

    async fn decommission<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, proto::DecommissionRequest>,
    ) -> ServiceResult<impl Encodable<proto::DecommissionResponse> + Send + use<'a>> {
        Err::<Response<proto::DecommissionResponse>, _>(ConnectError::unimplemented(NOT_LISTED))
    }

    async fn r#move<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, proto::MoveRequest>,
    ) -> ServiceResult<impl Encodable<proto::MoveResponse> + Send + use<'a>> {
        Err::<Response<proto::MoveResponse>, _>(ConnectError::unimplemented(NOT_LISTED))
    }
}

/// A stand-in for a machine of the mainframe of `authority`, on loopback: it answers
/// `OperatorService/GetStatus` with `status`, naming `leader` and saying `connected`.
pub(crate) async fn stand_in(
    authority: &Arc<Authority>,
    node: NodeId,
    leader: &str,
    connected: bool,
    status: Status,
) -> TestResult<Listener> {
    let key = PendingIdentity::generate()?;
    let certificate = authority.issue(&key.public_key(), &Role::Machine { node })?;
    let identity = key.complete(
        certificate,
        authority.certificate().clone(),
        &authority.certificate().fingerprint(),
    )?;

    let join = Arc::new(StandInJoin {
        authority: Arc::clone(authority),
    });
    let answer = MainframeStatus {
        status,
        leader: Some(leader.to_owned()),
        authority: authority.certificate().fingerprint(),
        connected,
    };
    let status = Arc::new(StandInStatus {
        answer: proto::GetStatusResponse::try_from(answer)?,
    });
    let services = Services::new()
        .add(
            join,
            &[GrpcMethod::new(
                JOIN_SERVICE_JOIN_SPEC.procedure,
                Access::Anyone,
                DEFAULT_MESSAGE_LIMIT,
            )],
        )
        .add(
            status,
            &[GrpcMethod::new(
                OPERATOR_SERVICE_GET_STATUS_SPEC.procedure,
                Access::OperatorOnly,
                DEFAULT_MESSAGE_LIMIT,
            )],
        );

    let bound = BoundListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
    let table = RouteTable {
        routes: Vec::new(),
        services,
    };
    Ok(bound.serve(&identity, table)?)
}
