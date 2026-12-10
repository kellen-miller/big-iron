//! The operator's routes: the mainframe's status, and commissioning a join code. Any machine
//! answers them; a command goes to the leader through [`Consensus::propose_through_leader`],
//! because the operator may not be able to reach the leader's own address.

use std::sync::Arc;

use big_iron_identity::JoinCode;
use big_iron_mainframe::api::{CommissionRequest, Commissioned, MainframeStatus};
use big_iron_mainframe::{Command, Outcome};
use hyper::StatusCode;

use crate::consensus::Consensus;
use crate::join::unix_now;
use crate::transport::{Access, Route, Routes, json_response, read_json, refusal};

const STATUS_PATH: &str = "/api/status";
const COMMISSIONS_PATH: &str = "/api/commissions";
/// The largest `/api/commissions` body.
const BODY_LIMIT: usize = 64 * 1024;
/// How long a commission lasts: 15 minutes.
const COMMISSION_LIFETIME: u64 = 15 * 60;

/// `GET /api/status` and `POST /api/commissions`, both for operators only.
pub(crate) fn routes(consensus: &Arc<Consensus>) -> Routes {
    let for_status = Arc::clone(consensus);
    let for_commissions = Arc::clone(consensus);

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

    vec![status, commissions]
}
