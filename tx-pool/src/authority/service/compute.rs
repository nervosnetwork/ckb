//! Dedicated bounded OS compute workers for synchronous transaction resolution,
//! script verification, and local fast-path admission without Tokio
//! `block_in_place` thread churn.

use super::Error;
use ckb_util::parking_lot::{Condvar, Mutex, MutexGuard};
use ckb_vm::machine::Pause;
use std::{
    cell::RefCell,
    collections::VecDeque,
    panic::AssertUnwindSafe,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

thread_local! {
    /// Per-worker reusable VM pause token installed on each `ComputePool` OS
    /// thread so synchronous local script verification can be cooperatively
    /// interrupted by `VerificationControl` without any heap allocation or lock.
    static WORKER_PAUSE: RefCell<Option<Pause>> = const { RefCell::new(None) };
}

/// Return the reusable VM [`Pause`] token belonging to the current `ComputePool`
/// OS worker thread, if executing on one.
pub(crate) fn current_worker_pause() -> Option<Pause> {
    WORKER_PAUSE.with(|slot| slot.borrow().clone())
}

/// Brief single-worker adaptive spin before sleeping in the kernel after a
/// local RPC task finishes. Cuts cross-thread wake latency on serial RPC
/// workloads while keeping idle CPU at zero and bounding spinning to one core.
const LOCAL_IDLE_SPIN: Duration = Duration::from_micros(100);

pub(crate) type ComputeTask = Box<dyn FnOnce() + Send + 'static>;

/// Result of one attempt to execute a queued direct local submission on a
/// compute worker.
pub(crate) enum LocalStep {
    /// Finished (or handed off to async fallback); do not requeue.
    Finished,
    /// Compute or active-job capacity was momentarily contended; requeue at the
    /// front of `local` and wait for a capacity release or a permitted task.
    RetryOnCapacity,
}

pub(crate) type LocalTask = Box<dyn FnMut() -> LocalStep + Send + 'static>;

/// Why a task could not be accepted into [`ComputePool`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PushErrorKind {
    /// The pool has already closed for shutdown.
    Closed,
    /// Starting the first required OS worker thread failed; the caller's exact
    /// task is returned without modifying queue state so later calls can retry.
    WorkerSpawnFailed,
}

struct Queue {
    /// Callers that already hold a `ComputePermit` (background workers and
    /// async local fallback retries). Always drained before `local` so
    /// permitted work can never starve or deadlock behind unpermitted jobs.
    permitted: VecDeque<ComputeTask>,
    /// Direct local RPC fast-path jobs waiting in strict FIFO order.
    local: VecDeque<LocalTask>,
    work_idle: usize,
    capacity_idle: usize,
    /// At most one idle worker is briefly spinning before kernel park.
    spinning: bool,
    /// Number of successfully created OS workers currently alive in `threads`.
    live_workers: usize,
    /// Unassigned indices into `Shared::worker_pauses`. Each live or in-flight
    /// worker exclusively owns one slot; failed spawns return their slot here
    /// while `next_worker_id` stays monotonic for thread naming/diagnostics.
    free_pause_slots: Vec<usize>,
    next_worker_id: usize,
    closed: bool,
}

impl Queue {
    /// Reserve a diagnostic worker ID and an exclusive `Pause` slot when queued
    /// work exceeds all idle/spinning workers and a slot remains free.
    fn maybe_claim_spawn(&mut self) -> Option<(usize, usize)> {
        let total_idle = self
            .work_idle
            .saturating_add(self.capacity_idle)
            .saturating_add(usize::from(self.spinning));
        let pending = self.permitted.len().saturating_add(self.local.len());
        if !self.free_pause_slots.is_empty() && pending > total_idle {
            let slot = self.free_pause_slots.pop()?;
            self.next_worker_id = self.next_worker_id.saturating_add(1);
            Some((self.next_worker_id, slot))
        } else {
            None
        }
    }
}

/// Returns a reserved `Pause` slot to `Queue::free_pause_slots` if spawning the
/// OS worker fails or unwinds before the thread becomes live.
struct PauseSlotGuard<'a> {
    queue: &'a Mutex<Queue>,
    slot: Option<usize>,
}

impl<'a> PauseSlotGuard<'a> {
    fn new(queue: &'a Mutex<Queue>, slot: usize) -> Self {
        Self {
            queue,
            slot: Some(slot),
        }
    }

    fn commit(mut self) {
        self.slot = None;
    }
}

impl Drop for PauseSlotGuard<'_> {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            self.queue.lock().free_pause_slots.push(slot);
        }
    }
}

struct Shared {
    worker_pauses: Arc<[Pause]>,
    has_worker: AtomicBool,
    closed_flag: AtomicBool,
    local_queued: AtomicUsize,
    permitted_queued: AtomicUsize,
    capacity_epoch: AtomicU64,
    waiting_capacity: AtomicUsize,
    queue: Mutex<Queue>,
    work_ready: Condvar,
    capacity_ready: Condvar,
}

/// Lock-free wake handle attached to [`super::ComputePermit`] and
/// [`super::ActivePermit`] so capacity-waiting `ComputePool` workers resume
/// immediately after capacity is released, without snowballing into async
/// fallback tasks.
#[derive(Clone)]
pub(crate) struct CapacitySignal {
    shared: Arc<Shared>,
}

impl CapacitySignal {
    pub(in crate::authority) fn notify(&self) {
        self.shared.capacity_epoch.fetch_add(1, Ordering::SeqCst);
        if self.shared.waiting_capacity.load(Ordering::SeqCst) > 0 {
            let _guard = self.shared.queue.lock();
            self.shared.capacity_ready.notify_all();
        }
    }
}

#[cfg(test)]
pub(super) type SpawnHook = Arc<dyn Fn(usize) -> Option<std::io::Result<()>> + Send + Sync>;

/// Bounded lazy-spawning OS worker pool owned by one [`super::Pool`] generation.
///
/// Worker threads never retain `Arc<Pool>` across idle waits, so dropping the
/// pool cleanly closes the queue and joins every spawned OS thread with no
/// reference cycle.
///
/// Lock order: `first_worker` -> `threads` -> `queue`.
/// The first worker is established and committed in the same `queue` transition
/// that accepts the caller's task, so a cold-start thread creation failure can
/// only return that caller's own task and never strands acknowledged work.
pub(crate) struct ComputePool {
    shared: Arc<Shared>,
    first_worker: Mutex<()>,
    threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
    #[cfg(test)]
    spawn_hook: Mutex<Option<SpawnHook>>,
}

impl ComputePool {
    pub(crate) fn new(max_threads: usize) -> Self {
        let max_threads = max_threads.max(1);
        let worker_pauses: Arc<[Pause]> = (0..max_threads).map(|_| Pause::new()).collect();
        Self {
            shared: Arc::new(Shared {
                worker_pauses,
                has_worker: AtomicBool::new(false),
                closed_flag: AtomicBool::new(false),
                local_queued: AtomicUsize::new(0),
                permitted_queued: AtomicUsize::new(0),
                capacity_epoch: AtomicU64::new(0),
                waiting_capacity: AtomicUsize::new(0),
                queue: Mutex::new(Queue {
                    permitted: VecDeque::new(),
                    local: VecDeque::new(),
                    work_idle: 0,
                    capacity_idle: 0,
                    spinning: false,
                    live_workers: 0,
                    free_pause_slots: (0..max_threads).rev().collect(),
                    next_worker_id: 0,
                    closed: false,
                }),
                work_ready: Condvar::new(),
                capacity_ready: Condvar::new(),
            }),
            first_worker: Mutex::new(()),
            threads: Mutex::new(Vec::new()),
            #[cfg(test)]
            spawn_hook: Mutex::new(None),
        }
    }

    pub(super) fn worker_pauses(&self) -> Arc<[Pause]> {
        Arc::clone(&self.shared.worker_pauses)
    }

    pub(crate) fn signal(&self) -> CapacitySignal {
        CapacitySignal {
            shared: Arc::clone(&self.shared),
        }
    }

    #[cfg(test)]
    pub(in crate::authority) fn capacity_epoch(&self) -> u64 {
        self.shared.capacity_epoch.load(Ordering::SeqCst)
    }

    pub(super) fn notify_capacity(&self) {
        self.signal().notify();
    }

    #[cfg(test)]
    pub(super) fn set_spawn_hook(&self, hook: Option<SpawnHook>) {
        *self.spawn_hook.lock() = hook;
    }

    fn spawn_worker_thread(
        &self,
        id: usize,
        slot: usize,
    ) -> std::io::Result<std::thread::JoinHandle<()>> {
        #[cfg(test)]
        {
            let hook = self.spawn_hook.lock().clone();
            if let Some(hook) = hook
                && let Some(Err(error)) = hook(id)
            {
                return Err(error);
            }
        }
        let shared = Arc::clone(&self.shared);
        let pause = self
            .shared
            .worker_pauses
            .get(slot)
            .cloned()
            .unwrap_or_default();
        std::thread::Builder::new()
            .name(format!("TxPoolCpu-{id}"))
            .spawn(move || worker_loop(shared, pause))
    }

    fn spawn_extra_worker(&self, id: usize, slot: usize) {
        let guard = PauseSlotGuard::new(&self.shared.queue, slot);
        if let Ok(handle) = self.spawn_worker_thread(id, slot) {
            guard.commit();
            self.threads.lock().push(handle);
            let mut q = self.shared.queue.lock();
            q.live_workers = q.live_workers.saturating_add(1);
            if q.closed {
                self.shared.work_ready.notify_all();
            }
        }
    }

    /// Cold-start path: establish the first live OS worker and commit `task`
    /// inside one `queue` transition so no caller is acknowledged before a live
    /// worker exists, and spawn failure returns only this caller's exact task.
    fn push_cold<T>(
        &self,
        task: T,
        enqueue: impl FnOnce(&mut Queue, &Shared, T),
        push_warm: impl FnOnce(&Self, T) -> Result<(), (PushErrorKind, T)>,
    ) -> Result<(), (PushErrorKind, T)> {
        let _startup = self.first_worker.lock();
        if self.shared.has_worker.load(Ordering::SeqCst) {
            drop(_startup);
            return push_warm(self, task);
        }
        let (id, slot) = {
            let mut q = self.shared.queue.lock();
            if q.closed {
                return Err((PushErrorKind::Closed, task));
            }
            debug_assert_eq!(q.live_workers, 0);
            let Some(slot) = q.free_pause_slots.pop() else {
                return Err((PushErrorKind::WorkerSpawnFailed, task));
            };
            q.next_worker_id = q.next_worker_id.saturating_add(1);
            (q.next_worker_id, slot)
        };
        let guard = PauseSlotGuard::new(&self.shared.queue, slot);
        let handle = match self.spawn_worker_thread(id, slot) {
            Ok(handle) => {
                guard.commit();
                handle
            }
            Err(_) => return Err((PushErrorKind::WorkerSpawnFailed, task)),
        };
        self.threads.lock().push(handle);
        let mut q = self.shared.queue.lock();
        q.live_workers = q.live_workers.saturating_add(1);
        if q.closed {
            self.shared.work_ready.notify_all();
            return Err((PushErrorKind::Closed, task));
        }
        self.shared.has_worker.store(true, Ordering::SeqCst);
        enqueue(&mut q, &self.shared, task);
        if q.work_idle > 0 {
            self.shared.work_ready.notify_one();
        }
        Ok(())
    }

    pub(crate) fn push_permitted(
        &self,
        task: ComputeTask,
    ) -> Result<(), (PushErrorKind, ComputeTask)> {
        if !self.shared.has_worker.load(Ordering::SeqCst) {
            return self.push_cold(
                task,
                |q, shared, task| {
                    q.permitted.push_back(task);
                    shared.permitted_queued.fetch_add(1, Ordering::SeqCst);
                },
                Self::push_permitted_warm,
            );
        }
        self.push_permitted_warm(task)
    }

    fn push_permitted_warm(&self, task: ComputeTask) -> Result<(), (PushErrorKind, ComputeTask)> {
        let need_spawn = {
            let mut q = self.shared.queue.lock();
            if q.closed {
                return Err((PushErrorKind::Closed, task));
            }
            q.permitted.push_back(task);
            self.shared.permitted_queued.fetch_add(1, Ordering::SeqCst);
            if q.work_idle > 0 {
                self.shared.work_ready.notify_one();
                None
            } else if q.capacity_idle > 0 {
                self.shared.capacity_ready.notify_one();
                None
            } else {
                q.maybe_claim_spawn()
            }
        };
        if let Some((id, slot)) = need_spawn {
            self.spawn_extra_worker(id, slot);
        }
        Ok(())
    }

    pub(super) fn push_local(&self, task: LocalTask) -> Result<(), (PushErrorKind, LocalTask)> {
        if !self.shared.has_worker.load(Ordering::SeqCst) {
            return self.push_cold(
                task,
                |q, shared, task| {
                    q.local.push_back(task);
                    shared.local_queued.fetch_add(1, Ordering::SeqCst);
                },
                Self::push_local_warm,
            );
        }
        self.push_local_warm(task)
    }

    fn push_local_warm(&self, task: LocalTask) -> Result<(), (PushErrorKind, LocalTask)> {
        let need_spawn = {
            let mut q = self.shared.queue.lock();
            if q.closed {
                return Err((PushErrorKind::Closed, task));
            }
            q.local.push_back(task);
            self.shared.local_queued.fetch_add(1, Ordering::SeqCst);
            if q.work_idle > 0 {
                self.shared.work_ready.notify_one();
                None
            } else {
                q.maybe_claim_spawn()
            }
        };
        if let Some((id, slot)) = need_spawn {
            self.spawn_extra_worker(id, slot);
        }
        Ok(())
    }

    /// Execute a synchronous closure on a dedicated worker for a caller that
    /// already holds a [`super::ComputePermit`], propagating panics to the caller.
    pub(crate) async fn run_permitted<T: Send + 'static>(
        &self,
        operation: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, Error> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let task: ComputeTask = Box::new(move || {
            let _ = tx.send(std::panic::catch_unwind(AssertUnwindSafe(operation)));
        });
        if let Err((kind, task)) = self.push_permitted(task) {
            drop(task);
            return Err(match kind {
                PushErrorKind::Closed => Error::Closed,
                PushErrorKind::WorkerSpawnFailed => {
                    Error::Full("compute worker unavailable".into())
                }
            });
        }
        match rx.await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(payload)) => std::panic::resume_unwind(payload),
            Err(_) => Err(Error::Closed),
        }
    }
}

impl Drop for ComputePool {
    fn drop(&mut self) {
        self.shared.closed_flag.store(true, Ordering::SeqCst);
        let (leftover_permitted, leftover_local): (Vec<ComputeTask>, Vec<LocalTask>) = {
            let mut q = self.shared.queue.lock();
            q.closed = true;
            let permitted_len = q.permitted.len();
            let permitted = if permitted_len > 0 {
                self.shared
                    .permitted_queued
                    .fetch_sub(permitted_len, Ordering::SeqCst);
                q.permitted.drain(..).collect()
            } else {
                Vec::new()
            };
            let local_len = q.local.len();
            let local = if local_len > 0 {
                self.shared
                    .local_queued
                    .fetch_sub(local_len, Ordering::SeqCst);
                q.local.drain(..).collect()
            } else {
                Vec::new()
            };
            self.shared.work_ready.notify_all();
            self.shared.capacity_ready.notify_all();
            (permitted, local)
        };
        drop(leftover_permitted);
        drop(leftover_local);
        let current = std::thread::current().id();
        let handles: Vec<_> = self.threads.lock().drain(..).collect();
        for handle in handles {
            if handle.thread().id() != current {
                let _ = handle.join();
            }
        }
    }
}

fn wait_for_capacity(shared: &Shared, q: &mut MutexGuard<'_, Queue>, epoch: u64) {
    shared.waiting_capacity.fetch_add(1, Ordering::SeqCst);
    while !q.closed
        && q.permitted.is_empty()
        && shared.capacity_epoch.load(Ordering::SeqCst) == epoch
    {
        q.capacity_idle = q.capacity_idle.saturating_add(1);
        shared.capacity_ready.wait(q);
        q.capacity_idle = q.capacity_idle.saturating_sub(1);
    }
    shared.waiting_capacity.fetch_sub(1, Ordering::SeqCst);
}

fn spin_briefly_for_local<'a>(
    shared: &'a Shared,
    mut q: MutexGuard<'a, Queue>,
) -> MutexGuard<'a, Queue> {
    q.spinning = true;
    drop(q);
    if let Some(deadline) = Instant::now().checked_add(LOCAL_IDLE_SPIN) {
        while !shared.closed_flag.load(Ordering::SeqCst)
            && shared.local_queued.load(Ordering::SeqCst) == 0
            && shared.permitted_queued.load(Ordering::SeqCst) == 0
            && Instant::now() < deadline
        {
            std::hint::spin_loop();
        }
    }
    let mut q = shared.queue.lock();
    q.spinning = false;
    q
}

struct WorkerPauseGuard;

impl Drop for WorkerPauseGuard {
    fn drop(&mut self) {
        WORKER_PAUSE.with(|slot| *slot.borrow_mut() = None);
    }
}

fn worker_loop(shared: Arc<Shared>, pause: Pause) {
    WORKER_PAUSE.with(|slot| *slot.borrow_mut() = Some(pause));
    let _pause_guard = WorkerPauseGuard;
    let mut q = shared.queue.lock();
    let mut should_spin = false;
    loop {
        if let Some(task) = q.permitted.pop_front() {
            shared.permitted_queued.fetch_sub(1, Ordering::SeqCst);
            drop(q);
            let _ = std::panic::catch_unwind(AssertUnwindSafe(task));
            should_spin = false;
            q = shared.queue.lock();
            continue;
        }
        if let Some(mut task) = q.local.pop_front() {
            shared.local_queued.fetch_sub(1, Ordering::SeqCst);
            let epoch = shared.capacity_epoch.load(Ordering::SeqCst);
            drop(q);
            let retry = matches!(
                std::panic::catch_unwind(AssertUnwindSafe(&mut task)),
                Ok(LocalStep::RetryOnCapacity)
            );
            if !retry {
                // Releasing the last owner of a task can close this queue.
                drop(task);
                should_spin = true;
                q = shared.queue.lock();
                continue;
            }
            q = shared.queue.lock();
            if q.closed {
                drop(q);
                drop(task);
                return;
            }
            q.local.push_front(task);
            shared.local_queued.fetch_add(1, Ordering::SeqCst);
            if q.permitted.is_empty() {
                wait_for_capacity(&shared, &mut q, epoch);
            }
            should_spin = false;
            continue;
        }
        if q.closed {
            return;
        }
        let other_busy = q
            .live_workers
            .saturating_sub(1)
            .saturating_sub(q.work_idle)
            .saturating_sub(q.capacity_idle);
        if should_spin && !q.spinning && other_busy == 0 && q.capacity_idle == 0 {
            should_spin = false;
            q = spin_briefly_for_local(&shared, q);
            continue;
        }
        q.work_idle = q.work_idle.saturating_add(1);
        shared.work_ready.wait(&mut q);
        q.work_idle = q.work_idle.saturating_sub(1);
    }
}

#[cfg(test)]
#[path = "../../tests/authority/compute.rs"]
mod tests;
