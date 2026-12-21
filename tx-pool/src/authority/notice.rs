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
use crate::util::{block_offload, compact_packed};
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
use tokio_util::sync::CancellationToken;

/// Bound one endpoint handoff; each batch still settles and releases separately.
const PUBLISH_BATCH_LIMIT: usize = 32;
/// Floor for per-batch byte budgets so tiny test configurations can still carry one effect.
const MIN_BATCH_BUDGET_BYTES: usize = 4096;

#[cfg(test)]
#[path = "../tests/authority/notice.rs"]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NonblockingDrain {
    /// No ready work remains at the FIFO head (queue empty or head not yet ready).
    Idle,
    /// Blocking head, shutdown close, or bounded-prefix spillover needs `TxPoolPublisher`.
    WakeBackground,
    /// Endpoint panicked or FIFO invariant faulted; `publication_failed` already woke waiters.
    Faulted,
}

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

struct OutboxBudgets {
    budget: NoticeBudget,
    remote_batch: BatchLimit,
    trusted_batch: BatchLimit,
    critical_batch: BatchLimit,
}

/// Marks the outbox faulted if a publication step unwinds or returns early with
/// an error before disarming.
struct PublishFaultGuard<'a> {
    outbox: &'a Outbox,
    done: bool,
}

impl<'a> PublishFaultGuard<'a> {
    fn new(outbox: &'a Outbox) -> Self {
        Self {
            outbox,
            done: false,
        }
    }

    fn disarm(&mut self) {
        self.done = true;
    }
}

impl Drop for PublishFaultGuard<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.outbox.publication_failed();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PublisherRuntime {
    DedicatedThread,
    AsyncFallback,
}

/// Releases the exclusive `Endpoints` lease and escalates to a fault on
/// abnormal exit from either the dedicated publisher thread or its async fallback.
struct PublisherShutdownGuard {
    outbox: Arc<Outbox>,
    signal: CancellationToken,
    done: bool,
    runtime: PublisherRuntime,
}

impl PublisherShutdownGuard {
    fn new(outbox: Arc<Outbox>, signal: CancellationToken, runtime: PublisherRuntime) -> Self {
        Self {
            outbox,
            signal,
            done: false,
            runtime,
        }
    }

    fn disarm(&mut self) {
        self.done = true;
    }
}

impl Drop for PublisherShutdownGuard {
    fn drop(&mut self) {
        if !self.done {
            self.signal.cancel();
        }
        // A submitter may still be draining a non-blocking prefix; retire
        // endpoints only after it returns the lease. On the Tokio fallback
        // task, offload a contended lock wait so runtime workers stay unblocked.
        let endpoints = match self.runtime {
            PublisherRuntime::AsyncFallback => {
                if let Some(mut publisher) = self.outbox.publisher.try_lock() {
                    publisher.take()
                } else {
                    block_offload(|| self.outbox.publisher.lock().take())
                }
            }
            PublisherRuntime::DedicatedThread => self.outbox.publisher.lock().take(),
        };
        drop(endpoints);
        if !self.done {
            self.outbox.publication_failed();
        }
    }
}

/// Faults the outbox if the async task supervising `TxPoolPublisher` is dropped
/// before the native thread finishes.
struct PublisherAbortGuard {
    outbox: Arc<Outbox>,
    signal: CancellationToken,
    finished: bool,
}

impl Drop for PublisherAbortGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.signal.cancel();
            self.outbox.publication_failed();
        }
    }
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
    /// Endpoint failure policies may omit delivery; success does not acknowledge
    /// downstream relay consumption. Cancelling this waiter does not remove or
    /// cancel the committed batch.
    pub(super) async fn wait(&self, outbox: &Outbox) -> Result<(), Error> {
        loop {
            // Each notification is created before checking its factual flag.
            // notify_waiters is observed even if it precedes the first poll.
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

pub(super) struct Outbox {
    state: Mutex<State>,
    // Only the publisher runs blocking endpoints. Inline activation shares
    // this lease solely to drain a callback-free, in-memory prefix.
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
    pub(super) changed: Notify,
    pub(super) failed: Notify,
    pub(super) room: Notify,
}

#[cfg(test)]
pub(super) struct Reservation {
    outbox: Arc<Outbox>,
    batch: Arc<Batch>,
    appended: bool,
}

impl Outbox {
    fn compute_budgets(limits: &Limits) -> Result<OutboxBudgets, Error> {
        let arithmetic = || Error::Full("notice configuration arithmetic".into());
        let effects = crate::constants::MAX_POOL_MUTATION_CANDIDATES
            .checked_add(1)
            .ok_or_else(arithmetic)?;
        let admission_payload = limits
            .accepted
            .serialized
            .checked_add(limits.max_block_bytes)
            .ok_or_else(arithmetic)?
            .min(
                effects
                    .checked_mul(limits.max_block_bytes)
                    .ok_or_else(arithmetic)?,
            );
        let admission = admission_payload
            .checked_add(
                effects
                    .checked_mul(effect::PER_EFFECT_BUDGET_BYTES)
                    .ok_or_else(arithmetic)?,
            )
            .ok_or_else(arithmetic)?
            .max(MIN_BATCH_BUDGET_BYTES);
        let all_effects = limits.max_owners.checked_add(1).ok_or_else(arithmetic)?;
        let critical = limits
            .accepted
            .bytes
            .checked_add(limits.pipeline.bytes)
            .and_then(|b| b.checked_add(limits.max_block_bytes))
            .and_then(|b| b.checked_add(all_effects.checked_mul(effect::PER_EFFECT_BUDGET_BYTES)?))
            .ok_or_else(arithmetic)?
            .max(MIN_BATCH_BUDGET_BYTES);
        // `HashSet<Byte32>` rounds capacity up to a power-of-two table load bound
        // (at most `2 * len + 3` including small tables), so size the parent-hint
        // budget for the worst-case `parents.capacity()`.
        let max_parent_capacity = limits
            .per_job
            .edges
            .checked_mul(2)
            .and_then(|c| c.checked_add(3))
            .ok_or_else(arithmetic)?;
        let parents = max_parent_capacity
            .checked_mul(effect::UNKNOWN_PARENT_OVERHEAD)
            .and_then(|b| b.checked_add(effect::PER_EFFECT_BUDGET_BYTES))
            .ok_or_else(arithmetic)?;
        let remote_bytes = limits
            .accepted
            .serialized
            .checked_add(limits.pipeline.bytes)
            .and_then(|b| b.checked_mul(2))
            .ok_or_else(arithmetic)?
            .max(admission)
            .max(parents);
        let trusted_bytes = admission.max(parents);
        let remote = Charge {
            items: crate::constants::EFFECT_JOURNAL_REMOTE_MAX_BATCHES,
            bytes: remote_bytes,
        };
        let ordinary = remote
            .add(Charge {
                items: crate::constants::EFFECT_TRUSTED_HEADROOM_BATCHES,
                bytes: trusted_bytes,
            })
            .ok_or_else(arithmetic)?;
        let total = ordinary
            .add(Charge {
                items: 1,
                bytes: critical,
            })
            .ok_or_else(arithmetic)?;
        Ok(OutboxBudgets {
            budget: NoticeBudget {
                remote: Quota::new(remote),
                ordinary: Quota::new(ordinary),
                total: Quota::new(total),
            },
            remote_batch: BatchLimit {
                effects,
                bytes: remote_bytes,
            },
            trusted_batch: BatchLimit {
                effects,
                bytes: trusted_bytes,
            },
            critical_batch: BatchLimit {
                effects: all_effects,
                bytes: critical,
            },
        })
    }

    pub(super) fn new(limits: &Limits, faulted: Arc<AtomicBool>) -> Result<Arc<Self>, Error> {
        let budgets = Self::compute_budgets(limits)?;
        let mut queue = VecDeque::new();
        queue
            .try_reserve_exact(budgets.budget.total.limit.items)
            .map_err(|_| Error::Full("notice allocation".into()))?;
        Ok(Arc::new(Self {
            state: Mutex::new(State {
                queue,
                budget: budgets.budget,
                pending: BTreeMap::new(),
                closed: false,
            }),
            publisher: Mutex::new(None),
            publisher_contended: AtomicBool::new(false),
            wake_epoch: AtomicU64::new(0),
            publisher_sleeping: AtomicBool::new(false),
            wake_lock: Mutex::new(()),
            wake_cond: Condvar::new(),
            remote_batch: budgets.remote_batch,
            trusted_batch: budgets.trusted_batch,
            critical_batch: budgets.critical_batch,
            faulted,
            changed: Notify::new(),
            failed: Notify::new(),
            room: Notify::new(),
        }))
    }

    fn prepare_batch(
        &self,
        effects: Vec<Effect>,
        class: Class,
    ) -> Result<Option<Arc<Batch>>, Error> {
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
        let batch_limit = match class {
            Class::Remote => &self.remote_batch,
            Class::Trusted => &self.trusted_batch,
            Class::Critical => &self.critical_batch,
        };
        if effects.len() > batch_limit.effects || bytes > batch_limit.bytes {
            return Err(Error::Full("indivisible notice batch".into()));
        }
        let charge = Charge { items: 1, bytes };
        Ok(Some(Arc::new(Batch {
            effects,
            charge,
            class,
            ready: AtomicBool::new(false),
            published: AtomicBool::new(false),
            completed: Notify::new(),
        })))
    }

    /// Reserve quota and append one indivisible batch under a single outbox lock.
    /// The caller must activate the returned batch only after releasing its
    /// authority write lock.
    pub(super) fn commit(
        self: &Arc<Self>,
        effects: Vec<Effect>,
        class: Class,
    ) -> Result<Option<Arc<Batch>>, Error> {
        let Some(batch) = self.prepare_batch(effects, class)? else {
            return Ok(None);
        };
        let mut state = self.state.lock();
        state.reserve_quota(batch.charge, class)?;
        state.append_batch(&batch);
        Ok(Some(batch))
    }

    #[cfg(test)]
    pub(super) fn reserve(
        self: &Arc<Self>,
        effects: Vec<Effect>,
        class: Class,
    ) -> Result<Option<Reservation>, Error> {
        let Some(batch) = self.prepare_batch(effects, class)? else {
            return Ok(None);
        };
        self.state.lock().reserve_quota(batch.charge, class)?;
        Ok(Some(Reservation {
            outbox: Arc::clone(self),
            batch,
            appended: false,
        }))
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
        let snapshot = {
            let state = self.state.lock();
            let NoticeBudget {
                remote,
                ordinary,
                total,
            } = &state.budget;
            crate::metrics::EffectUsage {
                remote_batches: remote.used.items,
                remote_bytes: remote.used.bytes,
                ordinary_batches: ordinary.used.items,
                ordinary_bytes: ordinary.used.bytes,
                total_batches: total.used.items,
                total_bytes: total.used.bytes,
            }
        };
        snapshot.publish();
    }

    pub(super) fn notify_publisher(&self) {
        self.wake_epoch.fetch_add(1, Ordering::SeqCst);
        if self.publisher_sleeping.swap(false, Ordering::SeqCst) {
            let _guard = self.wake_lock.lock();
            self.wake_cond.notify_all();
        }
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
    pub(super) fn idle_for_test(&self) -> bool {
        let state = self.state.lock();
        let budget = &state.budget;
        state.queue.is_empty()
            && state.pending.is_empty()
            && [budget.remote.used, budget.ordinary.used, budget.total.used]
                .into_iter()
                .all(|charge| charge.items == 0 && charge.bytes == 0)
    }

    #[cfg(test)]
    pub(super) fn drain_for_test(&self) {
        let mut state = self.state.lock();
        while let Some(batch) = state.queue.pop_front() {
            self.release(&batch, &mut state);
        }
        state.pending.clear();
    }

    #[cfg(test)]
    fn publish_ready(&self, endpoints: &mut Endpoints) -> Result<bool, Error> {
        Ok(self.publish_ready_step(endpoints)?.0)
    }

    fn publish_ready_step(&self, endpoints: &mut Endpoints) -> Result<(bool, bool), Error> {
        let (head, count) = {
            let state = self.state.lock();
            let Some(head) = state
                .queue
                .front()
                .filter(|batch| batch.ready.load(Ordering::SeqCst))
            else {
                return Ok((false, false));
            };
            let count = state
                .queue
                .iter()
                .take(PUBLISH_BATCH_LIMIT)
                .take_while(|batch| batch.ready.load(Ordering::SeqCst))
                .count();
            (Arc::clone(head), count)
        };
        let offload = count > 1
            && head
                .effects
                .iter()
                .filter_map(Effect::callback)
                .any(|event| endpoints.blocking_callback_enabled(event));
        let has_more = if offload {
            block_offload(|| self.publish_prefix(endpoints, head, count))?
        } else {
            self.publish_prefix(endpoints, head, count)?
        };
        Ok((true, has_more))
    }

    fn retire_published_head(
        &self,
        batch: &Arc<Batch>,
        state: &mut State,
    ) -> Result<(Option<Arc<Batch>>, bool), Error> {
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
        let failed = self.release(batch, state);
        Ok((retired, failed))
    }

    fn complete_published_batch(
        &self,
        batch: &Arc<Batch>,
        retired: Option<Arc<Batch>>,
        failed: bool,
    ) {
        batch.published.store(true, Ordering::SeqCst);
        batch.completed.notify_waiters();
        if failed {
            self.failed.notify_waiters();
        }
        self.room.notify_waiters();
        drop(retired);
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
        // No await in a batch terminal: cancellation cannot replay a prefix.
        endpoints.publish_batch(&batch.effects);
        let mut state = self.state.lock();
        let (retired, failed) = self.retire_published_head(batch, &mut state)?;
        let next = inspect_next(&state, endpoints);
        drop(state);
        self.complete_published_batch(batch, retired, failed);
        Ok(next)
    }

    /// Settle a ready FIFO prefix without await. Complete each batch before
    /// running the next endpoint; displaced payloads outlive the state lock.
    /// Returns `true` if remaining batches or shutdown close need another pass.
    fn publish_prefix(
        &self,
        endpoints: &mut Endpoints,
        head: Arc<Batch>,
        count: usize,
    ) -> Result<bool, Error> {
        // One publisher owns removal, and readiness only opens.
        let mut next = Some(head);
        let mut has_more = false;
        for remaining in (0..count).rev() {
            let batch = next.take().ok_or(Error::Fault("notice FIFO head"))?;
            let (following, more) = self.settle_batch(endpoints, &batch, |state, _| {
                if remaining > 0 {
                    (
                        state
                            .queue
                            .front()
                            .filter(|batch| batch.ready.load(Ordering::SeqCst))
                            .cloned(),
                        false,
                    )
                } else {
                    (None, state.closed || !state.queue.is_empty())
                }
            })?;
            next = following;
            has_more = more;
        }
        Ok(has_more)
    }

    fn publication_failed(&self) {
        crate::metrics::record_failure(crate::metrics::FailureBoundary::EffectPublisher);
        self.faulted.store(true, Ordering::SeqCst);
        self.failed.notify_waiters();
        self.room.notify_waiters();
        self.notify_publisher();
    }

    /// Publish a ready prefix unless inline activation already holds the lease.
    /// The FIFO prefix and endpoint failure state remain under one exclusive
    /// lease, including across synchronous callbacks and their nested reads.
    fn try_publish(&self) -> Result<bool, Error> {
        let mut publisher = match self.publisher.try_lock() {
            Some(guard) => guard,
            None => {
                // Publish contention before one retry so a concurrent holder
                // releasing `publisher` cannot miss our wakeup flag (SeqCst Dekker).
                self.publisher_contended.store(true, Ordering::SeqCst);
                match self.publisher.try_lock() {
                    Some(guard) => guard,
                    None => return Ok(false),
                }
            }
        };
        let Some(endpoints) = publisher.as_mut() else {
            return Ok(false);
        };
        let mut guard = PublishFaultGuard::new(self);
        let (progress, has_more) = self.publish_ready_step(endpoints)?;
        guard.disarm();
        drop(publisher);
        if (progress && has_more) || self.publisher_contended.swap(false, Ordering::SeqCst) {
            // Re-arm the publisher wakeup when more batches remain, shutdown is
            // draining, or another caller observed the lease busy.
            self.notify_publisher();
        }
        Ok(progress)
    }

    /// Drain a bounded leading ready non-blocking FIFO prefix under the held
    /// `publisher` lease. Stops immediately before any blocking batch, unready
    /// head, shutdown close, or `PUBLISH_BATCH_LIMIT`.
    fn drain_nonblocking_prefix(&self, endpoints: &mut Endpoints) -> NonblockingDrain {
        let mut next = {
            let state = self.state.lock();
            if state.closed {
                return NonblockingDrain::WakeBackground;
            }
            let Some(head) = state.queue.front() else {
                return NonblockingDrain::Idle;
            };
            if !head.ready.load(Ordering::SeqCst) {
                return NonblockingDrain::Idle;
            }
            if !endpoints.batch_is_nonblocking(head) {
                return NonblockingDrain::WakeBackground;
            }
            Arc::clone(head)
        };
        let mut guard = PublishFaultGuard::new(self);
        let mut wake_background = false;
        for drained in 1..=PUBLISH_BATCH_LIMIT {
            let batch = next;
            let Ok((following, wake)) = self.settle_batch(endpoints, &batch, |state, endpoints| {
                if state.closed {
                    (None, true)
                } else if let Some(head) = state.queue.front() {
                    if !head.ready.load(Ordering::SeqCst) {
                        (None, false)
                    } else if drained < PUBLISH_BATCH_LIMIT && endpoints.batch_is_nonblocking(head)
                    {
                        (Some(Arc::clone(head)), false)
                    } else {
                        (None, true)
                    }
                } else {
                    (None, false)
                }
            }) else {
                return NonblockingDrain::Faulted;
            };
            wake_background = wake;
            if let Some(following) = following {
                next = following;
            } else {
                break;
            }
        }
        guard.disarm();
        if wake_background {
            NonblockingDrain::WakeBackground
        } else {
            NonblockingDrain::Idle
        }
    }

    /// Borrow the exclusive publisher without blocking and drain only a leading
    /// ready FIFO prefix whose effects require no blocking external callbacks,
    /// no persistent `recent_reject` DB writes, no peer bans, and no block
    /// updates. Flat-combines contended non-blocking batches onto the active
    /// `publisher` holder and avoids waking `TxPoolPublisher` unless a blocking
    /// batch, shutdown drain, or bounded-pass spillover remains.
    pub(super) fn publish_nonblocking_or_defer(&self) {
        for attempt in 0..2 {
            let mut publisher = match self.publisher.try_lock() {
                Some(guard) => guard,
                None => {
                    if attempt == 0 {
                        // SeqCst Dekker: publish contention before one final
                        // try_lock so the current holder cannot release
                        // `publisher` without observing our ready batch.
                        self.publisher_contended.store(true, Ordering::SeqCst);
                        match self.publisher.try_lock() {
                            Some(guard) => guard,
                            None => return,
                        }
                    } else {
                        self.notify_publisher();
                        return;
                    }
                }
            };
            let Some(endpoints) = publisher.as_mut() else {
                drop(publisher);
                self.notify_publisher();
                return;
            };
            // Clear any pre-existing contention flag before scanning `state.queue`
            // so batches activated prior to this scan are drained in one pass,
            // while any caller contending after this point sets the flag again
            // before our post-drop `swap(false)` check.
            self.publisher_contended.store(false, Ordering::SeqCst);
            let outcome = self.drain_nonblocking_prefix(endpoints);
            drop(publisher);
            match outcome {
                NonblockingDrain::WakeBackground => {
                    self.notify_publisher();
                    return;
                }
                NonblockingDrain::Idle => {
                    if !self.publisher_contended.swap(false, Ordering::SeqCst) {
                        return;
                    }
                }
                NonblockingDrain::Faulted => return,
            }
        }
        self.notify_publisher();
    }

    fn run_dedicated_loop(self: Arc<Self>, signal: CancellationToken) -> Result<(), Error> {
        let mut shutdown = PublisherShutdownGuard::new(
            Arc::clone(&self),
            signal,
            PublisherRuntime::DedicatedThread,
        );
        loop {
            let observed = self.wake_epoch.load(Ordering::SeqCst);
            match self.try_publish() {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => return Err(error),
            }
            if self.drained() {
                shutdown.disarm();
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

    /// Run the sole publisher on one dedicated OS thread so synchronous
    /// endpoints (callbacks, `recent_reject`, `fee_estimator`, `ban_peer`)
    /// never invoke Tokio `block_in_place` or churn `GlobalRt` threads.
    /// The task reports publication success. The receiver closes only when
    /// the native publisher has released its endpoints or failed to start.
    pub(super) fn spawn_dedicated(
        self: Arc<Self>,
        handle: &ckb_async_runtime::Handle,
        endpoints: Endpoints,
        signal: CancellationToken,
    ) -> (
        tokio::task::JoinHandle<Result<(), Error>>,
        tokio::sync::oneshot::Receiver<()>,
    ) {
        // Only the native thread owns this sender. A failed spawn drops it
        // immediately, so runtime teardown never waits on a fallback task.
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
                let result = worker_outbox.run_dedicated_loop(worker_signal);
                let _ = done_tx.send(result);
            });
        let task = match spawned {
            Ok(thread_handle) => {
                // Arm before spawning so cancellation before the first poll also
                // wakes the publisher. A timed-out callback owns its endpoints
                // until it returns. Never join that thread on a runtime worker.
                let guard = PublisherAbortGuard {
                    outbox: self,
                    signal,
                    finished: false,
                };
                handle.spawn(async move {
                    let mut guard = guard;
                    let result = done_rx
                        .await
                        .unwrap_or(Err(Error::Fault("notice publisher")));
                    guard.finished = true;
                    let _ = tokio::task::spawn_blocking(move || thread_handle.join()).await;
                    result
                })
            }
            Err(_) => handle.spawn(async move { self.run_installed(signal).await }),
        };
        (task, exited)
    }

    #[cfg(test)]
    pub(super) async fn run(
        self: Arc<Self>,
        endpoints: Endpoints,
        signal: CancellationToken,
    ) -> Result<(), Error> {
        {
            let mut publisher = self.publisher.lock();
            if publisher.is_some() {
                return Err(Error::Fault("duplicate notice publisher"));
            }
            *publisher = Some(endpoints);
        }
        self.run_installed(signal).await
    }

    async fn run_installed(self: Arc<Self>, signal: CancellationToken) -> Result<(), Error> {
        // The fallback task can be dropped before the service observes
        // shutdown. Offload the publisher lock wait during drop so Tokio
        // runtime workers never stall behind an inline submitter.
        let mut shutdown =
            PublisherShutdownGuard::new(Arc::clone(&self), signal, PublisherRuntime::AsyncFallback);
        loop {
            let changed = self.changed.notified();
            if self.try_publish()? {
                continue;
            }
            if self.drained() {
                shutdown.disarm();
                return Ok(());
            }
            if self.faulted.load(Ordering::SeqCst) {
                return Err(Error::Fault("notice publisher"));
            }
            changed.await;
        }
    }
}

#[cfg(test)]
impl Reservation {
    /// Called only after the final owner cut has no expected failure left.
    pub(super) fn append(mut self) -> Arc<Batch> {
        let batch = Arc::clone(&self.batch);
        self.appended = true;
        self.outbox.state.lock().append_batch(&batch);
        batch
    }
}

#[cfg(test)]
impl Drop for Reservation {
    fn drop(&mut self) {
        if !self.appended {
            let mut state = self.outbox.state.lock();
            let failed = self.outbox.release(&self.batch, &mut state);
            drop(state);
            if failed {
                self.outbox.failed.notify_waiters();
            }
            self.outbox.room.notify_waiters();
            self.outbox.notify_publisher();
        }
    }
}
