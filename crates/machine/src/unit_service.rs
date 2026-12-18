//! The target's half of a move: the gRPC `UnitService`, which the machine that has an app's unit
//! calls on the machine the unit is moving to. Both methods are for machines only, and answer only
//! while this machine's own replicated state shows the move, by id, in progress towards it, placed
//! on the caller. The state may be a moment behind the caller's, so a call waits up to
//! [`STATE_WAIT`] for it, and ends early when the state shows that move id began and is over.
//!
//! This service never serves a unit. `Receive` restores one frozen, out of anyone's reach, and
//! hands it to the reconciler with [`Local::hold`] before it answers; the reconciler adopts it
//! when the state places the app here, and drops it when the state shows the move gone. A refusal
//! is `FailedPrecondition`, except a `Prepare` for a component this machine cannot run, which is
//! [`CANNOT_RUN`].
//!
//! Restores are one at a time, and each has [`FROZEN_LIMIT`], so the turn is always released. A
//! `Receive` is checked before it waits for its turn to restore, so a call that would be refused
//! holds up no other, and checked again when the turn comes, as the move may have ended meanwhile.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use big_iron_mainframe::{AppName, InvalidAppName, NodeId, State};
use big_iron_proto::connect::bigiron::v1::{
    UNIT_SERVICE_PREPARE_SPEC, UNIT_SERVICE_RECEIVE_SPEC, UnitService,
};
use big_iron_proto::generated::bigiron::v1 as proto;
use big_iron_units::{Snapshot, Units};
use connectrpc::{
    ConnectError, Encodable, ErrorCode, RequestContext, Response, ServiceRequest, ServiceResult,
};
use tokio::sync::{Mutex, watch};

use crate::local::Local;
use crate::moves::FROZEN_LIMIT;
use crate::transport::{Access, Caller, DEFAULT_MESSAGE_LIMIT, GrpcMethod};

/// The largest `Receive` message: a unit at its cap of 64 MiB, its code and the header.
pub(crate) const RECEIVE_LIMIT: usize = 96 * 1024 * 1024;
/// How long a call waits for this machine's state to show the move: the caller may have read a
/// newer state than this machine has.
const STATE_WAIT: Duration = Duration::from_secs(2);

/// The methods of `UnitService`, both for machines only.
pub(crate) const METHODS: [GrpcMethod; 2] = [
    GrpcMethod::new(
        UNIT_SERVICE_PREPARE_SPEC.procedure,
        Access::MachineOnly,
        DEFAULT_MESSAGE_LIMIT,
    ),
    GrpcMethod::new(
        UNIT_SERVICE_RECEIVE_SPEC.procedure,
        Access::MachineOnly,
        RECEIVE_LIMIT,
    ),
];

/// The status of a `Prepare` refused because this machine cannot run the component. The source
/// tells it from every other refusal by this status alone. Nothing else answers a `Prepare` with
/// it: the other refusals are `FailedPrecondition` (the state does not show the move),
/// `PermissionDenied`, `InvalidArgument`, `Unavailable` and `Internal`, and no layer between the
/// two machines uses it either.
pub(crate) const CANNOT_RUN: ErrorCode = ErrorCode::OutOfRange;

/// The `UnitService` this machine serves.
pub(crate) struct Handover {
    node: NodeId,
    units: Arc<Units>,
    state: watch::Receiver<Arc<State>>,
    local: Local,
    /// The move of each app whose snapshot this service handed to the reconciler last. Held for
    /// the whole of a `Receive`, so a second copy of a snapshot finds the first one done.
    received: Mutex<BTreeMap<AppName, u64>>,
}

impl Handover {
    pub(crate) fn new(
        node: NodeId,
        units: Arc<Units>,
        state: watch::Receiver<Arc<State>>,
        local: Local,
    ) -> Handover {
        Handover {
            node,
            units,
            state,
            local,
            received: Mutex::new(BTreeMap::new()),
        }
    }

    /// Checks a call: the caller is a machine, the app's name is valid, and, waiting up to
    /// [`STATE_WAIT`] for it, this machine's state shows what [`Handover::shown`] asks. Returns
    /// the app, the caller and that state.
    async fn expect(
        &self,
        ctx: &RequestContext,
        app: &str,
        move_id: u64,
    ) -> Result<(AppName, NodeId, Arc<State>), ConnectError> {
        let Some(Caller::Machine { node: caller }) = ctx.extensions().get::<Caller>() else {
            return Err(ConnectError::permission_denied(
                "only a machine may call UnitService",
            ));
        };
        let caller = *caller;
        let app: AppName = app
            .parse()
            .map_err(|error: InvalidAppName| ConnectError::invalid_argument(error.to_string()))?;

        let node = self.node;
        let mut states = self.state.clone();
        // A wait that runs out leaves the check below to refuse with the state as it is.
        if let Ok(Err(_)) = tokio::time::timeout(
            STATE_WAIT,
            states.wait_for(|state| {
                shows(state, node, &app, move_id) || state.next_move_id() > move_id
            }),
        )
        .await
        {
            return Err(ConnectError::unavailable("this machine is stopping"));
        }

        let state = self.shown(&app, move_id, caller)?;
        Ok((app, caller, state))
    }

    /// The latest state, if it shows move `move_id` of `app` in progress towards this machine,
    /// with the app placed on `caller`.
    fn shown(
        &self,
        app: &AppName,
        move_id: u64,
        caller: NodeId,
    ) -> Result<Arc<State>, ConnectError> {
        let state = Arc::clone(&self.state.borrow());
        if !shows(&state, self.node, app, move_id) {
            return Err(ConnectError::failed_precondition(format!(
                "this machine's state does not show move {move_id} of {app} in progress towards it"
            )));
        }

        if state.placement(app).map(|placement| placement.node) != Some(caller) {
            return Err(ConnectError::permission_denied(
                "the caller is not the machine the app is placed on",
            ));
        }

        Ok(state)
    }
}

/// Whether `state` shows move `move_id` of `app` in progress towards `node`.
fn shows(state: &State, node: NodeId, app: &AppName, move_id: u64) -> bool {
    state
        .moving(app)
        .is_some_and(|moving| moving.id == move_id && moving.to == node)
}

impl UnitService for Handover {
    /// Compiles and starts a unit of the app's deployed component, which nothing reaches, and
    /// drops it again, which stops it: proof that this machine can run it, found before the
    /// source pauses anything. The units have no way to compile without starting.
    async fn prepare<'a>(
        &'a self,
        ctx: RequestContext,
        request: ServiceRequest<'_, proto::PrepareRequest>,
    ) -> ServiceResult<impl Encodable<proto::PrepareResponse> + Send + use<'a>> {
        let (app, _, state) = self.expect(&ctx, request.app, request.move_id).await?;
        let record = state.app(&app).ok_or_else(|| {
            ConnectError::internal("a move is in progress for an app with no record")
        })?;
        let loaded = self.units.load(record.component.bytes()).await;
        loaded.map(drop).map_err(|error| {
            ConnectError::new(
                CANNOT_RUN,
                format!("this machine cannot run {app}: {error}"),
            )
        })?;
        Response::ok(proto::PrepareResponse::default())
    }

    /// Restores the snapshot frozen and hands the unit to the reconciler, before it answers: the
    /// source proposes the move's completion only once it has the answer, so the reconciler has
    /// the unit before any state that places the app here. A snapshot of a move already handed
    /// over is answered with success and nothing else. The state is looked at again after the
    /// restore, which takes seconds: a move that ended meanwhile leaves nothing here.
    async fn receive<'a>(
        &'a self,
        ctx: RequestContext,
        request: ServiceRequest<'_, proto::ReceiveRequest>,
    ) -> ServiceResult<impl Encodable<proto::ReceiveResponse> + Send + use<'a>> {
        let move_id = request.move_id;
        let (app, caller, _) = self.expect(&ctx, request.app, move_id).await?;
        let mut received = self.received.lock().await;
        let state = self.shown(&app, move_id, caller)?;
        if received.get(&app) == Some(&move_id) {
            return Response::ok(proto::ReceiveResponse::default());
        }

        let record = state.app(&app).ok_or_else(|| {
            ConnectError::internal("a move is in progress for an app with no record")
        })?;
        // The snapshot is read only for a move this machine's state shows.
        let snapshot = Snapshot::from_bytes(request.snapshot).map_err(|error| {
            ConnectError::invalid_argument(format!("the snapshot is unreadable: {error}"))
        })?;

        // The source's limit ends a move: its call has what is left of `FROZEN_LIMIT` after the
        // capture. When that runs out, the call's deadline here, or the reset of its stream,
        // drops this handler and the restore with it. So the limit below only releases the lock
        // for a call whose deadline is later. A dropped restore unloads what it had started;
        // a compilation, on a blocking thread, cannot be stopped and finishes unused.
        let restoring = self.units.restore(&snapshot, record.component.bytes());
        let unit = tokio::time::timeout(FROZEN_LIMIT, restoring)
            .await
            .map_err(|_| {
                ConnectError::deadline_exceeded(format!(
                    "this machine did not restore {app} within {FROZEN_LIMIT:?}"
                ))
            })?
            .map_err(|error| {
                ConnectError::failed_precondition(format!(
                    "this machine cannot restore {app}: {error}"
                ))
            })?;
        tracing::info!(%app, move_id, kind = ?unit.kind(), unit = %unit.id(), "restored the unit a move carries");

        // Returning drops the unit, which stops it.
        if !shows(&self.state.borrow(), self.node, &app, move_id) {
            return Err(ConnectError::failed_precondition(format!(
                "move {move_id} of {app} ended while its unit was restored"
            )));
        }

        received.insert(app.clone(), move_id);
        self.local.hold(&app, move_id, unit);
        Response::ok(proto::ReceiveResponse::default())
    }
}
