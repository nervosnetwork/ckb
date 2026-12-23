//! Immutable, bounded FIFO notice outbox state machine.
//!
//! Batches are pre-sized off-lock (`PreparedBatch`), appended atomically with
//! the owner commit under `Store`'s write lock, and activated strictly after
//! lock release. External endpoint I/O and dedicated OS thread scheduling live
//! in `runtime::publisher` over this single shared FIFO queue.

mod effect;
mod mailbox;

pub(crate) use effect::{Effect, Rejection, RelayRejectPolicy, bounded_text};
#[cfg(test)]
pub(crate) use effect::{MAX_DYNAMIC_REJECT_TEXT_BYTES, bound_reject_diagnostic};
pub use mailbox::TxVerificationResult;
#[cfg(test)]
pub(crate) use mailbox::{
    RelayMailboxConfigError, authority_relay_mailbox_with_minimum, minimum_relay_mailbox_bytes,
};
pub(crate) use mailbox::{
    RelayMailboxDisposition, RelayReceiver, RelaySink, production_authority_relay_mailbox,
    unknown_parents,
};

use super::{
    entry::{Error, FullReason, Source},
    limits::Limits,
};
use crate::util::compact_packed;
use ckb_types::packed::Byte32;
use ckb_util::parking_lot::{Condvar, Mutex};
use std::{
    collections::{BTreeMap, VecDeque},
    mem::size_of,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use tokio::sync::Notify;

/// Floor for per-batch byte budgets so tiny test configurations can still carry one effect.
const MIN_BATCH_BUDGET_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    Remote,
    Trusted,
    Critical,
}

impl Class {
    /// Map a transaction source to its notice outbox admission class.
    pub(crate) fn from_source(source: Source) -> Self {
        match source {
            Source::Remote { .. } => Self::Remote,
            Source::Proposal { .. } | Source::Recovery | Source::Local => Self::Trusted,
        }
    }
}

#[derive(Clone, Copy, Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub(crate) struct Charge {
    pub(crate) items: usize,
    pub(crate) bytes: usize,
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
pub(crate) struct Quota {
    pub(crate) used: Charge,
    pub(crate) limit: Charge,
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
pub(crate) struct NoticeBudget {
    pub(crate) remote: Quota,
    pub(crate) ordinary: Quota,
    pub(crate) total: Quota,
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

pub(crate) struct Batch {
    effects: Vec<Effect>,
    charge: Charge,
    class: Class,
    ready: AtomicBool,
    published: AtomicBool,
    completed: Notify,
}

impl Batch {
    pub(crate) fn effects(&self) -> &[Effect] {
        &self.effects
    }

    #[cfg(test)]
    pub(crate) fn charge_bytes(&self) -> usize {
        self.charge.bytes
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.ready.load(Ordering::SeqCst)
    }

    /// Mark this appended FIFO batch eligible for publication without yet
    /// waking `TxPoolPublisher` (used by `ActivatedBatch` and `activate`).
    pub(crate) fn mark_ready(&self) {
        self.ready.store(true, Ordering::SeqCst);
    }

    /// Open publication only after `Store::commit` has released its commit guards.
    /// An appended batch keeps its FIFO position while waiting for activation.
    pub(crate) fn activate(&self, outbox: &Outbox) {
        self.mark_ready();
        outbox.notify_publisher();
    }

    pub(crate) fn is_published(&self) -> bool {
        self.published.load(Ordering::SeqCst)
    }

    /// Wait for the synchronous endpoint pass and removal from the outbox.
    /// Cancelling this waiter does not remove or cancel the committed batch.
    pub(crate) async fn wait(&self, outbox: &Outbox) -> Result<(), Error> {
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

struct WakeOnDrop(Option<Arc<Outbox>>);

impl Drop for WakeOnDrop {
    fn drop(&mut self) {
        if let Some(outbox) = self.0.take() {
            outbox.notify_publisher();
        }
    }
}

/// RAII handle for a ready FIFO batch whose publisher wake has been deferred
/// for cooperative inline non-blocking publication by `runtime::publisher::Publisher`.
///
/// Dropping `ActivatedBatch` without calling `Publisher::publish_nonblocking_or_defer`
/// automatically wakes `TxPoolPublisher`, making forgotten activations unrepresentable.
pub(crate) struct ActivatedBatch {
    batch: Arc<Batch>,
    wake: WakeOnDrop,
}

impl ActivatedBatch {
    pub(crate) fn new(batch: Arc<Batch>, outbox: Arc<Outbox>) -> Self {
        batch.mark_ready();
        Self {
            batch,
            wake: WakeOnDrop(Some(outbox)),
        }
    }

    /// Disarm the fallback wake guard and return the activated batch so
    /// `runtime::publisher::Publisher` can attempt inline non-blocking drain
    /// (which wakes the background publisher whenever needed).
    pub(crate) fn into_disarmed_batch(self) -> Arc<Batch> {
        let Self { batch, mut wake } = self;
        wake.0 = None;
        batch
    }
}

pub(crate) struct OutboxState {
    pub(crate) queue: VecDeque<Arc<Batch>>,
    pub(crate) budget: NoticeBudget,
    pending: BTreeMap<Byte32, Weak<Batch>>,
    closed: bool,
}

impl OutboxState {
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

/// Read-only view of the locked `OutboxState` passed to `runtime::publisher`
/// callbacks so head inspection and retirement share one single lock acquisition.
#[derive(Clone, Copy)]
pub(crate) struct OutboxHead<'a> {
    state: &'a OutboxState,
}

impl<'a> OutboxHead<'a> {
    pub(crate) fn is_closed(&self) -> bool {
        self.state.closed
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.state.queue.is_empty()
    }

    pub(crate) fn ready_head(&self) -> Option<&'a Arc<Batch>> {
        self.state.queue.front().filter(|batch| batch.is_ready())
    }

    pub(crate) fn ready_prefix_len(&self, limit: usize) -> usize {
        self.state
            .queue
            .iter()
            .take(limit)
            .take_while(|batch| batch.is_ready())
            .count()
    }
}

/// Pre-sized effect batch prepared off-lock so `state.write()` only validates
/// batch limits and outbox quota before consuming it. On `Error::Full` or
/// `Error::Stale`, ownership stays with the caller for zero-copy retry and
/// off-lock drop.
pub(crate) struct PreparedBatch {
    batch: Arc<Batch>,
}

impl PreparedBatch {
    pub(crate) fn new(effects: Vec<Effect>, class: Class) -> Result<Option<Self>, Error> {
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
    pub(crate) fn batch_weak(&self) -> Weak<Batch> {
        Arc::downgrade(&self.batch)
    }
}

#[cfg(test)]
struct OutboxQuotaHold {
    outbox: Arc<Outbox>,
    class: Class,
    charge: Charge,
}

#[cfg(test)]
impl Drop for OutboxQuotaHold {
    fn drop(&mut self) {
        let mut state = self.outbox.state.lock();
        for quota in state.budget.charged_by(self.class) {
            quota.used = quota.used.sub(self.charge).unwrap();
        }
        drop(state);
        self.outbox.room.notify_waiters();
    }
}

pub(crate) struct Outbox {
    state: Mutex<OutboxState>,
    wake_epoch: AtomicU64,
    publisher_sleeping: AtomicBool,
    wake_lock: Mutex<()>,
    wake_cond: Condvar,
    remote_batch: BatchLimit,
    trusted_batch: BatchLimit,
    critical_batch: BatchLimit,
    faulted: Arc<AtomicBool>,
    #[cfg(test)]
    pub(crate) changed: Notify,
    pub(crate) failed: Notify,
    pub(crate) room: Notify,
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

    pub(crate) fn new(limits: &Limits, faulted: Arc<AtomicBool>) -> Result<Arc<Self>, Error> {
        let (budget, [remote_batch, trusted_batch, critical_batch]) =
            Self::compute_budgets(limits)?;
        let mut queue = VecDeque::new();
        queue
            .try_reserve_exact(budget.total.limit.items)
            .map_err(|_| Error::Full("notice allocation".into()))?;
        Ok(Arc::new(Self {
            state: Mutex::new(OutboxState {
                queue,
                budget,
                pending: BTreeMap::new(),
                closed: false,
            }),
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
    /// single outbox lock. On any failure before append, `prepared` stays
    /// untouched in place so retry or off-lock drop never rebuilds or destroys
    /// effects inside `state.write()`.
    pub(crate) fn commit_prepared(
        self: &Arc<Self>,
        prepared: &mut Option<PreparedBatch>,
    ) -> Result<Option<Arc<Batch>>, Error> {
        let Some(ready) = prepared.as_ref() else {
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
            return Err(Error::Full("indivisible notice batch".into()));
        }
        let mut state = self.state.lock();
        state.reserve_quota(ready.batch.charge, ready.batch.class)?;
        state.append_batch(&ready.batch);
        Ok(prepared.take().map(|ready| ready.batch))
    }

    #[cfg(test)]
    pub(crate) fn commit(
        self: &Arc<Self>,
        effects: Vec<Effect>,
        class: Class,
    ) -> Result<Option<Arc<Batch>>, Error> {
        let mut prepared = PreparedBatch::new(effects, class)?;
        self.commit_prepared(&mut prepared)
    }

    pub(crate) fn pending_reject(&self, hash: &Byte32) -> Option<String> {
        let batch = self.state.lock().pending.get(hash)?.upgrade()?;
        batch.effects.iter().rev().find_map(|effect| {
            effect
                .recent()
                .filter(|(key, _)| *key == hash)
                .map(|(_, encoded)| encoded.to_owned())
        })
    }

    fn release(&self, batch: &Batch, state: &mut OutboxState) -> bool {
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

    pub(crate) fn publish_metrics(&self) {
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

    pub(crate) fn wake_epoch(&self) -> u64 {
        self.wake_epoch.load(Ordering::SeqCst)
    }

    pub(crate) fn is_faulted(&self) -> bool {
        self.faulted.load(Ordering::SeqCst)
    }

    pub(crate) fn notify_publisher(&self) {
        self.wake_epoch.fetch_add(1, Ordering::SeqCst);
        if self.publisher_sleeping.swap(false, Ordering::SeqCst) {
            let _guard = self.wake_lock.lock();
            self.wake_cond.notify_all();
        }
        #[cfg(test)]
        self.changed.notify_one();
    }

    /// Block the dedicated publisher OS thread until `wake_epoch` advances
    /// beyond `observed`, the outbox is drained, or the generation faults.
    pub(crate) fn wait_for_wake(&self, observed: u64) {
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

    pub(crate) fn close(&self) {
        self.state.lock().closed = true;
        self.notify_publisher();
        self.room.notify_waiters();
    }

    pub(crate) fn drained(&self) -> bool {
        let state = self.state.lock();
        state.closed && state.queue.is_empty() && state.budget.total.used.items == 0
    }

    #[cfg(test)]
    pub(crate) fn is_closed(&self) -> bool {
        self.state.lock().closed
    }

    pub(crate) fn publication_failed(&self) {
        crate::metrics::record_failure(crate::metrics::FailureBoundary::EffectPublisher);
        self.faulted.store(true, Ordering::SeqCst);
        self.failed.notify_waiters();
        self.room.notify_waiters();
        self.notify_publisher();
    }

    /// Inspect the locked FIFO head state once without exposing `OutboxState`.
    pub(crate) fn inspect_head<R>(&self, inspect: impl FnOnce(OutboxHead<'_>) -> R) -> R {
        let state = self.state.lock();
        inspect(OutboxHead { state: &state })
    }

    /// Retire one already-published FIFO head, release its quota, inspect the
    /// next scheduling decision under the same lock, then notify completion /
    /// room waiters and drop retired payloads strictly outside the lock.
    pub(crate) fn settle_head<T>(
        &self,
        batch: &Arc<Batch>,
        inspect_next: impl FnOnce(OutboxHead<'_>) -> T,
    ) -> Result<T, Error> {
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
        let next = inspect_next(OutboxHead { state: &state });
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

    #[cfg(test)]
    pub(crate) fn state_lock_for_test(&self) -> ckb_util::parking_lot::MutexGuard<'_, OutboxState> {
        self.state.lock()
    }

    #[cfg(test)]
    pub(crate) fn remote_batch_effects_for_test(&self) -> usize {
        self.remote_batch.effects
    }

    #[cfg(test)]
    pub(crate) fn idle_for_test(&self) -> bool {
        let state = self.state.lock();
        let b = &state.budget;
        state.queue.is_empty()
            && state.pending.is_empty()
            && [b.remote.used, b.ordinary.used, b.total.used]
                .into_iter()
                .all(|c| c.items == 0 && c.bytes == 0)
    }

    #[cfg(test)]
    pub(crate) fn drain_for_test(&self) {
        let mut state = self.state.lock();
        while let Some(batch) = state.queue.pop_front() {
            self.release(&batch, &mut state);
        }
        state.pending.clear();
        drop(state);
        self.room.notify_waiters();
    }

    #[cfg(test)]
    pub(crate) fn hold_quota_for_test(self: &Arc<Self>, class: Class) -> impl Drop + use<> {
        let charge = Charge { items: 1, bytes: 1 };
        let mut state = self.state.lock();
        state.reserve_quota(charge, class).unwrap();
        OutboxQuotaHold {
            outbox: Arc::clone(self),
            class,
            charge,
        }
    }

    #[cfg(test)]
    pub(crate) fn exhaust_quota_for_test(self: &Arc<Self>, class: Class) -> impl Drop + use<> {
        let mut state = self.state.lock();
        let remaining_items = state
            .budget
            .charged_by(class)
            .map(|quota| quota.limit.items.saturating_sub(quota.used.items))
            .min()
            .unwrap_or(0);
        let charge = Charge {
            items: remaining_items,
            bytes: 0,
        };
        state.reserve_quota(charge, class).unwrap();
        OutboxQuotaHold {
            outbox: Arc::clone(self),
            class,
            charge,
        }
    }
}
