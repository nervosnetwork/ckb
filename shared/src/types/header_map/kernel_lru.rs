use std::path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(feature = "stats")]
use ckb_logger::info;
use ckb_metrics::HistogramTimer;
use ckb_util::Mutex;
#[cfg(feature = "stats")]
use ckb_util::MutexGuard;

use ckb_types::packed::Byte32;

use super::{KeyValueBackend, MemoryMap};
use crate::types::HeaderIndexView;

pub(crate) struct HeaderMapKernel<Backend>
where
    Backend: KeyValueBackend,
{
    // In-memory LRU cache of hot headers; `limit_memory` moves the oldest entries
    // beyond `memory_limit` to `backend`, and `get` promotes them back on access.
    pub(crate) memory: MemoryMap,
    pub(crate) backend: Backend,
    // Serializes moving entries between memory and backend (promotion in `get`, the end of
    // eviction in `evict`) with removals, so a concurrent `get` never observes the entry missing
    // from both storages, and a removed entry is never written back.
    promotion: Mutex<()>,
    // Configuration
    memory_limit: usize,
    // if ckb is in IBD mode, don't shrink memory map
    ibd_finished: Arc<AtomicBool>,
    // Statistics
    #[cfg(feature = "stats")]
    stats: Mutex<HeaderMapKernelStats>,
}

#[cfg(feature = "stats")]
#[derive(Default)]
struct HeaderMapKernelStats {
    frequency: usize,

    trace_progress: usize,

    primary_contain: usize,
    primary_select: usize,
    primary_insert: usize,
    primary_delete: usize,

    backend_contain: usize,
    backend_delete: usize,
}

impl<Backend> HeaderMapKernel<Backend>
where
    Backend: KeyValueBackend,
{
    pub(crate) fn new<P>(
        tmpdir: Option<P>,
        memory_limit: usize,
        ibd_finished: Arc<AtomicBool>,
    ) -> Self
    where
        P: AsRef<path::Path>,
    {
        let memory = Default::default();
        let backend = Backend::new(tmpdir);

        #[cfg(not(feature = "stats"))]
        {
            Self {
                memory,
                backend,
                promotion: Mutex::new(()),
                memory_limit,
                ibd_finished,
            }
        }

        #[cfg(feature = "stats")]
        {
            Self {
                memory,
                backend,
                promotion: Mutex::new(()),
                memory_limit,
                ibd_finished,
                stats: Mutex::new(HeaderMapKernelStats::new(50_000)),
            }
        }
    }

    pub(crate) fn contains_key(&self, hash: &Byte32) -> bool {
        #[cfg(feature = "stats")]
        {
            self.stats().tick_primary_contain();
        }
        if self.memory.contains_key(hash) {
            if let Some(metrics) = ckb_metrics::handle() {
                metrics.ckb_header_map_memory_hit_miss_count.hit.inc()
            }
            return true;
        }
        if let Some(metrics) = ckb_metrics::handle() {
            metrics.ckb_header_map_memory_hit_miss_count.miss.inc();
        }

        if self.backend.is_empty() {
            return false;
        }
        #[cfg(feature = "stats")]
        {
            self.stats().tick_backend_contain();
        }
        // A concurrent promotion inserts into memory before removing from backend,
        // so re-check memory if the backend misses.
        self.backend.contains_key(hash) || self.memory.contains_key(hash)
    }

    pub(crate) fn get(&self, hash: &Byte32) -> Option<HeaderIndexView> {
        #[cfg(feature = "stats")]
        {
            self.stats().tick_primary_select();
        }
        if let Some(view) = self.memory.get_refresh(hash) {
            if let Some(metrics) = ckb_metrics::handle() {
                metrics.ckb_header_map_memory_hit_miss_count.hit.inc();
            }
            return Some(view);
        }

        if let Some(metrics) = ckb_metrics::handle() {
            metrics.ckb_header_map_memory_hit_miss_count.miss.inc();
        }

        if self.backend.is_empty() {
            return None;
        }

        let _guard = self.promotion.lock();
        // Another thread may have promoted this entry while we were waiting for the lock.
        if let Some(view) = self.memory.get_refresh(hash) {
            return Some(view);
        }
        let view = self.backend.get(hash)?;
        #[cfg(feature = "stats")]
        {
            self.stats().tick_primary_insert();
        }
        // Insert into memory before removing from backend, so lock-free readers
        // (e.g. `contains_key`) always find the entry in at least one storage.
        self.memory.insert(view.clone());
        #[cfg(feature = "stats")]
        {
            self.stats().tick_backend_delete();
        }
        self.backend.remove_no_return(hash);
        Some(view)
    }

    pub(crate) fn insert(&self, view: HeaderIndexView) -> Option<()> {
        #[cfg(feature = "stats")]
        {
            self.trace();
            self.stats().tick_primary_insert();
        }
        self.memory.insert(view)
    }

    pub(crate) fn remove(&self, hash: &Byte32) {
        #[cfg(feature = "stats")]
        {
            self.trace();
            self.stats().tick_primary_delete();
        }
        // Hold the promotion lock, so an in-flight `get` can't re-insert the removed entry.
        let _guard = self.promotion.lock();
        // If IBD is not finished, don't shrink memory map
        let allow_shrink_to_fit = self.ibd_finished.load(Ordering::Acquire);
        self.memory.remove(hash, allow_shrink_to_fit);
        if self.backend.is_empty() {
            return;
        }
        self.backend.remove_no_return(hash);
    }

    pub(crate) fn limit_memory(&self) {
        let _trace_timer: Option<HistogramTimer> = ckb_metrics::handle()
            .map(|handle| handle.ckb_header_map_limit_memory_duration.start_timer());

        if let Some(values) = self.memory.front_n(self.memory_limit) {
            self.evict(&values);
        }
    }

    // Moves `values`, a snapshot of memory entries, to the backend.
    pub(super) fn evict(&self, values: &[HeaderIndexView]) {
        tokio::task::block_in_place(|| {
            self.backend.insert_batch(values);
        });

        // The snapshot is written without the promotion lock, so an entry may have been removed
        // or replaced in memory meanwhile. Its backend copy is stale and must be dropped, or
        // a removed entry would come back.
        let _guard = self.promotion.lock();
        // If IBD is not finished, don't shrink memory map
        let allow_shrink_to_fit = self.ibd_finished.load(Ordering::Acquire);
        for hash in self
            .memory
            .remove_batch_if_unchanged(values, allow_shrink_to_fit)
        {
            self.backend.remove_no_return(&hash);
        }
    }

    #[cfg(feature = "stats")]
    fn trace(&self) {
        let mut stats = self.stats();
        let progress = stats.trace_progress();
        let frequency = stats.frequency();
        if progress.is_multiple_of(frequency) {
            info!(
                "Header Map Statistics\
            \n>\t| storage | length  |  limit  | contain |   select   | insert  | delete  |\
            \n>\t|---------+---------+---------+---------+------------+---------+---------|\
            \n>\t| memory  |{:>9}|{:>9}|{:>9}|{:>12}|{:>9}|{:>9}|\
            \n>\t| backend |{:>9}|{:>9}|{:>9}|{:>12}|{:>9}|{:>9}|\
            ",
                self.memory.len(),
                self.memory_limit,
                stats.primary_contain,
                stats.primary_select,
                stats.primary_insert,
                stats.primary_delete,
                self.backend.len(),
                '-',
                stats.backend_contain,
                '-',
                '-',
                stats.backend_delete,
            );
            stats.trace_progress_reset();
        } else {
            stats.trace_progress_tick();
        }
    }

    #[cfg(feature = "stats")]
    fn stats(&self) -> MutexGuard<'_, HeaderMapKernelStats> {
        self.stats.lock()
    }
}

#[cfg(feature = "stats")]
impl HeaderMapKernelStats {
    fn new(frequency: usize) -> Self {
        Self {
            frequency,
            ..Default::default()
        }
    }

    fn frequency(&self) -> usize {
        self.frequency
    }

    fn trace_progress(&self) -> usize {
        self.trace_progress
    }

    fn trace_progress_reset(&mut self) {
        self.trace_progress = 1;
    }

    fn trace_progress_tick(&mut self) {
        self.trace_progress += 1;
    }

    fn tick_primary_contain(&mut self) {
        self.primary_contain += 1;
    }

    fn tick_backend_contain(&mut self) {
        self.backend_contain += 1;
    }

    fn tick_primary_select(&mut self) {
        self.primary_select += 1;
    }

    fn tick_primary_insert(&mut self) {
        self.primary_insert += 1;
    }

    fn tick_primary_delete(&mut self) {
        self.primary_delete += 1;
    }

    fn tick_backend_delete(&mut self) {
        self.backend_delete += 1;
    }
}
