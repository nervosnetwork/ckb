//! Single-writer transaction-pool store, priority-aware lock boundary and post-lock publication.
//!
//! `Store` pairs one short-hold `RwLock<AuthorityState>` with a `ReorgGate`
//! priority barrier, `ActiveBudget`, runnable work `Queues`, and the ordered
//! `Outbox`. All I/O, VM verification, template construction, callbacks and
//! payload drops happen outside the lock.

mod commit;

pub(super) use super::residency::materialize_pool_cell;
pub(super) use commit::{Commit, PublishMode};

use super::{
    budget::{ActiveBudget, Limits},
    jobs::Job,
    model::{Entry, Error, OutPointKey, Premises, hash_key},
    notice::Outbox,
    queue::{Queues, WorkSelection, WorkStage},
    ranks::RankedPriorities,
    state::{AuthorityState, WAKE_PAGE},
    template::TemplateSource,
};
use crate::util::{DeadlineCache, FastHashMap};
use ckb_app_config::TxPoolConfig;
use ckb_network::PeerIndex;
use ckb_snapshot::Snapshot;
use ckb_types::{
    core::{TransactionView, cell::CellMeta},
    packed::{Byte32, OutPoint},
};
#[cfg(any(test, feature = "internal"))]
use ckb_util::parking_lot::Mutex;
use ckb_util::parking_lot::{RwLock, RwLockReadGuard};
use commit::ReorgGate;
use std::{
    collections::{BTreeSet, btree_set},
    ops::Bound::{Excluded, Included, Unbounded},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Notify;

#[cfg(test)]
#[path = "../tests/authority/concurrency.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/authority/state_transitions.rs"]
mod transition_tests;

/// Single-lock batched read observation for transaction resolution.
///
/// Only accepted pool producers actually found in `state.owners` are stored in
/// `pool_owners`, so normal on-chain transactions allocate zero prefetch maps.
pub(super) struct ResolutionObservation {
    pub(super) view: u64,
    pub(super) snapshot: Arc<Snapshot>,
    pub(super) before: Option<Arc<Entry>>,
    pub(super) pool_owners: FastHashMap<[u8; 32], Arc<Entry>>,
}

fn observe_point<'a>(
    state: &'a AuthorityState,
    key: OutPointKey,
    premises: &mut Premises,
) -> Result<Option<&'a Arc<Entry>>, Error> {
    premises.observe_spender_key(key, state.spenders.get(&key).copied())?;
    let tx_hash = *key.tx_hash();
    let owner = state.owners.get(&tx_hash);
    premises.observe_owner_key(tx_hash, owner)?;
    Ok(owner.filter(|entry| entry.accepted().is_some()))
}

/// Coherent snapshot of owners without retaining any authority lock.
pub(super) struct Captured {
    pub(super) view: u64,
    pub(super) snapshot: Arc<Snapshot>,
    pub(super) owners: Vec<Arc<Entry>>,
    pub(super) accepted_count: usize,
    pub(super) proposed_count: usize,
    pub(super) accepted_revision: u64,
    pub(super) accepted_detach_revision: u64,
    pub(super) proposed_revision: u64,
    pub(super) dependencies: DependencyFacts,
}

/// Independent proofs from the same cut as the accepted owners. An
/// uncertified relationship must be derived from the captured bodies.
#[derive(Clone, Copy, Default)]
pub(super) struct DependencyFacts {
    pub(super) no_pool_parents: bool,
    pub(super) no_spent_deps: bool,
}

/// Dual rotating cursors across `deadlines` and `accepted_times` sharing one
/// bounded per-tick expiry budget.
///
/// Each index is guaranteed at least half of the tick budget whenever both have
/// expired entries (preventing starvation even under continuous arrival), while
/// unused capacity is borrowed by the other index with zero duplicates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ExpiryCursors {
    deadline: Option<(Instant, [u8; 32])>,
    accepted: Option<(u64, [u8; 32])>,
}

/// Single-pass cyclic iterator over expired keys in one ordered `BTreeSet`
/// index, starting strictly after the previous cursor and wrapping at most once
/// to `..=cursor` so every expired entry is visited at most once per tick.
struct CyclicExpiredIter<'a, T: Copy + Ord, F> {
    first: btree_set::Range<'a, (T, [u8; 32])>,
    wrap: Option<btree_set::Range<'a, (T, [u8; 32])>>,
    is_expired: F,
}

impl<T: Copy + Ord, F: Fn(T) -> bool> Iterator for CyclicExpiredIter<'_, T, F> {
    type Item = (T, [u8; 32]);

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(&key @ (at, _)) = self.first.next()
            && (self.is_expired)(at)
        {
            return Some(key);
        }
        // Once the tail either ends or hits the first non-expired key, wrap at
        // most once to `..=cursor`.
        if let Some(wrap) = self.wrap.take() {
            self.first = wrap;
            if let Some(&key @ (at, _)) = self.first.next()
                && (self.is_expired)(at)
            {
                return Some(key);
            }
        }
        None
    }
}

/// Resumable per-index scan holding one cyclic iterator and updating its
/// persistent cursor on [`Self::finish`] (resetting to `None` only once the
/// iterator proves every currently expired entry was visited).
struct ExpiryScan<'a, T: Copy + Ord, F> {
    cursor: &'a mut Option<(T, [u8; 32])>,
    iter: CyclicExpiredIter<'a, T, F>,
    last: Option<(T, [u8; 32])>,
    exhausted: bool,
}

impl<'a, T: Copy + Ord, F: Fn(T) -> bool> ExpiryScan<'a, T, F> {
    fn new(
        index: &'a BTreeSet<(T, [u8; 32])>,
        cursor: &'a mut Option<(T, [u8; 32])>,
        is_expired: F,
    ) -> Self {
        let (first, wrap) = match *cursor {
            Some(key) => (
                index.range((Excluded(key), Unbounded)),
                Some(index.range((Unbounded, Included(key)))),
            ),
            None => (index.range(..), None),
        };
        Self {
            cursor,
            iter: CyclicExpiredIter {
                first,
                wrap,
                is_expired,
            },
            last: None,
            exhausted: false,
        }
    }

    fn fill(
        &mut self,
        owners: &FastHashMap<[u8; 32], Arc<Entry>>,
        results: &mut Vec<Arc<Entry>>,
        target: usize,
    ) {
        while !self.exhausted && results.len() < target {
            let Some(key @ (_, hash)) = self.iter.next() else {
                self.exhausted = true;
                break;
            };
            if let Some(owner) = owners.get(&hash) {
                results.push(Arc::clone(owner));
                self.last = Some(key);
            }
        }
    }

    fn finish(self) {
        if self.exhausted {
            *self.cursor = None;
        } else if let Some(last) = self.last {
            *self.cursor = Some(last);
        }
    }
}
/// Snapshot of one dirty dependency's wake page for off-lock DB checks.
pub(super) struct WakePageSnapshot {
    pub(super) view: u64,
    pub(super) snapshot: Arc<Snapshot>,
    pub(super) key: OutPointKey,
    pub(super) pass: u64,
    pub(super) after: Option<[u8; 32]>,
    pub(super) entries: Vec<Arc<Entry>>,
}

#[cfg(test)]
type BeforeCommitHook = Arc<dyn Fn() + Send + Sync>;

#[cfg(any(test, feature = "internal"))]
pub type VerifyObserverHook = Arc<dyn Fn(&Byte32) + Send + Sync>;

/// Poll slice for contended `RwLock::try_read_for` waits so shutdown, faults,
/// and paused Tokio clock deadlines are observed promptly.
const RWLOCK_POLL_SLICE: Duration = Duration::from_millis(5);

/// Acquire a `parking_lot::RwLock` read guard bounded by `deadline`.
///
/// Uncontended reads return immediately without offloading; contended reads
/// offload and wait in bounded slices so shutdown, faults and deadline expiry
/// (including paused Tokio clocks) are observed promptly.
pub(super) fn read_rwlock_until<'a, T>(
    lock: &'a RwLock<T>,
    deadline: tokio::time::Instant,
    timeout_reason: &'static str,
    check_open: impl Fn() -> Result<(), Error>,
) -> Result<RwLockReadGuard<'a, T>, Error> {
    if let Some(guard) = lock.try_read() {
        check_open()?;
        return Ok(guard);
    }
    crate::util::block_offload(|| {
        loop {
            check_open()?;
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(Error::Full(timeout_reason.into()));
            }
            let slice = remaining.min(RWLOCK_POLL_SLICE);
            if let Some(guard) = lock.try_read_for(slice) {
                check_open()?;
                return Ok(guard);
            }
        }
    })
}

const BUDGET_COOLDOWN_CAPACITY: usize = 1_024;
const BUDGET_COOLDOWN_TTL: Duration = Duration::from_secs(30);

/// Bounded, non-persistent short-TTL cooldown key `(tx_hash, witness_hash)` for
/// remote transactions that recently exhausted their VM CPU-time budget.
type CooldownKey = ([u8; 32], [u8; 32]);

#[cfg(test)]
pub(super) type RankRebuildObserverHook = Arc<dyn Fn(usize) + Send + Sync>;

/// Acyclic lock hierarchy:
///   1. `state: RwLock<AuthorityState>`
///   2. Leaf bookkeeping locks:
///      - `queues.resolve -> queues.verify -> {queues.paced_peers, budget.active}`
///      - `outbox.state`
///      - `budget_cooldown`
///      - template publication (`candidate_uncles -> current`)
pub(super) struct Store {
    #[cfg(test)]
    pub(super) before_commit: Mutex<Option<BeforeCommitHook>>,
    #[cfg(any(test, feature = "internal"))]
    pub(super) verify_observer: Mutex<Option<VerifyObserverHook>>,
    #[cfg(test)]
    pub(super) preview_observer: Mutex<Option<VerifyObserverHook>>,
    #[cfg(test)]
    pub(super) rank_rebuild_observer: Mutex<Option<RankRebuildObserverHook>>,
    #[cfg(test)]
    live_resolved: Arc<std::sync::atomic::AtomicUsize>,
    state: RwLock<AuthorityState>,
    reorg: ReorgGate,
    arrival: AtomicU64,
    stopped: AtomicBool,
    faulted: Arc<AtomicBool>,
    pub(super) budget: Arc<ActiveBudget>,
    pub(super) outbox: Arc<Outbox>,
    queues: Queues,
    budget_cooldown: DeadlineCache<CooldownKey>,
    pub(super) changed: Notify,
    pub(super) template_changed: Notify,
    /// Publication or a terminal state. Readers must wake even if the driver exits.
    pub(super) template_updated: Notify,
    pub(super) work: Notify,
}

impl Store {
    pub(super) fn with_runtime_workers(
        snapshot: Arc<Snapshot>,
        config: &TxPoolConfig,
        runtime_workers: Option<usize>,
    ) -> Result<Arc<Self>, Error> {
        let limits = Limits::with_runtime_workers(config, snapshot.consensus(), runtime_workers)?;
        Self::with_limits(snapshot, config, limits)
    }

    pub(super) fn with_limits(
        snapshot: Arc<Snapshot>,
        config: &TxPoolConfig,
        limits: Limits,
    ) -> Result<Arc<Self>, Error> {
        let faulted = Arc::new(AtomicBool::new(false));
        let outbox = Outbox::new(&limits, Arc::clone(&faulted))?;
        let budget = ActiveBudget::new(limits, Arc::clone(&faulted));
        Ok(Arc::new(Self {
            #[cfg(test)]
            before_commit: Mutex::new(None),
            #[cfg(any(test, feature = "internal"))]
            verify_observer: Mutex::new(None),
            #[cfg(test)]
            preview_observer: Mutex::new(None),
            #[cfg(test)]
            rank_rebuild_observer: Mutex::new(None),
            #[cfg(test)]
            live_resolved: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            state: RwLock::new(AuthorityState::new(snapshot)),
            reorg: ReorgGate::default(),
            arrival: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
            faulted,
            budget,
            outbox,
            queues: Queues::new(config.verify_ordering, config.max_tx_verify_cycles),
            budget_cooldown: DeadlineCache::new(BUDGET_COOLDOWN_CAPACITY),
            changed: Notify::new(),
            template_changed: Notify::new(),
            template_updated: Notify::new(),
            work: Notify::new(),
        }))
    }

    pub(super) fn state_read(&self) -> RwLockReadGuard<'_, AuthorityState> {
        self.state.read()
    }

    pub(super) fn try_state_read(&self) -> Option<RwLockReadGuard<'_, AuthorityState>> {
        self.state.try_read()
    }

    pub(super) fn check_open_with(
        &self,
        allow_stopped: bool,
        fault_context: &'static str,
    ) -> Result<(), Error> {
        // Sample `stopped` before `faulted` so `Pool::fault()` (`faulted = true`
        // followed by `stopped = true`) can never be observed as a clean stop.
        let stopped = self.is_stopped();
        if self.is_faulted() {
            Err(Error::Fault(fault_context))
        } else if !allow_stopped && stopped {
            Err(Error::Closed)
        } else {
            Ok(())
        }
    }

    pub(super) fn check_open(&self, allow_stopped: bool) -> Result<(), Error> {
        self.check_open_with(allow_stopped, "closed generation")
    }

    pub(super) fn should_continue(&self, fault_context: &'static str) -> Result<bool, Error> {
        let stopped = self.is_stopped();
        if self.is_faulted() {
            Err(Error::Fault(fault_context))
        } else {
            Ok(!stopped)
        }
    }

    pub(super) fn open_state_read(&self) -> Result<RwLockReadGuard<'_, AuthorityState>, Error> {
        let state = self.state.read();
        self.check_open(true)?;
        Ok(state)
    }

    /// Acquire `state.read()` bounded by `deadline`, checking fault/stop and
    /// virtual/wall-clock expiry if a writer holds the lock.
    fn open_state_read_until(
        &self,
        deadline: tokio::time::Instant,
    ) -> Result<RwLockReadGuard<'_, AuthorityState>, Error> {
        read_rwlock_until(&self.state, deadline, "template refresh timeout", || {
            self.check_open(false)
        })
    }

    pub(super) fn is_tx_budget_cooled_down(&self, tx: &TransactionView, now: Instant) -> bool {
        self.budget_cooldown.has_active(now)
            && self.budget_cooldown.is_active(
                &(hash_key(tx.hash_ref()), hash_key(&tx.witness_hash())),
                now,
            )
    }

    pub(super) fn pace_peer(&self, peer: PeerIndex, delay: Duration) {
        self.queues.pace_peer(peer, delay);
    }

    pub(super) fn view(&self) -> u64 {
        self.state.read().view
    }

    pub(super) fn snapshot(&self) -> (u64, Arc<Snapshot>) {
        let state = self.state.read();
        (state.view, Arc::clone(&state.snapshot))
    }

    pub(super) fn next_arrival(&self) -> Result<u64, Error> {
        match self
            .arrival
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                current.checked_add(1)
            }) {
            Ok(current) => Ok(current),
            Err(_) => {
                self.fault();
                Err(Error::Fault("arrival counter"))
            }
        }
    }

    /// Publish the terminal fault flag synchronously (safe to call while
    /// holding `state.write()` before releasing the lock).
    pub(super) fn mark_faulted(&self) {
        if !self.faulted.swap(true, Ordering::SeqCst) {
            crate::metrics::record_failure(crate::metrics::FailureBoundary::TypedFault);
        }
    }

    pub(super) fn fault(&self) {
        self.mark_faulted();
        self.changed.notify_waiters();
        self.template_changed.notify_waiters();
        self.template_updated.notify_waiters();
        self.work.notify_waiters();
        self.outbox.failed.notify_waiters();
        self.outbox.room.notify_waiters();
        self.outbox.notify_publisher();
        self.budget.active_changed.notify_waiters();
    }

    #[cfg(test)]
    pub(super) fn arrival_counter_for_test(&self) -> u64 {
        self.arrival.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn track_live_resolved(&self) -> super::model::LiveResolvedGuard {
        super::model::LiveResolvedGuard::new(&self.live_resolved)
    }

    #[cfg(test)]
    pub(super) fn live_resolved_for_test(&self) -> usize {
        self.live_resolved.load(Ordering::SeqCst)
    }

    pub(super) fn is_faulted(&self) -> bool {
        self.faulted.load(Ordering::SeqCst)
    }

    pub(super) fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.work.notify_waiters();
        self.changed.notify_waiters();
        self.template_changed.notify_waiters();
        self.template_updated.notify_waiters();
    }

    pub(super) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    pub(super) fn is_current(&self, entry: &Arc<Entry>) -> bool {
        self.state.read().is_owner(entry)
    }

    pub(super) fn get(
        &self,
        hash: &Byte32,
        premises: &mut Premises,
    ) -> Result<Option<Arc<Entry>>, Error> {
        let entry = self.state.read().owners.get(&hash_key(hash)).cloned();
        premises.observe_owner(hash, entry.as_ref())?;
        Ok(entry)
    }

    /// Observe chain view, snapshot, optional own entry, and every prefetched
    /// outpoint's spender/producer under one single short `state.read()`.
    pub(super) fn observe_resolution(
        &self,
        own_hash: Option<&Byte32>,
        points: &[OutPointKey],
        premises: &mut Premises,
    ) -> Result<ResolutionObservation, Error> {
        let mut pool_owners = FastHashMap::default();
        premises.reserve(points.len());
        let state = self.state.read();
        let view = state.view;
        let snapshot = Arc::clone(&state.snapshot);
        let before = own_hash.and_then(|hash| state.owners.get(&hash_key(hash)).cloned());
        if before.as_ref().is_none_or(|e| e.accepted().is_none()) {
            for &key in points {
                if let Some(owner) = observe_point(&state, key, premises)? {
                    pool_owners
                        .entry(*key.tx_hash())
                        .or_insert_with(|| Arc::clone(owner));
                }
            }
        }
        Ok(ResolutionObservation {
            view,
            snapshot,
            before,
            pool_owners,
        })
    }

    pub(super) fn observe_point_premises(
        &self,
        key: OutPointKey,
        premises: &mut Premises,
    ) -> Result<Option<Arc<Entry>>, Error> {
        Ok(observe_point(&self.state.read(), key, premises)?.cloned())
    }

    /// Observe spender/producer under one short read lock, then copy detached payload off-lock.
    pub(super) fn resolve_pool_cell(
        &self,
        point: &OutPoint,
        byte_limit: usize,
        premises: &mut Premises,
    ) -> Result<Option<CellMeta>, Error> {
        let key = OutPointKey::from_out_point(point);
        let Some(owner) = self.observe_point_premises(key, premises)? else {
            return Ok(None);
        };
        materialize_pool_cell(&owner, point, key.index(), byte_limit)
    }

    #[cfg(test)]
    pub(super) fn check_premises(&self, view: u64, premises: &Premises) -> Result<(), Error> {
        self.open_state_read()?.validate_premises(view, premises)
    }

    pub(super) fn validate_preview_premises(
        &self,
        view: u64,
        premises: &Premises,
    ) -> Result<(), Error> {
        #[cfg(test)]
        self.run_before_commit();
        self.open_state_read()?.validate_premises(view, premises)
    }

    pub(super) fn snapshot_checked(
        &self,
        view: u64,
        premises: &Premises,
    ) -> Result<Arc<Snapshot>, Error> {
        let state = self.open_state_read()?;
        state.validate_premises(view, premises)?;
        Ok(Arc::clone(&state.snapshot))
    }

    pub(super) fn check_accepted_revision(
        &self,
        view: u64,
        accepted_revision: u64,
    ) -> Result<(), Error> {
        let state = self.open_state_read()?;
        if state.view == view && state.accepted_revision == accepted_revision {
            Ok(())
        } else {
            Err(Error::Stale)
        }
    }

    /// Validate a `TemplateSource` under one short read guard (optionally
    /// bounded by `deadline`) and run `publish`. O(1) when
    /// `accepted_detach_revision` is unchanged since template capture.
    pub(super) fn read_template_at<R>(
        &self,
        source: &TemplateSource,
        deadline: Option<tokio::time::Instant>,
        publish: impl FnOnce() -> R,
    ) -> Result<R, Error> {
        let state = match deadline {
            Some(deadline) => self.open_state_read_until(deadline)?,
            None => self.open_state_read()?,
        };
        if state.view != source.view {
            return Err(Error::Stale);
        }
        if state.accepted_detach_revision != source.removal_revision {
            for (hash, expected) in &source.selected_owners {
                if state
                    .owners
                    .get(hash)
                    .is_none_or(|current| !std::ptr::eq(expected.as_ptr(), Arc::as_ptr(current)))
                {
                    return Err(Error::Stale);
                }
            }
        }
        Ok(publish())
    }

    pub(super) fn capture_all(&self) -> Captured {
        self.capture(false)
    }

    pub(super) fn capture_accepted(&self) -> Captured {
        self.capture(true)
    }

    fn capture(&self, accepted_only: bool) -> Captured {
        self.reorg.wait_if_pending();
        let state = self.state.read();
        let owners = state.collect_owners(accepted_only);
        let dependencies = DependencyFacts {
            no_pool_parents: state.children.is_empty(),
            no_spent_deps: state.spent_deps_count == 0,
        };
        Captured {
            view: state.view,
            snapshot: Arc::clone(&state.snapshot),
            owners,
            accepted_count: state.usage.accepted.items,
            proposed_count: state.proposed_count,
            accepted_revision: state.accepted_revision,
            accepted_detach_revision: state.accepted_detach_revision,
            proposed_revision: state.proposed_revision,
            dependencies,
        }
    }

    pub(super) fn install_unproposed_ranks(
        &self,
        view: u64,
        accepted_revision: u64,
        ranks: RankedPriorities,
    ) {
        self.reorg.wait_if_pending();
        let retired = {
            let mut state = self.state.write();
            if state.view == view && state.accepted_revision == accepted_revision {
                state.unproposed_ranks.replace(ranks)
            } else {
                // Move stale ranks out so deallocation happens strictly off-lock.
                Some(ranks)
            }
        };
        drop(retired);
    }

    /// Capture both entry-band and residency counters under one short read
    /// guard and publish them after lock release.
    pub(super) fn publish_metrics(&self) {
        if ckb_metrics::handle().is_none() {
            return;
        }
        let (pending, gap, proposed, accepted, pipeline, remote, history) = {
            let state = self.state.read();
            (
                state.pending_only_count(),
                state.gap_count,
                state.proposed_count,
                state.usage.accepted.items,
                state.usage.pipeline,
                state.usage.remote,
                state.usage.history,
            )
        };
        if let Some(pending) = pending {
            crate::metrics::publish_entry_usage(pending, gap, proposed);
        } else {
            ckb_logger::error!(
                "Inconsistent tx-pool entry metrics: accepted={}, gap={}, proposed={}",
                accepted,
                gap,
                proposed,
            );
        }
        crate::metrics::publish_pipeline_residency(
            pipeline.items,
            pipeline.bytes,
            remote.items,
            remote.bytes,
            history.items,
            history.bytes,
            self.budget.active_total(),
        );
    }

    pub(super) fn has_queued_work(&self) -> bool {
        !self.queues.is_empty()
    }

    pub(super) fn queued_len(&self) -> usize {
        self.queues.queued_len()
    }

    pub(super) fn has_verify_work(&self) -> bool {
        self.queues.has_verify_work()
    }

    pub(super) fn pop(
        self: &Arc<Self>,
        stage: WorkStage,
        selection: WorkSelection,
    ) -> Result<Option<Job>, Error> {
        if self.is_stopped() {
            return Ok(None);
        }
        let Some((entry, permit)) = self.queues.pop(stage, selection, &self.budget)? else {
            return Ok(None);
        };
        let view = {
            let state = self.state.read();
            state.is_owner(&entry).then_some(state.view)
        };
        Ok(view.map(|view| Job::new(Arc::clone(self), entry, view, permit)))
    }

    pub(super) fn wake_page(&self, cursor: &mut Option<OutPointKey>) -> Option<WakePageSnapshot> {
        let state = self.state.read();
        let key = *cursor
            .as_ref()
            .and_then(|after| state.dirty_wakes.range((Excluded(after), Unbounded)).next())
            .or_else(|| state.dirty_wakes.first())?;
        *cursor = Some(key);
        let row = state.waiters.get(&key)?;
        let wake = row.wake.as_ref()?;
        // The owner's edge charge covers every trigger. Admit the first
        // owner unconditionally so that even a large row makes progress.
        let mut remaining = self.budget.limits.per_job.edges;
        let mut after = wake.after;
        let mut entries = Vec::new();
        for hash in row
            .wake_candidates(wake.pass, wake.after.as_ref())
            .take(WAKE_PAGE)
        {
            let entry = state.owners.get(hash)?;
            let edges = entry.charge().edges;
            if !entries.is_empty() && edges > remaining {
                break;
            }
            remaining = remaining.saturating_sub(edges);
            entries.push(Arc::clone(entry));
            after = Some(*hash);
        }
        Some(WakePageSnapshot {
            view: state.view,
            snapshot: Arc::clone(&state.snapshot),
            key,
            pass: wake.pass,
            after,
            entries,
        })
    }

    pub(super) fn expired(
        &self,
        now: Instant,
        accepted_before: u64,
        max: usize,
        cursors: &mut ExpiryCursors,
    ) -> Vec<Arc<Entry>> {
        if max == 0 {
            return Vec::new();
        }
        let state = self.state.read();
        let mut results = Vec::with_capacity(max.min(32));
        let mut accepted = ExpiryScan::new(&state.accepted_times, &mut cursors.accepted, |at| {
            at < accepted_before
        });
        let mut deadlines =
            ExpiryScan::new(&state.deadlines, &mut cursors.deadline, |at| at <= now);
        accepted.fill(&state.owners, &mut results, max.div_ceil(2));
        deadlines.fill(&state.owners, &mut results, max);
        accepted.fill(&state.owners, &mut results, max);
        accepted.finish();
        deadlines.finish();
        results
    }

    #[cfg(test)]
    fn run_before_commit(&self) {
        thread_local! {
            static IN_BEFORE_COMMIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        if IN_BEFORE_COMMIT.with(|flag| flag.replace(true)) {
            return;
        }
        let _reset = crate::util::OnDrop::new(|| IN_BEFORE_COMMIT.with(|flag| flag.set(false)));
        let hook = self.before_commit.lock().clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    pub(super) fn run_preview_observer(&self, hash: &Byte32) {
        let hook = self.preview_observer.lock().clone();
        if let Some(hook) = hook {
            hook(hash);
        }
    }
}
