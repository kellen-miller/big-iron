//! The operator's routes: the mainframe's status, commissioning a join code, deploying an app,
//! and decommissioning a machine. Any machine answers them; a command goes to the leader through
//! [`Consensus::propose_through_leader`], because the operator may not be able to reach the
//! leader's own address.

use std::sync::Arc;

use big_iron_identity::JoinCode;
use big_iron_mainframe::api::{CommissionRequest, Commissioned, DeployRequest, MainframeStatus};
use big_iron_mainframe::{
    AppName, COMPONENT_LIMIT, Command, MachineStatus, NodeId, OVER_BUDGET, Outcome,
};
use hyper::StatusCode;

use crate::consensus::Consensus;
use crate::join::unix_now;
use crate::transport::{Access, Route, Routes, json_response, read_json, refusal};

const STATUS_PATH: &str = "/api/status";
const COMMISSIONS_PATH: &str = "/api/commissions";
const APPS_PATH: &str = "/api/apps";
/// `/api/machines/<name>/decommission`.
const MACHINES_PATH: &str = "/api/machines/";
const DECOMMISSION: &str = "/decommission";
/// The largest `/api/commissions` and `/api/machines/` body.
const BODY_LIMIT: usize = 64 * 1024;
/// The largest `/api/apps` body: a component of 16 MiB is about 21.4 MiB as base64 in JSON.
const DEPLOY_LIMIT: usize = 24 * 1024 * 1024;
/// How every WebAssembly component begins: the magic `\0asm`, then the component encoding's
/// version and layer. A core module has another layer.
const COMPONENT_HEADER: [u8; 8] = [0x00, 0x61, 0x73, 0x6d, 0x0d, 0x00, 0x01, 0x00];
/// How long a commission lasts: 15 minutes.
const COMMISSION_LIFETIME: u64 = 15 * 60;

/// `GET /api/status`, `POST /api/commissions`, `POST /api/apps` and
/// `POST /api/machines/<name>/decommission`, all for operators only.
pub(crate) fn routes(consensus: &Arc<Consensus>) -> Routes {
    let for_status = Arc::clone(consensus);
    let for_commissions = Arc::clone(consensus);
    let for_apps = Arc::clone(consensus);
    let for_machines = Arc::clone(consensus);

    // The status from this machine's copy of the state. The body is never read.
    let status = Route::new(
        STATUS_PATH,
        Access::OperatorOnly,
        0,
        move |_caller, _request| {
            let consensus = Arc::clone(&for_status);
            async move {
                let state = Arc::clone(&consensus.state().borrow());
                let Some(authority) = state.authority() else {
                    return refusal(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "this machine has not caught up with the mainframe yet",
                    );
                };
                let leader = consensus
                    .leader()
                    .and_then(|leader| state.machine(leader.node))
                    .map(|record| record.info.name.clone());
                json_response(
                    StatusCode::OK,
                    &MainframeStatus {
                        status: state.status(),
                        leader,
                        authority: authority.certificate().fingerprint(),
                        connected: consensus.connected(),
                    },
                )
            }
        },
    );

    // Commissions one join code, as the operator typed it, for 15 minutes from now.
    let commissions = Route::new(
        COMMISSIONS_PATH,
        Access::OperatorOnly,
        BODY_LIMIT,
        move |_caller, request| {
            let consensus = Arc::clone(&for_commissions);
            async move {
                let CommissionRequest { code } = match read_json(request).await {
                    Ok(request) => request,
                    Err(refused) => return refused,
                };
                let code: JoinCode = match code.parse() {
                    Ok(code) => code,
                    Err(error) => return refusal(StatusCode::BAD_REQUEST, &error.to_string()),
                };
                let issued_at = unix_now();
                let expires_at = issued_at + COMMISSION_LIFETIME;
                let command = Command::Commission {
                    code,
                    issued_at,
                    expires_at,
                };
                match consensus.propose_through_leader(command).await {
                    Ok(Outcome::Applied) => {
                        json_response(StatusCode::OK, &Commissioned { code, expires_at })
                    }

                    Ok(Outcome::Rejected { reason }) => refusal(StatusCode::CONFLICT, &reason),
                    Err(error) => refusal(StatusCode::SERVICE_UNAVAILABLE, &error.to_string()),
                }
            }
        },
    );

    // Deploys an app. What is plainly wrong is refused here, before it is replicated to every
    // machine; the replicated state checks the port, the size and the storage budget itself.
    let apps = Route::new(
        APPS_PATH,
        Access::OperatorOnly,
        DEPLOY_LIMIT,
        move |_caller, request| {
            let consensus = Arc::clone(&for_apps);
            async move {
                let DeployRequest {
                    name,
                    port,
                    component,
                } = match read_json(request).await {
                    Ok(request) => request,
                    Err(refused) => return refused,
                };
                let name: AppName = match name.parse() {
                    Ok(name) => name,
                    Err(error) => return refusal(StatusCode::BAD_REQUEST, &error.to_string()),
                };
                if !component.bytes().starts_with(&COMPONENT_HEADER) {
                    return refusal(
                        StatusCode::BAD_REQUEST,
                        "the file is not a WebAssembly component: it does not begin with the \
                         component header",
                    );
                }

                if component.bytes().len() > COMPONENT_LIMIT {
                    return refusal(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "the component is larger than 16 MiB",
                    );
                }

                let command = Command::DeployApp {
                    name,
                    port,
                    component,
                };
                match consensus.propose_through_leader(command).await {
                    Ok(outcome @ Outcome::Applied) => json_response(StatusCode::OK, &outcome),
                    Ok(Outcome::Rejected { reason }) if reason.starts_with(OVER_BUDGET) => {
                        refusal(StatusCode::INSUFFICIENT_STORAGE, &reason)
                    }

                    Ok(Outcome::Rejected { reason }) => refusal(StatusCode::CONFLICT, &reason),
                    Err(error) => refusal(StatusCode::SERVICE_UNAVAILABLE, &error.to_string()),
                }
            }
        },
    );

    // Retires the machine with a name for good: `POST /api/machines/<name>/decommission` marks it
    // down. From there it is what happens to any machine marked down: its units move, it stops
    // itself, and its vote goes to a spare if there is one. The body is never read.
    let machines = Route::new(
        MACHINES_PATH,
        Access::OperatorOnly,
        BODY_LIMIT,
        move |_caller, request| {
            let consensus = Arc::clone(&for_machines);
            async move {
                let Some(name) = request
                    .uri()
                    .path()
                    .strip_prefix(MACHINES_PATH)
                    .and_then(|rest| rest.strip_suffix(DECOMMISSION))
                else {
                    return refusal(StatusCode::NOT_FOUND, "no such route");
                };
                // A machine started again joins under a new node id, so a name can belong to
                // machines that are down as well as to the one that is not.
                let state = Arc::clone(&consensus.state().borrow());
                let named: Vec<(NodeId, MachineStatus)> = state
                    .machines()
                    .filter(|(_, record)| record.info.name == name)
                    .map(|(node, record)| (node, record.status))
                    .collect();
                if named.is_empty() {
                    return refusal(
                        StatusCode::NOT_FOUND,
                        &format!("there is no machine named {name}"),
                    );
                }

                let live: Vec<NodeId> = named
                    .into_iter()
                    .filter(|(_, status)| *status != MachineStatus::Down)
                    .map(|(node, _)| node)
                    .collect();
                let [node] = live[..] else {
                    let reason = if live.is_empty() {
                        format!("the machine {name} is already down")
                    } else {
                        format!("more than one machine that is not down is named {name}")
                    };
                    return refusal(StatusCode::CONFLICT, &reason);
                };

                match consensus
                    .propose_through_leader(Command::MarkMachineDown { node })
                    .await
                {
                    Ok(outcome @ Outcome::Applied) => json_response(StatusCode::OK, &outcome),
                    Ok(Outcome::Rejected { reason }) => refusal(StatusCode::CONFLICT, &reason),
                    Err(error) => refusal(StatusCode::SERVICE_UNAVAILABLE, &error.to_string()),
                }
            }
        },
    );

    vec![status, commissions, apps, machines]
}
