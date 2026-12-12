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
//! What a snapshot cannot hold is a handle to a resource of the host: a guest that keeps one in a
//! static would trap using it after a restore. The host's resource table has an entry for each
//! such handle, so a capture finds them there and refuses.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::time::Instant;
use wasmtime::Store;
use wasmtime::component::Instance;
use wasmtime_wizer::{WasmtimeWizerComponent, Wizer};

use crate::limits::UNIT_CALL_BYTES;
use crate::runs::{BoundedReads, MAX_RUNS};
use crate::{Compiled, Kind, STATEFUL_MEMORY, UnitError, UnitKind, UnitState, Units};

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
    /// The guest holds a handle to a resource of the host, which a snapshot cannot carry.
    #[error("the guest holds a handle to a resource of the host, which a snapshot cannot carry")]
    HoldsHandles,
    /// A memory of the guest has no room to grow by what capturing it takes.
    #[error("a memory of the guest has no room for what capturing it takes")]
    Full,
    /// The unit cannot be captured at all, for the reason given.
    #[error("the unit cannot be captured: {0}")]
    NotMovable(String),
    /// No unit is loaded under the app name, or it left while it was captured.
    #[error("no unit is loaded under this app name")]
    NotLoaded,
    /// The host failed, or the guest died while it was captured.
    #[error("capturing the unit failed: {0}")]
    Host(String),
}

/// Why a unit could not be restored from a snapshot.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RestoreError {
    /// The app already has a unit. Unload it first.
    #[error("the app already has a unit; unload it before restoring")]
    Occupied,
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
    /// Freezes the unit loaded under `app` and captures it. The requests that have a turn finish,
    /// [`Units::admit`] waits, and once nothing is in flight, that is, the guest's work on every
    /// request has ended, including what a guest does after it has answered, and its store has no
    /// guest task left, the unit is checked and captured.
    ///
    /// `patience` counts from this call and bounds all the waiting together: for another capture
    /// of this unit, for the requests in flight, for another capture on this machine (capturing
    /// takes the host many times the memory it reads, so one runs at a time) and for the store to
    /// be idle. The capture itself takes what it takes.
    ///
    /// The unit stays frozen when this succeeds: [`Units::resume`] lets it serve again, and
    /// [`Units::unload`] fails the requests that wait. Any failure, and dropping this future,
    /// leaves the unit as it was: serving, with its state intact, or frozen if it was frozen
    /// already. A capture that Wizer has begun when the future is dropped still runs to its end,
    /// and a stateful unit answers again after it.
    ///
    /// A stateful unit is captured only if it is movable (Wizer accepted its component, and its
    /// memory is not in too many small pieces), its guest holds no handle to a resource of the
    /// host, and every memory has room for what capturing it takes: Wizer reads each memory
    /// twice, each read grows it by a page, and a growth that fails kills the instance. So each
    /// memory needs room for two pages, within its own maximum and, all together, within the
    /// unit's limit. The pages stay: every capture of an instance that goes on serving leaves
    /// each of its memories two pages larger. A snapshot does not carry them.
    ///
    /// # Errors
    ///
    /// Returns [`CaptureError::NotLoaded`] if nothing is loaded under `app` or the unit leaves
    /// while this waits, [`CaptureError::Frozen`] if the unit is frozen already,
    /// [`CaptureError::Busy`] if a wait outlasts `patience`, [`CaptureError::NotMovable`],
    /// [`CaptureError::HoldsHandles`] or [`CaptureError::Full`] if a check refuses, and
    /// [`CaptureError::Host`] if the capture itself fails or the unit could not start again after
    /// a restart; if the capture takes the instance down, the unit's supervisor starts a fresh
    /// one.
    pub async fn capture(&self, app: &str, patience: Duration) -> Result<Snapshot, CaptureError> {
        let deadline = Instant::now() + patience;
        let loaded = self.find(app).ok_or(CaptureError::NotLoaded)?;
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

    /// Lets a frozen unit serve again: the requests that wait for a turn get one. Does nothing
    /// for a unit that is not frozen.
    ///
    /// # Errors
    ///
    /// Returns [`UnitError::NotLoaded`] if nothing is loaded under `app`.
    pub async fn resume(&self, app: &str) -> Result<(), UnitError> {
        let loaded = self.find(app).ok_or(UnitError::NotLoaded)?;
        *loaded.frozen.lock().await = None;
        Ok(())
    }

    /// Starts a unit under `app` from `snapshot`. `component` is the component the unit was
    /// deployed from. The unit starts frozen, so [`Units::admit`] waits until [`Units::resume`].
    ///
    /// A stateful unit starts from the snapshot's component, instrumented again so that it can
    /// be captured again; if Wizer refuses that, the unit still starts, not movable. When it
    /// traps, runs out of memory or gets stuck, it starts fresh from the deployed component, not
    /// from the snapshot, so the deployed component is compiled only then. Restores are rarely
    /// restarted, and compiling it now would double the time a move takes.
    ///
    /// # Errors
    ///
    /// Returns [`RestoreError::Occupied`] if `app` already has a unit,
    /// [`RestoreError::WrongComponent`] if the snapshot is of another component, or of another
    /// kind of unit than `component` makes, [`RestoreError::WrongWasmtime`] if another Wasmtime
    /// captured it, and [`RestoreError::Unit`] if the unit cannot be started.
    pub async fn restore(
        &self,
        app: &str,
        snapshot: &Snapshot,
        component: &[u8],
    ) -> Result<UnitKind, RestoreError> {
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

        if self.find(app).is_some() {
            return Err(RestoreError::Occupied);
        }

        let deployed: Arc<[u8]> = Arc::from(component);
        let compiling = match snapshot.kind {
            UnitKind::Stateless => &deployed,
            UnitKind::Stateful => &snapshot.component,
        };
        let mut compiled = crate::compile_blocking(&self.engine, &self.linker, compiling).await?;
        if compiled.kind() != snapshot.kind {
            return Err(RestoreError::WrongComponent);
        }

        // The next capture rewrites the deployed component, not this snapshot of it. The two
        // differ only in the data and the initial values of their modules, so the instance that
        // runs has the accessors Wizer expects of the deployed component.
        if let Compiled::Stateful(build) = &mut compiled
            && let Ok(basis) = &mut build.movable
        {
            *basis = Arc::clone(&deployed);
        }

        let (loaded, kind) = self
            .start_unit(app, digest, deployed, compiled, true)
            .await?;
        let mut components = self
            .components
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if components.contains_key(app) {
            drop(components);
            loaded.gone.close();
            return Err(RestoreError::Occupied);
        }

        components.insert(app.to_owned(), loaded);
        Ok(kind)
    }
}

/// Checks that an instance can be captured and captures it: the component Wizer makes, with the
/// state of the instance baked in. Nothing is touched until every check has passed, in this order:
/// the unit is movable, the guest holds no handle to a resource of the host (the resource table
/// has the `handles` entries it had when the instance started), and every memory can grow by
/// what the capture takes.
///
/// The store must be idle: Wizer reads the state through calls into the guest, which would run
/// any guest task left in it, so a capture beside one could miss its change or tear it. The
/// driver calls this only once Wasmtime reports no guest task left. `movable` holds the component
/// the capture rewrites, or why the instance cannot be captured.
pub(crate) async fn capture_instance(
    store: &mut Store<UnitState>,
    instance: Instance,
    movable: &Result<Arc<[u8]>, String>,
    handles: usize,
) -> Result<Vec<u8>, CaptureError> {
    let basis = movable
        .as_ref()
        .map_err(|reason| CaptureError::NotMovable(reason.clone()))?;
    if store.data().table.len() != handles {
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
