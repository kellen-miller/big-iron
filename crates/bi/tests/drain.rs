//! Draining a machine, end to end: three machines in this process, apps deployed with
//! [`Operator::deploy`], the drain asked for with `bi machine decommission`, and the time
//! constants the machines really use. A drain must move the machine's units away with their state,
//! keep the machine until the requests through it are answered, and then mark it down. A machine
//! here stops itself when its state shows it down, as the `big-iron` program does.
//!
//! On Linux the machines get `127.0.0.1`, `127.0.0.2` and `127.0.0.3`, so requests can enter
//! through a chosen machine. macOS has only `127.0.0.1`, where one machine wins each app port and
//! another binds it within a second of that machine stopping; the tests that need a request to
//! pass through the draining machine send it to the machine's `/unit/` route, or deploy the app
//! while the founder is alone, so that the founder holds its port everywhere ([`on_founder`]),
//! and drain the founder.

mod answered_by;
mod app_connection;
mod app_reply;
mod app_requests;
mod command_line;
mod entrances;
mod formation;
mod guests;
mod held;
mod machine_identity;
mod moving;
mod unit_route;

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use app_connection::{keep_sending, read_slowly};
use app_reply::Reply;
use app_requests::{POLL, REQUEST_LIMIT, wait_for, wait_ok};
use bi::{Operator, OperatorError};
use big_iron::machine::{Machine, MachineError};
use big_iron_mainframe::api::MainframeStatus;
use big_iron_mainframe::{AppFate, MachineStatus, MoveEnd};
use command_line::bi;
use connectrpc::ErrorCode;
use entrances::loopbacks;
use formation::{
    TestResult, build_component, form, found_alone, free_port, hello_component, join_others,
    wait_status,
};
use guests::guests;
use held::{Held, in_the_unit};
use hyper::{Request, StatusCode};
use machine_identity::machine_tls;
use moving::{Counting, counted_by};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_rustls::rustls::ClientConfig;

/// The node of the machine certificate the tests call `/unit/` routes with.
const CERTIFIED_NODE: u64 = 9_000_005;
/// How long a drain may take to end, whichever way it ends: a move's capture waits up to 8
/// seconds for a busy unit and is tried again, and the leader gives up on a drain after 120.
const DRAINED_WITHIN: Duration = Duration::from_secs(150);
/// How long a machine that stopped without a drain may take to show as down, with its apps placed
/// elsewhere: the 15 seconds of silence after which the leader marks it down, and the placing.
const RECOVERED_WITHIN: Duration = Duration::from_secs(120);
/// How long the slow request takes in a unit.
const SLOW: Duration = Duration::from_secs(3);
/// The size of the large answer read slowly.
const LARGE_ANSWER_MIB: usize = 8;
/// How much of it is read slowly, at the end: more than the kernel buffers of a connection hold
/// on the systems the tests run on, so the machine's HTTP connection still holds part of the
/// answer, unwritten, when the machine has handed it the last of the body.
const SLOW_TAIL_MIB: usize = 5;
/// How long a draining machine that has closed admission may take to be seen to.
const CLOSED_WITHIN: Duration = Duration::from_secs(10);

/// What the machine does when its state shows it down, as `big-iron` does: stops at once. Returns
/// when it stopped, and why.
fn stops_when_down(mut machine: Machine) -> JoinHandle<(Instant, Result<(), MachineError>)> {
    tokio::spawn(async move {
        let stopped = machine.stopped().await;
        let at = Instant::now();
        machine.stop().await;
        (at, stopped)
    })
}

/// Takes the machine `name` out of `counting` and lets it stop itself once it is down. The
/// operator of `counting` asks only the machines left from then on.
fn retire(
    counting: &mut Counting,
    name: &str,
) -> TestResult<JoinHandle<(Instant, Result<(), MachineError>)>> {
    let machine = counting
        .machines
        .remove(name)
        .ok_or_else(|| format!("{name} is not running"))?;
    let endpoints = counting.machines.values().map(Machine::address).collect();
    counting.operator = Operator::load(&counting.path)?.with_endpoints(endpoints);
    Ok(stops_when_down(machine))
}

/// Runs `bi machine decommission name` as a person does, reaching the mainframe through every
/// machine: the one drained stops, and the others answer in its place. Requires that it names the
/// node of the machine drained once, first, and returns what it printed after that.
async fn decommission(operator: &Operator, path: &Path, name: &str) -> TestResult<String> {
    let status = operator.status().await?;
    let node = status
        .status
        .machines
        .iter()
        .find(|machine| machine.name == name)
        .map(|machine| machine.node)
        .ok_or_else(|| format!("{name} is not in the status"))?;
    let mut arguments: Vec<String> = status
        .status
        .machines
        .iter()
        .flat_map(|machine| ["--endpoint".to_owned(), machine.address.to_string()])
        .collect();
    arguments.extend(["machine", "decommission", name].map(str::to_owned));
    let output = bi(path, arguments).await?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let printed = String::from_utf8(output.stdout)?;
    let announced = format!("decommissioning {name}, node {node:016x}\n");
    let after = printed
        .strip_prefix(&announced)
        .ok_or_else(|| format!("bi did not begin with {announced:?}: {printed:?}"))?;
    assert!(
        !after.contains("node "),
        "the node is named once: {printed:?}"
    );
    Ok(after.to_owned())
}

/// Asserts that `stopped` is a machine that stopped because it was marked down.
fn marked_down(stopped: &Result<(), MachineError>) {
    assert!(
        matches!(stopped, Err(MachineError::MarkedDown)),
        "{stopped:?}"
    );
}

/// The status of the machine named `name`.
fn status_of(status: &MainframeStatus, name: &str) -> Option<MachineStatus> {
    status
        .status
        .machines
        .iter()
        .find(|line| line.name == name)
        .map(|line| line.status)
}

/// The machine `app` is placed on.
fn placed_on(status: &MainframeStatus, app: &str) -> Option<String> {
    status
        .status
        .apps
        .iter()
        .find(|line| line.name.as_str() == app)
        .and_then(|line| line.placed_on.clone())
}

/// What the counter answers once it has counted to `count`.
fn counted(count: u32) -> String {
    format!("counter={count}\n")
}

/// `GET path` at `entrance` once it answers 200, as it does after the machine that held the port
/// stopped and another bound it. An answer is never one that asks to be tried again.
async fn answer_of(entrance: SocketAddr, path: &str) -> TestResult<Reply> {
    let reply = wait_for(entrance, path, "200", |reply| {
        reply.status == StatusCode::OK
    })
    .await?;
    assert!(!reply.retry_after, "{reply:?}");
    Ok(reply)
}

/// Three machines with `app` deployed while the founder, `first`, was alone, and then moved to
/// `second`. `first` holds the app's port on every system, as the others joined only after it had
/// bound it, and it holds no unit, so it is empty from the first moment of its drain.
async fn on_founder(
    test: &str,
    app: &'static str,
    component: &Path,
    ready: &str,
) -> TestResult<Counting> {
    let ips = loopbacks();
    let mut formation = found_alone(test, ips[0]).await?;
    let port = free_port()?;
    formation
        .operator
        .deploy(app, port, std::fs::read(component)?)
        .await?;
    wait_ok(SocketAddr::from((ips[0], port)), ready).await?;
    join_others(&mut formation, [ips[1], ips[2]]).await?;

    let counting = Counting::deployed(formation, ips, app, port, ready).await?;
    let moved = counting.moved_to("second").await?;
    assert!(matches!(moved.end, MoveEnd::Completed { .. }), "{moved:?}");
    Ok(counting)
}

/// `GET path` on the `/unit/` route of the machine at `at`, as another machine passes a request
/// on, read whole.
async fn passed_on(tls: &Arc<ClientConfig>, at: SocketAddr, path: &str) -> TestResult<Reply> {
    let response = unit_route::get(Arc::clone(tls), at, path, &[]).await?;
    Reply::read(response, REQUEST_LIMIT).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_drained_machines_counter_keeps_its_count_on_another_machine() -> TestResult {
    let mut counting =
        Counting::start("drain-count", "counter", &guests()?.counter, "/history").await?;
    let source = counting.placed_on().await?;
    // One request through each address the app's port is reached at.
    let entrances = counting.entrances();
    for (count, entrance) in (1..).zip(&entrances) {
        let reply = answer_of(*entrance, "/").await?;
        assert_eq!(reply.body, counted(count), "{reply:?}");
    }

    let stopped = retire(&mut counting, &source)?;
    let printed = decommission(&counting.operator, &counting.path, &source).await?;

    let status = counting.operator.status().await?;
    let target = placed_on(&status, "counter").ok_or("the counter is placed")?;
    assert_ne!(target, source);
    assert_eq!(
        printed,
        format!("counter moved to {target} with its state\n{source} is down\n")
    );
    let (_, result) = stopped.await?;
    marked_down(&result);

    // The next count, from the unit that moved. The port may need a moment to be bound again by
    // a machine that is left, so it is asked for a count that does not count first.
    let entrance = counting.entrance(&target)?;
    answer_of(entrance, "/history").await?;
    let next = u32::try_from(entrances.len())? + 1;
    counted_by(entrance, next, &target).await?;
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_passing_through_the_draining_machine_is_answered_and_only_then_the_machine_goes_down()
-> TestResult {
    let mut counting =
        Counting::start("drain-in-flight", "counter", &guests()?.counter, "/history").await?;
    let source = counting.placed_on().await?;
    let (drained, _) = Counting::others(&source)?;
    let entrance = counting.entrance(&source)?;
    for count in 1..=3 {
        let reply = answer_of(entrance, "/").await?;
        assert_eq!(reply.body, counted(count), "{reply:?}");
    }

    // The drained machine has no unit: it is empty from the first moment of the drain, and the
    // one request it is passing on to the machine that has the counter is all it has left. The
    // request goes to its `/unit/` route: where every machine has one address, a request to the
    // app port could enter through another machine.
    let at = counting
        .machines
        .get(&drained)
        .ok_or("the drained machine runs")?
        .address();
    let authority = counting.operator.status().await?.authority;
    let tls = machine_tls(&counting.operator, &authority, at, CERTIFIED_NODE).await?;
    let stopped = retire(&mut counting, &drained)?;
    let sent = Instant::now();
    let slow = tokio::spawn(async move {
        let response = unit_route::get(tls, at, "/unit/counter/slow?ms=3000", &[]).await?;
        Reply::read(response, REQUEST_LIMIT).await
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    counting.operator.decommission(&drained).await?;

    let reply = slow.await??;
    assert_eq!(reply.status, StatusCode::OK, "{reply:?}");
    assert_eq!(reply.body, counted(4), "{reply:?}");
    assert_eq!(reply.machine.as_deref(), Some(source.as_str()), "{reply:?}");

    // The machine went down once that answer was given. It was empty half a second into the
    // request, so a machine that did not wait for the request would have been down within a
    // second or two of it, well before the 3 seconds the request takes.
    let (down_at, result) = stopped.await?;
    marked_down(&result);
    assert!(
        down_at.duration_since(sent) >= SLOW,
        "the machine went down {:?} after the request",
        down_at.duration_since(sent)
    );

    wait_status(
        &counting.operator,
        DRAINED_WITHIN,
        "the machine down",
        |status| status_of(status, &drained) == Some(MachineStatus::Down),
    )
    .await?;
    let reply = answer_of(entrance, "/").await?;
    assert_eq!(reply.body, counted(5), "{reply:?}");
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_keeps_sending_on_one_connection_to_the_draining_machine_is_never_cut_off()
-> TestResult {
    let mut counting = on_founder("drain-kept", "counter", &guests()?.counter, "/history").await?;
    let entrance = counting.entrance("first")?;
    let stopped = retire(&mut counting, "first")?;

    // One connection to the port of the machine that drains, busy all the time: each request
    // waits 200 ms in the unit, on the other machine, and counts; the next is sent as soon as the
    // last is answered. Requests go on being sent after the machine is empty and has begun to
    // wait, until the machine closes the connection.
    let sending = tokio::spawn(async move { keep_sending(entrance, "/slow?ms=200").await });
    tokio::time::sleep(Duration::from_secs(1)).await;
    counting.operator.decommission("first").await?;

    let kept = sending.await??;
    assert!(kept.answered > 0, "{kept:?}");
    let (_, result) = stopped.await?;
    marked_down(&result);

    // Every request the unit counted was answered: the next count is the one after them.
    let reply = answer_of(counting.entrance("second")?, "/").await?;
    assert_eq!(reply.body, counted(kept.answered + 1), "{reply:?} {kept:?}");
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_large_answer_read_slowly_through_the_draining_machine_is_received_whole() -> TestResult {
    let mut counting = on_founder(
        "drain-slow-reader",
        "stateful",
        &guests()?.stateful,
        "/peek",
    )
    .await?;
    let entrance = counting.entrance("first")?;
    let stopped = retire(&mut counting, "first")?;

    // The drain begins as the answer begins to arrive. The client reads the last part of it
    // slowly, so the request's count ends, with the last of the body handed to the machine's
    // connection, while part of it is still to be written; the machine must stay up to write it.
    let (headed, head) = oneshot::channel();
    let path = format!("/big?mib={LARGE_ANSWER_MIB}");
    let fast = (LARGE_ANSWER_MIB - SLOW_TAIL_MIB) * 1024 * 1024;
    let reading = tokio::spawn(async move { read_slowly(entrance, &path, fast, headed).await });
    head.await?;
    counting.operator.decommission("first").await?;

    let read = reading.await??;
    assert_eq!(read.status, StatusCode::OK, "{read:?}");
    assert_eq!(read.bytes, LARGE_ANSWER_MIB * 1024 * 1024, "{read:?}");
    let (_, result) = stopped.await?;
    marked_down(&result);
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_passed_to_the_draining_machine_after_it_closed_admission_is_told_to_try_again()
-> TestResult {
    let mut counting =
        Counting::start("drain-closed", "counter", &guests()?.counter, "/history").await?;
    let source = counting.placed_on().await?;
    let (drained, _) = Counting::others(&source)?;
    let at = counting
        .machines
        .get(&drained)
        .ok_or("the drained machine runs")?
        .address();
    let authority = counting.operator.status().await?.authority;
    let tls = machine_tls(&counting.operator, &authority, at, CERTIFIED_NODE).await?;
    let stopped = retire(&mut counting, &drained)?;

    // A request let in before the drain, passed through the drained machine and held in the
    // unit, keeps the machine waiting with admission closed.
    let holding = Arc::clone(&tls);
    let held = Held::sent(|body| async move {
        let request = Request::post("/unit/counter/hold").body(body)?;
        unit_route::send(holding, at, request).await
    });
    in_the_unit(counting.entrance(&source)?).await?;
    counting.operator.decommission(&drained).await?;

    // Requests that another machine passes on from now on, asking for a path that does not count
    // until the drained machine has applied the drain.
    let deadline = Instant::now() + CLOSED_WITHIN;
    let refused = loop {
        let reply = passed_on(&tls, at, "/unit/counter/history").await?;
        if reply.status == StatusCode::SERVICE_UNAVAILABLE {
            break reply;
        }

        if Instant::now() >= deadline {
            return Err(format!("the drained machine still lets requests in: {reply:?}").into());
        }

        tokio::time::sleep(POLL).await;
    };
    let counting_path = passed_on(&tls, at, "/unit/counter/").await?;
    for reply in [&refused, &counting_path] {
        assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE, "{reply:?}");
        assert!(reply.retry_after, "{reply:?}");
        assert_eq!(reply.body, "machine is draining\n", "{reply:?}");
    }

    // The held request is answered and counts; the one refused did not count.
    let reply = held.release().await?;
    assert_eq!(reply.body, counted(1), "{reply:?}");
    let (_, result) = stopped.await?;
    marked_down(&result);
    let reply = answer_of(counting.entrance(&source)?, "/").await?;
    assert_eq!(reply.body, counted(2), "{reply:?}");
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_unit_that_cannot_be_captured_restarts_fresh_and_the_command_says_why() -> TestResult {
    let mut counting =
        Counting::start("drain-handles", "stateful", &guests()?.stateful, "/peek").await?;
    let source = counting.placed_on().await?;
    let (_, third) = Counting::others(&source)?;
    let entrance = counting.entrance(&third)?;
    assert_eq!(answer_of(entrance, "/pin").await?.body, "pinned\n");
    assert_eq!(answer_of(entrance, "/").await?.body, counted(1));

    let stopped = retire(&mut counting, &source)?;
    let printed = decommission(&counting.operator, &counting.path, &source).await?;

    let status = counting.operator.status().await?;
    let target = placed_on(&status, "stateful").ok_or("the unit is placed again")?;
    assert_ne!(target, source);
    assert_eq!(
        printed,
        format!(
            "stateful restarted fresh on {target}: it holds resources that cannot be carried\n{source} is down\n"
        )
    );
    let (_, result) = stopped.await?;
    marked_down(&result);

    // A fresh unit, with no count.
    let reply = answer_of(counting.entrance(&target)?, "/").await?;
    assert_eq!(reply.body, counted(1), "{reply:?}");
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_placed_on_or_moved_to_a_draining_machine() -> TestResult {
    let mut counting = Counting::start(
        "drain-nothing-placed",
        "counter",
        &guests()?.counter,
        "/history",
    )
    .await?;
    let source = counting.placed_on().await?;
    let (_, third) = Counting::others(&source)?;
    // The drain lasts while this request holds the unit: the move waits for it.
    let held = Held::start(counting.entrance(&third)?).await?;

    let stopped = retire(&mut counting, &source)?;
    counting.operator.decommission(&source).await?;
    let status = wait_status(
        &counting.operator,
        DRAINED_WITHIN,
        "the machine draining",
        |status| status_of(status, &source) == Some(MachineStatus::Draining),
    )
    .await?;
    let line = status
        .status
        .machines
        .iter()
        .find(|line| line.name == source)
        .ok_or("the machine has a line")?;
    let drain = line.drain.as_ref().ok_or("the drain is recorded")?;
    // The counter, held there by the request, is still staying.
    assert!(
        matches!(
            drain.apps.values().collect::<Vec<_>>()[..],
            [AppFate::Staying { .. }]
        ),
        "{drain:?}"
    );

    // Apps deployed now are placed on the other machines, and none can be moved to this one.
    let apps = ["hello-a", "hello-b", "hello-c", "hello-d"];
    let component = std::fs::read(hello_component()?)?;
    for app in apps {
        counting
            .operator
            .deploy(app, free_port()?, component.clone())
            .await?;
    }

    let status = wait_status(
        &counting.operator,
        DRAINED_WITHIN,
        "the apps placed",
        |status| apps.iter().all(|app| placed_on(status, app).is_some()),
    )
    .await?;
    for app in apps {
        let machine = placed_on(&status, app).ok_or("the app is placed")?;
        assert_ne!(machine, source, "{app} was placed on the draining machine");
    }

    let refused = counting
        .operator
        .move_app("hello-a", &source)
        .await
        .err()
        .ok_or("a move to a draining machine is refused")?;
    assert!(
        matches!(
            refused,
            OperatorError::Refused {
                code: ErrorCode::NotFound,
                ..
            }
        ),
        "{refused:?}"
    );

    held.release().await?;
    wait_status(
        &counting.operator,
        DRAINED_WITHIN,
        "the machine down",
        |status| status_of(status, &source) == Some(MachineStatus::Down),
    )
    .await?;
    let (_, result) = stopped.await?;
    marked_down(&result);
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn draining_the_leader_works() -> TestResult {
    // Every machine on one address, so the port of an app is reached the same way throughout.
    let formation = form("drain-leader").await?;
    let ips = [Ipv4Addr::LOCALHOST; 3];
    let mut counting =
        Counting::deploy(formation, ips, "counter", &guests()?.counter, "/history").await?;
    let leader = counting
        .operator
        .status()
        .await?
        .leader
        .ok_or("the mainframe has a leader")?;
    if counting.placed_on().await? != leader {
        let last = counting.moved_to(&leader).await?;
        assert!(matches!(last.end, MoveEnd::Completed { .. }), "{last:?}");
    }

    let (_, third) = Counting::others(&leader)?;
    for count in 1..=2 {
        let reply = answer_of(counting.entrance(&third)?, "/").await?;
        assert_eq!(reply.body, counted(count), "{reply:?}");
    }

    let stopped = retire(&mut counting, &leader)?;
    let printed = decommission(&counting.operator, &counting.path, &leader).await?;

    let status = counting.operator.status().await?;
    let target = placed_on(&status, "counter").ok_or("the counter is placed")?;
    assert_ne!(target, leader);
    assert_eq!(
        printed,
        format!("counter moved to {target} with its state\n{leader} is down\n")
    );
    let (_, result) = stopped.await?;
    marked_down(&result);

    // Another machine leads, and the counter goes on.
    let status = wait_status(
        &counting.operator,
        DRAINED_WITHIN,
        "another leader",
        |status| {
            status
                .leader
                .as_ref()
                .is_some_and(|elected| *elected != leader)
        },
    )
    .await?;
    assert_eq!(status_of(&status, &leader), Some(MachineStatus::Down));
    let reply = answer_of(counting.entrance(&target)?, "/").await?;
    assert_eq!(reply.body, counted(3), "{reply:?}");
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_dies_while_draining_is_marked_down_by_the_failure_detector() -> TestResult {
    let mut counting =
        Counting::start("drain-dies", "counter", &guests()?.counter, "/history").await?;
    let source = counting.placed_on().await?;
    let (_, third) = Counting::others(&source)?;
    let held = Held::start(counting.entrance(&third)?).await?;

    counting.operator.decommission(&source).await?;
    wait_status(
        &counting.operator,
        DRAINED_WITHIN,
        "the machine draining",
        |status| status_of(status, &source) == Some(MachineStatus::Draining),
    )
    .await?;
    counting.stop(&source).await?;
    drop(held);

    let status = wait_status(
        &counting.operator,
        RECOVERED_WITHIN,
        "the machine down and the counter placed elsewhere",
        |status| {
            status_of(status, &source) == Some(MachineStatus::Down)
                && placed_on(status, "counter").is_some_and(|machine| machine != source)
        },
    )
    .await?;
    // The record of the drain stays, as it does for a machine that finished.
    let line = status
        .status
        .machines
        .iter()
        .find(|line| line.name == source)
        .ok_or("the machine has a line")?;
    assert!(line.drain.is_some(), "{line:?}");

    let target = placed_on(&status, "counter").ok_or("the counter is placed")?;
    let reply = answer_of(counting.entrance(&target)?, "/").await?;
    assert_eq!(reply.body, counted(1), "{reply:?}");
    counting.stop_all().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn apps_that_call_each_other_move_off_a_drained_machine_and_go_on_counting() -> TestResult {
    let mut counting =
        Counting::start("drain-calls", "counter", &guests()?.counter, "/history").await?;
    let source = counting.placed_on().await?;
    let (other, _) = Counting::others(&source)?;

    // `front` calls `counter` by name, and both are on the machine that drains.
    let front_port = free_port()?;
    counting
        .operator
        .deploy("front", front_port, std::fs::read(front_component()?)?)
        .await?;
    wait_status(
        &counting.operator,
        DRAINED_WITHIN,
        "front placed",
        |status| placed_on(status, "front").is_some(),
    )
    .await?;
    if placed_on(&counting.operator.status().await?, "front").as_deref() != Some(source.as_str()) {
        let id = counting.operator.move_app("front", &source).await?;
        wait_status(
            &counting.operator,
            DRAINED_WITHIN,
            "front moved to the machine that drains",
            |status| {
                placed_on(status, "front").as_deref() == Some(source.as_str())
                    && status.status.last_move_id >= id
                    && status.status.apps.iter().all(|line| line.moving.is_none())
            },
        )
        .await?;
    }

    let mut front = counting.entrance(&other)?;
    front.set_port(front_port);
    for count in 1..=2 {
        let reply = answer_of(front, "/").await?;
        assert_eq!(
            reply.body,
            format!("front saw counter={count}\n"),
            "{reply:?}"
        );
    }

    let stopped = retire(&mut counting, &source)?;
    let printed = decommission(&counting.operator, &counting.path, &source).await?;

    // Both moved, with their state, in the order of their names.
    let status = counting.operator.status().await?;
    let lines: Vec<&str> = printed.lines().collect();
    let moved = |app: &str| -> TestResult<String> {
        let target = placed_on(&status, app).ok_or("the app is placed")?;
        Ok(format!("{app} moved to {target} with its state"))
    };
    assert_eq!(
        lines,
        [
            moved("counter")?,
            moved("front")?,
            format!("{source} is down")
        ]
    );
    let (_, result) = stopped.await?;
    marked_down(&result);
    for app in ["counter", "front"] {
        assert_ne!(placed_on(&status, app).as_deref(), Some(source.as_str()));
    }

    let reply = answer_of(front, "/").await?;
    assert_eq!(reply.body, "front saw counter=3\n", "{reply:?}");
    counting.stop_all().await;
    Ok(())
}

/// The demo app `front`, which calls `counter` by name. Built once per test run: the tests run at
/// the same time, and a build replaces the file another is reading.
fn front_component() -> TestResult<PathBuf> {
    static BUILT: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    Ok(BUILT
        .get_or_init(|| build_component("apps/front", "front", "wasm32-wasip3"))
        .clone()?)
}
