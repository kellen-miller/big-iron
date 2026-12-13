//! How much of a guest's memory Wizer may see. Before it merges any, Wizer keeps a record on the
//! host of every run of nonzero bytes, page by page, so a memory in many small pieces, such as a
//! large array of small numbers, costs the host many times the guest's memory. [`BoundedReads`]
//! stands between Wizer and the instance, counts the runs of each memory as Wizer reads it, and,
//! past [`MAX_RUNS`], shows Wizer a memory of zeros instead.

use wasmtime_wizer::{ComponentInstanceState, WasmtimeWizerComponent};

use crate::UnitState;

/// Runs of nonzero bytes, all memories of an instance together, that a capture takes on.
///
/// Wizer 51.0.1 takes about 60 bytes of host memory for each, at its peak, so this bounds a capture
/// near 120 MiB. Measured in a test build: 48 MiB of small numbers, twelve million runs, took the
/// process from 121 MiB to a peak of 867 MiB; 7 MiB of them, just under the limit, from 81 MiB to
/// 193 MiB.
pub(crate) const MAX_RUNS: usize = 2_000_000;
/// The piece of memory Wizer looks for runs in: a run that crosses a boundary counts twice.
const PAGE: usize = 64 * 1024;

/// An instance as Wizer reads it, with the reading of its memories bounded. When
/// [`BoundedReads::refused`], what Wizer made of it is worthless.
pub(crate) struct BoundedReads<'a> {
    instance: WasmtimeWizerComponent<'a, UnitState>,
    /// Runs seen in the memories read so far.
    runs: usize,
    /// The accessors of the memories read so far. Wizer reads a memory a second time to copy the
    /// runs it found, which must then be there: only the first read is counted and can be zeros.
    read: Vec<String>,
}

impl<'a> BoundedReads<'a> {
    pub(crate) fn new(instance: WasmtimeWizerComponent<'a, UnitState>) -> BoundedReads<'a> {
        BoundedReads {
            instance,
            runs: 0,
            read: Vec::new(),
        }
    }

    /// Whether the memories hold more than [`MAX_RUNS`] runs, so that some were shown as zeros.
    pub(crate) fn refused(&self) -> bool {
        self.runs > MAX_RUNS
    }
}

impl ComponentInstanceState for BoundedReads<'_> {
    async fn call_func_ret_list_u8(
        &mut self,
        instance: &str,
        func: &str,
        contents: impl FnOnce(&[u8]) + Send,
    ) {
        let first = !self.read.iter().any(|read| read == func);
        if first {
            self.read.push(func.to_owned());
        }

        let runs = &mut self.runs;
        self.instance
            .call_func_ret_list_u8(instance, func, |memory| {
                if first {
                    // Counting stops soon after the limit: how far past it does not matter.
                    let found = memory
                        .chunks(PAGE)
                        .flat_map(|page| page.split(|byte| *byte == 0))
                        .filter(|run| !run.is_empty())
                        .take(MAX_RUNS + 1)
                        .count();
                    *runs = runs.saturating_add(found);
                    if *runs > MAX_RUNS {
                        // Zeros of the same length, not nothing: Wizer takes the least size of
                        // the memory it writes from the length, and checks in a debug build that
                        // the component is still valid, which it is not if another module imports
                        // the memory with a larger least size.
                        return contents(&vec![0; memory.len()]);
                    }
                }

                contents(memory);
            })
            .await;
    }

    async fn call_func_ret_s32(&mut self, instance: &str, func: &str) -> i32 {
        self.instance.call_func_ret_s32(instance, func).await
    }

    async fn call_func_ret_s64(&mut self, instance: &str, func: &str) -> i64 {
        self.instance.call_func_ret_s64(instance, func).await
    }

    async fn call_func_ret_f32(&mut self, instance: &str, func: &str) -> u32 {
        self.instance.call_func_ret_f32(instance, func).await
    }

    async fn call_func_ret_f64(&mut self, instance: &str, func: &str) -> u64 {
        self.instance.call_func_ret_f64(instance, func).await
    }
}
