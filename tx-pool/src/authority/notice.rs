//! Immutable, bounded notices are appended with the owner commit and published
//! serially after its guards open. There is no preallocated sequence gap.

mod effect;
mod endpoints;

pub(super) use effect::{Effect, RelayRejectPolicy};
pub(crate) use endpoints::Endpoints;

#[cfg(test)]
use effect::{MAX_DYNAMIC_REJECT_TEXT_BYTES, bound_reject_diagnostic};
#[cfg(test)]
use endpoints::RecentWrites;

use super::{
    budget::Limits,
    model::{Error, FullReason},
};
use crate::util::{OnDrop, block_offload, compact_packed};
use ckb_types::packed::Byte32;
use ckb_util::parking_lot::{Condvar, Mutex, MutexGuard};
use std::{
    collections::{BTreeMap, VecDeque},
    mem::size_of,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// Bound one endpoint handoff; each batch still settles and releases separately.
const PUBLISH_BATCH_LIMIT: usize = 32;
/// Floor for per-batch byte budgets so tiny test configurations can still carry one effect.
const MIN_BATCH_BUDGET_BYTES: usize = 4096;

#[cfg(test)]
#[path = "../tests/authority/notice.rs"]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Class {
    Remote,
    Trusted,
    Critical,
}

#[derive(Clone, Copy, Default)]
struct Charge {
    items: usize,
    bytes: usize,
}

impl Charge {
    fn add(self, rhs: Self) -> Option<Self> {
        Some(Self {
            items: self.items.checked_add(rhs.items)?,
            bytes: self.bytes.checked_add(rhs.bytes)?,
        })
    }

    fn sub(self, rhs: Self) -> Option<Self> {
        Some(Self {
            items: self.items.checked_sub(rhs.items)?,
            bytes: self.bytes.checked_sub(rhs.bytes)?,
        })
    }

    fn fits(self, rhs: Self) -> bool {
        self.items <= rhs.items && self.bytes <= rhs.bytes
    }
}

#[derive(Clone, Copy)]
struct Quota {
    used: Charge,
    limit: Charge,
}

impl Quota {
    fn new(limit: Charge) -> Self {
        Self {
            used: Charge::default(),
            limit,
        }
    }
}

/// Remote batches also consume ordinary and total capacity; trusted batches
/// consume ordinary and total, leaving the remaining headroom for critical work.
#[derive(Clone, Copy)]
struct NoticeBudget {
    remote: Quota,
    ordinary: Quota,
    total: Quota,
}

impl NoticeBudget {
    fn charged_by(&mut self, class: Class) -> impl Iterator<Item = &mut Quota> {
        let Self {
            remote,
            ordinary,
            total,
        } = self;
        match class {
            Class::Remote => [Some(remote), Some(ordinary), Some(total)],
            Class::Trusted => [None, Some(ordinary), Some(total)],
            Class::Critical => [None, None, Some(total)],
        }
        .into_iter()
        .flatten()
    }
}

/// Bounds one indivisible batch; `NoticeBudget` accounts for all retained batches.
struct BatchLimit {
    effects: usize,
    bytes: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DrainMode {
    /// Dedicated background publisher draining a bounded ready FIFO prefix.
    Background,
    /// Inline fast-path submitter draining only non-blocking in-memory batches.
    InlineNonBlocking,
}

enum PublishStep {
    /// Publish this ready FIFO head next.
    Publish(Arc<Batch>),
    /// No ready work remains at the FIFO head (queue empty or head unready).
    Idle,
    /// Remaining ready work, blocking head, shutdown close, or pass limit needs the publisher.
    WakeBackground,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DrainOutcome {
    progress: bool,
    wake_background: bool,
}

pub(crate) struct Batch {
    effects: Vec<Effect>,
    charge: Charge,
    class: Class,
    ready: AtomicBool,
    published: AtomicBool,
    completed: Notify,
}

impl Batch {
    #[cfg(test)]
    pub(super) fn effects(&self) -> &[Effect] {
        &self.effects
    }

    /// Open publication only after `Store::commit` has released its commit guards.
    /// An appended batch keeps its FIFO position while waiting for activation.
    pub(super) fn activate(&self, outbox: &Outbox) {
        self.ready.store(true, Ordering::SeqCst);
        outbox.notify_publisher();
    }

    /// Open publication and drain any ready non-blocking FIFO prefix inline on
    /// the calling thread when `publisher` is uncontended.
    ///
    /// Blocking external callbacks, `recent_reject` DB writes, peer bans, and
    /// block updates stay isolated on `TxPoolPublisher`. Under concurrent
    /// commits, newly ready non-blocking batches flat-combine onto the active
    /// `publisher` holder and defer behind an unready FIFO head without waking
    /// `TxPoolPublisher`.
    pub(super) fn activate_nonblocking(&self, outbox: &Outbox) {
        self.ready.store(true, Ordering::SeqCst);
        outbox.publish_nonblocking_or_defer();
    }

    pub(super) fn is_published(&self) -> bool {
        self.published.load(Ordering::SeqCst)
    }

    /// Wait for the synchronous endpoint pass and removal from the outbox.
    /// Cancelling this waiter does not remove or cancel the committed batch.
    pub(super) async fn wait(&self, outbox: &Outbox) -> Result<(), Error> {
        loop {
            let completed = self.completed.notified();
            let failed = outbox.failed.notified();
            if self.published.load(Ordering::SeqCst) {
                return Ok(());
            }
            if outbox.faulted.load(Ordering::SeqCst) {
                return Err(Error::Fault("notice publisher"));
            }
            tokio::select! {
                biased;
                _ = completed => {},
                _ = failed => {},
            }
        }
    }
}

struct State {
    queue: VecDeque<Arc<Batch>>,
    budget: NoticeBudget,
    pending: BTreeMap<Byte32, Weak<Batch>>,
    closed: bool,
}

impl State {
    fn reserve_quota(&mut self, charge: Charge, class: Class) -> Result<(), Error> {
        if self.closed {
            return Err(Error::Closed);
        }
        let mut projected = self.budget;
        for quota in projected.charged_by(class) {
            quota.used = quota
                .used
                .add(charge)
                .filter(|value| value.fits(quota.limit))
                .ok_or(Error::Full(FullReason::NoticeOutbox))?;
        }
        self.budget = projected;
        Ok(())
    }

    fn append_batch(&mut self, batch: &Arc<Batch>) {
        for effect in &batch.effects {
            if let Some((hash, _)) = effect.recent() {
                self.pending
                    .insert(compact_packed(hash), Arc::downgrade(batch));
            }
        }
        self.queue.push_back(Arc::clone(batch));
    }
}

/// Pre-sized effect batch prepared off-lock so `state.write()` only validates
/// batch limits and outbox quota before consuming it. On `Error::Full` or
/// `Error::Stale`, ownership stays with the caller for zero-copy retry and
/// off-lock drop.
pub(super) struct PreparedBatch {
    batch: Arc<Batch>,
}

impl PreparedBatch {
    pub(super) fn new(effects: Vec<Effect>, class: Class) -> Result<Option<Self>, Error> {
        if effects.is_empty() {
            return Ok(None);
        }
        let base = effects
            .capacity()
            .checked_mul(size_of::<Effect>())
            .and_then(|b| b.checked_add(size_of::<Batch>()))
            .ok_or(Error::Full("notice vector arithmetic".into()))?;
        let bytes = effects
            .iter()
            .try_fold(base, |sum, effect| sum.checked_add(effect.bytes()?))
            .ok_or(Error::Full("notice byte arithmetic".into()))?;
        Ok(Some(Self {
            batch: Arc::new(Batch {
                effects,
                charge: Charge { items: 1, bytes },
                class,
                ready: AtomicBool::new(false),
                published: AtomicBool::new(false),
                completed: Notify::new(),
            }),
        }))
    }

    #[cfg(test)]
    pub(super) fn batch_weak(&self) -> Weak<Batch> {
        Arc::downgrade(&self.batch)
    }
}

pub(super) struct Outbox {
    state: Mutex<State>,
    // Only the publisher runs blocking endpoints. Inline activation shares
    // this lease solely to drain a non-blocking, in-memory prefix.
    publisher: Mutex<Option<Endpoints>>,
    // Set when a caller sees `publisher` busy so the current holder wakes the
    // background owner upon release even if the queue looked empty earlier.
    publisher_contended: AtomicBool,
    wake_epoch: AtomicU64,
    publisher_sleeping: AtomicBool,
    wake_lock: Mutex<()>,
    wake_cond: Condvar,
    remote_batch: BatchLimit,
    trusted_batch: BatchLimit,
    critical_batch: BatchLimit,
    faulted: Arc<AtomicBool>,
    #[cfg(test)]
    pub(super) changed: Notify,
    pub(super) failed: Notify,
    pub(super) room: Notify,
}

impl Outbox {
    fn compute_budgets(limits: &Limits) -> Result<(NoticeBudget, [BatchLimit; 3]), Error> {
        (|| {
            let effects = crate::constants::MAX_POOL_MUTATION_CANDIDATES.checked_add(1)?;
            let admission_payload = limits
                .accepted
                .serialized
                .checked_add(limits.max_block_bytes)?
                .min(effects.checked_mul(limits.max_block_bytes)?);
            let admission = admission_payload
                .checked_add(effects.checked_mul(effect::PER_EFFECT_BUDGET_BYTES)?)?
                .max(MIN_BATCH_BUDGET_BYTES);
            let all_effects = limits.max_owners.checked_add(1)?;
            let critical = limits
                .accepted
                .bytes
                .checked_add(limits.pipeline.bytes)?
                .checked_add(limits.max_block_bytes)?
                .checked_add(all_effects.checked_mul(effect::PER_EFFECT_BUDGET_BYTES)?)?
                .max(MIN_BATCH_BUDGET_BYTES);
            let parents = crate::util::hash_set_max_capacity(limits.per_job.edges)?
                .checked_mul(effect::UNKNOWN_PARENT_OVERHEAD)?
                .checked_add(effect::PER_EFFECT_BUDGET_BYTES)?;
            let remote_bytes = limits
                .accepted
                .serialized
                .checked_add(limits.pipeline.bytes)?
                .checked_mul(2)?
                .max(admission)
                .max(parents);
            let trusted_bytes = admission.max(parents);
            let remote = Charge {
                items: crate::constants::EFFECT_JOURNAL_REMOTE_MAX_BATCHES,
                bytes: remote_bytes,
            };
            let ordinary = remote.add(Charge {
                items: crate::constants::EFFECT_TRUSTED_HEADROOM_BATCHES,
                bytes: trusted_bytes,
            })?;
            let total = ordinary.add(Charge {
                items: 1,
                bytes: critical,
            })?;
            Some((
                NoticeBudget {
                    remote: Quota::new(remote),
                    ordinary: Quota::new(ordinary),
                    total: Quota::new(total),
                },
                [
                    BatchLimit {
                        effects,
                        bytes: remote_bytes,
                    },
                    BatchLimit {
                        effects,
                        bytes: trusted_bytes,
                    },
                    BatchLimit {
                        effects: all_effects,
                        bytes: critical,
                    },
                ],
            ))
        })()
        .ok_or_else(|| Error::Full("notice configuration arithmetic".into()))
    }

    pub(super) fn new(limits: &Limits, faulted: Arc<AtomicBool>) -> Result<Arc<Self>, Error> {
        let (budget, [remote_batch, trusted_batch, critical_batch]) =
            Self::compute_budgets(limits)?;
        let mut queue = VecDeque::new();
        queue
            .try_reserve_exact(budget.total.limit.items)
            .map_err(|_| Error::Full("notice allocation".into()))?;
        Ok(Arc::new(Self {
            state: Mutex::new(State {
                queue,
                budget,
                pending: BTreeMap::new(),
                closed: false,
            }),
            publisher: Mutex::new(None),
            publisher_contended: AtomicBool::new(false),
            wake_epoch: AtomicU64::new(0),
            publisher_sleeping: AtomicBool::new(false),
            wake_lock: Mutex::new(()),
            wake_cond: Condvar::new(),
            remote_batch,
            trusted_batch,
            critical_batch,
            faulted,
            #[cfg(test)]
            changed: Notify::new(),
            failed: Notify::new(),
            room: Notify::new(),
        }))
    }

    /// Validate limits, reserve quota, and consume one pre-built batch under a
    /// single outbox lock. On any error, `prepared` is restored untouched so
    /// retry or off-lock drop never rebuilds or destroys effects inside
    /// `state.write()`.
    pub(super) fn commit_prepared(
        self: &Arc<Self>,
        prepared: &mut Option<PreparedBatch>,
    ) -> Result<Option<Arc<Batch>>, Error> {
        let Some(ready) = prepared.take() else {
            return Ok(None);
        };
        let batch_limit = match ready.batch.class {
            Class::Remote => &self.remote_batch,
            Class::Trusted => &self.trusted_batch,
            Class::Critical => &self.critical_batch,
        };
        if ready.batch.effects.len() > batch_limit.effects
            || ready.batch.charge.bytes > batch_limit.bytes
        {
            *prepared = Some(ready);
            return Err(Error::Full("indivisible notice batch".into()));
        }
        let mut state = self.state.lock();
        if let Err(error) = state.reserve_quota(ready.batch.charge, ready.batch.class) {
            drop(state);
            *prepared = Some(ready);
            return Err(error);
        }
        state.append_batch(&ready.batch);
        Ok(Some(ready.batch))
    }

    #[cfg(test)]
    pub(super) fn commit(
        self: &Arc<Self>,
        effects: Vec<Effect>,
        class: Class,
    ) -> Result<Option<Arc<Batch>>, Error> {
        let mut prepared = PreparedBatch::new(effects, class)?;
        self.commit_prepared(&mut prepared)
    }

    pub(super) fn pending_reject(&self, hash: &Byte32) -> Option<String> {
        let batch = self.state.lock().pending.get(hash)?.upgrade()?;
        batch.effects.iter().rev().find_map(|effect| {
            effect
                .recent()
                .filter(|(key, _)| *key == hash)
                .map(|(_, encoded)| encoded.to_owned())
        })
    }

    fn release(&self, batch: &Batch, state: &mut State) -> bool {
        let mut failed = false;
        for quota in state.budget.charged_by(batch.class) {
            if let Some(next) = quota.used.sub(batch.charge) {
                quota.used = next;
            } else {
                self.faulted.store(true, Ordering::SeqCst);
                failed = true;
            }
        }
        failed
    }

    pub(super) fn publish_metrics(&self) {
        if ckb_metrics::handle().is_none() {
            return;
        }
        let NoticeBudget {
            remote,
            ordinary,
            total,
        } = self.state.lock().budget;
        crate::metrics::publish_effect_usage(
            remote.used.items,
            remote.used.bytes,
            ordinary.used.items,
            ordinary.used.bytes,
            total.used.items,
            total.used.bytes,
        );
    }

    pub(super) fn notify_publisher(&self) {
        self.wake_epoch.fetch_add(1, Ordering::SeqCst);
        if self.publisher_sleeping.swap(false, Ordering::SeqCst) {
            let _guard = self.wake_lock.lock();
            self.wake_cond.notify_all();
        }
        #[cfg(test)]
        self.changed.notify_one();
    }

    pub(super) fn close(&self) {
        self.state.lock().closed = true;
        self.notify_publisher();
        self.room.notify_waiters();
    }

    pub(super) fn drained(&self) -> bool {
        let state = self.state.lock();
        state.closed && state.queue.is_empty() && state.budget.total.used.items == 0
    }

    #[cfg(test)]
    pub(in crate::authority) fn is_closed(&self) -> bool {
        self.state.lock().closed
    }

    fn publication_failed(&self) {
        crate::metrics::record_failure(crate::metrics::FailureBoundary::EffectPublisher);
        self.faulted.store(true, Ordering::SeqCst);
        self.failed.notify_waiters();
        self.room.notify_waiters();
        self.notify_publisher();
    }

    /// Publish one ready FIFO head, retire it and release its quota under
    /// `self.state`, inspect the next scheduling decision under the same lock,
    /// then wake completion/room waiters and drop retired payloads outside the lock.
    fn settle_batch<T>(
        &self,
        endpoints: &mut Endpoints,
        batch: &Arc<Batch>,
        inspect_next: impl FnOnce(&State, &Endpoints) -> T,
    ) -> Result<T, Error> {
        endpoints.publish_batch(&batch.effects);
        let mut state = self.state.lock();
        if !state
            .queue
            .front()
            .is_some_and(|head| Arc::ptr_eq(head, batch))
        {
            return Err(Error::Fault("notice FIFO head"));
        }
        for effect in &batch.effects {
            if let Some((hash, _)) = effect.recent()
                && state
                    .pending
                    .get(hash)
                    .is_some_and(|old| std::ptr::eq(old.as_ptr(), Arc::as_ptr(batch)))
            {
                state.pending.remove(hash);
            }
        }
        let retired = state.queue.pop_front();
        let failed = self.release(batch, &mut state);
        let next = inspect_next(&state, endpoints);
        drop(state);
        batch.published.store(true, Ordering::SeqCst);
        batch.completed.notify_waiters();
        if failed {
            self.failed.notify_waiters();
        }
        self.room.notify_waiters();
        drop(retired);
        Ok(next)
    }

    fn next_ready_head(
        state: &State,
        endpoints: &Endpoints,
        mode: DrainMode,
        can_continue: bool,
    ) -> PublishStep {
        let inline = mode == DrainMode::InlineNonBlocking;
        if inline && state.closed {
            return PublishStep::WakeBackground;
        }
        let Some(head) = state
            .queue
            .front()
            .filter(|batch| batch.ready.load(Ordering::SeqCst))
        else {
            return PublishStep::Idle;
        };
        if !can_continue || (inline && !endpoints.batch_is_nonblocking(head)) {
            return PublishStep::WakeBackground;
        }
        PublishStep::Publish(Arc::clone(head))
    }

    /// Drain a bounded leading ready FIFO prefix under the held `publisher`
    /// lease. Under [`DrainMode::InlineNonBlocking`], stops before any blocking
    /// batch, shutdown close, or `PUBLISH_BATCH_LIMIT`.
    fn drain_ready(
        &self,
        endpoints: &mut Endpoints,
        mode: DrainMode,
    ) -> Result<DrainOutcome, Error> {
        let (mut next, limit, offload) = {
            let state = self.state.lock();
            let head = match Self::next_ready_head(&state, endpoints, mode, true) {
                PublishStep::Publish(head) => head,
                PublishStep::Idle => {
                    return Ok(DrainOutcome {
                        progress: false,
                        wake_background: false,
                    });
                }
                PublishStep::WakeBackground => {
                    return Ok(DrainOutcome {
                        progress: false,
                        wake_background: true,
                    });
                }
            };
            let limit = match mode {
                DrainMode::InlineNonBlocking => PUBLISH_BATCH_LIMIT,
                DrainMode::Background => state
                    .queue
                    .iter()
                    .take(PUBLISH_BATCH_LIMIT)
                    .take_while(|batch| batch.ready.load(Ordering::SeqCst))
                    .count(),
            };
            let offload = mode == DrainMode::Background
                && limit > 1
                && head
                    .effects
                    .iter()
                    .filter_map(Effect::callback)
                    .any(|event| endpoints.blocking_callback_enabled(event));
            (head, limit, offload)
        };
        let run = || -> Result<bool, Error> {
            for drained in 1..=limit {
                let batch = next;
                let step = self.settle_batch(endpoints, &batch, |state, endpoints| {
                    if mode == DrainMode::Background && drained == limit {
                        if state.closed || !state.queue.is_empty() {
                            PublishStep::WakeBackground
                        } else {
                            PublishStep::Idle
                        }
                    } else {
                        Self::next_ready_head(state, endpoints, mode, drained < limit)
                    }
                })?;
                match step {
                    PublishStep::Publish(following) => next = following,
                    PublishStep::Idle => return Ok(false),
                    PublishStep::WakeBackground => return Ok(true),
                }
            }
            Ok(false)
        };
        let wake_background = if offload { block_offload(run)? } else { run()? };
        Ok(DrainOutcome {
            progress: true,
            wake_background,
        })
    }

    /// Non-blocking SeqCst Dekker acquisition of the exclusive `publisher`
    /// lease: sets `publisher_contended` before one final retry so an active
    /// holder cannot release the lease without noticing a waiting caller.
    fn try_lock_publisher(
        &self,
        publish_contention: bool,
    ) -> Option<MutexGuard<'_, Option<Endpoints>>> {
        if let Some(guard) = self.publisher.try_lock() {
            return Some(guard);
        }
        if !publish_contention {
            return None;
        }
        self.publisher_contended.store(true, Ordering::SeqCst);
        self.publisher.try_lock()
    }

    /// Publish a ready prefix unless inline activation already holds the lease.
    fn try_publish(&self) -> Result<bool, Error> {
        let Some(mut publisher) = self.try_lock_publisher(true) else {
            return Ok(false);
        };
        let Some(endpoints) = publisher.as_mut() else {
            return Ok(false);
        };
        let mut fault_guard = OnDrop::new(|| self.publication_failed());
        let outcome = self.drain_ready(endpoints, DrainMode::Background)?;
        fault_guard.disarm();
        drop(publisher);
        if outcome.wake_background || self.publisher_contended.swap(false, Ordering::SeqCst) {
            self.notify_publisher();
        }
        Ok(outcome.progress)
    }

    /// Borrow the exclusive publisher without blocking and drain a leading
    /// ready non-blocking FIFO prefix, flat-combining contended callers onto
    /// the active holder without waking `TxPoolPublisher` unless needed.
    pub(super) fn publish_nonblocking_or_defer(&self) {
        for attempt in 0..2 {
            let Some(mut publisher) = self.try_lock_publisher(attempt == 0) else {
                if attempt > 0 {
                    self.notify_publisher();
                }
                return;
            };
            let Some(endpoints) = publisher.as_mut() else {
                drop(publisher);
                self.notify_publisher();
                return;
            };
            self.publisher_contended.store(false, Ordering::SeqCst);
            let mut fault_guard = OnDrop::new(|| self.publication_failed());
            let outcome = self.drain_ready(endpoints, DrainMode::InlineNonBlocking);
            if outcome.is_ok() {
                fault_guard.disarm();
            }
            drop(fault_guard);
            drop(publisher);
            match outcome {
                Ok(DrainOutcome {
                    wake_background: true,
                    ..
                }) => {
                    self.notify_publisher();
                    return;
                }
                Ok(DrainOutcome {
                    wake_background: false,
                    ..
                }) => {
                    if !self.publisher_contended.swap(false, Ordering::SeqCst) {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
        self.notify_publisher();
    }

    fn run_dedicated_loop(self: Arc<Self>, signal: CancellationToken) -> Result<(), Error> {
        let mut shutdown = OnDrop::new({
            let outbox = Arc::clone(&self);
            move || {
                signal.cancel();
                drop(outbox.publisher.lock().take());
                outbox.publication_failed();
            }
        });
        loop {
            let observed = self.wake_epoch.load(Ordering::SeqCst);
            if self.try_publish()? {
                continue;
            }
            if self.drained() {
                shutdown.disarm();
                drop(self.publisher.lock().take());
                return Ok(());
            }
            if self.faulted.load(Ordering::SeqCst) {
                return Err(Error::Fault("notice publisher"));
            }
            let mut guard = self.wake_lock.lock();
            self.publisher_sleeping.store(true, Ordering::SeqCst);
            if self.wake_epoch.load(Ordering::SeqCst) == observed
                && !self.drained()
                && !self.faulted.load(Ordering::SeqCst)
            {
                self.wake_cond.wait(&mut guard);
            }
            self.publisher_sleeping.store(false, Ordering::SeqCst);
        }
    }

    /// Run the sole publisher on one dedicated OS thread (falling back to
    /// Tokio's blocking pool if OS thread creation fails) so synchronous
    /// endpoints never stall async runtime workers.
    pub(super) fn spawn_dedicated(
        self: Arc<Self>,
        handle: &ckb_async_runtime::Handle,
        endpoints: Endpoints,
        signal: CancellationToken,
    ) -> (
        tokio::task::JoinHandle<Result<(), Error>>,
        tokio::sync::oneshot::Receiver<()>,
    ) {
        // Only the native thread owns this sender; a failed spawn drops it immediately.
        let (lifetime, exited) = tokio::sync::oneshot::channel();
        {
            let mut publisher = self.publisher.lock();
            if publisher.is_some() {
                return (
                    handle.spawn(async { Err(Error::Fault("duplicate notice publisher")) }),
                    exited,
                );
            }
            *publisher = Some(endpoints);
        }
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let worker_outbox = Arc::clone(&self);
        let worker_signal = signal.clone();
        let spawned = std::thread::Builder::new()
            .name("TxPoolPublisher".to_owned())
            .spawn(move || {
                let _lifetime = lifetime;
                let _ = done_tx.send(worker_outbox.run_dedicated_loop(worker_signal));
            });
        // Arm before spawning so cancellation before the first poll also wakes
        // the publisher; a timed-out callback keeps endpoints until it returns.
        let mut abort_guard = OnDrop::new({
            let outbox = Arc::clone(&self);
            let signal = signal.clone();
            move || {
                signal.cancel();
                outbox.publication_failed();
            }
        });
        let task = match spawned {
            Ok(thread_handle) => handle.spawn(async move {
                let result = done_rx
                    .await
                    .unwrap_or(Err(Error::Fault("notice publisher")));
                abort_guard.disarm();
                let _ = tokio::task::spawn_blocking(move || thread_handle.join()).await;
                result
            }),
            Err(_) => handle.spawn(async move {
                let result = tokio::task::spawn_blocking(move || self.run_dedicated_loop(signal))
                    .await
                    .unwrap_or(Err(Error::Fault("notice publisher")));
                abort_guard.disarm();
                result
            }),
        };
        (task, exited)
    }
}
