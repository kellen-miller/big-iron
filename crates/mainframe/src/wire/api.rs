//! The status and the requests and answers of [`crate::api`] to and from the messages of
//! `proto/bigiron/v1/join.proto` and `operator.proto`. A request converts only as far as its
//! message allows; the handler validates it, as it does today.

use big_iron_identity::AuthorityFingerprint;
use big_iron_proto::generated::bigiron::v1 as proto;
use proto::__buffa::oneof::join_response;

use super::{
    WireError, WireFault, address, address_message, app_name, identity, machine_status, port,
    present,
};
use crate::api::{
    CommissionRequest, CommissionResponse, DecommissionRequest, DecommissionResponse,
    DeployRequest, JoinRequest, JoinResponse, Joined, MainframeStatus, Waiting,
};
use crate::app::{Component, digest_from_hex, digest_to_hex};
use crate::state::{
    AppStatusLine, DrainRecord, LastMoveStatus, MachineStatusLine, Outcome, Status, StorageStatus,
    UnitRestart,
};

impl From<MachineStatusLine> for proto::MachineStatusLine {
    fn from(line: MachineStatusLine) -> Self {
        proto::MachineStatusLine {
            node: line.node,
            name: line.name,
            address: address_message(line.address).into(),
            arch: line.arch,
            status: proto::MachineStatus::from(line.status).into(),
            voter: line.voter,
            drain: line.drain.map(proto::DrainRecord::from).into(),
            ..Default::default()
        }
    }
}

impl TryFrom<proto::MachineStatusLine> for MachineStatusLine {
    type Error = WireError;

    fn try_from(message: proto::MachineStatusLine) -> Result<Self, Self::Error> {
        let at = present("MachineStatusLine.address", message.address.into_option())?;
        Ok(MachineStatusLine {
            node: message.node,
            name: message.name,
            address: address(&at)?,
            arch: message.arch,
            status: machine_status("MachineStatusLine.status", message.status)?,
            voter: message.voter,
            drain: message
                .drain
                .into_option()
                .map(DrainRecord::try_from)
                .transpose()?,
        })
    }
}

/// Fallible because the line holds its digest as text, which travels as its 32 bytes.
impl TryFrom<AppStatusLine> for proto::AppStatusLine {
    type Error = WireError;

    fn try_from(line: AppStatusLine) -> Result<Self, Self::Error> {
        let digest = digest_from_hex(&line.digest).ok_or(WireError {
            field: "AppStatusLine.digest",
            fault: WireFault::NotHex,
        })?;
        Ok(proto::AppStatusLine {
            name: line.name.into(),
            port: line.port.into(),
            placed_on: line.placed_on,
            digest: digest.to_vec(),
            last_restart: line.last_restart.map(proto::UnitRestart::from).into(),
            incarnation: line.incarnation,
            moving: line.moving.map(proto::MoveStatus::from).into(),
            last_move: line.last_move.map(proto::LastMoveStatus::from).into(),
            ..Default::default()
        })
    }
}

impl TryFrom<proto::AppStatusLine> for AppStatusLine {
    type Error = WireError;

    fn try_from(message: proto::AppStatusLine) -> Result<Self, Self::Error> {
        let actual = message.digest.len();
        let digest = <[u8; 32]>::try_from(message.digest).map_err(|_| WireError {
            field: "AppStatusLine.digest",
            fault: WireFault::Length {
                expected: 32,
                actual,
            },
        })?;
        Ok(AppStatusLine {
            name: app_name("AppStatusLine.name", message.name)?,
            port: port("AppStatusLine.port", message.port)?,
            placed_on: message.placed_on,
            digest: digest_to_hex(&digest),
            last_restart: message
                .last_restart
                .into_option()
                .map(UnitRestart::try_from)
                .transpose()?,
            incarnation: message.incarnation,
            moving: message.moving.into_option().map(Into::into),
            last_move: message
                .last_move
                .into_option()
                .map(LastMoveStatus::try_from)
                .transpose()?,
        })
    }
}

impl From<StorageStatus> for proto::StorageStatus {
    fn from(storage: StorageStatus) -> Self {
        proto::StorageStatus {
            used: storage.used,
            budget: storage.budget,
            ..Default::default()
        }
    }
}

impl From<proto::StorageStatus> for StorageStatus {
    fn from(message: proto::StorageStatus) -> Self {
        StorageStatus {
            used: message.used,
            budget: message.budget,
        }
    }
}

/// Fallible only for an app line's digest; see `TryFrom<AppStatusLine>`.
impl TryFrom<Status> for proto::Status {
    type Error = WireError;

    fn try_from(status: Status) -> Result<Self, Self::Error> {
        Ok(proto::Status {
            machines: status.machines.into_iter().map(Into::into).collect(),
            voters: status.voters,
            apps: status
                .apps
                .into_iter()
                .map(proto::AppStatusLine::try_from)
                .collect::<Result<_, _>>()?,
            storage: proto::StorageStatus::from(status.storage).into(),
            last_move_id: status.last_move_id,
            replaced_voters: status
                .replaced_voters
                .map(|nodes| proto::NodeSet {
                    nodes,
                    ..Default::default()
                })
                .into(),
            ..Default::default()
        })
    }
}

impl TryFrom<proto::Status> for Status {
    type Error = WireError;

    fn try_from(message: proto::Status) -> Result<Self, Self::Error> {
        Ok(Status {
            machines: message
                .machines
                .into_iter()
                .map(MachineStatusLine::try_from)
                .collect::<Result<_, _>>()?,
            voters: message.voters,
            apps: message
                .apps
                .into_iter()
                .map(AppStatusLine::try_from)
                .collect::<Result<_, _>>()?,
            storage: present("Status.storage", message.storage.into_option())?.into(),
            last_move_id: message.last_move_id,
            replaced_voters: message
                .replaced_voters
                .into_option()
                .map(|voters| voters.nodes),
        })
    }
}

impl TryFrom<MainframeStatus> for proto::GetStatusResponse {
    type Error = WireError;

    fn try_from(status: MainframeStatus) -> Result<Self, Self::Error> {
        Ok(proto::GetStatusResponse {
            status: proto::Status::try_from(status.status)?.into(),
            leader: status.leader,
            authority: proto::AuthorityFingerprint::from(status.authority).into(),
            connected: status.connected,
            ..Default::default()
        })
    }
}

impl TryFrom<proto::GetStatusResponse> for MainframeStatus {
    type Error = WireError;

    fn try_from(message: proto::GetStatusResponse) -> Result<Self, Self::Error> {
        let authority: AuthorityFingerprint = identity(
            "GetStatusResponse.authority",
            message.authority.into_option(),
        )?;
        Ok(MainframeStatus {
            status: present("GetStatusResponse.status", message.status.into_option())?
                .try_into()?,
            leader: message.leader,
            authority,
            connected: message.connected,
        })
    }
}

impl From<JoinRequest> for proto::JoinRequest {
    fn from(request: JoinRequest) -> Self {
        proto::JoinRequest {
            key: proto::PublicKey::from(request.key).into(),
            claim: proto::Claim::from(request.claim).into(),
            ..Default::default()
        }
    }
}

/// The claim is not checked here: the join handler checks it.
impl TryFrom<proto::JoinRequest> for JoinRequest {
    type Error = WireError;

    fn try_from(message: proto::JoinRequest) -> Result<Self, Self::Error> {
        Ok(JoinRequest {
            key: identity("JoinRequest.key", message.key.into_option())?,
            claim: present("JoinRequest.claim", message.claim.into_option())?.try_into()?,
        })
    }
}

impl From<Joined> for proto::Joined {
    fn from(joined: Joined) -> Self {
        proto::Joined {
            certificate: proto::IssuedCertificate::from(joined.certificate).into(),
            authority: proto::AuthorityCertificate::from(joined.authority).into(),
            ..Default::default()
        }
    }
}

impl TryFrom<proto::Joined> for Joined {
    type Error = WireError;

    fn try_from(message: proto::Joined) -> Result<Self, Self::Error> {
        Ok(Joined {
            certificate: identity("Joined.certificate", message.certificate.into_option())?,
            authority: identity("Joined.authority", message.authority.into_option())?,
        })
    }
}

impl From<Waiting> for proto::Waiting {
    fn from(waiting: Waiting) -> Self {
        proto::Waiting {
            code: proto::JoinCode::from(waiting.code).into(),
            ..Default::default()
        }
    }
}

impl TryFrom<proto::Waiting> for Waiting {
    type Error = WireError;

    fn try_from(message: proto::Waiting) -> Result<Self, Self::Error> {
        Ok(Waiting {
            code: identity("Waiting.code", message.code.into_option())?,
        })
    }
}

impl From<JoinResponse> for proto::JoinResponse {
    fn from(response: JoinResponse) -> Self {
        let result = match response {
            JoinResponse::Joined(joined) => {
                join_response::Result::from(proto::Joined::from(joined))
            }
            JoinResponse::Waiting(waiting) => {
                join_response::Result::from(proto::Waiting::from(waiting))
            }
        };
        proto::JoinResponse {
            result: Some(result),
            ..Default::default()
        }
    }
}

impl TryFrom<proto::JoinResponse> for JoinResponse {
    type Error = WireError;

    fn try_from(message: proto::JoinResponse) -> Result<Self, Self::Error> {
        match present("JoinResponse.result", message.result)? {
            join_response::Result::Joined(joined) => {
                Ok(JoinResponse::Joined((*joined).try_into()?))
            }
            join_response::Result::Waiting(waiting) => {
                Ok(JoinResponse::Waiting((*waiting).try_into()?))
            }
        }
    }
}

impl From<CommissionRequest> for proto::CommissionRequest {
    fn from(request: CommissionRequest) -> Self {
        proto::CommissionRequest {
            code: request.code,
            ..Default::default()
        }
    }
}

/// The code stays text as the operator typed it: the handler parses it.
impl From<proto::CommissionRequest> for CommissionRequest {
    fn from(message: proto::CommissionRequest) -> Self {
        CommissionRequest { code: message.code }
    }
}

impl From<CommissionResponse> for proto::CommissionResponse {
    fn from(response: CommissionResponse) -> Self {
        proto::CommissionResponse {
            outcome: proto::Outcome::from(response.outcome).into(),
            code: proto::JoinCode::from(response.code).into(),
            expires_at: response.expires_at,
            ..Default::default()
        }
    }
}

impl TryFrom<proto::CommissionResponse> for CommissionResponse {
    type Error = WireError;

    fn try_from(message: proto::CommissionResponse) -> Result<Self, Self::Error> {
        Ok(CommissionResponse {
            outcome: present("CommissionResponse.outcome", message.outcome.into_option())?
                .try_into()?,
            code: identity("CommissionResponse.code", message.code.into_option())?,
            expires_at: message.expires_at,
        })
    }
}

impl From<DeployRequest> for proto::DeployRequest {
    fn from(request: DeployRequest) -> Self {
        proto::DeployRequest {
            name: request.name,
            port: request.port.into(),
            component: request.component.bytes().to_vec(),
            ..Default::default()
        }
    }
}

/// The name stays text and the component is not checked: the deploy handler does both.
impl TryFrom<proto::DeployRequest> for DeployRequest {
    type Error = WireError;

    fn try_from(message: proto::DeployRequest) -> Result<Self, Self::Error> {
        Ok(DeployRequest {
            name: message.name,
            port: port("DeployRequest.port", message.port)?,
            component: Component::new(message.component),
        })
    }
}

impl From<Outcome> for proto::DeployResponse {
    fn from(result: Outcome) -> Self {
        proto::DeployResponse {
            outcome: proto::Outcome::from(result).into(),
            ..Default::default()
        }
    }
}

impl TryFrom<proto::DeployResponse> for Outcome {
    type Error = WireError;

    fn try_from(message: proto::DeployResponse) -> Result<Self, Self::Error> {
        present("DeployResponse.outcome", message.outcome.into_option())?.try_into()
    }
}

impl From<DecommissionRequest> for proto::DecommissionRequest {
    fn from(request: DecommissionRequest) -> Self {
        proto::DecommissionRequest {
            name: request.name,
            ..Default::default()
        }
    }
}

/// The name stays text: the handler looks it up.
impl From<proto::DecommissionRequest> for DecommissionRequest {
    fn from(message: proto::DecommissionRequest) -> Self {
        DecommissionRequest { name: message.name }
    }
}

impl From<DecommissionResponse> for proto::DecommissionResponse {
    fn from(response: DecommissionResponse) -> Self {
        proto::DecommissionResponse {
            outcome: proto::Outcome::from(response.outcome).into(),
            node: response.node,
            ..Default::default()
        }
    }
}

impl TryFrom<proto::DecommissionResponse> for DecommissionResponse {
    type Error = WireError;

    fn try_from(message: proto::DecommissionResponse) -> Result<Self, Self::Error> {
        Ok(DecommissionResponse {
            outcome: present(
                "DecommissionResponse.outcome",
                message.outcome.into_option(),
            )?
            .try_into()?,
            node: message.node,
        })
    }
}
