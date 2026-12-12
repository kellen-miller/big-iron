//! What one store may hold: linear memory up to a cap, and a few instances, memories and tables.

use wasmtime::ResourceLimiter;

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

/// Caps one store at a number of bytes across all of its linear memories, which Wasmtime's
/// `StoreLimits` counts one by one, and at a few instances and tables.
pub(crate) struct UnitLimits {
    /// Bytes of linear memory the store may hold in all.
    cap: usize,
    /// Bytes of linear memory granted so far. A growth that was granted but then failed stays
    /// counted, which only makes the limit stricter.
    memory: usize,
    /// Set once a growth was refused for lack of room under the cap.
    refused: bool,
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
            refused: false,
            memories: Vec::new(),
            started: false,
        }
    }

    /// Whether a growth was ever refused for lack of room under the cap. A guest that is refused
    /// memory it needs usually crashes, so this is how a crash is told from running out of memory.
    pub(crate) fn refused(&self) -> bool {
        self.refused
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
            self.refused = true;
            return Ok(false);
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
