use std::path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[cfg(feature = "stats")]
use ckb_logger::info;
use ckb_metrics::HistogramTimer;
use ckb_util::Mutex;
#[cfg(feature = "stats")]
use ckb_util::MutexGuard;

use ckb_types::packed::Byte32;

use super::{KeyValueBackend, MemoryMap};
use crate::types::HeaderIndexView;

// Max number of entries moved to the backend while holding the promotion lock once
const EVICT_CHUNK_SIZE: usize = 1_000;

pub(crate) struct HeaderMapKernel<Backend>
where
    Backend: KeyValueBackend,
{
    // In-memory LRU cache of hot headers; `limit_memory` moves the oldest entries
    // beyond `memory_limit` to `backend`, and `get` promotes them back on access.
    pub(crate) memory: MemoryMap,
    pub(crate) backend: Backend,
    // Serializes moving entries between memory and backend (promotion in `get`, eviction in
    // `evict`) with removals, so a concurrent `get` never observes the entry missing from both
    // storages, and a removed entry is never written back.
    promotion: Mutex<()>,
    eviction_generation: AtomicU64,
    // Configuration
    memory_limit: usize,
    // if ckb is in IBD mode, don't shrink memory map
    ibd_finished: Arc<AtomicBool>,
    // Statistics
    #[cfg(feature = "stats")]
    stats: Mutex<HeaderMapKernelStats>,
}

#[cfg(all(test, feature = "simulation"))]
mod simulation_tests {
    use super::{HeaderMapKernel, KeyValueBackend};
    use crate::types::{HeaderIndexView, header_map::backend_sled::SledBackend};
    use ckb_types::{U256, core::HeaderBuilder};
    use std::sync::{Arc, atomic::AtomicBool};

    #[test]
    fn spills_headers_in_single_thread_simulation() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        ckb_systemtime::with_simulation_clock(
            || Some(1),
            || {
                runtime.block_on(async {
                    let map = HeaderMapKernel::<SledBackend>::new(
                        None::<&std::path::Path>,
                        1,
                        Arc::new(AtomicBool::new(false)),
                    );
                    let first: HeaderIndexView = (
                        HeaderBuilder::default().timestamp(1u64).build(),
                        U256::zero(),
                    )
                        .into();
                    let second: HeaderIndexView = (
                        HeaderBuilder::default().timestamp(2u64).build(),
                        U256::zero(),
                    )
                        .into();
                    let first_hash = first.hash();
                    let second_hash = second.hash();
                    map.insert(first);
                    map.insert(second);
                    map.limit_memory();
                    assert_eq!(map.backend.len(), 1);
                    assert!(map.get(&first_hash).is_some());
                    assert!(map.get(&second_hash).is_some());
                })
            },
        );
    }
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
        Self {
            memory: MemoryMap::default(),
            backend: Backend::new(tmpdir),
            promotion: Mutex::new(()),
            eviction_generation: AtomicU64::new(0),
            memory_limit,
            ibd_finished,
            #[cfg(feature = "stats")]
            stats: Mutex::new(HeaderMapKernelStats::new(50_000)),
        }
    }

    #[cfg(test)]
    pub(super) fn can_promote(&self) -> bool {
        self.promotion.try_lock().is_some() && self.memory.can_write()
    }

    pub(crate) fn contains_key(&self, hash: &Byte32) -> bool {
        #[cfg(feature = "stats")]
        {
            self.stats().tick_primary_contain();
        }
        if self.memory.contains_key(hash) {
            if let Some(metrics) = ckb_metrics::handle() {
                metrics.ckb_header_map_memory_hit_miss_count.hit.inc();
            }
            return true;
        }
        if let Some(metrics) = ckb_metrics::handle() {
            metrics.ckb_header_map_memory_hit_miss_count.miss.inc();
        }

        let generation = self.eviction_generation.load(Ordering::Acquire);
        // Promotion can move the header into memory before the sled probe.
        // Only a subsequent eviction can make both probes miss a live header.
        if self.backend_contains_key(hash) || self.memory.contains_key(hash) {
            return true;
        }
        if self.eviction_generation.load(Ordering::Acquire) == generation {
            return false;
        }
        let _guard = self.promotion.lock();
        self.memory.contains_key(hash) || self.backend_contains_key(hash)
    }

    fn backend_contains_key(&self, hash: &Byte32) -> bool {
        if self.backend.is_empty() {
            return false;
        }
        #[cfg(feature = "stats")]
        self.stats().tick_backend_contain();
        self.backend.contains_key(hash)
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

        let _guard = self.promotion.lock();
        // Another thread may have promoted this entry while we were waiting for the lock.
        if let Some(view) = self.memory.get_refresh(hash) {
            return Some(view);
        }
        if self.backend.is_empty() {
            return None;
        }
        let view = self.backend.get(hash)?;
        #[cfg(feature = "stats")]
        {
            self.stats().tick_primary_insert();
        }
        // Publish the memory copy before removing the backend copy.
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
        // If IBD is not finished, don't shrink memory map
        let allow_shrink_to_fit = self.ibd_finished.load(Ordering::Acquire);
        let evict = || {
            // The lock is taken per chunk to bound how long `remove` and backend reads in `get`
            // wait for the backend write.
            for chunk in values.chunks(EVICT_CHUNK_SIZE) {
                // Hold the promotion lock from the check to the cleanup, so an entry removed
                // after the snapshot is never written to the backend, and `remove` can't run
                // until the evicted entries are out of memory.
                let _guard = self.promotion.lock();
                let unchanged = self.memory.filter_unchanged(chunk);
                self.backend.insert_batch(&unchanged);
                // Publish the new generation after the disk copy is visible and before
                // dropping the memory copy, so readers can detect a full round trip.
                self.eviction_generation.fetch_add(1, Ordering::Release);
                // `insert` doesn't take the lock and may replace an entry after the check. The
                // new value stays in memory, which readers check first, and the stale backend
                // copy is dropped.
                for hash in self
                    .memory
                    .remove_batch_if_unchanged(&unchanged, allow_shrink_to_fit)
                {
                    self.backend.remove_no_return(&hash);
                }
            }
        };
        #[cfg(feature = "simulation")]
        if ckb_systemtime::simulation_clock_active() {
            return evict();
        }
        tokio::task::block_in_place(evict)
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
