//! Moving a unit: [`Units::capture`] freezes a unit and turns it into a [`Snapshot`], which is
//! bytes, and [`Units::restore`] starts a unit from one, in this process or another, on this CPU
//! type or another. [`Units::resume`] lets a frozen unit serve again.
//!
//! A unit is frozen by taking every one of its turns: the requests that have a turn finish, and
//! [`Units::admit`] waits behind the freeze, which is why waiting requests keep their
//! [`ADMIT_LIMIT`](crate::ADMIT_LIMIT) and fail with [`UnitError::Gone`] when the unit is
//! unloaded. A stateless unit has no state, so its snapshot is the header alone. A stateful unit's
//! snapshot holds a new component with the memory and mutable globals of its instance baked in as
//! data, made by Wizer. A restored unit runs that component, instrumented again, and can be captured
//! again. Every capture rewrites the component the unit was deployed from, never an earlier
//! snapshot: a rewrite keeps the data segments of its input and adds more, and a module may hold
//! only so many, so rewriting snapshots would in time make a unit that moved often unloadable.
//!
//! What a snapshot cannot hold is a handle to something of the host: a resource, a stream, a
//! future or a waitable set. A guest that keeps one in a static would trap using it after a
//! restore. The host's tables have an entry for each such handle, so a capture finds them there
//! and refuses (see [`Handles`]).

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::time::Instant;
use wasmparser::{Parser, Payload};
use wasmtime::Store;
use wasmtime::component::Instance;
use wasmtime_wizer::{WasmtimeWizerComponent, Wizer};

use crate::limits::UNIT_CALL_BYTES;
use crate::runs::{BoundedReads, MAX_RUNS};
use crate::{Kind, STATEFUL_MEMORY, Unit, UnitError, UnitId, UnitKind, UnitState, Units};

/// What every snapshot starts with.
const MAGIC: [u8; 8] = *b"BIGIRSNP";
/// The layout of the bytes after the magic. A snapshot of another version is refused.
const FORMAT: u32 = 1;
/// The Wasmtime this crate is built with, which the workspace manifest pins exactly. Compiled code
/// and the component model's rules are only as stable as Wasmtime's version, so a snapshot is
/// restored only by the same one. Moving to another Wasmtime means changing this with the pin; a
/// test fails until both agree.
const WASMTIME_VERSION: &str = "51.0.1";

/// Bytes in one WebAssembly page.
const PAGE: usize = 64 * 1024;
/// How many times Wizer calls the accessor of each memory in one capture, at most.
///
/// In 51.0.1 it is twice (`snapshot_memories` in `snapshot.rs`): once to find the runs of nonzero
/// bytes and, when the module has any, once more to copy them. Each call grows the memory by one
/// page of its own size, which is 64 KiB, or 8 bytes for a memory of one-byte pages
/// (`component/instrument.rs`), and traps if the growth fails; the adapter then panics
/// (`component/wasmtime.rs`). So this is exactly what a capture takes, with nothing to spare: a
/// later Wizer that reads a memory once more has to raise it.
const ACCESSOR_CALLS: usize = 2;

/// Data segments a module of a deployed component may have for its unit to be movable.
///
/// Wizer 51.0.1 keeps every segment of the module it rewrites, those that fill memory as empty
/// ones, and appends up to 10,000 for the memory as it is (`MAX_DATA_SEGMENTS` in `snapshot.rs`).
/// wasmparser 0.263.0 reads no module with more than 100,000 (`MAX_WASM_DATA_SEGMENTS` in
/// `limits.rs`), so a module past this could be captured into bytes no machine will restore.
const MOVABLE_DATA_SEGMENTS: u32 = 90_000;

/// Whether Wizer can capture `component` into something that can be restored, or why not.
pub(crate) fn rewritable(component: &[u8]) -> Result<(), String> {
    for payload in Parser::new(0).parse_all(component) {
        match payload.map_err(|error| error.to_string())? {
            Payload::DataSection(segments) if segments.count() > MOVABLE_DATA_SEGMENTS => {
                return Err(format!(
                    "a module of it has {} data segments, more than the {MOVABLE_DATA_SEGMENTS} \
                     a snapshot of it could be restored with",
                    segments.count()
                ));
            }

            Payload::ModuleSection {
                unchecked_range: range,
                ..
            } => {
                let module = usize::try_from(range.start)
                    .ok()
                    .zip(usize::try_from(range.end).ok())
                    .and_then(|(start, end)| component.get(start..end))
                    .ok_or("a module of it ends after the component")?;
                state_readable(module)?;
            }

            _ => {}
        }
    }

    Ok(())
}

/// Whether Wizer can read the state of the core module `module`, or why not.
///
/// Wizer 51.0.1 reads a module's memories and mutable globals through exports it adds to the
/// module's export section, and adds none to a module that has no such section
/// (`instrument.rs`). Capturing a module that has state and no export section then fails an
/// assertion (`rewrite.rs`), which kills the instance.
fn state_readable(module: &[u8]) -> Result<(), String> {
    let mut state = false;
    for payload in Parser::new(0).parse_all(module) {
        match payload.map_err(|error| error.to_string())? {
            Payload::MemorySection(memories) => state |= memories.count() > 0,
            Payload::GlobalSection(globals) => {
                for global in globals {
                    state |= global.map_err(|error| error.to_string())?.ty.mutable;
                }
            }

            Payload::ExportSection(_) => return Ok(()),
            _ => {}
        }
    }

    if state {
        return Err(
            "a module of it has a memory or a mutable global and no export section, which Wizer \
             cannot read the state of"
                .to_owned(),
        );
    }

    Ok(())
}

/// Why a snapshot could not be read from bytes.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SnapshotError {
    /// The bytes do not start with the snapshot magic.
    #[error("not a snapshot: the bytes do not start with the snapshot magic")]
    BadMagic,
    /// The bytes are a snapshot of a layout this machine does not read.
    #[error("the snapshot has format version {found}, which this machine does not read")]
    BadFormat { found: u32 },
    /// The bytes end before the snapshot does.
    #[error("the snapshot is truncated")]
    Truncated,
    /// The bytes go on after the end of the snapshot.
    #[error("the snapshot is followed by bytes that are not part of it")]
    Trailing,
    /// The snapshot names a kind of unit that does not exist.
    #[error("the snapshot names an unknown kind of unit: {0}")]
    BadKind(u8),
    /// The Wasmtime version in the header is not text.
    #[error("the snapshot's Wasmtime version is not text")]
    BadVersion,
    /// The snapshot is of a stateless unit and carries a component, which it has no use for.
    #[error("the snapshot of a stateless unit carries a component")]
    StatelessWithComponent,
    /// The snapshot is of a stateful unit and carries no component to restore it from.
    #[error("the snapshot of a stateful unit carries no component")]
    StatefulWithoutComponent,
}

/// Why a unit could not be captured.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CaptureError {
    /// The patience ran out while a request or a guest task was still in flight, or another
    /// capture was still running.
    #[error("the unit or the machine was still busy when the patience ran out")]
    Busy,
    /// The unit is frozen already, by an earlier capture or a restore. It stays frozen.
    #[error("the unit is already frozen")]
    Frozen,
    /// The guest holds a handle to a resource of the host, a stream, a future or a waitable set,
    /// which a snapshot cannot carry.
    #[error(
        "the guest holds a handle to a resource of the host, a stream, a future or a waitable \
         set, which a snapshot cannot carry"
    )]
    HoldsHandles,
    /// A memory of the guest has no room to grow by what capturing it takes.
    #[error("a memory of the guest has no room for what capturing it takes")]
    Full,
    /// The unit cannot be captured at all, for the reason given.
    #[error("the unit cannot be captured: {0}")]
    NotMovable(String),
    /// The unit is not installed, or it left while it was captured.
    #[error("the unit is not installed")]
    NotLoaded,
    /// The host failed, or the guest died while it was captured.
    #[error("capturing the unit failed: {0}")]
    Host(String),
}

/// Why a unit could not be restored from a snapshot.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RestoreError {
    /// The snapshot is of another component than the one given.
    #[error("the snapshot is of another component")]
    WrongComponent,
    /// The snapshot was captured by another Wasmtime than this machine's.
    #[error(
        "the snapshot was captured by Wasmtime {captured}, and this machine runs {WASMTIME_VERSION}"
    )]
    WrongWasmtime { captured: String },
    /// The unit could not be started.
    #[error(transparent)]
    Unit(#[from] UnitError),
}

/// A unit's state as bytes: which component it is of, which Wasmtime captured it, and, for a
/// stateful unit, a component with the state of its instance baked in. Opaque; [`to_bytes`] and
/// [`from_bytes`] move it between machines.
///
/// [`to_bytes`]: Snapshot::to_bytes
/// [`from_bytes`]: Snapshot::from_bytes
#[derive(Clone)]
pub struct Snapshot {
    digest: [u8; 32],
    wasmtime: String,
    kind: UnitKind,
    /// Empty for a stateless unit.
    component: Arc<[u8]>,
}

impl fmt::Debug for Snapshot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Snapshot")
            .field("kind", &self.kind)
            .field("wasmtime", &self.wasmtime)
            .field("component_bytes", &self.component.len())
            .finish_non_exhaustive()
    }
}

impl Snapshot {
    /// The SHA-256 digest of the component the unit was deployed from.
    pub fn digest(&self) -> &[u8; 32] {
        &self.digest
    }

    /// The version of the Wasmtime that captured the snapshot.
    pub fn wasmtime(&self) -> &str {
        &self.wasmtime
    }

    /// The kind of unit the snapshot is of.
    pub fn kind(&self) -> UnitKind {
        self.kind
    }

    /// The snapshot as bytes: a header of the magic, the format version, the deployed component's
    /// digest, the Wasmtime version and the kind, then the snapshot component's bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.component.len() + 64);
        bytes.extend_from_slice(&MAGIC);
        bytes.extend_from_slice(&FORMAT.to_be_bytes());
        bytes.extend_from_slice(&self.digest);
        // A version string is a few bytes; the cast saturates rather than wraps.
        let version_len = u16::try_from(self.wasmtime.len()).unwrap_or(u16::MAX);
        bytes.extend_from_slice(&version_len.to_be_bytes());
        bytes.extend_from_slice(self.wasmtime.as_bytes());
        bytes.push(match self.kind {
            UnitKind::Stateless => 0,
            UnitKind::Stateful => 1,
        });
        let component_len = u64::try_from(self.component.len()).unwrap_or(u64::MAX);
        bytes.extend_from_slice(&component_len.to_be_bytes());
        bytes.extend_from_slice(&self.component);
        bytes
    }

    /// Reads a snapshot from the bytes [`Snapshot::to_bytes`] made.
    ///
    /// # Errors
    ///
    /// Returns a [`SnapshotError`] if the bytes do not start with the magic, are of another format
    /// version, end early, go on after the end or name something that does not exist.
    pub fn from_bytes(bytes: &[u8]) -> Result<Snapshot, SnapshotError> {
        let mut input = bytes;
        if take_array::<8>(&mut input)? != MAGIC {
            return Err(SnapshotError::BadMagic);
        }

        let format = u32::from_be_bytes(take_array(&mut input)?);
        if format != FORMAT {
            return Err(SnapshotError::BadFormat { found: format });
        }

        let digest = take_array(&mut input)?;
        let version_len = usize::from(u16::from_be_bytes(take_array(&mut input)?));
        let wasmtime = std::str::from_utf8(take(&mut input, version_len)?)
            .map_err(|_| SnapshotError::BadVersion)?;
        let kind = match take_array::<1>(&mut input)?[0] {
            0 => UnitKind::Stateless,
            1 => UnitKind::Stateful,
            other => return Err(SnapshotError::BadKind(other)),
        };
        let component_len = u64::from_be_bytes(take_array(&mut input)?);
        let component_len = usize::try_from(component_len).map_err(|_| SnapshotError::Truncated)?;
        match (kind, component_len) {
            (UnitKind::Stateless, 1..) => return Err(SnapshotError::StatelessWithComponent),
            (UnitKind::Stateful, 0) => return Err(SnapshotError::StatefulWithoutComponent),
            _ => {}
        }

        let component = take(&mut input, component_len)?;
        if !input.is_empty() {
            return Err(SnapshotError::Trailing);
        }

        Ok(Snapshot {
            digest,
            wasmtime: wasmtime.to_owned(),
            kind,
            component: Arc::from(component),
        })
    }
}

/// Splits the first `len` bytes off `input`.
fn take<'a>(input: &mut &'a [u8], len: usize) -> Result<&'a [u8], SnapshotError> {
    let (head, tail) = input
        .split_at_checked(len)
        .ok_or(SnapshotError::Truncated)?;
    *input = tail;
    Ok(head)
}

/// Splits the first `N` bytes off `input`.
fn take_array<const N: usize>(input: &mut &[u8]) -> Result<[u8; N], SnapshotError> {
    let (head, tail) = input
        .split_first_chunk::<N>()
        .ok_or(SnapshotError::Truncated)?;
    *input = tail;
    Ok(*head)
}

impl Units {
    /// Freezes `unit`, which must be installed, and captures it. The requests that have a turn finish,
    /// [`Units::admit`] waits, and once nothing is in flight, that is, the guest's work on every
    /// request has ended, including what a guest does after it has answered, and its store has no
    /// guest task left, the unit is checked and captured.
    ///
    /// `patience` counts from this call and bounds all the waiting together: for another capture
    /// of this unit, for the requests in flight, for another capture on this machine (capturing
    /// takes the host many times the memory it reads, so one runs at a time), for the unit to
    /// take the order, which it does not while it restarts, and for the store to be idle. A
    /// capture that gives up lets another capture on this machine run at once. The capture
    /// itself takes what it takes.
    ///
    /// The unit stays frozen when this succeeds: [`Units::resume`] lets it serve again, and
    /// [`Units::unload`] fails the requests that wait. Any failure, and dropping this future,
    /// leaves the unit as it was: serving, with its state intact, or frozen if it was frozen
    /// already. A capture the unit has taken when the future is dropped still runs to its end,
    /// and a stateful unit answers again after it; one it has not taken never runs.
    ///
    /// A stateful unit is captured only if it is movable (Wizer accepted its component, can read
    /// the state of each of its modules, and its memory is not in too many small pieces), its
    /// guest holds no handle to a resource of the host, a stream, a future or a waitable set, and
    /// every memory has room for what capturing it takes: Wizer reads each memory twice, each
    /// read grows it by a page, and a growth that fails kills the instance. So each memory needs
    /// room for two pages, within its own maximum and, all together, within the unit's limit. The pages stay: every capture of an instance
    /// that goes on serving leaves each of its memories two pages larger. A snapshot does not
    /// carry them.
    ///
    /// # Errors
    ///
    /// Returns [`CaptureError::NotLoaded`] if `unit` is not installed or leaves while this
    /// waits, [`CaptureError::Frozen`] if the unit is frozen already,
    /// [`CaptureError::Busy`] if a wait outlasts `patience`, [`CaptureError::NotMovable`],
    /// [`CaptureError::HoldsHandles`] or [`CaptureError::Full`] if a check refuses, and
    /// [`CaptureError::Host`] if the capture itself fails or the unit could not start again after
    /// a restart; if the capture takes the instance down, the unit's supervisor starts a fresh
    /// one.
    pub async fn capture(
        &self,
        unit: UnitId,
        patience: Duration,
    ) -> Result<Snapshot, CaptureError> {
        let deadline = Instant::now() + patience;
        let loaded = self.find_unit(unit).ok_or(CaptureError::NotLoaded)?;
        let mut frozen = loaded.within(deadline, loaded.frozen.lock()).await?;
        if frozen.is_some() {
            return Err(CaptureError::Frozen);
        }

        // The turns are this future's until the capture has succeeded, so that an error or a
        // caller that gives up hands them back.
        let (turns, count) = loaded.kind.turns();
        let every_turn = loaded
            .within(deadline, Arc::clone(turns).acquire_many_owned(count))
            .await?
            .map_err(|error| CaptureError::Host(error.to_string()))?;
        let component = match &loaded.kind {
            Kind::Stateless(_) => Vec::new(),
            Kind::Stateful(unit) => {
                let alone = loaded
                    .within(deadline, Arc::clone(&self.capturing).acquire_owned())
                    .await?
                    .map_err(|error| CaptureError::Host(error.to_string()))?;
                unit.capture(deadline, alone).await?
            }
        };
        *frozen = Some(every_turn);

        Ok(Snapshot {
            digest: loaded.digest,
            wasmtime: WASMTIME_VERSION.to_owned(),
            kind: loaded.kind.unit_kind(),
            component: component.into(),
        })
    }

    /// Lets `unit`, frozen, serve again: the requests that wait for a turn get one, and then the
    /// calls that waited out the freeze take a turn that is free, if one is. Does nothing for a
    /// unit that is not frozen.
    ///
    /// # Errors
    ///
    /// Returns [`UnitError::NotLoaded`] if `unit` is not installed.
    pub async fn resume(&self, unit: UnitId) -> Result<(), UnitError> {
        let loaded = self.find_unit(unit).ok_or(UnitError::NotLoaded)?;
        *loaded.frozen.lock().await = None;
        loaded.thaw.notify_waiters();
        Ok(())
    }

    /// Starts a unit from `snapshot`, which nothing can reach until [`Units::install`] puts it
    /// under an app's name. `component` is the component the unit was deployed from. The unit
    /// starts frozen, so [`Units::admit`] waits until [`Units::resume`].
    ///
    /// A stateful unit starts from the snapshot's component, instrumented again so that it can
    /// be captured again; if Wizer refuses that, the unit still starts, not movable. When it
    /// traps, runs out of memory or gets stuck, it starts fresh from the deployed component, not
    /// from the snapshot, so the deployed component is compiled only then. Restores are rarely
    /// restarted, and compiling it now would double the time a move takes.
    ///
    /// # Errors
    ///
    /// Returns [`RestoreError::WrongComponent`] if the snapshot is of another component, or of
    /// another kind of unit than `component` makes, [`RestoreError::WrongWasmtime`] if another
    /// Wasmtime captured it, and [`RestoreError::Unit`] if the unit cannot be started.
    pub async fn restore(
        &self,
        snapshot: &Snapshot,
        component: &[u8],
    ) -> Result<Unit, RestoreError> {
        // This establishes which deployment the snapshot says it is of, not that its component was
        // made from that deployment: the header is the sender's word. The code is trusted because
        // only the machine the app is placed on can send a snapshot, and that machine already
        // runs the app and answers for it.
        let digest: [u8; 32] = Sha256::digest(component).into();
        if digest != snapshot.digest {
            return Err(RestoreError::WrongComponent);
        }

        if snapshot.wasmtime != WASMTIME_VERSION {
            return Err(RestoreError::WrongWasmtime {
                captured: snapshot.wasmtime.clone(),
            });
        }

        let deployed: Arc<[u8]> = Arc::from(component);
        let compiling = match snapshot.kind {
            UnitKind::Stateless => &deployed,
            UnitKind::Stateful => &snapshot.component,
        };
        // The next capture rewrites the deployed component, not this snapshot of it. The two
        // differ only in the data and the initial values of their modules, so the instance that
        // runs has the accessors Wizer expects of the deployed component.
        let compiled =
            crate::compile_blocking(&self.engine, &self.linker, compiling, &deployed).await?;
        if compiled.kind() != snapshot.kind {
            return Err(RestoreError::WrongComponent);
        }

        Ok(self.start_unit(digest, deployed, compiled, true).await?)
    }
}

/// How many entries the host's two tables of one store hold for its guest.
///
/// A capture requires the counts of the idle store to be those of the instance that had just
/// started: what a request brings into the tables is gone once the request has ended, so what is
/// left over is what the guest holds on to. Handles to resources a guest defines itself, which
/// one of the components it is made of can keep of another, live in the instance's own tables.
/// The host cannot count them, and a capture does not see them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Handles {
    /// Resources of the host: requests, responses, header maps and the like.
    resources: usize,
    /// Streams, futures, waitable sets and tasks, which Wasmtime keeps for the component model's
    /// concurrency.
    concurrent: usize,
}

impl Handles {
    pub(crate) fn held(store: &mut Store<UnitState>) -> Handles {
        Handles {
            resources: store.data().table.len(),
            // `None` only without concurrency support, which this engine has.
            concurrent: store
                .concurrent_resource_table()
                .map_or(0, |table| table.len()),
        }
    }
}

/// Checks that an instance can be captured and captures it: the component Wizer makes, with the
/// state of the instance baked in. Nothing is touched until every check has passed, in this order:
/// the unit is movable, the guest holds no handle to something of the host (the host's tables
/// hold what they held when the instance started, `handles`), and every memory can grow by what
/// the capture takes.
///
/// The store must be idle: Wizer reads the state through calls into the guest, which would run
/// any guest task left in it, so a capture beside one could miss its change or tear it. The
/// driver calls this only once Wasmtime reports no guest task left. `movable` holds the component
/// the capture rewrites, or why the instance cannot be captured.
pub(crate) async fn capture_instance(
    store: &mut Store<UnitState>,
    instance: Instance,
    movable: &Result<Arc<[u8]>, String>,
    handles: Handles,
) -> Result<Vec<u8>, CaptureError> {
    let basis = movable
        .as_ref()
        .map_err(|reason| CaptureError::NotMovable(reason.clone()))?;
    if Handles::held(store) != handles {
        return Err(CaptureError::HoldsHandles);
    }

    if !store.data().limits.can_grow_each(ACCESSOR_CALLS * PAGE) {
        return Err(CaptureError::Full);
    }

    // Instrumenting is deterministic, so this context names the accessors of the component the
    // instance runs; it borrows the bytes, which is why it is made again rather than kept.
    let wizer = Wizer::new();
    let (context, _) = wizer
        .instrument_component(basis)
        .map_err(|error| CaptureError::Host(format!("{error:#}")))?;
    // Wizer reads each memory whole, as the result of one call into the guest.
    store.set_hostcall_fuel(STATEFUL_MEMORY);
    let mut reads = BoundedReads::new(WasmtimeWizerComponent {
        store: &mut *store,
        instance,
    });
    let snapshot = wizer.snapshot_component(&context, &mut reads).await;
    let refused = reads.refused();
    store.set_hostcall_fuel(UNIT_CALL_BYTES);
    let component = snapshot.map_err(|error| CaptureError::Host(format!("{error:#}")))?;
    if refused {
        return Err(CaptureError::NotMovable(format!(
            "its memory holds more than {MAX_RUNS} separate runs of nonzero bytes, which would \
             take too much of the machine's memory to capture"
        )));
    }

    Ok(component)
}

#[cfg(test)]
mod tests {
    use super::WASMTIME_VERSION;

    #[test]
    fn the_wasmtime_version_is_the_one_the_workspace_pins() {
        let manifest = include_str!("../../../Cargo.toml");
        assert!(manifest.contains(&format!("wasmtime = {{ version = \"={WASMTIME_VERSION}\"")));
    }
}
