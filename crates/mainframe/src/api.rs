//! What travels between a machine and its callers: the requests and answers the machine program
//! serves and the `bi` tool reads, defined once here so `bi` need not depend on the machine
//! program. They travel as the protobuf messages `wire` converts them to and from. The status is
//! also what `bi mainframe status --json` prints, so it alone can be serialized.

use big_iron_identity::{
    AuthorityCertificate, AuthorityFingerprint, IssuedCertificate, JoinCode, PublicKey,
};
use serde::Serialize;

use crate::app::Component;
use crate::state::{Claim, NodeId, Outcome, Status};

/// A join request: a key and what it asks to be admitted as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinRequest {
    pub key: PublicKey,
    pub claim: Claim,
}

/// The answer to a join request whose key is admitted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Joined {
    pub certificate: IssuedCertificate,
    pub authority: AuthorityCertificate,
}

/// The answer to a join request when nothing has changed, and the key's code is not commissioned
/// yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Waiting {
    pub code: JoinCode,
}

/// The answer to a join request: admitted, or still waiting for the code to be commissioned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JoinResponse {
    Joined(Joined),
    Waiting(Waiting),
}

/// Commission the code as the operator typed it. The machine parses it, so a refusal can say
/// why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommissionRequest {
    pub code: String,
}

/// The answer to a commission request: the outcome of the commission command, the code it named
/// and when the commission expires, in seconds since the Unix epoch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommissionResponse {
    pub outcome: Outcome,
    pub code: JoinCode,
    pub expires_at: u64,
}

/// Deploy `component` as the app `name` on `port`. The name and the component are checked by
/// the machine, so a refusal can say why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeployRequest {
    pub name: String,
    pub port: u16,
    pub component: Component,
}

/// Retire the machine named `name` for good. The name is checked by the machine, so a refusal
/// can say why. A deploy is answered with the command's [`Outcome`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecommissionRequest {
    pub name: String,
}

/// The answer to a decommission request: the outcome of the drain command, and the node of the
/// machine it was proposed for, the one of that name that was not down. A name can outlive a
/// machine, since one that starts again joins under a new node, so the node is what to follow.
/// `None` when every machine of the name was down already and nothing was proposed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecommissionResponse {
    pub outcome: Outcome,
    pub node: Option<NodeId>,
}

/// The answer to a status request: the replicated status, the leader, the authority's
/// fingerprint, and whether the machine that answered is in contact with the mainframe. Printed
/// as JSON, it has the status's machines and voters at the top level.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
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
