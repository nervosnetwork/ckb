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
    memory: MemoryMap,
    backend: Backend,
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

        if let Some(keys) = self.memory.eviction_candidates(self.memory_limit) {
            tokio::task::block_in_place(|| self.evict(&keys));
        }
    }

    fn evict(&self, keys: &[Byte32]) {
        // Publish before removing any entry from memory. Never reset on drain.
        self.eviction_started.store(true, Ordering::Release);
        for hash in keys {
            let _guard = self.stripe(hash).lock();
            // The candidate may have been removed or replaced since selection.
            if let Some(view) = self.memory.get(hash) {
                self.backend.insert(&view);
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
mod tests {
    use super::*;
    use crate::types::header_map::SledBackend;
    use ckb_types::{
        U256,
        core::{EpochNumberWithFraction, HeaderBuilder},
    };
    use std::{sync::mpsc::channel, thread, time::Duration};

    fn map() -> HeaderMapKernel<SledBackend> {
        HeaderMapKernel::new(None::<&path::Path>, 0, Arc::new(AtomicBool::new(false)))
    }

    fn header() -> HeaderIndexView {
        let header = HeaderBuilder::default()
            .number(1u64)
            .epoch(EpochNumberWithFraction::new(0, 1, 10))
            .build();
        (header, U256::one()).into()
    }

    #[test]
    fn remove_during_promotion() {
        const TIMEOUT: Duration = Duration::from_secs(10);
        let mut map = map();
        let view = header();
        let hash = view.hash();
        assert!(!map.contains_key(&hash));
        assert!(map.get(&hash).is_none());
        map.insert(view.clone());
        map.limit_memory();
        assert!(map.contains_key(&hash));

        // Stop after the Sled deletion but before the memory insertion.
        let (paused, ready) = channel();
        map.backend.after_take = Some(Box::new(move || {
            let (resume, wait) = channel();
            paused.send(resume).unwrap();
            wait.recv_timeout(TIMEOUT).expect("resume promotion");
        }));

        thread::scope(|scope| {
            let reader = scope.spawn(|| map.get(&hash));
            let resume = ready.recv_timeout(TIMEOUT).expect("pause promotion");
            assert!(map.backend.is_empty());
            assert!(map.eviction_started.load(Ordering::Acquire));
            assert!(!map.backend.contains_key(&hash));
            assert!(!map.memory.contains_key(&hash));
            // Probe exclusion synchronously instead of relying on the remover
            // being scheduled before the reader resumes.
            assert!(map.stripe(&hash).try_lock().is_none());
            let remover = scope.spawn(|| map.remove(&hash));
            resume.send(()).unwrap();
            assert_eq!(reader.join().unwrap(), Some(view));
            remover.join().unwrap();
        });
        assert!(!map.memory.contains_key(&hash));
        assert!(!map.backend.contains_key(&hash));
    }

    #[test]
    fn remove_during_eviction() {
        let map = map();
        let view = header();
        let hash = view.hash();
        map.insert(view);
        let candidates = map.memory.eviction_candidates(map.memory_limit).unwrap();
        map.remove(&hash);
        map.evict(&candidates);
        assert!(!map.contains_key(&hash));
    }

    #[test]
    fn eviction_preserves_replacement_and_promotes_it_on_read() {
        let map = map();
        let mut view = header();
        let hash = view.hash();
        map.insert(view.clone());
        let candidates = map.memory.eviction_candidates(map.memory_limit).unwrap();
        map.remove(&hash);
        view.skip_hash = Some(Byte32::zero());
        map.insert(view.clone());
        map.evict(&candidates);

        assert!(!map.memory.contains_key(&hash));
        assert_eq!(map.backend.len(), 1);
        assert!(map.contains_key(&hash));
        assert_eq!(map.get(&hash), Some(view));
        assert!(map.memory.contains_key(&hash));
        assert!(map.backend.is_empty());
        map.limit_memory();
        map.remove(&hash);
        assert_eq!(map.get(&hash), None);
        assert!(map.backend.is_empty());
    }
}
