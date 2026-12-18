//! Moving units: capturing a unit as a snapshot, which is bytes, and restoring it in another
//! `Units`, as a process on another machine would.

mod appended;
mod guests;
mod moving;

use std::sync::Arc;
use std::time::Duration;

use big_iron_units::{
    CaptureError, Queue, RestoreError, Snapshot, SnapshotError, UnitError, UnitId, UnitKind, Units,
};
use sha2::{Digest, Sha256};
use tokio::time::Instant;
use wasmparser::{DataKind, Instance, Payload};

use appended::{leb, payloads, section, with_modules};
use guests::{component, get, install, send, start_units};
use moving::{BOUNDED, BOUNDED_PAGES, CAP_PAGES, PATIENCE, STATEFUL, ask, fill, restored, started};

const HELLO: &str = "hello";
const COUNTER: &str = "counter";
/// Core instances one component may create.
const INSTANCES: u8 = 16;
/// A core module that does nothing.
const EMPTY: &[u8] = b"\0asm\x01\0\0\0";

/// Captures `unit` of `app`, passes the snapshot through its bytes, and restores it into new
/// units, which serve at once. Says which unit serves there.
async fn moved(from: &Units, app: &str, unit: UnitId) -> (Units, UnitId) {
    let snapshot = from
        .capture(unit, PATIENCE)
        .await
        .unwrap_or_else(|error| panic!("capturing {app}: {error}"));
    let snapshot = Snapshot::from_bytes(&snapshot.to_bytes())
        .unwrap_or_else(|error| panic!("reading the snapshot of {app}: {error}"));
    let to = start_units();
    let unit = restored(&to, app, &snapshot, &component(app)).await;
    to.resume(unit)
        .await
        .unwrap_or_else(|error| panic!("resuming {app}: {error}"));
    (to, unit)
}

/// The data segments of the modules in the component a snapshot carries.
#[derive(Debug, Default)]
struct Segments {
    total: usize,
    /// Those that are not copied into memory at the start: what a rewrite leaves of the active
    /// segments of its input.
    passive: usize,
}

/// The component a snapshot carries, which follows the header: the magic, the format version, the
/// digest, the Wasmtime version with its length, the kind and the component's length.
fn carried(snapshot: &Snapshot) -> Vec<u8> {
    let header = 8 + 4 + 32 + 2 + snapshot.wasmtime().len() + 1 + 8;
    snapshot.to_bytes().split_off(header)
}

fn segments(snapshot: &Snapshot) -> Segments {
    let component = carried(snapshot);
    let mut segments = Segments::default();
    for payload in payloads(&component) {
        let Payload::DataSection(reader) = payload else {
            continue;
        };

        for data in reader {
            let data = data.unwrap_or_else(|error| panic!("reading a data segment: {error}"));
            let passive = matches!(data.kind, DataKind::Passive);
            segments.total += 1;
            segments.passive += usize::from(passive);
        }
    }

    segments
}

/// `component` with empty modules added and instantiated until it creates `instances` core
/// instances.
fn with_instances(component: &[u8], instances: u8) -> Vec<u8> {
    let mut created = 0;
    for payload in payloads(component) {
        if let Payload::InstanceSection(reader) = payload {
            created += reader
                .into_iter()
                .filter(|instance| matches!(instance, Ok(Instance::Instantiate { .. })))
                .count();
        }
    }

    assert!(
        created < usize::from(instances),
        "the guest creates {created} already"
    );
    let created = u8::try_from(created).unwrap_or(instances);
    with_modules(component, EMPTY, instances - created)
}

/// Data segments a module may have for its component to be movable.
const MOST_SEGMENTS: usize = 90_000;
/// Pages of 64 KiB of the memory [`fragmented`] makes: enough for more runs of nonzero bytes than
/// a capture takes on.
const FRAGMENTED_PAGES: usize = 64;

/// A core module: the header, then `sections`.
fn module(sections: &[Vec<u8>]) -> Vec<u8> {
    [EMPTY.to_vec(), sections.concat()].concat()
}

/// A data segment that writes `bytes` at `offset` of the memory when the module is instantiated.
fn segment(offset: usize, bytes: &[u8]) -> Vec<u8> {
    // The offset is an `i32.const`, which is signed: a LEB128 whose last byte has bit 6 set reads
    // as negative, so such a one gets a byte more.
    let mut at = leb(offset);
    if at.last().is_some_and(|last| last & 0x40 != 0) {
        if let Some(last) = at.last_mut() {
            *last |= 0x80;
        }

        at.push(0);
    }

    [
        vec![0, 0x41],
        at,
        vec![0x0b],
        leb(bytes.len()),
        bytes.to_vec(),
    ]
    .concat()
}

/// A module with a memory of `pages`, exported as `m`, and the data segments `data`. Wizer reads
/// a memory only of a module with an export section.
fn with_memory(pages: usize, data: &[Vec<u8>]) -> Vec<u8> {
    let memory = [vec![1, 0], leb(pages)].concat();
    let data = [leb(data.len()), data.concat()].concat();
    module(&[
        section(5, &memory),
        section(7, &[1, 1, b'm', 2, 0]),
        section(11, &data),
    ])
}

/// A module with `count` data segments, each writing one byte, far enough apart that Wizer keeps
/// them apart.
fn segmented(count: usize) -> Vec<u8> {
    let segments: Vec<_> = (0..count).map(|index| segment(index * 8, &[1])).collect();
    with_memory(count * 8 / (64 * 1024) + 1, &segments)
}

/// A module in whose memory every other byte is nonzero.
fn fragmented() -> Vec<u8> {
    let bytes = [1, 0].repeat(FRAGMENTED_PAGES * 32 * 1024);
    with_memory(FRAGMENTED_PAGES, &[segment(0, &bytes)])
}

/// `component` with [`fragmented`] added, and a second module that imports its memory, with the
/// minimum the memory has.
fn with_fragmented_memory_imported(component: &[u8]) -> Vec<u8> {
    let exporter: usize = payloads(component)
        .into_iter()
        .filter_map(|payload| match payload {
            Payload::InstanceSection(reader) => usize::try_from(reader.count()).ok(),
            _ => None,
        })
        .sum();
    let mut appended = with_modules(component, &fragmented(), 1);

    // Imports `m` of `a`, a memory of at least as many pages.
    let import = [vec![1, 1, b'a', 1, b'm', 2, 0], leb(FRAGMENTED_PAGES)].concat();
    appended.extend(section(1, &module(&[section(2, &import)])));
    let index = payloads(&appended)
        .iter()
        .filter(|payload| matches!(payload, Payload::ModuleSection { .. }))
        .count()
        - 1;
    // Instantiated with the exporter's instance as `a`.
    let instance = [
        vec![1, 0],
        leb(index),
        vec![1, 1, b'a', 0x12],
        leb(exporter),
    ]
    .concat();
    appended.extend(section(2, &instance));
    appended
}

/// Loads `component` as the unit of [`STATEFUL`] and counts once.
async fn counting(component: &[u8]) -> (Units, UnitId) {
    let units = start_units();
    let unit = install(&units, STATEFUL, component)
        .await
        .unwrap_or_else(|error| panic!("loading a component: {error}"));
    assert_eq!(ask(&units, STATEFUL, "/").await, "counter=1\n");
    (units, unit)
}

/// Requires that `unit` is not movable for a reason that names `why`, and keeps its count.
async fn assert_not_movable(units: &Units, unit: UnitId, why: &str) {
    let refused = units.capture(unit, PATIENCE).await;
    assert!(
        matches!(&refused, Err(CaptureError::NotMovable(reason)) if reason.contains(why)),
        "{refused:?}"
    );
    assert_eq!(ask(units, STATEFUL, "/").await, "counter=2\n");
}

#[tokio::test]
async fn a_component_with_too_many_data_segments_serves_and_is_not_movable() {
    let component = with_modules(&component(STATEFUL), &segmented(MOST_SEGMENTS + 1), 1);
    let (units, unit) = counting(&component).await;

    assert_not_movable(&units, unit, "data segments").await;
}

#[tokio::test]
async fn a_component_with_as_many_data_segments_as_it_may_is_moved_twice() {
    let component = with_modules(&component(STATEFUL), &segmented(MOST_SEGMENTS), 1);
    let (mut units, mut unit) = counting(&component).await;

    // The second capture is of a restored unit, whose own component has more.
    for count in 2..=3 {
        let snapshot = units.capture(unit, PATIENCE).await.unwrap();
        let to = start_units();
        unit = restored(&to, STATEFUL, &snapshot, &component).await;
        to.resume(unit).await.unwrap();
        units = to;
        assert_eq!(
            ask(&units, STATEFUL, "/").await,
            format!("counter={count}\n")
        );
    }
}

#[tokio::test]
async fn a_fragmented_memory_that_a_second_module_imports_is_refused_and_keeps_the_state() {
    let component = with_fragmented_memory_imported(&component(STATEFUL));
    let (units, unit) = counting(&component).await;

    assert_not_movable(&units, unit, "runs of nonzero bytes").await;
}

#[tokio::test]
async fn a_component_with_a_module_whose_state_wizer_cannot_read_serves_and_is_not_movable() {
    // A module with a memory, and one with a mutable `i32` global starting at 0, neither with an
    // export section, which Wizer adds the accessors for their state to.
    let memory = module(&[section(5, &[1, 0, 1])]);
    let global = module(&[section(6, &[1, 0x7f, 1, 0x41, 0, 0x0b])]);
    for stateful in [memory, global] {
        let component = with_modules(&component(STATEFUL), &stateful, 1);
        let (units, unit) = counting(&component).await;

        assert_not_movable(&units, unit, "no export section").await;
    }
}

#[tokio::test]
async fn a_restored_unit_continues_the_count_and_the_history() {
    let (source, unit) = started(COUNTER).await;
    for count in 1..=3 {
        assert_eq!(
            ask(&source, COUNTER, "/").await,
            format!("counter={count}\n")
        );
    }

    let history = ask(&source, COUNTER, "/history").await;
    let snapshot = source.capture(unit, PATIENCE).await.unwrap();
    assert_eq!(snapshot.kind(), UnitKind::Stateful);
    assert_eq!(
        snapshot.digest(),
        &<[u8; 32]>::from(Sha256::digest(component(COUNTER)))
    );

    let bytes = snapshot.to_bytes();
    let destination = start_units();
    let copy = destination
        .restore(&Snapshot::from_bytes(&bytes).unwrap(), &component(COUNTER))
        .await
        .unwrap();
    assert_eq!(copy.kind(), UnitKind::Stateful);
    // Nothing reaches a restored unit until it is installed.
    let answer = send(&destination, COUNTER, get("/")).await.map(|_| ());
    assert_eq!(answer, Err(UnitError::NotLoaded));
    let copied = copy.id();
    destination.install(COUNTER, copy);
    destination.resume(copied).await.unwrap();

    assert_eq!(ask(&destination, COUNTER, "/").await, "counter=4\n");
    // The history of the source, then the request for the history that asked, and the count.
    assert_eq!(
        ask(&destination, COUNTER, "/history").await,
        format!("{history}/\n/history\n")
    );
}

#[tokio::test]
async fn a_restored_unit_can_be_captured_and_restored_again_twice() {
    let (first, unit) = started(COUNTER).await;
    ask(&first, COUNTER, "/").await;
    ask(&first, COUNTER, "/").await;

    let (second, unit) = moved(&first, COUNTER, unit).await;
    assert_eq!(ask(&second, COUNTER, "/").await, "counter=3\n");

    let (third, _) = moved(&second, COUNTER, unit).await;
    assert_eq!(ask(&third, COUNTER, "/").await, "counter=4\n");
}

#[tokio::test]
async fn a_unit_moved_five_times_keeps_its_state_and_gathers_no_data_segments() {
    let (mut units, mut unit) = started(STATEFUL).await;
    let mut carried = Vec::new();
    for count in 1..=5 {
        assert_eq!(
            ask(&units, STATEFUL, "/").await,
            format!("counter={count}\n")
        );
        let snapshot = units.capture(unit, PATIENCE).await.unwrap();
        carried.push(segments(&snapshot));
        let to = start_units();
        unit = restored(&to, STATEFUL, &snapshot, &component(STATEFUL)).await;
        to.resume(unit).await.unwrap();
        units = to;
    }

    // A unit that was never moved and served as many requests.
    let (loaded, never) = started(STATEFUL).await;
    for _ in 1..=5 {
        ask(&loaded, STATEFUL, "/").await;
    }

    let never_moved = segments(&loaded.capture(never, PATIENCE).await.unwrap());
    // Every snapshot is a rewrite of the deployed component: the passive segments are those the
    // deployed component's became, and the others are the memory's, which move after move are no
    // more than a loaded unit's.
    assert!(never_moved.passive > 0, "{never_moved:?}");
    assert!(
        carried.iter().all(|one| one.passive == never_moved.passive),
        "{carried:?}, never moved: {never_moved:?}"
    );
    assert!(
        carried.iter().all(|one| one.total <= never_moved.total),
        "{carried:?}, never moved: {never_moved:?}"
    );
}

#[tokio::test]
async fn a_component_that_uses_every_instance_it_may_is_movable() {
    let component = with_instances(&component(STATEFUL), INSTANCES);
    let units = start_units();
    let unit = install(&units, STATEFUL, &component).await.unwrap();
    assert_eq!(ask(&units, STATEFUL, "/").await, "counter=1\n");

    let snapshot = units.capture(unit, PATIENCE).await.unwrap();
    let to = start_units();
    let copied = restored(&to, STATEFUL, &snapshot, &component).await;
    to.resume(copied).await.unwrap();

    assert_eq!(ask(&to, STATEFUL, "/").await, "counter=2\n");
}

#[tokio::test]
async fn a_snapshot_whose_component_does_not_fit_its_kind_is_refused() {
    let (units, unit) = started(HELLO).await;
    // A stateless unit's snapshot ends with its kind and a component length of zero.
    let bytes = units.capture(unit, PATIENCE).await.unwrap().to_bytes();
    let length = bytes.len() - 8;

    let mut stateless = bytes.clone();
    // It is refused on the length it claims, before the component is read.
    stateless[length..].copy_from_slice(&1_u64.to_be_bytes());
    assert_eq!(
        Snapshot::from_bytes(&stateless).unwrap_err(),
        SnapshotError::StatelessWithComponent
    );

    let mut stateful = bytes;
    stateful[length - 1] = 1;
    assert_eq!(
        Snapshot::from_bytes(&stateful).unwrap_err(),
        SnapshotError::StatefulWithoutComponent
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn capture_waits_for_a_request_in_flight_and_the_freeze_holds_requests_until_resume() {
    let (units, unit) = started(COUNTER).await;
    let units = Arc::new(units);
    let slow = tokio::spawn({
        let units = Arc::clone(&units);
        async move { ask(&units, COUNTER, "/slow?ms=600").await }
    });
    tokio::time::sleep(Duration::from_millis(150)).await;

    let capturing = Instant::now();
    let capture = tokio::spawn({
        let units = Arc::clone(&units);
        async move { units.capture(unit, PATIENCE).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let waiting = tokio::spawn({
        let units = Arc::clone(&units);
        async move { ask(&units, COUNTER, "/").await }
    });

    assert_eq!(slow.await.unwrap(), "counter=1\n");
    let snapshot = capture.await.unwrap().unwrap();
    let waited = capturing.elapsed();
    assert!(
        waited > Duration::from_millis(300),
        "captured after {waited:?}"
    );

    // The request that came during the freeze waits for the resume, and the same unit answers it.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished());
    units.resume(unit).await.unwrap();
    assert_eq!(waiting.await.unwrap(), "counter=2\n");

    // The snapshot was taken after the slow request counted and before the other one did.
    let copy = start_units();
    let copied = restored(&copy, COUNTER, &snapshot, &component(COUNTER)).await;
    copy.resume(copied).await.unwrap();
    assert_eq!(ask(&copy, COUNTER, "/").await, "counter=2\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn unloading_a_frozen_unit_fails_the_requests_waiting_for_it() {
    let (units, unit) = started(COUNTER).await;
    let units = Arc::new(units);
    units.capture(unit, PATIENCE).await.unwrap();
    let waiting = tokio::spawn({
        let units = Arc::clone(&units);
        async move { units.admit(COUNTER, Queue::Wait).await.map(|_| ()) }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!waiting.is_finished());

    units.unload(unit);

    assert_eq!(waiting.await.unwrap(), Err(UnitError::Gone));
}

#[tokio::test(flavor = "multi_thread")]
async fn capture_waits_for_work_that_outlives_its_caller_or_its_answer() {
    let (units, unit) = started(STATEFUL).await;
    // The caller gives up after 100 ms, while the guest takes 600 ms to count.
    let call = send(&units, STATEFUL, get("/late?ms=600"));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), call)
            .await
            .is_err()
    );
    // The answer and its body come at once; the count changes 600 ms later.
    assert_eq!(ask(&units, STATEFUL, "/after?ms=600").await, "answered\n");

    let capturing = Instant::now();
    let (copy, _) = moved(&units, STATEFUL, unit).await;
    let waited = capturing.elapsed();
    assert!(
        waited > Duration::from_millis(300),
        "captured after {waited:?}"
    );
    assert_eq!(ask(&copy, STATEFUL, "/peek").await, "counter=2\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn work_after_an_answer_that_outlasts_the_patience_makes_the_capture_busy() {
    let (units, unit) = started(STATEFUL).await;
    assert_eq!(ask(&units, STATEFUL, "/after?ms=1000").await, "answered\n");

    let refused = units.capture(unit, Duration::from_millis(200)).await;
    assert_eq!(refused.unwrap_err(), CaptureError::Busy);

    // The unit serves on, and the work finishes with the state it had.
    assert_eq!(ask(&units, STATEFUL, "/peek").await, "counter=0\n");
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(ask(&units, STATEFUL, "/peek").await, "counter=1\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_unit_that_cannot_start_again_fails_a_capture_waiting_for_it_and_later_ones() {
    // A snapshot of the stateful guest whose header names the stateless demo app as the deployed
    // component. It restores and serves, but cannot restart: the deployed component is not
    // stateful.
    let (source, unit) = started(STATEFUL).await;
    let mut bytes = source.capture(unit, PATIENCE).await.unwrap().to_bytes();
    let hello: [u8; 32] = Sha256::digest(component(HELLO)).into();
    bytes[12..44].copy_from_slice(&hello);
    let snapshot = Snapshot::from_bytes(&bytes).unwrap();
    let units = Arc::new(start_units());
    let unit = restored(&units, STATEFUL, &snapshot, &component(HELLO)).await;
    units.resume(unit).await.unwrap();

    // The capture waits for the request, which traps the instance; the restart then compiles the
    // deployed component and fails, which answers the capture.
    let trapping = tokio::spawn({
        let units = Arc::clone(&units);
        async move {
            send(&units, STATEFUL, get("/trap?ms=300"))
                .await
                .map(|_| ())
        }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let capturing = Instant::now();
    let waiting = units.capture(unit, PATIENCE).await;
    let waited = capturing.elapsed();
    assert!(
        matches!(waiting, Err(CaptureError::Host(_))),
        "{waiting:?} after {waited:?}"
    );
    assert!(matches!(
        trapping.await.unwrap(),
        Err(UnitError::Trapped(_))
    ));

    let later = units.capture(unit, PATIENCE).await;
    assert!(matches!(later, Err(CaptureError::Host(_))), "{later:?}");
    let resumed = tokio::time::timeout(Duration::from_secs(1), units.resume(unit)).await;
    assert_eq!(resumed.unwrap(), Ok(()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_outlasts_the_patience_makes_the_capture_busy_and_the_unit_serves_again() {
    let (units, unit) = started(COUNTER).await;
    let units = Arc::new(units);
    let slow = tokio::spawn({
        let units = Arc::clone(&units);
        async move { ask(&units, COUNTER, "/slow?ms=1500").await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    let refused = units.capture(unit, Duration::from_millis(200)).await;
    assert_eq!(refused.unwrap_err(), CaptureError::Busy);

    let answering = Instant::now();
    assert_eq!(ask(&units, COUNTER, "/").await, "counter=1\n");
    let answered = answering.elapsed();
    assert!(
        answered < Duration::from_millis(500),
        "answered after {answered:?}"
    );
    assert_eq!(slow.await.unwrap(), "counter=2\n");
}

#[tokio::test]
async fn a_guest_that_holds_a_handle_is_refused_and_keeps_working() {
    let (units, unit) = started(STATEFUL).await;
    assert_eq!(ask(&units, STATEFUL, "/").await, "counter=1\n");
    // Before it holds a handle, the guest is captured, and let go again.
    units.capture(unit, PATIENCE).await.unwrap();
    units.resume(unit).await.unwrap();

    assert_eq!(ask(&units, STATEFUL, "/pin").await, "pinned\n");
    let refused = units.capture(unit, PATIENCE).await;
    assert_eq!(refused.unwrap_err(), CaptureError::HoldsHandles);

    assert_eq!(ask(&units, STATEFUL, "/usepin").await, "pinned, 1 value\n");
    assert_eq!(ask(&units, STATEFUL, "/").await, "counter=2\n");
}

#[tokio::test]
async fn a_guest_with_no_room_to_grow_is_refused_and_keeps_its_count() {
    let (units, unit) = started(STATEFUL).await;
    assert_eq!(ask(&units, STATEFUL, "/").await, "counter=1\n");
    fill(&units, STATEFUL, CAP_PAGES - 1).await;

    let refused = units.capture(unit, PATIENCE).await;
    assert_eq!(refused.unwrap_err(), CaptureError::Full);

    assert_eq!(ask(&units, STATEFUL, "/peek").await, "counter=1\n");
    assert_eq!(ask(&units, STATEFUL, "/").await, "counter=2\n");
}

#[tokio::test]
async fn a_guest_whose_memory_is_at_its_declared_maximum_is_refused_and_keeps_its_count() {
    let (units, unit) = started(BOUNDED).await;
    assert_eq!(ask(&units, BOUNDED, "/").await, "counter=1\n");
    // With room under its maximum it is captured.
    units.capture(unit, PATIENCE).await.unwrap();
    units.resume(unit).await.unwrap();

    fill(&units, BOUNDED, BOUNDED_PAGES - 1).await;
    let refused = units.capture(unit, PATIENCE).await;
    assert_eq!(refused.unwrap_err(), CaptureError::Full);

    assert_eq!(ask(&units, BOUNDED, "/peek").await, "counter=1\n");
    assert_eq!(ask(&units, BOUNDED, "/").await, "counter=2\n");
}

#[tokio::test]
async fn a_snapshot_is_refused_for_another_component_or_another_wasmtime() {
    let (source, unit) = started(COUNTER).await;
    let snapshot = source.capture(unit, PATIENCE).await.unwrap();
    let destination = start_units();

    let other = destination.restore(&snapshot, &component(STATEFUL)).await;
    assert_eq!(other.unwrap_err(), RestoreError::WrongComponent);

    let mut bytes = snapshot.to_bytes();
    // Another Wasmtime's snapshot: the version in the header has its first digit changed.
    let version = snapshot.wasmtime().as_bytes();
    let at = bytes
        .windows(version.len())
        .position(|window| window == version)
        .unwrap();
    bytes[at] = b'9';
    let other = Snapshot::from_bytes(&bytes).unwrap();
    assert_ne!(other.wasmtime(), snapshot.wasmtime());
    let wrong = destination.restore(&other, &component(COUNTER)).await;
    assert_eq!(
        wrong.unwrap_err(),
        RestoreError::WrongWasmtime {
            captured: other.wasmtime().to_owned()
        }
    );

    // The same snapshot restores twice, as two units of their own.
    let once = destination
        .restore(&snapshot, &component(COUNTER))
        .await
        .unwrap();
    let twice = destination
        .restore(&snapshot, &component(COUNTER))
        .await
        .unwrap();
    assert_ne!(once.id(), twice.id());
}

#[tokio::test]
async fn damaged_snapshot_bytes_are_refused() {
    let (source, unit) = started(COUNTER).await;
    let bytes = source.capture(unit, PATIENCE).await.unwrap().to_bytes();

    for length in [0, 7, 30, 60, bytes.len() - 1] {
        let truncated = Snapshot::from_bytes(&bytes[..length]);
        assert_eq!(truncated.unwrap_err(), SnapshotError::Truncated, "{length}");
    }

    let mut wrong_magic = bytes.clone();
    wrong_magic[0] ^= 0xff;
    assert_eq!(
        Snapshot::from_bytes(&wrong_magic).unwrap_err(),
        SnapshotError::BadMagic
    );

    let mut wrong_format = bytes.clone();
    wrong_format[8..12].copy_from_slice(&9_u32.to_be_bytes());
    assert_eq!(
        Snapshot::from_bytes(&wrong_format).unwrap_err(),
        SnapshotError::BadFormat { found: 9 }
    );

    let mut trailing = bytes;
    trailing.push(0);
    assert_eq!(
        Snapshot::from_bytes(&trailing).unwrap_err(),
        SnapshotError::Trailing
    );
}

#[tokio::test]
async fn a_stateless_unit_is_captured_as_a_header_and_restored_frozen() {
    let (units, unit) = started(HELLO).await;
    let snapshot = units.capture(unit, PATIENCE).await.unwrap();
    assert_eq!(snapshot.kind(), UnitKind::Stateless);
    let bytes = snapshot.to_bytes();
    assert!(bytes.len() < 128, "{} bytes", bytes.len());

    let destination = start_units();
    let copy = destination
        .restore(&Snapshot::from_bytes(&bytes).unwrap(), &component(HELLO))
        .await
        .unwrap();
    assert_eq!(copy.kind(), UnitKind::Stateless);
    let copied = copy.id();
    destination.install(HELLO, copy);
    let frozen = tokio::time::timeout(
        Duration::from_millis(300),
        destination.admit(HELLO, Queue::Wait),
    )
    .await;
    assert!(
        frozen.is_err(),
        "a restored unit served before it was resumed"
    );

    destination.resume(copied).await.unwrap();
    assert_eq!(ask(&destination, HELLO, "/").await, "hello from big iron\n");

    // The source was frozen by the capture and serves again once resumed.
    units.resume(unit).await.unwrap();
    assert_eq!(ask(&units, HELLO, "/").await, "hello from big iron\n");
}

#[tokio::test]
async fn a_unit_that_is_not_installed_is_not_captured_or_resumed() {
    let units = start_units();
    let unit = units.load(&component(HELLO)).await.unwrap();
    let captured = units.capture(unit.id(), PATIENCE).await;
    assert_eq!(captured.unwrap_err(), CaptureError::NotLoaded);
    assert_eq!(units.resume(unit.id()).await, Err(UnitError::NotLoaded));
}
