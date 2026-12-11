//! Every machine answers for every app. One task, [`run`], keeps this machine in line with the
//! replicated state: a plain HTTP listener on every app's port, and the units placed here loaded.
//! A request on an app's port is answered by the unit when the unit is placed here, and is
//! otherwise passed to the machine that has it, over the mainframe's connection, as
//! `/unit/<app>/<original path>`. That route never passes a request on again, so a request
//! crosses at most one hop even while two machines disagree about where a unit is.
//!
//! A machine that has lost contact with the mainframe ([`Consensus::connected`]) answers every app
//! request, on an app's port or on `/unit/`, with 503, and runs and passes on nothing: what it
//! knows may be out of date, and the leader may already have given its units to another machine.
//! It serves again as soon as contact returns; nothing is unloaded or closed meanwhile.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::convert::Infallible;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use big_iron_mainframe::{AppName, Command, NodeId, Outcome, RestartReason, State};
use big_iron_units::{Restart, RestartReason as UnitRestartReason, UnitError, UnitKind, Units};
use http_body_util::BodyExt;
use hyper::body::{Body, Bytes, Incoming};
use hyper::header::{CONTENT_TYPE, HeaderValue, RETRY_AFTER};
use hyper::http::uri::PathAndQuery;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode, Uri};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::{TcpListener, TcpSocket};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::watch;
use tokio::task::{AbortHandle, JoinSet};

use crate::consensus::Consensus;
use crate::join::unix_now;
use crate::transport::{
    Access, BodyError, Peer, Peers, ResponseBody, Route, full_body, strip_hop_by_hop,
};

/// The route other machines forward app requests to: `/unit/<app>/<original path and query>`.
const UNIT_PATH: &str = "/unit/";
/// The answer to every app request while this machine is out of contact with the mainframe.
const DISCONNECTED: &str = "machine is disconnected from the mainframe\n";
/// Names the machine whose unit answered.
const MACHINE_HEADER: &str = "x-big-iron-machine";
/// How long a forwarded request may wait for its response to begin: longer than a unit's own
/// limits for it together, a wait of up to 25 seconds for a turn and a run of up to 30 seconds
/// from the turn, so the unit's machine answers first.
const FORWARD_LIMIT: Duration = Duration::from_secs(60);
/// Connections an app's port queues before they are accepted.
const BACKLOG: u32 = 1024;
/// How long an app's listener pauses after a failed accept, such as when it is out of file
/// handles.
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);
/// How often a port that could not be bound is tried again, even while the state does not
/// change, as it does not on a machine cut off from the mainframe.
const REBIND_EVERY: Duration = Duration::from_secs(1);

/// What the request handlers share with [`run`]: the units, the consensus with its state, and the
/// way to other machines.
pub(crate) struct Ingress {
    node: NodeId,
    /// This machine's name, sent with every answer its units give.
    name: HeaderValue,
    units: Units,
    consensus: Arc<Consensus>,
    state: watch::Receiver<Arc<State>>,
    peers: Arc<Peers>,
    /// The incarnation each unit that finished loading runs under, by app. A unit answers only
    /// while the state's placement has this incarnation, which a deploy of the same bytes changes
    /// too, so a redeployed unit never answers with the state of the one it replaced. Entries go
    /// when the unit is unloaded.
    running: Mutex<HashMap<AppName, u64>>,
    /// The load that failed, by app. Kept only while the state's placement has the same
    /// incarnation: a new deploy clears it.
    failed: Mutex<HashMap<AppName, FailedLoad>>,
}

/// Why a component could not be loaded.
struct FailedLoad {
    incarnation: u64,
    reason: String,
}

/// A load under way.
struct Load {
    incarnation: u64,
    task: AbortHandle,
}

/// What [`run`] has open and under way for the apps.
#[derive(Default)]
struct Local {
    /// The accept task of each app's listener; each task runs in `accepting`.
    listeners: BTreeMap<AppName, AbortHandle>,
    /// Aborts every listener, with its connections, when dropped.
    accepting: JoinSet<()>,
    /// Apps whose port could not be bound, already warned about.
    refused: BTreeSet<AppName>,
    loads: BTreeMap<AppName, Load>,
    /// Aborts every load when dropped. Each ends with the app, the incarnation it loaded under
    /// and how.
    loading: JoinSet<(AppName, u64, Result<UnitKind, UnitError>)>,
    /// The incarnation of the unit that may be loaded here, by app: one loading, loaded, or
    /// failed to load, which is not tried again under the same incarnation.
    held: BTreeMap<AppName, u64>,
}

impl Ingress {
    pub(crate) fn new(
        node: NodeId,
        name: HeaderValue,
        units: Units,
        consensus: Arc<Consensus>,
        peers: Arc<Peers>,
    ) -> Ingress {
        Ingress {
            node,
            name,
            units,
            state: consensus.state(),
            consensus,
            peers,
            running: Mutex::new(HashMap::new()),
            failed: Mutex::new(HashMap::new()),
        }
    }

    /// `/unit/<app>/<path>`, which another machine calls with a request that arrived on `app`'s
    /// port. It is for machines only and has no body limit, so a request behaves the same
    /// whichever machine it entered through. It restores the original path and query and serves
    /// the request only if the unit is placed here and this machine is in contact with the
    /// mainframe; it never forwards again.
    pub(crate) fn route(self: &Arc<Self>) -> Route {
        let ingress = Arc::clone(self);
        Route::new(
            UNIT_PATH,
            Access::MachineOnly,
            usize::MAX,
            move |_caller, mut request| {
                let ingress = Arc::clone(&ingress);
                async move {
                    if !ingress.consensus.connected() {
                        return unavailable(DISCONNECTED);
                    }

                    let uri = request.uri();
                    let Some((app, path)) = uri
                        .path()
                        .strip_prefix(UNIT_PATH)
                        .and_then(|rest| rest.find('/').map(|slash| rest.split_at(slash)))
                    else {
                        return plain(StatusCode::NOT_FOUND, "no such app\n");
                    };
                    let Ok(app) = app.parse::<AppName>() else {
                        return plain(StatusCode::NOT_FOUND, "no such app\n");
                    };
                    let original = match uri.query() {
                        Some(query) => format!("{path}?{query}"),
                        None => path.to_owned(),
                    };
                    match original.parse::<Uri>() {
                        Ok(original) => *request.uri_mut() = original,
                        Err(_) => return plain(StatusCode::BAD_REQUEST, "malformed path\n"),
                    }

                    let state = Arc::clone(&ingress.state.borrow());
                    match state.placement(&app) {
                        Some(placement) if placement.node == ingress.node => {
                            ingress
                                .serve_here(&app, placement.incarnation, request)
                                .await
                        }

                        _ => unavailable("unit is not placed here\n"),
                    }
                }
            },
        )
    }

    /// Answers a request that arrived on `app`'s port: with the unit when it is placed here, and
    /// otherwise by passing the request to the machine that has it. Both that machine and the app
    /// come from the state; nothing in the request chooses them. Out of contact with the
    /// mainframe it does neither.
    async fn answer(&self, app: &AppName, request: Request<Incoming>) -> Response<ResponseBody> {
        if !self.consensus.connected() {
            return unavailable(DISCONNECTED);
        }

        let state = Arc::clone(&self.state.borrow());
        let Some(placement) = state.placement(app) else {
            return unavailable("unit is not placed\n");
        };
        let node = placement.node;
        if node == self.node {
            return self.serve_here(app, placement.incarnation, request).await;
        }

        let Some(machine) = state.machine(node) else {
            return plain(StatusCode::BAD_GATEWAY, "unit is unreachable\n");
        };
        let peer = Peer {
            node,
            address: machine.info.address,
        };
        let original = request
            .uri()
            .path_and_query()
            .map_or("/", PathAndQuery::as_str);
        let path = format!("{UNIT_PATH}{app}{original}");
        match self
            .peers
            .forward(&peer, &path, request, FORWARD_LIMIT)
            .await
        {
            Ok(response) => response,
            Err(error) => {
                tracing::debug!(%app, node, %error, "cannot pass a request to the unit's machine");
                plain(StatusCode::BAD_GATEWAY, "unit is unreachable\n")
            }
        }
    }

    /// Answers with the unit loaded here, but only when it runs under `incarnation`, the one the
    /// state names. Until then the answer is 503, even while the unit of an older incarnation is
    /// still loaded: an app never answers with a unit the mainframe has replaced. The unit never
    /// sees the headers of the connection the request came on, so it gets the same request
    /// whether it arrived here directly or was passed on by another machine.
    async fn serve_here<B>(
        &self,
        app: &AppName,
        incarnation: u64,
        mut request: Request<B>,
    ) -> Response<ResponseBody>
    where
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<BodyError>,
    {
        if self.running().get(app) != Some(&incarnation) {
            let failure = self
                .failed()
                .get(app)
                .filter(|failed| failed.incarnation == incarnation)
                .map(|failed| failed.reason.clone());
            return match failure {
                Some(reason) => unavailable(&format!("unit failed to load: {reason}\n")),
                None => unavailable("unit is starting\n"),
            };
        }

        strip_hop_by_hop(request.headers_mut());
        let answered = match self.units.admit(app.as_str()).await {
            Ok(turn) => turn.handle(request).await,
            Err(error) => Err(error),
        };
        match answered {
            // A body the unit fails to finish ends with an error, so the client sees an
            // incomplete response rather than a short complete one.
            Ok(response) => {
                let (mut parts, body) = response.into_parts();
                parts.headers.insert(MACHINE_HEADER, self.name.clone());
                Response::from_parts(parts, body.map_err(BodyError::from).boxed_unsync())
            }

            Err(UnitError::Busy) => unavailable("machine is busy\n"),
            Err(UnitError::NotLoaded) => unavailable("unit is starting\n"),
            Err(error) => unit_failure(app, &error),
        }
    }

    fn failed(&self) -> MutexGuard<'_, HashMap<AppName, FailedLoad>> {
        self.failed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn running(&self) -> MutexGuard<'_, HashMap<AppName, u64>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Logs every restart of a stateful unit and tells the mainframe about it, until the units are
/// gone. Each restart is proposed through the leader as the incarnation the unit ran under and
/// the time this machine saw it, one at a time. A restart the mainframe does not take, or cannot
/// be asked about, is logged and dropped. A restart of a unit that is not running here any more
/// is not told: it belongs to a unit the mainframe has already replaced.
pub(crate) async fn report_restarts(
    ingress: Arc<Ingress>,
    mut restarts: UnboundedReceiver<(String, Restart)>,
) {
    while let Some((app, restart)) = restarts.recv().await {
        tracing::warn!(
            %app,
            reason = ?restart.reason,
            detail = %restart.detail,
            "a unit started a fresh instance"
        );
        let Ok(name) = app.parse::<AppName>() else {
            continue;
        };
        // The unit may already be replaced by a deploy that this machine has not yet seen; the
        // mainframe rejects the note when the incarnation is not the placement's.
        let Some(incarnation) = ingress.running().get(&name).copied() else {
            tracing::debug!(%app, "the unit that restarted is not running here any more");
            continue;
        };
        let reason = match restart.reason {
            UnitRestartReason::Trapped => RestartReason::Trapped,
            UnitRestartReason::OutOfMemory => RestartReason::OutOfMemory,
            UnitRestartReason::Stuck => RestartReason::Stuck,
        };
        let note = Command::NoteUnitRestart {
            app: name,
            incarnation,
            reason,
            at: unix_now(),
        };
        match ingress.consensus.propose_through_leader(note).await {
            Ok(Outcome::Applied) => {}
            Ok(Outcome::Rejected { reason }) => {
                tracing::debug!(%app, incarnation, %reason, "the mainframe did not note a restart");
            }

            Err(error) => {
                tracing::warn!(%app, incarnation, %error, "could not tell the mainframe about a restart");
            }
        }
    }
}

/// Keeps this machine in line with the replicated state until the state stops changing: on
/// every change, whenever a load ends, and every [`REBIND_EVERY`] while a port could not be
/// bound, it runs [`Local::align`]. Listeners bind to `ip`, the
/// address the machine listens on. Aborting it closes every app's port and gives up every load.
pub(crate) async fn run(ingress: Arc<Ingress>, ip: IpAddr) {
    let mut changes = ingress.state.clone();
    let mut local = Local::default();
    loop {
        let state = Arc::clone(&changes.borrow_and_update());
        local.align(&ingress, &state, ip);

        tokio::select! {
            changed = changes.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            Some(ended) = local.loading.join_next(), if !local.loading.is_empty() => {
                // A load that was given up ends cancelled; there is nothing to record.
                if let Ok((app, incarnation, result)) = ended {
                    local.loaded(&ingress, app, incarnation, result);
                }
            }
            Some(_closed) = local.accepting.join_next(), if !local.accepting.is_empty() => {}
            () = tokio::time::sleep(REBIND_EVERY), if !local.refused.is_empty() => {}
        }
    }
}

impl Local {
    /// Brings this machine in line with `state`.
    fn align(&mut self, ingress: &Arc<Ingress>, state: &State, ip: IpAddr) {
        // 1. A listener on every app's port.
        self.listen_for_apps(ingress, state, ip);

        // 2. Close the listeners of apps that no longer exist.
        self.listeners.retain(|app, accepting| {
            let exists = state.app(app).is_some();
            if !exists {
                accepting.abort();
            }

            exists
        });
        self.refused.retain(|app| state.app(app).is_some());

        // 3. Unload the units that are not placed here, or are placed here under another
        //    incarnation than the one held, and give up their loads. A redeployed app's unit
        //    goes this way even when the component is the same, and so loses its state.
        let node = ingress.node;
        self.held.retain(|app, held| {
            if state
                .placement(app)
                .is_some_and(|placement| placement.node == node && placement.incarnation == *held)
            {
                return true;
            }

            if let Some(load) = self.loads.remove(app) {
                load.task.abort();
            }

            ingress.running().remove(app);
            ingress.units.unload(app.as_str());
            false
        });

        // 4. Load every unit placed here that is not held.
        self.load_placed_units(ingress, state);
    }

    /// Opens a listener on the port of every app that has none. A port that cannot be bound, for
    /// example because another machine on the same computer has it, is warned about once and
    /// tried again at the next alignment. An app keeps its port for as long as it exists.
    fn listen_for_apps(&mut self, ingress: &Arc<Ingress>, state: &State, ip: IpAddr) {
        for (app, record) in state.apps() {
            if self.listeners.contains_key(app) {
                continue;
            }

            let address = SocketAddr::new(ip, record.port);
            match listen(address) {
                Ok(listener) => {
                    self.refused.remove(app);
                    let accepting =
                        self.accepting
                            .spawn(serve_app(Arc::clone(ingress), app.clone(), listener));
                    self.listeners.insert(app.clone(), accepting);
                    tracing::info!(%app, %address, "listening for the app");
                }

                Err(error) => {
                    if self.refused.insert(app.clone()) {
                        tracing::warn!(
                            %app,
                            port = record.port,
                            %error,
                            "cannot listen on the app's port; trying again at the next change"
                        );
                    }
                }
            }
        }
    }

    /// Starts loading every unit placed here that is not held, which is every one under an
    /// incarnation it has not loaded, is not loading and has not failed to load. A failure is
    /// forgotten once the placement has another incarnation, or is elsewhere.
    ///
    /// The incarnation makes a comparison of components redundant: the state gives a placed app
    /// a new one whenever its component is replaced, and gives one for the same bytes as well.
    fn load_placed_units(&mut self, ingress: &Arc<Ingress>, state: &State) {
        let node = ingress.node;
        ingress.failed().retain(|app, failed| {
            state.placement(app).is_some_and(|placement| {
                placement.node == node && placement.incarnation == failed.incarnation
            })
        });
        for (app, record) in state.apps() {
            let Some(placement) = state
                .placement(app)
                .filter(|placement| placement.node == node)
            else {
                continue;
            };
            let incarnation = placement.incarnation;
            if self.held.get(app) == Some(&incarnation) {
                continue;
            }

            // Compiling takes seconds on a slow machine, so it runs beside this loop and the
            // request handlers.
            self.held.insert(app.clone(), incarnation);
            let loading = Arc::clone(ingress);
            let name = app.clone();
            let component = record.component.clone();
            let task = self.loading.spawn(async move {
                let result = loading.units.load(name.as_str(), component.bytes()).await;
                (name, incarnation, result)
            });
            self.loads.insert(app.clone(), Load { incarnation, task });
        }
    }

    /// Records how the load of `app` under `incarnation` ended. Only the load still wanted counts:
    /// one given up may still have finished, and what it left is unloaded here unless another
    /// unit of the app is loading or running.
    fn loaded(
        &mut self,
        ingress: &Ingress,
        app: AppName,
        incarnation: u64,
        result: Result<UnitKind, UnitError>,
    ) {
        let wanted = self
            .loads
            .get(&app)
            .is_some_and(|load| load.incarnation == incarnation);
        if wanted {
            self.loads.remove(&app);
        }

        match result {
            Ok(kind) if wanted => {
                tracing::info!(%app, incarnation, ?kind, "unit loaded");
                ingress.running().insert(app, incarnation);
            }

            Ok(_) if !self.loads.contains_key(&app) && !ingress.running().contains_key(&app) => {
                ingress.units.unload(app.as_str());
            }

            Err(error) if wanted => {
                let reason = error.to_string().replace('\n', " ");
                tracing::warn!(%app, incarnation, %reason, "unit failed to load; it is not tried again");
                ingress.failed().insert(
                    app,
                    FailedLoad {
                        incarnation,
                        reason,
                    },
                );
            }

            Ok(_) | Err(_) => {}
        }
    }
}

/// Logs that `app`'s unit did not answer and gives the response that says why, by the kind of
/// failure.
fn unit_failure(app: &AppName, error: &UnitError) -> Response<ResponseBody> {
    tracing::warn!(%app, %error, "the unit did not answer");
    match error {
        UnitError::Trapped(_) => plain(StatusCode::INTERNAL_SERVER_ERROR, "unit crashed\n"),
        UnitError::DeadlineExceeded => {
            plain(StatusCode::GATEWAY_TIMEOUT, "unit missed its deadline\n")
        }

        UnitError::InvalidRequest(_) => plain(
            StatusCode::BAD_REQUEST,
            "the request cannot be handed to the unit\n",
        ),

        // The unit left this machine, or was restarted, and the request may be sent again.
        UnitError::Gone | UnitError::Restarted => unavailable("unit is not available\n"),
        // A unit that stopped and could not start again, as one that failed to load.
        UnitError::InvalidComponent(reason) => unavailable(&format!(
            "unit failed to start: {}\n",
            reason.replace('\n', " ")
        )),

        _ => plain(StatusCode::INTERNAL_SERVER_ERROR, "unit failed to answer\n"),
    }
}

/// Binds `address` and listens on it. The address may be bound again at once after this machine
/// stops, as for any server.
fn listen(address: SocketAddr) -> io::Result<TcpListener> {
    let socket = if address.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    socket.set_reuseaddr(true)?;
    socket.bind(address)?;
    socket.listen(BACKLOG)
}

/// Accepts connections on `app`'s port and answers every request on them with
/// [`Ingress::answer`], over HTTP/1.1. Aborting it closes every connection with it.
async fn serve_app(ingress: Arc<Ingress>, app: AppName, listener: TcpListener) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((tcp, _)) => {
                    let ingress = Arc::clone(&ingress);
                    let app = app.clone();
                    let service = service_fn(move |request| {
                        let ingress = Arc::clone(&ingress);
                        let app = app.clone();
                        async move { Ok::<_, Infallible>(ingress.answer(&app, request).await) }
                    });
                    connections.spawn(async move {
                        let served = hyper::server::conn::http1::Builder::new()
                            .timer(TokioTimer::new())
                            .serve_connection(TokioIo::new(tcp), service)
                            .await;
                        if let Err(error) = served {
                            tracing::debug!(%error, "app connection ended");
                        }
                    });
                }

                Err(error) => {
                    tracing::warn!(%app, %error, "accept failed");
                    tokio::time::sleep(ACCEPT_PAUSE).await;
                }
            },
            Some(_finished) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

/// A one-line text answer.
fn plain(status: StatusCode, line: &str) -> Response<ResponseBody> {
    let mut response = Response::new(full_body(line.as_bytes().to_vec()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

/// 503 with `retry-after: 1`: the unit may answer in a moment.
fn unavailable(line: &str) -> Response<ResponseBody> {
    let mut response = plain(StatusCode::SERVICE_UNAVAILABLE, line);
    response
        .headers_mut()
        .insert(RETRY_AFTER, HeaderValue::from_static("1"));
    response
}
