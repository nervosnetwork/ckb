//! Dedicated bounded OS compute workers, compute permits, and scoped VM
//! verification pause control shared by `runtime` and `service`.
//!
//! This module has zero upward dependencies into `pool` or `service`.

use crate::util::OnDrop;
use ckb_script::ChunkCommand;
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
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

/// Failure dispatching or executing synchronous compute work on [`ComputePool`].
///
/// Queue insertion returns `Result<(), (ComputeError, T)>` so callers reclaim
/// unqueued tasks intact; [`ComputePool::run_permitted`] returns
/// `Result<T, ComputeError>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ComputeError {
    /// The compute pool has already closed for shutdown.
    Closed,
    /// Starting the first required OS worker thread failed.
    WorkerSpawnFailed,
}

impl From<ComputeError> for crate::core::entry::Error {
    fn from(value: ComputeError) -> Self {
        match value {
            ComputeError::Closed => Self::Closed,
            ComputeError::WorkerSpawnFailed => Self::Full("compute worker unavailable".into()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PauseScope {
    External,
    Background,
    BlockScripts,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PauseFlags {
    external: bool,
    block_background: bool,
    block_script: bool,
    stopped: bool,
}

impl PauseFlags {
    fn command(self, paused: bool) -> ChunkCommand {
        if self.stopped {
            ChunkCommand::Stop
        } else if paused {
            ChunkCommand::Suspend
        } else {
            ChunkCommand::Resume
        }
    }

    fn background(self) -> ChunkCommand {
        self.command(self.external || self.block_background || self.block_script)
    }

    fn local(self) -> ChunkCommand {
        self.command(self.external || self.block_script)
    }
}

struct VerificationControlInner {
    flags: Mutex<PauseFlags>,
    background: watch::Sender<ChunkCommand>,
    local: watch::Sender<ChunkCommand>,
    local_pauses: Arc<[Pause]>,
}

/// Scoped pause control separating background queue workers from local RPC
/// submission (`External` and `BlockScripts` pause both; `Background` pauses
/// only queue workers; `stop()` is terminal).
#[derive(Clone)]
pub(crate) struct VerificationControl(Arc<VerificationControlInner>);

impl VerificationControl {
    pub(crate) fn channel(
        command: ChunkCommand,
        local_pauses: Arc<[Pause]>,
    ) -> (
        Self,
        watch::Receiver<ChunkCommand>,
        watch::Receiver<ChunkCommand>,
    ) {
        let initial = PauseFlags {
            external: matches!(command, ChunkCommand::Suspend),
            stopped: matches!(command, ChunkCommand::Stop),
            ..PauseFlags::default()
        };
        let (background, bg_rx) = watch::channel(initial.background());
        let (local, local_rx) = watch::channel(initial.local());
        let control = Self(Arc::new(VerificationControlInner {
            flags: Mutex::new(initial),
            background,
            local,
            local_pauses,
        }));
        if initial.local() != ChunkCommand::Resume {
            control.interrupt_local_pauses();
        }
        (control, bg_rx, local_rx)
    }

    fn interrupt_local_pauses(&self) {
        for pause in self.0.local_pauses.iter() {
            pause.interrupt();
        }
    }

    pub(crate) fn set_paused(&self, scope: PauseScope, paused: bool) -> Result<(), ComputeError> {
        let mut flags = self.0.flags.lock();
        if flags.stopped || self.0.background.is_closed() {
            return Err(ComputeError::Closed);
        }
        match scope {
            PauseScope::External => flags.external = paused,
            PauseScope::Background => flags.block_background = paused,
            PauseScope::BlockScripts => flags.block_script = paused,
        }
        let local_next = flags.local();
        for (sender, next) in [
            (&self.0.background, flags.background()),
            (&self.0.local, local_next.clone()),
        ] {
            sender.send_if_modified(|current| {
                let changed = *current != next;
                *current = next;
                changed
            });
        }
        // Interrupt synchronous local compute workers AFTER publishing `local`
        // so every worker's Dekker check (`pause.free()` then `local.borrow()`)
        // is guaranteed to observe either the interrupt or the non-Resume state.
        if local_next != ChunkCommand::Resume {
            self.interrupt_local_pauses();
        }
        Ok(())
    }

    pub(in crate::runtime) fn stop(&self) {
        let mut flags = self.0.flags.lock();
        flags.stopped = true;
        self.0.background.send_replace(ChunkCommand::Stop);
        self.0.local.send_replace(ChunkCommand::Stop);
        self.interrupt_local_pauses();
    }

    #[cfg(feature = "internal")]
    pub(crate) fn subscribe(&self) -> watch::Receiver<ChunkCommand> {
        self.0.background.subscribe()
    }

    #[cfg(feature = "internal")]
    pub(crate) fn subscribe_local(&self) -> watch::Receiver<ChunkCommand> {
        self.0.local.subscribe()
    }
}

/// Computation admitted through the pool's capacity and pause gate. The owned
/// permit stays with the caller while synchronous or asynchronous work runs.
pub(crate) struct ComputePermit {
    permit: Option<OwnedSemaphorePermit>,
    signal: CapacitySignal,
}

impl ComputePermit {
    pub(in crate::runtime) fn new(permit: OwnedSemaphorePermit, signal: CapacitySignal) -> Self {
        Self {
            permit: Some(permit),
            signal,
        }
    }
}

impl Drop for ComputePermit {
    fn drop(&mut self) {
        // Release the semaphore permit before notifying capacity waiters so an
        // awakened worker immediately observes the freed slot.
        self.permit = None;
        self.signal.notify();
    }
}

/// Borrows a background worker's optional [`ComputePermit`] across `VmRunner`
/// slices so `ChunkCommand::Suspend` releases `self.cpu` back to local RPCs
/// and re-acquires it before resuming VM execution.
pub(in crate::runtime) struct PermitLease<'a> {
    permit: &'a mut Option<ComputePermit>,
    semaphore: &'a Arc<Semaphore>,
    signal: CapacitySignal,
}

impl<'a> PermitLease<'a> {
    pub(in crate::runtime) fn new(
        permit: &'a mut Option<ComputePermit>,
        semaphore: &'a Arc<Semaphore>,
        signal: CapacitySignal,
    ) -> Self {
        Self {
            permit,
            semaphore,
            signal,
        }
    }

    pub(in crate::runtime) fn is_held(&self) -> bool {
        self.permit.is_some()
    }

    pub(in crate::runtime) fn release(&mut self) {
        drop(self.permit.take());
    }

    pub(in crate::runtime) async fn acquire(&mut self) -> Result<(), ()> {
        if self.permit.is_some() {
            return Ok(());
        }
        let permit = Arc::clone(self.semaphore)
            .acquire_owned()
            .await
            .map_err(|_| ())?;
        *self.permit = Some(ComputePermit::new(permit, self.signal.clone()));
        Ok(())
    }
}

thread_local! {
    /// Per-worker reusable VM pause token installed on each `ComputePool` OS
    /// thread so synchronous local script verification can be cooperatively
    /// interrupted by `VerificationControl` without any heap allocation or lock.
    static WORKER_PAUSE: RefCell<Option<Pause>> = const { RefCell::new(None) };
}

/// Return the reusable VM [`Pause`] token belonging to the current `ComputePool`
/// OS worker thread, if executing on one.
pub(in crate::runtime) fn current_worker_pause() -> Option<Pause> {
    WORKER_PAUSE.with(|slot| slot.borrow().clone())
}

/// Brief single-worker adaptive spin before sleeping in the kernel after a
/// local RPC task finishes. Cuts cross-thread wake latency on serial RPC
/// workloads while keeping idle CPU at zero and bounding spinning to one core.
const LOCAL_IDLE_SPIN: Duration = Duration::from_micros(100);

type ComputeTask = Box<dyn FnOnce() + Send + 'static>;

/// Pending synchronous work dispatched onto [`ComputePool`] for a caller that
/// already holds a [`ComputePermit`]. Resumes worker panics on poll completion.
pub(in crate::runtime) struct PermittedTask<T> {
    rx: tokio::sync::oneshot::Receiver<std::thread::Result<T>>,
}

#[cfg(test)]
impl<T> PermittedTask<T> {
    pub(in crate::runtime) fn from_receiver(
        rx: tokio::sync::oneshot::Receiver<std::thread::Result<T>>,
    ) -> Self {
        Self { rx }
    }
}

impl<T> std::future::Future for PermittedTask<T> {
    type Output = Result<T, ComputeError>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.rx)
            .poll(cx)
            .map(|completed| match completed {
                Ok(Ok(value)) => Ok(value),
                Ok(Err(payload)) => std::panic::resume_unwind(payload),
                Err(_) => Err(ComputeError::Closed),
            })
    }
}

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

trait PoolTask: Sized {
    /// Permitted tasks already hold a `ComputePermit` and may wake
    /// capacity-parked workers; unpermitted local tasks may not.
    const WAKE_CAPACITY: bool;

    fn enqueue(self, q: &mut Queue, shared: &Shared);
}

impl PoolTask for ComputeTask {
    const WAKE_CAPACITY: bool = true;

    fn enqueue(self, q: &mut Queue, shared: &Shared) {
        q.permitted.push_back(self);
        shared.activity_epoch.fetch_add(1, Ordering::Release);
    }
}

impl PoolTask for LocalTask {
    const WAKE_CAPACITY: bool = false;

    fn enqueue(self, q: &mut Queue, shared: &Shared) {
        q.local.push_back(self);
        shared.activity_epoch.fetch_add(1, Ordering::Release);
    }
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

struct Shared {
    worker_pauses: Arc<[Pause]>,
    has_worker: AtomicBool,
    /// Monotonic signal bumped under `queue` on every enqueue and on close so a
    /// briefly spinning idle worker exits without mirroring queue lengths.
    /// Kept strictly separate from `capacity_epoch` so ordinary local enqueues
    /// never wake or spin capacity-parked workers.
    activity_epoch: AtomicU64,
    capacity_epoch: AtomicU64,
    waiting_capacity: AtomicUsize,
    queue: Mutex<Queue>,
    work_ready: Condvar,
    capacity_ready: Condvar,
}

impl Shared {
    fn notify_capacity(&self) {
        self.capacity_epoch.fetch_add(1, Ordering::SeqCst);
        if self.waiting_capacity.load(Ordering::SeqCst) > 0 {
            let _guard = self.queue.lock();
            self.capacity_ready.notify_all();
        }
    }
}

/// Lock-free wake handle attached to [`ComputePermit`] and `ActivePermit` so
/// capacity-waiting `ComputePool` workers resume immediately after capacity is
/// released, without snowballing into async fallback tasks.
#[derive(Clone)]
pub(in crate::runtime) struct CapacitySignal {
    shared: Arc<Shared>,
}

impl CapacitySignal {
    pub(in crate::runtime) fn notify(&self) {
        self.shared.notify_capacity();
    }
}

#[cfg(test)]
pub(in crate::runtime) type SpawnHook =
    Arc<dyn Fn(usize) -> Option<std::io::Result<()>> + Send + Sync>;

/// Bounded lazy-spawning OS worker pool owned by one `Pool` generation.
///
/// Worker threads never retain `Arc<Pool>` across idle waits, so dropping the
/// pool cleanly closes the queue and joins every spawned OS thread with no
/// reference cycle.
///
/// Lock order: `first_worker` -> `threads` -> `queue`.
/// The first worker is established and committed in the same `queue` transition
/// that accepts the caller's task, so a cold-start thread creation failure can
/// only return that caller's own task and never strands acknowledged work.
pub(in crate::runtime) struct ComputePool {
    shared: Arc<Shared>,
    first_worker: Mutex<()>,
    threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
    #[cfg(test)]
    spawn_hook: Mutex<Option<SpawnHook>>,
}

impl ComputePool {
    pub(in crate::runtime) fn new(max_threads: usize) -> Self {
        let max_threads = max_threads.max(1);
        let worker_pauses: Arc<[Pause]> = (0..max_threads).map(|_| Pause::new()).collect();
        Self {
            shared: Arc::new(Shared {
                worker_pauses,
                has_worker: AtomicBool::new(false),
                activity_epoch: AtomicU64::new(0),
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

    pub(in crate::runtime) fn worker_pauses(&self) -> Arc<[Pause]> {
        Arc::clone(&self.shared.worker_pauses)
    }

    pub(in crate::runtime) fn signal(&self) -> CapacitySignal {
        CapacitySignal {
            shared: Arc::clone(&self.shared),
        }
    }

    pub(in crate::runtime) fn notify_capacity(&self) {
        self.shared.notify_capacity();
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

    fn spawn_registered_worker(
        &self,
        id: usize,
        slot: usize,
    ) -> std::io::Result<MutexGuard<'_, Queue>> {
        let mut slot_guard = OnDrop::new(|| self.shared.queue.lock().free_pause_slots.push(slot));
        let handle = self.spawn_worker_thread(id, slot)?;
        slot_guard.disarm();
        self.threads.lock().push(handle);
        let mut q = self.shared.queue.lock();
        q.live_workers = q.live_workers.saturating_add(1);
        Ok(q)
    }

    fn spawn_extra_worker(&self, id: usize, slot: usize) {
        if let Ok(q) = self.spawn_registered_worker(id, slot)
            && q.closed
        {
            self.shared.work_ready.notify_all();
        }
    }

    /// Cold-start path: establish the first live OS worker and commit `task`
    /// inside one `queue` transition so no caller is acknowledged before a live
    /// worker exists, and spawn failure returns only this caller's exact task.
    fn push_cold<T: PoolTask>(&self, task: T) -> Result<(), (ComputeError, T)> {
        let _startup = self.first_worker.lock();
        if self.shared.has_worker.load(Ordering::SeqCst) {
            drop(_startup);
            return self.push_warm(task);
        }
        let (id, slot) = {
            let mut q = self.shared.queue.lock();
            if q.closed {
                return Err((ComputeError::Closed, task));
            }
            debug_assert_eq!(q.live_workers, 0);
            let Some(slot) = q.free_pause_slots.pop() else {
                return Err((ComputeError::WorkerSpawnFailed, task));
            };
            q.next_worker_id = q.next_worker_id.saturating_add(1);
            (q.next_worker_id, slot)
        };
        let Ok(mut q) = self.spawn_registered_worker(id, slot) else {
            return Err((ComputeError::WorkerSpawnFailed, task));
        };
        if q.closed {
            self.shared.work_ready.notify_all();
            return Err((ComputeError::Closed, task));
        }
        self.shared.has_worker.store(true, Ordering::SeqCst);
        task.enqueue(&mut q, &self.shared);
        if q.work_idle > 0 {
            self.shared.work_ready.notify_one();
        }
        Ok(())
    }

    fn push_warm<T: PoolTask>(&self, task: T) -> Result<(), (ComputeError, T)> {
        let need_spawn = {
            let mut q = self.shared.queue.lock();
            if q.closed {
                return Err((ComputeError::Closed, task));
            }
            task.enqueue(&mut q, &self.shared);
            if q.work_idle > 0 {
                self.shared.work_ready.notify_one();
                None
            } else if T::WAKE_CAPACITY && q.capacity_idle > 0 {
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

    fn push_task<T: PoolTask>(&self, task: T) -> Result<(), (ComputeError, T)> {
        if !self.shared.has_worker.load(Ordering::SeqCst) {
            self.push_cold(task)
        } else {
            self.push_warm(task)
        }
    }

    fn push_permitted(&self, task: ComputeTask) -> Result<(), (ComputeError, ComputeTask)> {
        self.push_task(task)
    }

    pub(in crate::runtime) fn push_local(
        &self,
        task: LocalTask,
    ) -> Result<(), (ComputeError, LocalTask)> {
        self.push_task(task)
    }

    /// Enqueue a synchronous closure on a dedicated worker for a caller that
    /// already holds a [`ComputePermit`], returning a [`PermittedTask`] handle
    /// that can be polled alongside cancellation/timeout futures.
    pub(in crate::runtime) fn spawn_permitted<T: Send + 'static>(
        &self,
        operation: impl FnOnce() -> T + Send + 'static,
    ) -> Result<PermittedTask<T>, ComputeError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let task: ComputeTask = Box::new(move || {
            let _ = tx.send(std::panic::catch_unwind(AssertUnwindSafe(operation)));
        });
        if let Err((error, task)) = self.push_permitted(task) {
            drop(task);
            return Err(error);
        }
        Ok(PermittedTask { rx })
    }

    /// Execute a synchronous closure on a dedicated worker for a caller that
    /// already holds a [`ComputePermit`], propagating panics to the caller.
    pub(in crate::runtime) async fn run_permitted<T: Send + 'static>(
        &self,
        operation: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, ComputeError> {
        self.spawn_permitted(operation)?.await
    }
}

impl Drop for ComputePool {
    fn drop(&mut self) {
        let (leftover_permitted, leftover_local): (Vec<ComputeTask>, Vec<LocalTask>) = {
            let mut q = self.shared.queue.lock();
            q.closed = true;
            self.shared.activity_epoch.fetch_add(1, Ordering::Release);
            let permitted = q.permitted.drain(..).collect();
            let local = q.local.drain(..).collect();
            self.shared.work_ready.notify_all();
            self.shared.capacity_ready.notify_all();
            (permitted, local)
        };
        drop((leftover_permitted, leftover_local));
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
    let observed = shared.activity_epoch.load(Ordering::Acquire);
    q.spinning = true;
    drop(q);
    if let Some(deadline) = Instant::now().checked_add(LOCAL_IDLE_SPIN) {
        while shared.activity_epoch.load(Ordering::Acquire) == observed && Instant::now() < deadline
        {
            std::hint::spin_loop();
        }
    }
    let mut q = shared.queue.lock();
    q.spinning = false;
    q
}

fn worker_loop(shared: Arc<Shared>, pause: Pause) {
    WORKER_PAUSE.with(|slot| *slot.borrow_mut() = Some(pause));
    let _pause_guard = OnDrop::new(|| WORKER_PAUSE.with(|slot| *slot.borrow_mut() = None));
    let mut q = shared.queue.lock();
    let mut should_spin = false;
    loop {
        if let Some(task) = q.permitted.pop_front() {
            drop(q);
            let _ = std::panic::catch_unwind(AssertUnwindSafe(task));
            should_spin = false;
            q = shared.queue.lock();
            continue;
        }
        if let Some(mut task) = q.local.pop_front() {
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
#[path = "../tests/authority/compute.rs"]
mod tests;
