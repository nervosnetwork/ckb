use std::path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(feature = "stats")]
use ckb_logger::info;
use ckb_metrics::HistogramTimer;
use ckb_util::Mutex;
#[cfg(feature = "stats")]
use ckb_util::MutexGuard;

use ckb_types::{packed::Byte32, prelude::Entity};

use super::{KeyValueBackend, MemoryMap};
use crate::types::HeaderIndexView;

pub(crate) struct HeaderMapKernel<Backend>
where
    Backend: KeyValueBackend,
{
    pub(super) memory: MemoryMap,
    pub(super) backend: Backend,
    // Set before the first eviction. An empty backend alone is insufficient:
    // the last entry may be in transit from Sled to memory.
    eviction_started: AtomicBool,
    // Serialize changes to a hash across both tiers without holding the memory
    // map lock during disk I/O. Never acquire more than one stripe at a time.
    stripes: [Mutex<()>; 256],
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
        Self {
            memory: MemoryMap::default(),
            backend: Backend::new(tmpdir),
            eviction_started: AtomicBool::new(false),
            stripes: std::array::from_fn(|_| Mutex::new(())),
            memory_limit,
            ibd_finished,
            #[cfg(feature = "stats")]
            stats: Mutex::new(HeaderMapKernelStats::new(50_000)),
        }
    }

    fn stripe(&self, hash: &Byte32) -> &Mutex<()> {
        // Spread keys with repeating low bytes across different stripes.
        let bytes = hash.as_slice();
        &self.stripes[usize::from(bytes[0] ^ bytes[3])]
    }

    #[cfg(test)]
    pub(super) fn can_promote(&self, hash: &Byte32) -> bool {
        self.stripe(hash).try_lock().is_some() && self.memory.can_write()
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

        if !self.eviction_started.load(Ordering::Acquire) {
            return false;
        }
        let _guard = self.stripe(hash).lock();
        // A concurrent get may have promoted this header while we waited.
        if self.memory.contains_key(hash) {
            return true;
        }
        if self.backend.is_empty() {
            return false;
        }
        #[cfg(feature = "stats")]
        {
            self.stats().tick_backend_contain();
        }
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

        if !self.eviction_started.load(Ordering::Acquire) {
            return None;
        }
        let _guard = self.stripe(hash).lock();
        if let Some(view) = self.memory.get_refresh(hash) {
            return Some(view);
        }
        if self.backend.is_empty() {
            return None;
        }
        #[cfg(feature = "stats")]
        {
            self.stats().tick_backend_delete();
        }
        if let Some(view) = self.backend.remove(hash) {
            #[cfg(feature = "stats")]
            {
                self.stats().tick_primary_insert();
            }
            self.memory.insert(view.clone());
            Some(view)
        } else {
            None
        }
    }

    pub(crate) fn insert(&self, view: HeaderIndexView) -> Option<()> {
        #[cfg(feature = "stats")]
        {
            self.trace();
            self.stats().tick_primary_insert();
        }
        let _guard = self.stripe(&view.hash).lock();
        self.memory.insert(view)
    }

    pub(crate) fn remove(&self, hash: &Byte32) {
        #[cfg(feature = "stats")]
        {
            self.trace();
            self.stats().tick_primary_delete();
        }
        let _guard = self.stripe(hash).lock();
        // If IBD is not finished, don't shrink memory map
        let allow_shrink_to_fit = self.ibd_finished.load(Ordering::Acquire);
        self.memory.remove(hash, allow_shrink_to_fit);
        // Uncontended removals in the eviction tests also exercise this check,
        // so a concurrent promotion cannot mask a missing removal guard.
        #[cfg(test)]
        debug_assert!(self.stripe(hash).try_lock().is_none());
        if self.backend.is_empty() {
            return;
        }
        self.backend.remove_no_return(hash);
    }

    pub(crate) fn limit_memory(&self) {
        let _trace_timer: Option<HistogramTimer> = ckb_metrics::handle()
            .map(|handle| handle.ckb_header_map_limit_memory_duration.start_timer());

        if let Some(values) = self.memory.front_n(self.memory_limit) {
            tokio::task::block_in_place(|| self.evict(&values));
        }
    }

    pub(super) fn evict(&self, values: &[HeaderIndexView]) {
        // Publish before removing any entry from memory. Never reset on drain.
        self.eviction_started.store(true, Ordering::Release);
        for view in values {
            let hash = &view.hash;
            let _guard = self.stripe(hash).lock();
            // Skip removed or replaced entries. The stripe keeps this value stable
            // through the backend write without holding the memory map lock.
            if self.memory.get(hash).as_ref() == Some(view) {
                self.backend.insert(view);
                self.memory.remove(hash, false);
            }
        }
        if self.ibd_finished.load(Ordering::Acquire) {
            self.memory.shrink_to_fit();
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

#[cfg(test)]
#[path = "tests/migration.rs"]
mod tests;
