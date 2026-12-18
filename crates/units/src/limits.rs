//! What one store may hold: linear memory up to a cap, a few instances, memories and tables, and,
//! in the host, a bounded number of resources of a bounded size.
//!
//! # What a unit can hold in the host
//!
//! A guest pays for none of this out of its linear memory, so each part has a limit of its own.
//! The largest thing one entry of the host's resource table can be is a request the guest built:
//!
//! | part | bytes | limit |
//! |---|---|---|
//! | method name | 128 KiB | [`UNIT_CALL_BYTES`], as `http` sets none |
//! | path and query | 64 KiB | `http` |
//! | authority | 64 KiB | `http` |
//! | header map | 128 KiB | [`UNIT_FIELD_BYTES`], times the map's own overhead |
//!
//! That is 384 KiB, and [`UNIT_HANDLES`] of them are 96 MiB. Streams, futures, waitable sets and
//! tasks add [`UNIT_ASYNC_HANDLES`] entries of under 1 KiB, 16 MiB, and the tables of the guest's
//! modules, 16 of 100,000 pointers, 12 MiB.
//!
//! The stream of an incoming body holds more than its entry: what is left of the frame it last
//! read, which keeps that frame's whole buffer, over HTTP/1 the whole of hyper's read buffer of
//! 408 KiB. A guest can keep the stream after its request has ended, which the contract for apps
//! forbids, so a stateful unit may have only [`UNIT_BODIES`] bodies of requests alive: 26 MiB.
//! (A stateless unit's bodies go with the store, at the end of the request.)
//!
//! A call the guest makes holds two bodies, the one it writes and the one it reads the answer
//! from, and a store may have [`UNIT_CALLS`] calls open. Every body a guest writes, to a call or
//! as an answer, is cut into pieces of at most [`UNIT_BODY_CHUNK`], and the host holds the piece
//! being sent and one more: two pieces, 128 KiB, for the body of the call. The answer holds one
//! piece of the callee's, as the callee's body, and what is left of the frame it last read. That
//! frame is such a piece too, or a smaller frame of the connection to another machine, unless
//! the callee is a WASI 0.3 guest on this machine that passed on, as its answer, a body it
//! received: the host does not cut such a body, and its frames are those hyper read it in, each
//! of which over HTTP/1 keeps the whole of hyper's read buffer, 408 KiB. That is at most
//! 128 + 64 + 408 = 600 KiB a call, and 19 MiB for all of them. Nothing in the host cuts such a
//! frame smaller: a piece cut from it would keep the same buffer. What another machine's answers
//! have sent and nobody has read yet is held by the connection to that machine, at most its
//! window of 5 MiB for every unit of this machine together, and counted here for none.
//!
//! Together some 169 MiB at the very most (96 + 16 + 12 + 26 + 19): less than two and three
//! quarter times what a stateful unit may hold of linear memory
//! ([`STATEFUL_MEMORY`](crate::STATEFUL_MEMORY)), 176 MiB, and, for a stateless one, whose bodies
//! of requests are not counted, some 143 MiB, less than five times what one of its requests may
//! ([`UNIT_MEMORY`](crate::UNIT_MEMORY)).

use wasmtime::ResourceLimiter;

/// Entries the host's resource table of one store holds: every request, response, header map and
/// WASI 0.2 stream or pollable the guest has and has not dropped. A full stateful unit has 16
/// requests in flight, so this leaves 16 entries for each. A guest that needs one more traps.
pub(crate) const UNIT_HANDLES: usize = 256;
/// Entries of the table Wasmtime keeps for the component model's concurrency: tasks, streams,
/// futures and waitable sets. A guest that needs one more traps.
pub(crate) const UNIT_ASYNC_HANDLES: usize = 16 * 1024;
/// Bodies of requests a stateful unit may have alive at once, from when the unit is handed a
/// request until it drops the request's body. A unit handed one more is restarted.
///
/// A guest that keeps to the contract for apps never meets this: it holds a body only while the
/// body's request runs, which keeps one of the [`STATEFUL_TURNS`](crate::STATEFUL_TURNS), so it
/// has at most that many alive. The rest is room to spare for a body that is dropped a moment
/// after its request has given the turn back.
pub(crate) const UNIT_BODIES: usize = 4 * crate::STATEFUL_TURNS;
/// Bytes of names and values one header map the guest writes to may hold. A write past it is
/// refused with an error the guest can handle.
pub(crate) const UNIT_FIELD_BYTES: usize = 32 * 1024;
/// Bytes the guest may hand the host in one call, which is what bounds the strings the host keeps
/// that have no limit of their own. A call that passes more traps. Bytes of a WASI 0.3 body do
/// not count, and a WASI 0.2 body is written in [`UNIT_BODY_CHUNK`] pieces at most.
pub(crate) const UNIT_CALL_BYTES: usize = 128 * 1024;
/// Bytes a guest's body is cut into, which the host buffers until the body is read: what a WASI
/// 0.2 guest may write in one call, and the pieces a WASI 0.3 guest's writes are cut into. A
/// guest may start bodies that nobody will read, so each holds up to two of these.
pub(crate) const UNIT_BODY_CHUNK: usize = 64 * 1024;
/// Calls a store may have open at once, from when the guest sends one until it drops the call's
/// answer or the request that made it ends: on a stateful unit across all its requests, on a
/// stateless one for its request. A call past it is refused with an error the guest can handle. A
/// guest that keeps an answer after its request has ended keeps no place with it.
pub(crate) const UNIT_CALLS: usize = 2 * crate::STATEFUL_TURNS;

/// Core instances one component may create.
const UNIT_INSTANCES: usize = 16;
/// Core instances Wizer adds to a component it instruments: the one that reads the others' state.
const WIZER_INSTANCES: usize = 1;
/// Linear memories one instance may create. Equal to the instance cap: empty memories cost
/// nothing against the memory cap, but each reserves address space, so Wasmtime's default of
/// 10,000 would let a guest use up the machine's address space.
const UNIT_MEMORIES: usize = UNIT_INSTANCES;
/// Tables one instance may create.
const UNIT_TABLES: usize = 16;
/// Elements one table may grow to; each costs the host a pointer.
const UNIT_TABLE_ELEMENTS: usize = 100_000;

/// The guest asked for more linear memory than its store may hold. It ends the guest where it
/// asked, as a trap does.
#[derive(Debug, thiserror::Error)]
#[error("out of memory: the guest needs more than the {cap} bytes it may hold")]
pub(crate) struct OverMemory {
    cap: usize,
}

/// Caps one store at a number of bytes across all of its linear memories, which Wasmtime's
/// `StoreLimits` counts one by one, and at a few instances and tables.
pub(crate) struct UnitLimits {
    /// Bytes of linear memory the store may hold in all.
    cap: usize,
    /// Bytes of linear memory granted so far. A growth that was granted but then failed stays
    /// counted, which only makes the limit stricter.
    memory: usize,
    /// Every linear memory the store holds. The limiter is not told which memory it is asked
    /// about. All memories are created while the instance starts, and a new memory starts from
    /// nothing, so a request from nothing before [`UnitLimits::started`] is for a new memory, and
    /// every other one for the growth of a memory of that size and maximum. Two memories that
    /// agree on both are interchangeable.
    memories: Vec<Memory>,
    started: bool,
}

/// One linear memory, as the limiter sees it.
struct Memory {
    /// Bytes now.
    size: usize,
    /// Bytes the memory declares as its largest size, if it declares one.
    maximum: Option<usize>,
}

impl UnitLimits {
    pub(crate) fn new(cap: usize) -> UnitLimits {
        UnitLimits {
            cap,
            memory: 0,
            memories: Vec::new(),
            started: false,
        }
    }

    /// Marks the instance as started: every memory it has exists now.
    pub(crate) fn started(&mut self) {
        self.started = true;
    }

    /// Whether every linear memory could grow by `bytes` right now, each within its own maximum
    /// and all of them together within the cap.
    pub(crate) fn can_grow_each(&self, bytes: usize) -> bool {
        let together = self.memories.len().saturating_mul(bytes);
        self.memory.saturating_add(together) <= self.cap
            && self.memories.iter().all(|memory| {
                memory
                    .maximum
                    .is_none_or(|maximum| memory.size.saturating_add(bytes) <= maximum)
            })
    }
}

impl ResourceLimiter for UnitLimits {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        // A growth past the memory's own maximum fails anyway; do not count it.
        if maximum.is_some_and(|maximum| desired > maximum) {
            return Ok(false);
        }

        let memory = self.memory.saturating_sub(current).saturating_add(desired);
        if memory > self.cap {
            return Err(OverMemory { cap: self.cap }.into());
        }

        self.memory = memory;
        if self.started || current > 0 {
            if let Some(grown) = self
                .memories
                .iter_mut()
                .find(|known| known.size == current && known.maximum == maximum)
            {
                grown.size = desired;
            }
        } else {
            self.memories.push(Memory {
                size: desired,
                maximum,
            });
        }

        Ok(true)
    }

    fn table_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(desired <= UNIT_TABLE_ELEMENTS)
    }

    fn instances(&self) -> usize {
        UNIT_INSTANCES + WIZER_INSTANCES
    }

    fn tables(&self) -> usize {
        UNIT_TABLES
    }

    fn memories(&self) -> usize {
        UNIT_MEMORIES
    }
}
