//! What travels between a machine and its callers: the requests and answers the machine program
//! serves and the `bi` tool reads, defined once here so `bi` need not depend on the machine
//! program. All are JSON.

use big_iron_identity::{
    AuthorityCertificate, AuthorityFingerprint, IssuedCertificate, JoinCode, PublicKey,
};
use serde::{Deserialize, Serialize};

use crate::app::Component;
use crate::state::{Claim, Status};

/// The body of `POST /join`: a key and what it asks to be admitted as.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinRequest {
    pub key: PublicKey,
    pub claim: Claim,
}

/// The answer to `POST /join` with status 200: the key is admitted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Joined {
    pub certificate: IssuedCertificate,
    pub authority: AuthorityCertificate,
}

/// The answer to `POST /join` with status 202: nothing has changed, and the key's code is not
/// commissioned yet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waiting {
    pub code: JoinCode,
}

/// The body of `POST /api/commissions`: the code as the operator typed it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommissionRequest {
    pub code: String,
}

/// The answer to `POST /api/commissions`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commissioned {
    pub code: JoinCode,
    /// Seconds since the Unix epoch.
    pub expires_at: u64,
}

/// The body of `POST /api/apps`: deploy `component` as the app `name` on `port`. The name is
/// checked by the machine, so a refusal can say why; the component is base64 text in JSON.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeployRequest {
    pub name: String,
    pub port: u16,
    pub component: Component,
}

/// The answer to `GET /api/status`: the replicated status with the machines and voters at the
/// top level, the leader, the authority's fingerprint, and whether the machine that answered is
/// in contact with the mainframe.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MainframeStatus {
    #[serde(flatten)]
    pub status: Status,
    /// The leader's machine name, when known.
    pub leader: Option<String>,
    pub authority: AuthorityFingerprint,
    /// Whether the machine that answered was in contact with the mainframe within
    /// [`SERVE_LEASE`](crate::SERVE_LEASE). When it was not, the status may be out of date.
    pub connected: bool,
}

/// The JSON body of every refusal, with a non-2xx status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    pub error: String,
}

#[cfg(test)]
mod tests;
