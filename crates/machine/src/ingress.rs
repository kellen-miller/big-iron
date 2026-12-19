//! Every machine answers for every app. One task, [`run`], keeps a plain HTTP listener open on
//! every app's port; the units themselves are loaded and unloaded by the reconciler in
//! [`crate::local`]. A request on an app's port, or on `/unit/<app>/<original path>`, which is
//! what another machine passes a request on to, goes through one routing function,
//! [`Ingress::answer`]: the unit answers when it is placed here, and otherwise the request is
//! passed to the machine that has it, over the mainframe's connection.
//!
//! Requests are routed by the placement's incarnation. A request that is passed on carries the
//! incarnation its sender routed by, the number of times it has been passed on and the time it
//! has left to wait, in headers that begin `x-big-iron-`. A machine that is a moment behind the
//! sender waits for its state to catch up; one that is ahead routes by what it knows. Every
//! machine routes by a state at least as new as the last one's, so a request cannot circle, and
//! it is passed on at most [`MAX_FORWARDS`] times. Clients cannot send these headers: they are
//! removed from every request that arrives on an app's port. A request whose headers could not be
//! passed on, counted as the connection between machines counts them (see
//! [`fit_between_machines`]), is refused with 431 on the app's port wherever its unit is, so what
//! an app accepts does not depend on the machine its unit is on.
//!
//! A machine that has lost contact with the mainframe ([`Consensus::connected`]) answers every app
//! request, on an app's port or on `/unit/`, with 503, and runs and passes on nothing: what it
//! knows may be out of date, and the leader may already have given its units to another machine.
//! It serves again as soon as contact returns; nothing is unloaded or closed meanwhile.
//!
//! A wait for a turn can outlast the right to serve, so contact, the placement and the running
//! incarnation are looked at again once the turn is granted, before the unit gets the request. One
//! limit is accepted: a request that began in time may still finish after its machine has lost
//! contact, and even after it was marked down. WASI 0.3 cannot cancel it, and the state of a
//! machine that goes down is lost by decision, so its answer cannot fork a state that continues.
//!
//! A unit's call to another app is routed the same way (see [`calls`]), except that it waits for
//! a turn only while the callee is frozen for a move. How it waits, how many calls deep it is
//! and who calls travel with it when it is passed on.
//!
//! Every request is let in through [`Traffic`] before [`Ingress::answer`] routes it, whichever way
//! it came in, and counted until its response is over. A machine that drains ([`crate::drain`])
//! closes admission there: from then on a request is answered 503 at once, to be tried again,
//! every app's port closes, and every app connection finishes the request it serves, writes the
//! answer and closes. The machine waits for all of that to end before it asks to be marked down.

mod calls;
mod traffic;

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::ops::Bound;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use big_iron_mainframe::{
    AppCommand, AppName, Command, NodeId, Outcome, Placement, RestartReason, State,
};
use big_iron_units::{
    ADMIT_LIMIT, Queue, Restart, RestartReason as UnitRestartReason, Turn, UnitBody, UnitError,
    UnitId, Units,
};
use http_body_util::BodyExt;
use hyper::body::{Body, Bytes, Incoming};
use hyper::header::{CONNECTION, CONTENT_TYPE, HeaderName, HeaderValue, RETRY_AFTER};
use hyper::http::HeaderMap;
use hyper::http::uri::PathAndQuery;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode, Uri};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use tokio::net::{TcpListener, TcpSocket};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::{oneshot, watch};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::Instant;

pub(crate) use calls::Calls;
use traffic::Counted;
pub(crate) use traffic::Traffic;

use crate::consensus::Consensus;
use crate::local::{Local, Readiness, Serving, placed_under};
use crate::transport::{
    Access, BodyError, Peer, Peers, ResponseBody, Route, fit_between_machines, full_body,
    strip_hop_by_hop,
};

/// The route other machines pass app requests to: `/unit/<app>/<original path and query>`.
const UNIT_PATH: &str = "/unit/";
/// The answer to every app request while this machine is out of contact with the mainframe.
const DISCONNECTED: &str = "machine is disconnected from the mainframe\n";
/// The answer to every request that arrives once a draining machine has closed admission.
const DRAINING: &str = "machine is draining\n";
/// The answer to a request that waited as long as it may for a turn at a busy unit.
const BUSY: &str = "machine is busy\n";
/// The answer to a call from a unit that found no turn free at the app it called.
const APP_BUSY: &str = "app is busy\n";
/// Names the machine whose unit answered.
const MACHINE_HEADER: &str = "x-big-iron-machine";
/// Every header a machine sets on a request it passes on begins with this, and every such header
/// is removed from a request that arrives on an app's port.
const INTERNAL_PREFIX: &str = "x-big-iron-";
/// The incarnation the machine that passed a request on routed it by.
const INCARNATION_HEADER: &str = "x-big-iron-incarnation";
/// How many times a request has been passed on.
const FORWARDS_HEADER: &str = "x-big-iron-forwards";
/// How many milliseconds a request may still wait, from when the machine that passed it on sent
/// it. The time to connect to the next machine and to cross to it is not counted, as the clocks of
/// two machines cannot be compared, so a request can wait longer than [`WAIT_LIMIT`] by that much
/// for each time it is passed on.
const WAIT_HEADER: &str = "x-big-iron-wait-ms";
/// Present, with [`ONLY_WHILE_FROZEN`], on a call from a unit, which waits for a turn only while
/// the callee is frozen.
const QUEUE_HEADER: &str = "x-big-iron-queue";
const ONLY_WHILE_FROZEN: &str = "only-while-frozen";
/// The headers that say how a request was routed, which a machine removes from one passed on to
/// it once it has read them. The others that begin `x-big-iron-`, which say how many calls deep
/// a request is and which app called, go on with it to its unit.
const ROUTING_HEADERS: [&str; 4] = [
    INCARNATION_HEADER,
    FORWARDS_HEADER,
    WAIT_HEADER,
    QUEUE_HEADER,
];
/// How many times a request is passed from machine to machine.
const MAX_FORWARDS: u64 = 4;
/// How long a request may wait, in all, from its arrival at the first machine: for a machine's
/// state to catch up, for a unit to load and for a turn at the unit.
const WAIT_LIMIT: Duration = ADMIT_LIMIT;
/// How long a forwarded request may wait for its response to begin: longer than the wait it may
/// have left and a unit's run of up to 30 seconds from the turn together, so the unit's machine
/// answers first.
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
    units: Arc<Units>,
    consensus: Arc<Consensus>,
    state: watch::Receiver<Arc<State>>,
    peers: Arc<Peers>,
    /// Which incarnation of each app's unit runs here. A unit answers only while the state's
    /// placement has this incarnation, which a deploy of the same bytes changes too, so a
    /// redeployed unit never answers with the state of the one it replaced.
    local: Local,
    /// Admission, the requests in flight and the app listeners: what a drain closes and watches.
    pub(crate) traffic: Traffic,
}

/// Where a request is on its way: what the machine that passed it on told this one, or nothing
/// for a request that arrived on an app's port.
struct Hop {
    /// The incarnation the sender routed by.
    incarnation: Option<u64>,
    /// How many times the request has been passed on.
    forwards: u64,
    /// When the request has waited long enough.
    deadline: Instant,
    /// How it waits for a turn at the unit.
    queue: Queue,
}

impl Hop {
    /// A request that has just arrived at the first machine.
    fn arrived() -> Hop {
        Hop {
            incarnation: None,
            forwards: 0,
            deadline: Instant::now() + WAIT_LIMIT,
            queue: Queue::Wait,
        }
    }

    /// A request another machine passed on, as its headers say. `None` when one of the headers
    /// is not a number, or says no known way to wait.
    fn passed_on(headers: &HeaderMap) -> Option<Hop> {
        let incarnation = number(headers, INCARNATION_HEADER)?;
        let forwards = number(headers, FORWARDS_HEADER)?.unwrap_or(0);
        let wait = number(headers, WAIT_HEADER)?.map_or(WAIT_LIMIT, |millis| {
            Duration::from_millis(millis).min(WAIT_LIMIT)
        });
        let queue = match headers.get(QUEUE_HEADER) {
            None => Queue::Wait,
            Some(value) if value == ONLY_WHILE_FROZEN => Queue::OnlyWhileFrozen,
            Some(_) => return None,
        };
        Some(Hop {
            incarnation,
            forwards,
            deadline: Instant::now() + wait,
            queue,
        })
    }
}

/// The number in header `name`: `Some(None)` when the header is absent, `None` when it is not a
/// number.
fn number(headers: &HeaderMap, name: &str) -> Option<Option<u64>> {
    match headers.get(name) {
        None => Some(None),
        Some(value) => value.to_str().ok()?.parse().ok().map(Some),
    }
}

/// Removes every header that begins `x-big-iron-`.
fn remove_internal(headers: &mut HeaderMap) {
    let internal: Vec<HeaderName> = headers
        .keys()
        .filter(|name| name.as_str().starts_with(INTERNAL_PREFIX))
        .cloned()
        .collect();
    for name in internal {
        headers.remove(name);
    }
}

/// What a look at the state and at the units makes of a request.
enum Next {
    /// The request has its answer already.
    Answer(Response<ResponseBody>),
    /// The unit of this incarnation has a turn for the request.
    Serve(Turn, u64),
    /// The unit is placed on another machine: pass the request on.
    PassOn(Placement),
    /// Nothing to do yet: the state or the units change, and this is what 503 says if they do
    /// not within the request's wait.
    Wait(&'static str),
}

impl Ingress {
    pub(crate) fn new(
        node: NodeId,
        name: HeaderValue,
        units: Arc<Units>,
        consensus: Arc<Consensus>,
        peers: Arc<Peers>,
        local: Local,
    ) -> Ingress {
        Ingress {
            node,
            name,
            units,
            state: consensus.state(),
            consensus,
            peers,
            local,
            traffic: Traffic::new(),
        }
    }

    /// `/unit/<app>/<path>`, which another machine calls with a request that arrived on `app`'s
    /// port. It is for machines only and has no body limit, so a request behaves the same
    /// whichever machine it entered through. It restores the original path and query, reads the
    /// headers the sender added, and routes the request like one that arrived on the port. Once
    /// this machine has closed admission it answers 503 with `retry-after: 1` instead.
    pub(crate) fn route(self: &Arc<Self>) -> Route {
        let ingress = Arc::clone(self);
        Route::new(
            UNIT_PATH,
            Access::MachineOnly,
            usize::MAX,
            move |_caller, mut request| {
                let ingress = Arc::clone(&ingress);
                async move {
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

                    let Some(hop) = Hop::passed_on(request.headers()) else {
                        return plain(StatusCode::BAD_REQUEST, "malformed forwarding headers\n");
                    };
                    for name in ROUTING_HEADERS {
                        request.headers_mut().remove(name);
                    }

                    // The machine that passed it on gives the client this answer.
                    let Some(passing) = ingress.traffic.begin() else {
                        return unavailable(DRAINING);
                    };
                    ingress.answer(&app, hop, request, passing).await
                }
            },
        )
    }

    /// Answers a request for `app`, which arrived on its port or on `/unit/`: with the unit when
    /// it is placed here, and otherwise by passing the request on to the machine that has it.
    /// Both that machine and the app come from the state; nothing in the request chooses them,
    /// and the incarnation the request claims only makes this machine wait for its state.
    ///
    /// It looks at the state and at the units again whenever either changes, until `hop`'s
    /// deadline: for the state to reach the claimed incarnation, for the unit of the placement's
    /// incarnation to be running, and for a unit that left while the request waited for a turn,
    /// which sends the request round again with the state as it now is. So does a turn that
    /// [`Ingress::may_serve`] no longer allows to be used: it is given back. Out of contact with
    /// the mainframe, before or after any of those waits, it answers 503 and does nothing else.
    /// The headers of the client's connection are removed first. The request's body is not read
    /// until it is handed to the unit or passed on.
    ///
    /// `passing` is the request's count in [`Traffic`], taken when it was let in. It lasts until
    /// the response is over, body included, so a machine that drains can tell when nothing
    /// passes through it any more.
    async fn answer<B>(
        &self,
        app: &AppName,
        hop: Hop,
        request: Request<B>,
        passing: Counted,
    ) -> Response<ResponseBody>
    where
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<BodyError>,
    {
        let (parts, body) = self.route_to_answer(app, hop, request).await.into_parts();
        // The closure owns the count, which ends when the body is dropped: finished or abandoned.
        let counted = body.map_frame(move |frame| {
            let _passing = &passing;
            frame
        });
        Response::from_parts(parts, counted.boxed_unsync())
    }

    /// [`Ingress::answer`] without the count: the routing itself.
    async fn route_to_answer<B>(
        &self,
        app: &AppName,
        hop: Hop,
        mut request: Request<B>,
    ) -> Response<ResponseBody>
    where
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<BodyError>,
    {
        // Before anything is added to them: the client's `connection` header names what goes.
        strip_hop_by_hop(request.headers_mut());
        let mut states = self.state.clone();
        let mut serving = self.local.serving();
        loop {
            if !self.consensus.connected() {
                return unavailable(DISCONNECTED);
            }

            let state = Arc::clone(&states.borrow_and_update());
            let running = Arc::clone(&serving.borrow_and_update());
            let waiting = match self.look(app, &hop, &state, &running).await {
                Next::Answer(response) => return response,
                Next::Serve(turn, incarnation) => {
                    // Going round again drops the turn, which gives it back.
                    if !self.may_serve(app, incarnation, &states.borrow(), &serving.borrow()) {
                        continue;
                    }

                    let answered = turn.handle(request).await;
                    return self.respond(app, answered);
                }

                Next::PassOn(placement) => {
                    return self.pass_on(&state, app, &placement, &hop, request).await;
                }

                Next::Wait(why) => why,
            };

            let changed = tokio::time::timeout_at(hop.deadline, async {
                tokio::select! {
                    changed = states.changed() => changed.is_ok(),
                    changed = serving.changed() => changed.is_ok(),
                }
            })
            .await;
            if !changed.unwrap_or(false) {
                return unavailable(waiting);
            }
        }
    }

    /// What `state` and the units in `running` make of a request for `app`. Where the unit is
    /// placed here and running, it waits for a turn, at most until the request's deadline.
    async fn look(&self, app: &AppName, hop: &Hop, state: &State, running: &Serving) -> Next {
        let placement = state.placement(app);
        let known = placement.map_or(0, |placement| placement.incarnation);
        if hop.incarnation.is_some_and(|claimed| claimed > known) {
            return Next::Wait("machine is catching up with the mainframe\n");
        }

        let Some(placement) = placement else {
            return Next::Answer(unavailable("unit is not placed\n"));
        };
        if placement.node != self.node {
            return Next::PassOn(*placement);
        }

        match running.readiness(app, placement.incarnation) {
            Readiness::Pending => Next::Wait("unit is starting\n"),
            Readiness::Failed(reason) => {
                Next::Answer(unavailable(&format!("unit failed to load: {reason}\n")))
            }

            Readiness::Running => self.admit(app, placement.incarnation, hop).await,
        }
    }

    /// Whether this machine may hand a request to the unit of `app`'s `incarnation`: it is in
    /// contact with the mainframe, `state` places the app here under that incarnation, and that
    /// is the incarnation running.
    fn may_serve(&self, app: &AppName, incarnation: u64, state: &State, running: &Serving) -> bool {
        self.consensus.connected()
            && placed_under(state, self.node, app, incarnation)
            && matches!(running.readiness(app, incarnation), Readiness::Running)
    }

    /// Waits for a turn at `app`'s unit, running as `incarnation`, until `hop`'s deadline and as
    /// its queue says. A call that finds no turn free is answered that the app is busy.
    async fn admit(&self, app: &AppName, incarnation: u64, hop: &Hop) -> Next {
        let admitting = self.units.admit(app.as_str(), hop.queue);
        match tokio::time::timeout_at(hop.deadline, admitting).await {
            Ok(Ok(turn)) => Next::Serve(turn, incarnation),
            // The unit left while the request waited, or is going: the units say so in a moment,
            // and the state may already have moved on.
            Ok(Err(UnitError::Gone | UnitError::NotLoaded)) => Next::Wait("unit is starting\n"),
            Ok(Err(UnitError::Full)) => Next::Answer(unavailable(APP_BUSY)),
            Ok(Err(error)) => Next::Answer(unit_failure(app, &error)),
            Err(_) => Next::Answer(unavailable(BUSY)),
        }
    }

    /// The response to the client for what the unit answered. The unit never sees the headers of
    /// the connection the request came on, so it gets the same request whether it arrived here
    /// directly or was passed on by another machine.
    fn respond(
        &self,
        app: &AppName,
        answered: Result<Response<UnitBody>, UnitError>,
    ) -> Response<ResponseBody> {
        match answered {
            // A body the unit fails to finish ends with an error, so the client sees an
            // incomplete response rather than a short complete one.
            Ok(response) => {
                let (mut parts, body) = response.into_parts();
                parts.headers.insert(MACHINE_HEADER, self.name.clone());
                Response::from_parts(parts, body.map_err(BodyError::from).boxed_unsync())
            }

            Err(error) => unit_failure(app, &error),
        }
    }

    /// Passes `request` to the machine `placement` names, with the incarnation it was routed by,
    /// one more pass, the time left to wait and, for a call, how it waits, unless it has been
    /// passed on [`MAX_FORWARDS`] times already.
    async fn pass_on<B>(
        &self,
        state: &State,
        app: &AppName,
        placement: &Placement,
        hop: &Hop,
        mut request: Request<B>,
    ) -> Response<ResponseBody>
    where
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<BodyError>,
    {
        if hop.forwards >= MAX_FORWARDS {
            return unavailable("unit is not placed here\n");
        }

        let Some(machine) = state.machine(placement.node) else {
            return plain(StatusCode::BAD_GATEWAY, "unit is unreachable\n");
        };
        let peer = Peer {
            node: placement.node,
            address: machine.info.address,
        };
        let left = hop.deadline.saturating_duration_since(Instant::now());
        let headers = request.headers_mut();
        headers.insert(INCARNATION_HEADER, HeaderValue::from(placement.incarnation));
        headers.insert(FORWARDS_HEADER, HeaderValue::from(hop.forwards + 1));
        headers.insert(
            WAIT_HEADER,
            HeaderValue::from(u64::try_from(left.as_millis()).unwrap_or(u64::MAX)),
        );
        if hop.queue == Queue::OnlyWhileFrozen {
            headers.insert(QUEUE_HEADER, HeaderValue::from_static(ONLY_WHILE_FROZEN));
        }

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
                tracing::debug!(%app, node = placement.node, %error, "cannot pass a request to the unit's machine");
                plain(StatusCode::BAD_GATEWAY, "unit is unreachable\n")
            }
        }
    }
}

/// The restart reports that wait to be proposed: the latest of each app, taken from the apps in
/// turn by name, so one that restarts in a loop does not keep another's report waiting.
#[derive(Default)]
struct Reports {
    waiting: BTreeMap<AppName, Command>,
    /// The app whose report was taken last.
    last: Option<AppName>,
}

impl Reports {
    /// Takes the report of the first app after the last one taken, wrapping round.
    fn take_next(&mut self) -> Option<(AppName, Command)> {
        let after = self.last.as_ref().map_or(Bound::Unbounded, Bound::Excluded);
        let next = self.waiting.range((after, Bound::Unbounded)).next();
        let app = next.or_else(|| self.waiting.first_key_value())?.0.clone();
        let note = self.waiting.remove(&app)?;
        self.last = Some(app.clone());
        Some((app, note))
    }
}

/// Logs every restart of a stateful unit and tells the mainframe about it, until the units are
/// gone. A restart is told as the incarnation of the unit that restarted, which the reconciler's
/// table gives for the unit's id, and the time the restart happened. A restart of a unit that is
/// not the app's running unit any more is not told: it belongs to a unit already replaced.
///
/// One report is proposed through the leader at a time. While it is, the feed is still read, and
/// only the latest report of each app waits, as the status keeps only the latest restart, and
/// the apps are taken in turn. A report the mainframe does not take, or cannot be asked about, is
/// logged and dropped.
pub(crate) async fn report_restarts(
    ingress: Arc<Ingress>,
    mut restarts: UnboundedReceiver<(UnitId, Restart)>,
) {
    let mut reports = Reports::default();
    let mut proposing = JoinSet::new();
    loop {
        tokio::select! {
            restart = restarts.recv() => {
                let Some((unit, restart)) = restart else {
                    return;
                };
                if let Some((app, note)) = restart_note(&ingress.local, unit, &restart) {
                    reports.waiting.insert(app, note);
                }
            }
            Some(_proposed) = proposing.join_next(), if !proposing.is_empty() => {}
        }

        if proposing.is_empty()
            && let Some((app, note)) = reports.take_next()
        {
            let consensus = Arc::clone(&ingress.consensus);
            proposing.spawn(async move {
                match consensus.propose_through_leader(note).await {
                    Ok(Outcome::Applied) => {}
                    Ok(Outcome::Rejected { reason }) => {
                        tracing::debug!(%app, %reason, "the mainframe did not note a restart");
                    }

                    Err(error) => {
                        tracing::warn!(%app, %error, "could not tell the mainframe about a restart");
                    }
                }
            });
        }
    }
}

/// Logs the restart of `unit` and makes the note that tells the mainframe about it: the app and
/// incarnation the reconciler records for the unit, and when the restart happened. `None` when the
/// unit is not the running unit of its app.
fn restart_note(local: &Local, unit: UnitId, restart: &Restart) -> Option<(AppName, Command)> {
    let Some((app, incarnation)) = local.running_unit(unit) else {
        tracing::warn!(%unit, reason = ?restart.reason, detail = %restart.detail, "a unit that is not running here any more started a fresh instance");
        return None;
    };
    tracing::warn!(
        %app,
        incarnation,
        %unit,
        reason = ?restart.reason,
        detail = %restart.detail,
        "a unit started a fresh instance"
    );
    let reason = match restart.reason {
        UnitRestartReason::Trapped => RestartReason::Trapped,
        UnitRestartReason::OutOfMemory => RestartReason::OutOfMemory,
        UnitRestartReason::Stuck => RestartReason::Stuck,
    };
    let at = restart
        .at
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let note = Command::App(AppCommand::NoteRestart {
        app: app.clone(),
        incarnation,
        reason,
        at,
    });
    Some((app, note))
}

/// An app's listener that is open.
struct OpenListener {
    /// Ends the accept task and every connection it has.
    task: AbortHandle,
    /// Sending on it closes the port: the accept task stops accepting, tells its connections to
    /// finish, and ends with the last of them.
    close: oneshot::Sender<()>,
}

impl OpenListener {
    /// Closes the port. The connections made finish the requests they serve.
    fn close(self) {
        // The task may have ended already, and then there is nothing to close.
        let _already_closed = self.close.send(());
    }
}

/// What [`run`] has open for the apps.
#[derive(Default)]
struct Listeners {
    /// The accept task of each app's listener; each task runs in `accepting`.
    open: BTreeMap<AppName, OpenListener>,
    /// Aborts every listener, with its connections, when dropped.
    accepting: JoinSet<()>,
    /// Apps whose port could not be bound, already warned about.
    refused: BTreeSet<AppName>,
}

/// Keeps a listener on every app's port in line with the replicated state until the state stops
/// changing: on every change, and every [`REBIND_EVERY`] while a port could not be bound, it
/// opens the ports of new apps and closes those of apps that are gone. Listeners bind to `ip`,
/// the address the machine listens on. Once [`Traffic`] says admission is closed, as for a
/// machine that drains, it opens none and closes every one that is open, and each of those tells
/// its connections to finish. Aborting it closes every app's port, with every connection.
pub(crate) async fn run(ingress: Arc<Ingress>, ip: IpAddr) {
    let mut changes = ingress.state.clone();
    let mut admission = ingress.traffic.admission();
    let mut listeners = Listeners::default();
    loop {
        let state = Arc::clone(&changes.borrow_and_update());
        let open = admission.borrow_and_update().open;
        listeners.align(&ingress, &state, ip, open);

        tokio::select! {
            changed = changes.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            // Admission changes with every request counted in or out; only its opening and
            // closing matter here.
            changed = admission.wait_for(|now| now.open != open) => {
                if changed.is_err() {
                    return;
                }
            }
            Some(_closed) = listeners.accepting.join_next(), if !listeners.accepting.is_empty() => {}
            () = tokio::time::sleep(REBIND_EVERY), if !listeners.refused.is_empty() => {}
        }
    }
}

impl Listeners {
    /// Opens a listener on the port of every app that has none, and closes the listeners of apps
    /// that no longer exist. A port that cannot be bound, for example because another machine on
    /// the same computer has it, is warned about once and tried again at the next alignment. An
    /// app keeps its port for as long as it exists. With `open` false it closes every listener
    /// instead and opens none: their connections finish what they serve. A listener is counted
    /// in [`Traffic`] from before it binds, so none opens once admission is closed.
    fn align(&mut self, ingress: &Arc<Ingress>, state: &State, ip: IpAddr, open: bool) {
        if !open {
            for (_, open) in std::mem::take(&mut self.open) {
                open.close();
            }

            self.refused.clear();
            return;
        }

        for (app, record) in state.apps() {
            if self.open.contains_key(app) {
                continue;
            }

            // Admission closed since `open` was read: the next alignment closes the others.
            let Some(listening) = ingress.traffic.listen() else {
                return;
            };
            let address = SocketAddr::new(ip, record.port);
            match listen(address) {
                Ok(listener) => {
                    self.refused.remove(app);
                    let (close, closed) = oneshot::channel();
                    let task = self.accepting.spawn(serve_app(
                        Arc::clone(ingress),
                        app.clone(),
                        listener,
                        closed,
                        listening,
                    ));
                    self.open.insert(app.clone(), OpenListener { task, close });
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

        self.open.retain(|app, open| {
            let exists = state.app(app).is_some();
            if !exists {
                open.task.abort();
            }

            exists
        });
        self.refused.retain(|app| state.app(app).is_some());
    }
}

/// Logs that `app`'s unit did not answer and gives the response that says why, by the kind of
/// failure.
fn unit_failure(app: &AppName, error: &UnitError) -> Response<ResponseBody> {
    tracing::warn!(%app, %error, "the unit did not answer");
    match error {
        // The units limit the wait for a turn too. When that limit and the request's end at
        // once, it is theirs that is heard.
        UnitError::Busy => unavailable(BUSY),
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
/// [`Ingress::answer`], over HTTP/1.1, once the headers a client must not send are removed and
/// the request is let in. Aborting it closes every connection with it. When `closed` resolves,
/// which it does when its sender is dropped, it closes the port and tells every connection to
/// finish, and ends, dropping its count `listening`, only once the last has ended.
async fn serve_app(
    ingress: Arc<Ingress>,
    app: AppName,
    listener: TcpListener,
    mut closed: oneshot::Receiver<()>,
    listening: Counted,
) {
    let graceful = GracefulShutdown::new();
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut closed => break,
            accepted = listener.accept() => match accepted {
                Ok((tcp, _)) => {
                    let ingress = Arc::clone(&ingress);
                    let app = app.clone();
                    let service = service_fn(move |mut request: Request<Incoming>| {
                        let ingress = Arc::clone(&ingress);
                        let app = app.clone();
                        async move {
                            remove_internal(request.headers_mut());
                            // The same refusal wherever the unit is, and not only where the
                            // request would have to cross to another machine.
                            if !fit_between_machines(request.headers()) {
                                return Ok::<_, Infallible>(plain(
                                    StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
                                    "the request's headers are too large\n",
                                ));
                            }

                            // The client tries again on a new connection, which reaches another
                            // machine once this one's port is closed.
                            let Some(passing) = ingress.traffic.begin() else {
                                let mut refused = unavailable(DRAINING);
                                refused
                                    .headers_mut()
                                    .insert(CONNECTION, HeaderValue::from_static("close"));
                                return Ok(refused);
                            };
                            Ok(ingress.answer(&app, Hop::arrived(), request, passing).await)
                        }
                    });
                    let connection = hyper::server::conn::http1::Builder::new()
                        .timer(TokioTimer::new())
                        .serve_connection(TokioIo::new(tcp), service);
                    let served = graceful.watch(connection);
                    connections.spawn(async move {
                        if let Err(error) = served.await {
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

    // The port is closed. Every connection is told to finish: one that serves a request answers
    // it, writes the answer out and closes; an idle one closes at once. A connection ends only
    // after its last write, so the count ends after every answer this port owes is written.
    drop(listener);
    graceful.shutdown().await;
    while connections.join_next().await.is_some() {}
    drop(listening);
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

#[cfg(test)]
mod tests;
