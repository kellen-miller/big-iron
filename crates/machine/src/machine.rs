//! The life of a machine, in two stages. [`Machine::prepare`] does everything that needs nobody
//! else. [`Prepared::start`] does the rest, which for a joining machine lasts until an operator
//! has commissioned it, so the machine has its join code to show a person in between.

use std::net::SocketAddr;
use std::sync::Arc;

use big_iron_identity::{
    AuthorityFingerprint, IdentityError, JoinAddress, JoinCode, PendingIdentity,
};
use big_iron_mainframe::{
    Command, InvalidInfo, MachineInfo, MachineStatus, NodeId, OperatorGrant, Outcome,
};
use big_iron_units::{Outbound, UnitError, Units};
use hyper::header::HeaderValue;
use tokio::task::JoinHandle;

use crate::config::{ConfigError, MachineConfig};
use crate::consensus::{Consensus, ConsensusError};
use crate::ingress::{Calls, Ingress};
pub use crate::join::JoinError;
use crate::local::Local;
use crate::transport::{BoundListener, Listener, Peers, RouteTable, Services, TransportError};
use crate::unit_service::Handover;
use crate::{drain, ingress, join, leader, moves, operator, unit_service};

/// Why a machine could not start or can no longer run.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MachineError {
    /// Told neither to found a mainframe nor to join one. Founding is never a default.
    #[error("nothing to do: neither found nor join is given")]
    NothingToDo,
    #[error("configuration: {0}")]
    Config(#[from] ConfigError),
    #[error("choose a node id: {0}")]
    NodeId(getrandom::Error),
    #[error("make this machine's key: {0}")]
    Key(#[from] IdentityError),
    #[error("transport: {0}")]
    Transport(#[from] TransportError),
    #[error("get an identity: {0}")]
    Join(#[from] JoinError),
    #[error("consensus: {0}")]
    Consensus(#[from] ConsensusError),
    #[error("start the engine that runs units: {0}")]
    Units(#[from] UnitError),
    #[error("the new mainframe refused to be founded: {0}")]
    FoundRejected(String),
    /// The replicated state shows this machine down: the leader found it silent for too long, or
    /// an operator decommissioned it. It never comes back under its node id.
    #[error("marked down by the mainframe")]
    MarkedDown,
}

/// How this machine comes into a mainframe.
enum Entry {
    /// Found a new mainframe with this first operator.
    Found { operator: OperatorGrant },
    /// Ask the mainframe at `address` to admit the key made for this start.
    Join {
        address: JoinAddress,
        /// Boxed: the public key in it is almost 2 KiB.
        key: Box<PendingIdentity>,
    },
}

/// A machine that has done everything that needs nobody else: it has a node id, a bound socket
/// that accepts nothing yet, its details and, for a joiner, its new key.
pub struct Prepared {
    bound: BoundListener,
    node: NodeId,
    info: MachineInfo,
    entry: Entry,
}

/// A running machine: the handles of everything it started.
pub struct Machine {
    node: NodeId,
    address: SocketAddr,
    authority: AuthorityFingerprint,
    consensus: Arc<Consensus>,
    listener: Listener,
    duties: JoinHandle<()>,
    ingress: JoinHandle<()>,
    /// Loads, adopts, resumes and unloads the units placed here.
    reconciler: JoinHandle<()>,
    /// Carries out the moves of the units this machine has.
    moves: JoinHandle<()>,
    /// Logs the restarts of stateful units and tells the mainframe.
    restarts: JoinHandle<()>,
    /// Finishes this machine's own drain: closes the app ports once it holds nothing and the
    /// requests through it are answered, and proposes the end of the drain.
    drain: JoinHandle<()>,
}

impl Machine {
    /// Chooses a fresh node id, checks this machine's details, binds the socket and, for a
    /// joiner, makes its key.
    ///
    /// # Errors
    ///
    /// `NothingToDo` when the configuration neither founds nor joins, before anything happens; a
    /// configuration error for settings that do not go together or details the mainframe would
    /// refuse, before anything is bound; otherwise the bind or the key generation that failed.
    pub async fn prepare(config: MachineConfig) -> Result<Prepared, MachineError> {
        // 1. Told neither to found nor to join: stop before anything happens.
        if !config.found && config.join.is_none() {
            return Err(MachineError::NothingToDo);
        }

        config.check()?;

        // 2. A fresh random node id on every start: nothing survives a restart, and a node id
        //    is never used twice.
        let node = getrandom::u64().map_err(MachineError::NodeId)?;

        // 3. This machine's details, checked against the mainframe's rule now rather than after
        //    a person has commissioned the machine, and before anything is bound.
        let mut info = MachineInfo {
            name: config.name.clone(),
            address: config.reachable_address(),
            arch: std::env::consts::ARCH.to_owned(),
        };
        info.validate().map_err(ConfigError::Details)?;

        // 4. The socket, accepting nothing yet. With port 0 the system picked the port, and the
        //    advertised address takes it: from here on the address others dial is known.
        let bound = BoundListener::bind(config.listen).await?;
        if info.address.port() == 0 {
            info.address.set_port(bound.address().port());
        }

        // 5. A joiner makes its key now, so its join code can be shown before it asks.
        let entry = match (config.join, config.operator) {
            (Some(address), _) => Entry::Join {
                address,
                key: Box::new(PendingIdentity::generate()?),
            },
            (None, Some(operator)) => Entry::Found { operator },
            (None, None) => return Err(ConfigError::FoundWithoutOperator.into()),
        };

        Ok(Prepared {
            bound,
            node,
            info,
            entry,
        })
    }

    /// The address other machines dial.
    #[must_use]
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    #[must_use]
    pub fn node(&self) -> NodeId {
        self.node
    }

    /// This mainframe's authority fingerprint and this machine's advertised address.
    #[must_use]
    pub fn join_address(&self) -> JoinAddress {
        JoinAddress {
            authority: self.authority,
            endpoints: vec![self.address],
        }
    }

    /// Resolves when the machine can no longer run, with the reason: consensus failed, or the
    /// replicated state shows this machine down. The second is `SelfStop(m)` of
    /// `specs/Placement.tla` for a machine that can still hear the mainframe.
    ///
    /// # Errors
    ///
    /// Always: `MarkedDown`, or the fatal consensus error that stopped the machine.
    pub async fn stopped(&mut self) -> Result<(), MachineError> {
        let node = self.node;
        let mut state = self.consensus.state();
        let marked_down = async {
            let down = state.wait_for(|state| {
                state
                    .machine(node)
                    .is_some_and(|record| record.status == MachineStatus::Down)
            });
            // A closed channel means consensus has stopped, which `failed` reports.
            if down.await.is_err() {
                std::future::pending::<()>().await;
            }
        };

        tokio::select! {
            failed = self.consensus.failed() => Err(failed.into()),
            () = marked_down => Err(MachineError::MarkedDown),
        }
    }

    /// Stops the ingress, which closes every app's port, the reconciler of units, the carrying
    /// out of moves, the leader duties, the report of unit restarts and the finish of a drain,
    /// closes the listener with every connection, and stops consensus.
    pub async fn stop(self) {
        for (task, handle) in [
            ("ingress", self.ingress),
            ("reconciler", self.reconciler),
            ("moves", self.moves),
            ("leader duties", self.duties),
            ("unit restarts", self.restarts),
            ("drain", self.drain),
        ] {
            handle.abort();
            if let Err(error) = handle.await
                && !error.is_cancelled()
            {
                tracing::warn!(task, %error, "a machine task failed");
            }
        }

        self.listener.stop().await;
        self.consensus.stop().await;
    }
}

impl Prepared {
    /// What an operator must commission: `Some` for a machine that will ask to join.
    #[must_use]
    pub fn join_code(&self) -> Option<JoinCode> {
        match &self.entry {
            Entry::Join { key, .. } => Some(key.public_key().digest().code()),
            Entry::Found { .. } => None,
        }
    }

    /// Gets an identity, starts consensus, serves every route, founds the mainframe when told
    /// to, and starts the leader duties and the ingress. A joiner returns only once an operator
    /// has commissioned it.
    ///
    /// # Errors
    ///
    /// Fails when the identity, the unit engine, consensus or listener cannot be set up, a
    /// joiner's request is unreadable to the mainframe, or founding fails.
    pub async fn start(self) -> Result<Machine, MachineError> {
        let Prepared {
            bound,
            node,
            info,
            entry,
        } = self;

        // 1. An identity. A joiner is registered with the mainframe here, and the leader's
        //    attempts to reach it fail until step 4, which is expected: they are retried.
        let (identity, founding) = match entry {
            Entry::Found { operator } => {
                let founding = join::found(node)?;
                (founding.identity, Some((founding.authority, operator)))
            }

            Entry::Join { address, key } => {
                (join::request(*key, &address, node, &info).await?, None)
            }
        };

        // 2. The engine that runs units, with nothing loaded yet. Restarts of stateful units
        //    queue in `restarts` until step 7 starts the task that reports them. The calls units
        //    make go to the ingress, which needs the units: it is connected once it is made.
        let calls = Arc::new(Calls::default());
        let units = Arc::new(Units::start(Arc::clone(&calls) as Arc<dyn Outbound>)?);
        let restarts = units.restarts();

        // 3. Consensus, empty until it is initialized or the leader adds this machine. Its
        //    connections to other machines also carry the app requests forwarded to them.
        let peers = Arc::new(Peers::new(&identity)?);
        let consensus = Arc::new(Consensus::start(node, info.clone(), Arc::clone(&peers)).await?);
        let name = HeaderValue::from_str(&info.name)
            .map_err(|_| ConfigError::Details(InvalidInfo::Name))?;
        let (local, reconciler) = Local::new(node, Arc::clone(&units), consensus.state());
        let handover = Arc::new(Handover::new(
            node,
            Arc::clone(&units),
            consensus.state(),
            local.clone(),
        ));
        let source = Arc::new(moves::Source {
            node,
            consensus: Arc::clone(&consensus),
            peers: Arc::clone(&peers),
            units: Arc::clone(&units),
            local: local.clone(),
        });
        let ingress = Arc::new(Ingress::new(
            node,
            name,
            units,
            Arc::clone(&consensus),
            peers,
            local,
        ));
        calls.connect(&ingress);

        // 4. Accepting connections, with the complete route table: `/unit/` for machines and the
        //    gRPC services. App ports listen on the same address as the mainframe's port.
        let listen_ip = bound.address().ip();
        let table = RouteTable {
            routes: vec![ingress.route()],
            services: services(&consensus, handover),
        };
        let listener = bound.serve(&identity, table)?;

        // 5. A founder makes a group of one and records the authority, itself and the first
        //    operator. As the only member it leads as soon as it has voted for itself, and
        //    `propose_through_leader` waits for that.
        if let Some((authority, operator)) = founding {
            let found = Command::Found {
                authority,
                founder: node,
                info: info.clone(),
                operator,
            };
            let founded = match consensus.initialize_alone().await {
                Ok(()) => consensus.propose_through_leader(found).await,
                Err(error) => Err(error),
            };
            let failure = match founded {
                Ok(Outcome::Applied) => None,
                Ok(Outcome::Rejected { reason }) => Some(MachineError::FoundRejected(reason)),
                Err(error) => Some(error.into()),
            };
            if let Some(failure) = failure {
                listener.stop().await;
                consensus.stop().await;
                return Err(failure);
            }
        }

        // 6. The leader duties, which act only while this machine leads.
        let duties = tokio::spawn(leader::run(Arc::clone(&consensus), node));

        // 7. The reconciler, which loads and unloads the units placed here; the carrying out of
        //    the moves of those units; the ingress, a listener on every app's port, whose
        //    requests are answered here or passed to the machine that has the unit; and the task
        //    that logs every restart of a stateful unit and tells the mainframe.
        let reconciler = tokio::spawn(reconciler.run());
        let moves = tokio::spawn(moves::run(source));
        let restarts = tokio::spawn(ingress::report_restarts(Arc::clone(&ingress), restarts));
        let drain = tokio::spawn(drain::run(
            Arc::clone(&consensus),
            Arc::clone(&ingress),
            node,
        ));
        let ingress = tokio::spawn(ingress::run(ingress, listen_ip));

        Ok(Machine {
            node,
            address: info.address,
            authority: identity.authority().fingerprint(),
            consensus,
            listener,
            duties,
            ingress,
            reconciler,
            moves,
            restarts,
            drain,
        })
    }
}

/// The gRPC services a machine serves: [`Consensus::services`] and `UnitService` for machines,
/// `JoinService`, whose one method is open to anyone, and `OperatorService` for operators.
fn services(consensus: &Arc<Consensus>, handover: Arc<Handover>) -> Services {
    let admissions = Arc::new(join::Admissions {
        consensus: Arc::clone(consensus),
    });
    let operations = Arc::new(operator::Operations {
        consensus: Arc::clone(consensus),
    });
    consensus
        .services()
        .add(handover, &unit_service::METHODS)
        .add(admissions, &[join::METHOD])
        .add(operations, &operator::METHODS)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use big_iron_identity::{Authority, PendingIdentity, Role};
    use big_iron_mainframe::MachineInfo;
    use big_iron_units::Units;
    use hyper::header::HeaderValue;

    use super::services;
    use crate::consensus::Consensus;
    use crate::ingress::{Calls, Ingress};
    use crate::local::Local;
    use crate::transport::{Access, Peers};
    use crate::unit_service::Handover;

    /// The security rule, on the real table: `JoinService/Join` is the only entry open to anyone,
    /// every `OperatorService` method is for operators, and every other entry, `/unit/` and the
    /// consensus methods, is for machines.
    #[tokio::test]
    async fn only_join_is_open_and_only_operator_methods_are_for_operators() {
        let authority = Authority::create().expect("authority");
        let key = PendingIdentity::generate().expect("key");
        let certificate = authority
            .issue(&key.public_key(), &Role::Machine { node: 1 })
            .expect("certificate");
        let identity = key
            .complete(
                certificate,
                authority.certificate().clone(),
                &authority.certificate().fingerprint(),
            )
            .expect("identity");
        let info = MachineInfo {
            name: "one".to_owned(),
            address: "127.0.0.1:7443".parse().expect("address"),
            arch: "test".to_owned(),
        };
        let peers = Arc::new(Peers::new(&identity).expect("peers"));
        let consensus = Arc::new(
            Consensus::start(1, info, Arc::clone(&peers))
                .await
                .expect("consensus"),
        );
        let units = Arc::new(Units::start(Arc::new(Calls::default())).expect("units"));
        let (local, _reconciler) = Local::new(1, Arc::clone(&units), consensus.state());
        let handover = Arc::new(Handover::new(
            1,
            Arc::clone(&units),
            consensus.state(),
            local.clone(),
        ));
        let ingress = Arc::new(Ingress::new(
            1,
            HeaderValue::from_static("one"),
            units,
            Arc::clone(&consensus),
            peers,
            local,
        ));

        let unit = ingress.route();
        assert_eq!(
            (unit.prefix.as_str(), unit.access),
            ("/unit/", Access::MachineOnly)
        );

        let services = services(&consensus, handover);
        assert_eq!(services.methods.len(), 13);
        for method in &services.methods {
            let path = method.path;
            let expected = if path == "/bigiron.v1.JoinService/Join" {
                Access::Anyone
            } else if path.starts_with("/bigiron.v1.OperatorService/") {
                Access::OperatorOnly
            } else {
                assert!(
                    path.starts_with("/bigiron.v1.ConsensusService/")
                        || path.starts_with("/bigiron.v1.UnitService/"),
                    "{path}"
                );
                Access::MachineOnly
            };
            assert_eq!(method.access, expected, "{path}");
        }

        let limit = |path: &str| {
            services
                .methods
                .iter()
                .find(|method| method.path == path)
                .map(|method| method.limit)
        };
        assert_eq!(limit("/bigiron.v1.JoinService/Join"), Some(64 * 1024));
        assert_eq!(
            limit("/bigiron.v1.OperatorService/Deploy"),
            Some(17 * 1024 * 1024)
        );
        for method in ["GetStatus", "Commission", "Decommission", "Move"] {
            let path = format!("/bigiron.v1.OperatorService/{method}");
            assert_eq!(limit(&path), Some(64 * 1024), "{path}");
        }

        assert_eq!(limit("/bigiron.v1.UnitService/Prepare"), Some(64 * 1024));
        assert_eq!(
            limit("/bigiron.v1.UnitService/Receive"),
            Some(96 * 1024 * 1024)
        );

        consensus.stop().await;
    }
}
