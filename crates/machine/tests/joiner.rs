//! The joining machine's side of `JoinService/Join`, against a stand-in for the mainframe that
//! answers as a test tells it: which refusals end the wait, and which do not.

use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use big_iron::config::MachineConfig;
use big_iron::machine::{JoinError, Machine, MachineError};
use big_iron::transport::{
    Access, BoundListener, DEFAULT_MESSAGE_LIMIT, GrpcMethod, Listener, RouteTable, Services,
};
use big_iron_identity::{Authority, JoinAddress, PendingIdentity, Role};
use big_iron_mainframe::Claim;
use big_iron_mainframe::api::{JoinRequest, JoinResponse, Joined};
use big_iron_proto::connect::bigiron::v1::{JOIN_SERVICE_JOIN_SPEC, JoinService};
use big_iron_proto::generated::bigiron::v1 as proto;
use connectrpc::{
    ConnectError, Encodable, ErrorCode, RequestContext, Response, ServiceRequest, ServiceResult,
};
use tokio::time::Instant;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// What the stand-in refuses with until it admits.
const REFUSAL: &str = "the stand-in does not admit this key yet";
const JOINED_WITHIN: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(100);

/// A stand-in for the mainframe: it answers every join request with `refusal` until `admitting`
/// is set, and then issues the certificate the request claims. It counts the requests.
struct StandIn {
    authority: Authority,
    refusal: ErrorCode,
    admitting: AtomicBool,
    asked: AtomicUsize,
}

impl JoinService for StandIn {
    async fn join<'a>(
        &'a self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, proto::JoinRequest>,
    ) -> ServiceResult<impl Encodable<proto::JoinResponse> + Send + use<'a>> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        if !self.admitting.load(Ordering::SeqCst) {
            return Err(ConnectError::new(self.refusal, REFUSAL));
        }

        let JoinRequest { key, claim } = JoinRequest::try_from(request.to_owned_message())
            .map_err(|error| ConnectError::invalid_argument(error.to_string()))?;
        let Claim::Machine { node, .. } = claim else {
            return Err(ConnectError::invalid_argument("only machines"));
        };
        let certificate = self
            .authority
            .issue(&key, &Role::Machine { node })
            .map_err(|error| ConnectError::internal(error.to_string()))?;
        let joined = Joined {
            certificate,
            authority: self.authority.certificate().clone(),
        };
        Response::ok(proto::JoinResponse::from(JoinResponse::Joined(joined)))
    }
}

/// Serves a new stand-in that refuses with `refusal`, on loopback, as machine 1 of its own
/// authority. Returns it, its listener and the join address that names it.
async fn serve(refusal: ErrorCode) -> TestResult<(Arc<StandIn>, Listener, JoinAddress)> {
    let authority = Authority::create()?;
    let key = PendingIdentity::generate()?;
    let certificate = authority.issue(&key.public_key(), &Role::Machine { node: 1 })?;
    let fingerprint = authority.certificate().fingerprint();
    let identity = key.complete(certificate, authority.certificate().clone(), &fingerprint)?;
    let stand_in = Arc::new(StandIn {
        authority,
        refusal,
        admitting: AtomicBool::new(false),
        asked: AtomicUsize::new(0),
    });

    let method = GrpcMethod::new(
        JOIN_SERVICE_JOIN_SPEC.procedure,
        Access::Anyone,
        DEFAULT_MESSAGE_LIMIT,
    );
    let table = RouteTable {
        routes: Vec::new(),
        services: Services::new().add(Arc::clone(&stand_in), &[method]),
    };
    let bound = BoundListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
    let listener = bound.serve(&identity, table)?;
    let address = JoinAddress {
        authority: fingerprint,
        endpoints: vec![listener.address()],
    };
    Ok((stand_in, listener, address))
}

fn joiner(address: JoinAddress) -> MachineConfig {
    MachineConfig {
        name: "joiner".to_owned(),
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        advertise: None,
        found: false,
        join: Some(address),
        operator: None,
        interfaces: Vec::new(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_joiner_keeps_asking_and_joins_once_admitted() -> TestResult {
    let (stand_in, listener, address) = serve(ErrorCode::PermissionDenied).await?;
    let prepared = Machine::prepare(joiner(address.clone())).await?;
    let starting = tokio::spawn(prepared.start());

    // Asked again after a refusal, across the pause between rounds.
    let deadline = Instant::now() + JOINED_WITHIN;
    while stand_in.asked.load(Ordering::SeqCst) < 2 {
        assert!(Instant::now() < deadline, "the joiner stopped asking");
        tokio::time::sleep(POLL).await;
    }

    assert!(!starting.is_finished(), "a refusal ended the wait");

    stand_in.admitting.store(true, Ordering::SeqCst);
    let machine = tokio::time::timeout(JOINED_WITHIN, starting).await???;
    assert_eq!(machine.join_address().authority, address.authority);

    machine.stop().await;
    listener.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_joiner_whose_request_cannot_be_read_stops_and_says_why() -> TestResult {
    let (stand_in, listener, address) = serve(ErrorCode::InvalidArgument).await?;
    let endpoint = listener.address();
    let prepared = Machine::prepare(joiner(address)).await?;

    let started = tokio::time::timeout(JOINED_WITHIN, prepared.start()).await?;
    let error = started.err().ok_or("the joiner joined")?;
    assert!(
        matches!(&error, MachineError::Join(JoinError::BadRequest { endpoint: at, .. }) if *at == endpoint),
        "{error}"
    );
    let message = error.to_string();
    assert!(message.contains(REFUSAL), "{message}");
    assert_eq!(stand_in.asked.load(Ordering::SeqCst), 1);

    listener.stop().await;
    Ok(())
}
