//! The operator's gRPC `OperatorService`: the mainframe's status, commissioning a join code,
//! deploying an app, decommissioning a machine, and beginning a move. Any machine answers it; a
//! command goes to the leader through [`Consensus::propose_through_leader`], because the operator
//! may not be able to reach the leader's own address. A command's outcome, applied or rejected,
//! is the answer.
//!
//! A request converts with the `From` impls of `big_iron_mainframe` and is then checked here:
//! one that does not convert or breaks a rule is refused with `InvalidArgument`, a decommission of
//! a machine no one has is `NotFound`, and a machine that reaches no leader answers
//! `Unavailable`. `Move` is answered as begun only once this machine's own state shows the move's
//! begin, so that a status read from it afterwards does too. It names only a move it began
//! itself, and answers `Unavailable` when it cannot tell whether it began one. Requests carry
//! components and answers carry join codes, so no message is ever formatted or logged.

use std::sync::Arc;
use std::time::Duration;

use big_iron_identity::{IdentityError, JoinCode};
use big_iron_mainframe::api::{
    CommissionRequest, CommissionResponse, DecommissionRequest, DecommissionResponse,
    DeployRequest, MainframeStatus,
};
use big_iron_mainframe::{
    AppCommand, AppName, COMPONENT_LIMIT, Command, InvalidAppName, MachineCommand, MachineStatus,
    MoveCommand, NodeId, Outcome, STALE_MOVE_ID, State,
};
use big_iron_proto::connect::bigiron::v1::{
    OPERATOR_SERVICE_COMMISSION_SPEC, OPERATOR_SERVICE_DECOMMISSION_SPEC,
    OPERATOR_SERVICE_DEPLOY_SPEC, OPERATOR_SERVICE_GET_STATUS_SPEC, OPERATOR_SERVICE_MOVE_SPEC,
    OperatorService,
};
use big_iron_proto::generated::bigiron::v1 as proto;
use connectrpc::{
    ConnectError, Encodable, RequestContext, Response, ServiceRequest, ServiceResult,
};
use tokio::sync::watch;

use crate::consensus::Consensus;
use crate::join::unix_now;
use crate::transport::{Access, DEFAULT_MESSAGE_LIMIT, GrpcMethod};

/// The largest `Deploy` message: a component of 16 MiB, its name and port, and room to spare.
const DEPLOY_LIMIT: usize = 17 * 1024 * 1024;
/// How every WebAssembly component begins: the magic `\0asm`, then the component encoding's
/// version and layer. A core module has another layer.
const COMPONENT_HEADER: [u8; 8] = [0x00, 0x61, 0x73, 0x6d, 0x0d, 0x00, 0x01, 0x00];
/// How long a commission lasts: 15 minutes.
const COMMISSION_LIFETIME: u64 = 15 * 60;
/// How many times `Move` proposes a move that was rejected for an id that is not the next one.
const MOVE_ATTEMPTS: usize = 5;
/// How long `Move` waits for this machine's state to show the move begun under the id it
/// proposed. The leader has applied it already; this machine hears of it with its next messages.
const SHOWN_WITHIN: Duration = Duration::from_secs(5);

/// The methods of `OperatorService`, all for operators only.
pub(crate) const METHODS: [GrpcMethod; 5] = [
    GrpcMethod::new(
        OPERATOR_SERVICE_GET_STATUS_SPEC.procedure,
        Access::OperatorOnly,
        DEFAULT_MESSAGE_LIMIT,
    ),
    GrpcMethod::new(
        OPERATOR_SERVICE_COMMISSION_SPEC.procedure,
        Access::OperatorOnly,
        DEFAULT_MESSAGE_LIMIT,
    ),
    GrpcMethod::new(
        OPERATOR_SERVICE_DEPLOY_SPEC.procedure,
        Access::OperatorOnly,
        DEPLOY_LIMIT,
    ),
    GrpcMethod::new(
        OPERATOR_SERVICE_DECOMMISSION_SPEC.procedure,
        Access::OperatorOnly,
        DEFAULT_MESSAGE_LIMIT,
    ),
    GrpcMethod::new(
        OPERATOR_SERVICE_MOVE_SPEC.procedure,
        Access::OperatorOnly,
        DEFAULT_MESSAGE_LIMIT,
    ),
];

/// The `OperatorService` this machine serves. The gate lets only operators call it, so no
/// method looks at the caller.
pub(crate) struct Operations {
    pub(crate) consensus: Arc<Consensus>,
}

impl OperatorService for Operations {
    /// The status from this machine's copy of the state, and whether this machine is in contact
    /// with the mainframe.
    async fn get_status<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, proto::GetStatusRequest>,
    ) -> ServiceResult<impl Encodable<proto::GetStatusResponse> + Send + use<'a>> {
        let state = Arc::clone(&self.consensus.state().borrow());
        let Some(authority) = state.authority() else {
            return Err(ConnectError::unavailable(
                "this machine has not caught up with the mainframe yet",
            ));
        };
        let leader = self
            .consensus
            .leader()
            .and_then(|leader| state.machine(leader.node))
            .map(|record| record.info.name.clone());
        let status = MainframeStatus {
            status: state.status(),
            leader,
            authority: authority.certificate().fingerprint(),
            connected: self.consensus.connected(),
        };
        let message = proto::GetStatusResponse::try_from(status).map_err(|error| {
            ConnectError::internal(format!("the status does not convert: {error}"))
        })?;
        Response::ok(message)
    }

    /// Commissions one join code, as the operator typed it, for 15 minutes from now.
    async fn commission<'a>(
        &'a self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, proto::CommissionRequest>,
    ) -> ServiceResult<impl Encodable<proto::CommissionResponse> + Send + use<'a>> {
        let CommissionRequest { code } = CommissionRequest::from(request.to_owned_message());
        let code: JoinCode = code
            .parse()
            .map_err(|error: IdentityError| ConnectError::invalid_argument(error.to_string()))?;
        let issued_at = unix_now();
        let expires_at = issued_at + COMMISSION_LIFETIME;
        let command = Command::Machine(MachineCommand::Commission {
            code,
            issued_at,
            expires_at,
        });
        let outcome = self
            .consensus
            .propose_through_leader(command)
            .await
            .map_err(|error| ConnectError::unavailable(error.to_string()))?;
        Response::ok(proto::CommissionResponse::from(CommissionResponse {
            outcome,
            code,
            expires_at,
        }))
    }

    /// Deploys an app. What is plainly wrong is refused here, before it is replicated to every
    /// machine; the replicated state checks the port, the size and the storage budget itself.
    async fn deploy<'a>(
        &'a self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, proto::DeployRequest>,
    ) -> ServiceResult<impl Encodable<proto::DeployResponse> + Send + use<'a>> {
        let DeployRequest {
            name,
            port,
            component,
        } = DeployRequest::try_from(request.to_owned_message()).map_err(|error| {
            ConnectError::invalid_argument(format!("the deploy request does not convert: {error}"))
        })?;
        let name: AppName = name
            .parse()
            .map_err(|error: InvalidAppName| ConnectError::invalid_argument(error.to_string()))?;
        if !component.bytes().starts_with(&COMPONENT_HEADER) {
            return Err(ConnectError::invalid_argument(
                "the file is not a WebAssembly component: it does not begin with the component \
                 header",
            ));
        }

        if component.bytes().len() > COMPONENT_LIMIT {
            return Err(ConnectError::invalid_argument(
                "the component is larger than 16 MiB",
            ));
        }

        let command = Command::App(AppCommand::Deploy {
            name,
            port,
            component,
        });
        let outcome = self
            .consensus
            .propose_through_leader(command)
            .await
            .map_err(|error| ConnectError::unavailable(error.to_string()))?;
        Response::ok(proto::DeployResponse::from(outcome))
    }

    /// Retires the machine with a name for good by proposing `Drain` for it: nothing is placed
    /// on it or moved to it, its units move to other machines with their state, and once it
    /// holds nothing and the requests through it are answered it marks itself down (see
    /// [`crate::drain`]). From there it is what happens to any machine marked down: it stops
    /// itself, and its vote goes to a spare if there is one. The answer comes when the drain
    /// has begun, not when it ends, and names the node it was proposed for.
    ///
    /// What `Drain` does is decided when it is applied, not from this machine's view, which may
    /// be behind: a machine still joining is marked down, one draining or down already is left as
    /// it is and the answer is applied, so a request repeated after its answer was lost, or a
    /// second operator, is told the retirement is under way. A drain that would leave the voters
    /// without a majority is rejected with what to do. A name that only machines already down
    /// have is applied with no node: the machine named may have stopped itself and cut its own
    /// answer off, so the operator asks the next endpoint, which must not report the retirement
    /// that happened as a failure.
    async fn decommission<'a>(
        &'a self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, proto::DecommissionRequest>,
    ) -> ServiceResult<impl Encodable<proto::DecommissionResponse> + Send + use<'a>> {
        let DecommissionRequest { name } = DecommissionRequest::from(request.to_owned_message());
        // A machine started again joins under a new node id, so a name can belong to machines
        // that are down as well as to the one that is not.
        let state = Arc::clone(&self.consensus.state().borrow());
        let named: Vec<(NodeId, MachineStatus)> = state
            .machines()
            .filter(|(_, record)| record.info.name == name)
            .map(|(node, record)| (node, record.status))
            .collect();
        if named.is_empty() {
            return Err(ConnectError::not_found(format!(
                "there is no machine named {name}"
            )));
        }

        let live: Vec<NodeId> = named
            .into_iter()
            .filter(|(_, status)| *status != MachineStatus::Down)
            .map(|(node, _)| node)
            .collect();
        let response = match live[..] {
            [] => DecommissionResponse {
                outcome: Outcome::Applied,
                node: None,
            },

            [node] => {
                let drain = Command::Machine(MachineCommand::Drain { node });
                let outcome = self
                    .consensus
                    .propose_through_leader(drain)
                    .await
                    .map_err(|error| ConnectError::unavailable(error.to_string()))?;
                DecommissionResponse {
                    outcome,
                    node: Some(node),
                }
            }

            _ => DecommissionResponse {
                outcome: Outcome::Rejected {
                    reason: format!("more than one machine that is not down is named {name}"),
                },
                node: None,
            },
        };
        Response::ok(proto::DecommissionResponse::from(response))
    }

    /// Begins moving an app's unit to the one machine that is up with the name given. The move
    /// takes the id this machine's state says is next, which may lag behind the leader's. The
    /// proposal is then applied, or rejected as stale because the id is used; either way the
    /// leader's state has a move begun under that id, and the answer waits until this machine's
    /// state does too.
    ///
    /// A stale rejection does not say whose move has the id: a proposal that had been committed
    /// is refused the same way when it is made again, as after its answer was lost. So
    /// [`began_here`] reads the state's record of the id:
    ///
    /// - It is of this proposal: the move has begun.
    /// - It is of another: it tries again with the next id, at most [`MOVE_ATTEMPTS`] times in
    ///   all.
    /// - There is none, as after a deploy of the app or a later move of it: the move may have
    ///   begun, which is what the answer says, and nothing more is proposed.
    ///
    /// The answer is the outcome and, when applied, the move's id: the unit moves after the
    /// answer, by the machine that has it.
    async fn r#move<'a>(
        &'a self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, proto::MoveRequest>,
    ) -> ServiceResult<impl Encodable<proto::MoveResponse> + Send + use<'a>> {
        let app: AppName = request
            .app
            .parse()
            .map_err(|error: InvalidAppName| ConnectError::invalid_argument(error.to_string()))?;
        let mut states = self.consensus.state();
        let to = up_machine(&states.borrow(), request.machine)?;
        let mut outcome = Outcome::Rejected {
            reason: STALE_MOVE_ID.to_owned(),
        };
        let mut begun = None;
        for _ in 0..MOVE_ATTEMPTS {
            let proposal = Proposal {
                id: states.borrow_and_update().next_move_id(),
                app: &app,
                to,
                started_at: unix_now(),
            };
            let begin = Command::Move(MoveCommand::Begin {
                id: proposal.id,
                app: app.clone(),
                to,
                now: proposal.started_at,
            });
            outcome = self
                .consensus
                .propose_through_leader(begin)
                .await
                .map_err(|error| ConnectError::unavailable(error.to_string()))?;
            match &outcome {
                Outcome::Applied => {}
                Outcome::Rejected { reason } if reason.starts_with(STALE_MOVE_ID) => {}
                Outcome::Rejected { .. } => break,
            }

            let state = shows_begin(&mut states, &app, proposal.id).await?;
            if outcome == Outcome::Applied || began_here(&state, &proposal)? {
                outcome = Outcome::Applied;
                begun = Some(proposal.id);
                break;
            }
        }

        Response::ok(proto::MoveResponse {
            outcome: proto::Outcome::from(outcome).into(),
            move_id: begun,
            ..Default::default()
        })
    }
}

/// A move an endpoint proposes to begin: what it chose for it.
struct Proposal<'a> {
    id: u64,
    app: &'a AppName,
    to: NodeId,
    /// This machine's clock as it proposed, which the state keeps as the move's start.
    started_at: u64,
}

/// This machine's state once it shows that move `id` has begun, waiting for that at most
/// [`SHOWN_WITHIN`]. `Unavailable` otherwise, as a move of `app` may have begun under that id.
async fn shows_begin(
    states: &mut watch::Receiver<Arc<State>>,
    app: &AppName,
    id: u64,
) -> Result<Arc<State>, ConnectError> {
    let shown = states.wait_for(|state| state.last_move_id() >= id);
    match tokio::time::timeout(SHOWN_WITHIN, shown).await {
        Ok(Ok(state)) => Ok(Arc::clone(&state)),
        Ok(Err(_)) => Err(ConnectError::unavailable("this machine is stopping")),
        Err(_) => Err(ConnectError::unavailable(format!(
            "move {id} of {app} may have begun: this machine's state does not show it yet"
        ))),
    }
}

/// Whether the move `state` has under the id of `proposal` is the one proposed. `state` must show
/// the id as begun.
///
/// A record of the id, of a move in progress or ended, is the proposal's when app, target and
/// start time all agree. The endpoint chooses the start time when it proposes, and the state
/// keeps it with the move and with its end, so it tells apart proposals that agree on the rest.
/// Start times are whole seconds: two endpoints asked for the same move of the same app to the
/// same target within one second of their clocks cannot be told apart, and both are answered with
/// the one move that began, which is what both operators asked for.
///
/// A record that differs, or one of the id under another app, is someone else's. With no record
/// of the id at all, a deploy cleared it or a later move of the app replaced it, and nothing can
/// tell whose it was.
///
/// # Errors
///
/// `Unavailable`, saying that the move may have begun, when the state keeps no record of the id.
fn began_here(state: &State, proposal: &Proposal<'_>) -> Result<bool, ConnectError> {
    let Proposal {
        id,
        app,
        to,
        started_at,
    } = *proposal;
    let in_progress = state
        .moving(app)
        .filter(|moving| moving.id == id)
        .map(|moving| (moving.to, moving.started_at));
    let ended = state
        .last_move(app)
        .filter(|last| last.id == id)
        .map(|last| (last.to, last.started_at));
    if let Some(recorded) = in_progress.or(ended) {
        return Ok(recorded == (to, started_at));
    }

    let another_apps = state.apps().any(|(other, _)| {
        state.moving(other).is_some_and(|moving| moving.id == id)
            || state.last_move(other).is_some_and(|last| last.id == id)
    });
    if another_apps {
        return Ok(false);
    }

    Err(ConnectError::unavailable(format!(
        "move {id} of {app} may have begun: the state keeps no record that tells"
    )))
}

/// The node of the one machine named `name` that is up. A machine started again joins under a new
/// node id, so a name can belong to machines that are down as well as to the one that is up.
fn up_machine(state: &State, name: &str) -> Result<NodeId, ConnectError> {
    let up: Vec<NodeId> = state
        .machines()
        .filter(|(_, record)| record.info.name == name && record.status == MachineStatus::Up)
        .map(|(node, _)| node)
        .collect();
    match up[..] {
        [node] => Ok(node),
        [] => Err(ConnectError::not_found(format!(
            "there is no machine named {name} that is up"
        ))),
        _ => Err(ConnectError::failed_precondition(format!(
            "more than one machine that is up is named {name}"
        ))),
    }
}
