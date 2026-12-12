//! A certificate for a machine, for the tests that call what only machines may call. The mainframe
//! admits the machine's key as it does any machine's; nothing runs behind the node it names.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bi::Operator;
use big_iron_identity::{AuthorityFingerprint, Dialer, Identity, PendingIdentity, join_tls};
use big_iron_mainframe::api::{JoinRequest, JoinResponse};
use big_iron_mainframe::{Claim, MachineInfo, NodeId};
use big_iron_proto::connect::bigiron::v1::JoinServiceClient;
use connectrpc::client::CallOptions;
use tokio_rustls::rustls::ClientConfig;

use crate::formation::TestResult;

/// The longest the join call may take.
const CALL_LIMIT: Duration = Duration::from_secs(15);

/// TLS settings of a machine that `operator` commissioned and the machine at `at` admitted as
/// node `node`.
pub(crate) async fn machine_tls(
    operator: &Operator,
    authority: &AuthorityFingerprint,
    at: SocketAddr,
    node: NodeId,
) -> TestResult<Arc<ClientConfig>> {
    let info = MachineInfo {
        name: "certificate".to_owned(),
        address: SocketAddr::from(([127, 0, 0, 1], 9)),
        arch: "test".to_owned(),
    };
    let identity = admitted(operator, authority, at, node, info).await?;
    Ok(identity.client_tls()?)
}

/// The identity of a machine that `operator` commissioned and the machine at `at` admitted as
/// node `node`, with the details `info`.
pub(crate) async fn admitted(
    operator: &Operator,
    authority: &AuthorityFingerprint,
    at: SocketAddr,
    node: NodeId,
    info: MachineInfo,
) -> TestResult<Identity> {
    let key = PendingIdentity::generate()?;
    operator
        .commission(&key.public_key().digest().code())
        .await?;
    let request = JoinRequest {
        key: key.public_key(),
        claim: Claim::Machine { node, info },
    };
    let clients = Dialer::new(join_tls(authority)?)?.clients([at], JoinServiceClient::new);
    let (_, client) = clients.first().ok_or("one client for one endpoint")?;
    let options = CallOptions::default().with_timeout(CALL_LIMIT);
    let answer = client.join_with_options(request.into(), options).await?;
    let JoinResponse::Joined(joined) = JoinResponse::try_from(answer.into_owned())? else {
        return Err("the commissioned key was not admitted".into());
    };
    Ok(key.complete(joined.certificate, joined.authority, authority)?)
}
