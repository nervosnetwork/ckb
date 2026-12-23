//! Single-writer transaction-pool store, priority-aware lock boundary and post-lock publication.
//!
//! `Store` pairs one short-hold `RwLock<AuthorityState>` with a `ReorgGate`
//! priority barrier, `ActiveBudget`, runnable work `Queues`, and the ordered
//! `Outbox`. All I/O, VM verification, template construction, callbacks and
//! payload drops happen outside the lock.

mod claim;
mod commit;

pub(in crate::core) use super::entry::materialize_pool_cell;
pub(crate) use claim::WorkClaim;
#[cfg(test)]
pub(crate) use commit::OffLockDropGuard;
pub(crate) use commit::{Commit, CommitNotice};

use super::{
    capture::{Captured, DependencyFacts, TemplateSource},
    entry::{Entry, Error, OutPointKey, Premises, hash_key},
    limits::Limits,
    outbox::Outbox,
    queue::{ActiveBudget, Queues, WorkSelection, WorkStage},
    ranks::RankedPriorities,
    state::{AuthorityState, WAKE_PAGE},
};
use crate::util::{DeadlineCache, FastHashMap};
use ckb_app_config::TxPoolConfig;
#[cfg(test)]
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
    collections::BTreeSet,
    ops::Bound::{Excluded, Included, Unbounded},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Notify;

#[cfg(any(test, feature = "internal"))]
#[path = "../../tests/authority/store_internal.rs"]
mod internal;

#[cfg(test)]
#[path = "../../tests/authority/store_helpers.rs"]
mod helpers;

#[cfg(test)]
#[path = "../../tests/authority/store_budget.rs"]
mod store_budget;
#[cfg(test)]
pub(crate) use store_budget::OwnerUsage;

#[cfg(test)]
#[path = "../../tests/authority/ranks.rs"]
mod rank_tests;

/// Single-lock batched read observation for transaction resolution.
///
/// Only accepted pool producers actually found in `state.owners` are stored in
/// `pool_owners`, so normal on-chain transactions allocate zero prefetch maps.
pub(crate) struct ResolutionObservation {
    pub(crate) view: u64,
    pub(crate) snapshot: Arc<Snapshot>,
    pub(crate) before: Option<Arc<Entry>>,
    pub(crate) pool_owners: FastHashMap<[u8; 32], Arc<Entry>>,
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

/// Dual rotating cursors across `deadlines` and `accepted_times` sharing one
/// bounded per-tick expiry budget.
///
/// Each index is guaranteed at least half of the tick budget whenever both have
/// expired entries (preventing starvation even under continuous arrival), while
/// unused capacity is borrowed by the other index with zero duplicates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ExpiryCursors {
    deadline: Option<(Instant, [u8; 32])>,
    accepted: Option<(u64, [u8; 32])>,
}

/// Single-pass cyclic iterator over expired keys in one ordered `BTreeSet`
/// index, starting strictly after `cursor` and wrapping at most once to
/// `..=cursor` so every expired entry is visited at most once per tick.
fn cyclic_expired<'a, T: Copy + Ord>(
    index: &'a BTreeSet<(T, [u8; 32])>,
    cursor: Option<(T, [u8; 32])>,
    is_expired: impl Fn(T) -> bool + Copy + 'a,
) -> impl Iterator<Item = (T, [u8; 32])> + 'a {
    let (tail, wrap) = match cursor {
        Some(key) => (
            index.range((Excluded(key), Unbounded)),
            Some(index.range((Unbounded, Included(key)))),
        ),
        None => (index.range(..), None),
    };
    tail.copied()
        .take_while(move |&(at, _)| is_expired(at))
        .chain(
            wrap.into_iter()
                .flatten()
                .copied()
                .take_while(move |&(at, _)| is_expired(at)),
        )
}

/// Pull expired owners until `results` reaches `target` or `iter` is observed
/// exhausted. Resets `cursor` to `None` only upon actual exhaustion so an
/// exact-budget page continues strictly after its last returned key next tick.
fn fill_expired<T: Copy + Ord>(
    iter: &mut impl Iterator<Item = (T, [u8; 32])>,
    cursor: &mut Option<(T, [u8; 32])>,
    owners: &FastHashMap<[u8; 32], Arc<Entry>>,
    results: &mut Vec<Arc<Entry>>,
    target: usize,
) {
    while results.len() < target {
        let Some(key @ (_, hash)) = iter.next() else {
            *cursor = None;
            return;
        };
        if let Some(owner) = owners.get(&hash) {
            results.push(Arc::clone(owner));
            *cursor = Some(key);
        }
    }
}
/// Snapshot of one dirty dependency's wake page for off-lock DB checks.
pub(crate) struct WakePageSnapshot {
    pub(crate) view: u64,
    pub(crate) snapshot: Arc<Snapshot>,
    pub(crate) key: OutPointKey,
    pub(crate) pass: u64,
    pub(crate) after: Option<[u8; 32]>,
    pub(crate) entries: Vec<Arc<Entry>>,
}

#[cfg(test)]
type BeforeCommitHook = Arc<dyn Fn() + Send + Sync>;

#[cfg(any(test, feature = "internal"))]
pub type VerifyObserverHook = Arc<dyn Fn(&Byte32) + Send + Sync>;

/// Poll slice for contended `RwLock::try_read_for` waits so shutdown, faults,
/// and paused Tokio clock deadlines are observed promptly.
const RWLOCK_POLL_SLICE: Duration = Duration::from_millis(5);

/// Synchronously poll a contended `parking_lot::RwLock` until `deadline`,
/// checking `check_open` and deadline expiry (including paused Tokio clocks)
/// on every slice. Callers on async workers should attempt `try_read()` first
/// and wrap this helper in `block_offload` only on contention.
pub(crate) fn read_rwlock_until_sync<'a, T>(
    lock: &'a RwLock<T>,
    deadline: tokio::time::Instant,
    timeout_reason: &'static str,
    check_open: impl Fn() -> Result<(), Error>,
) -> Result<RwLockReadGuard<'a, T>, Error> {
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
}

const BUDGET_COOLDOWN_CAPACITY: usize = 1_024;
const BUDGET_COOLDOWN_TTL: Duration = Duration::from_secs(30);

/// Bounded, non-persistent short-TTL cooldown key `(tx_hash, witness_hash)` for
/// remote transactions that recently exhausted their VM CPU-time budget.
type CooldownKey = ([u8; 32], [u8; 32]);

#[cfg(test)]
pub(in crate::core) type RankRebuildObserverHook = Arc<dyn Fn(usize) + Send + Sync>;

/// Acyclic lock hierarchy:
///   1. `state: RwLock<AuthorityState>`
///   2. Leaf bookkeeping locks:
///      - `queues.resolve -> queues.verify -> {queues.paced_peers, budget.active}`
///      - `outbox.state`
///      - `budget_cooldown`
///      - template publication (`candidate_uncles -> current`)
pub(crate) struct Store {
    #[cfg(test)]
    pub(crate) before_commit: Mutex<Option<BeforeCommitHook>>,
    #[cfg(any(test, feature = "internal"))]
    pub(crate) verify_observer: Mutex<Option<VerifyObserverHook>>,
    #[cfg(test)]
    pub(crate) preview_observer: Mutex<Option<VerifyObserverHook>>,
    #[cfg(test)]
    pub(crate) rank_rebuild_observer: Mutex<Option<RankRebuildObserverHook>>,
    #[cfg(test)]
    live_resolved: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    resolve_prefetched_calls: std::sync::atomic::AtomicUsize,
    state: RwLock<AuthorityState>,
    reorg: ReorgGate,
    arrival: AtomicU64,
    stopped: AtomicBool,
    faulted: Arc<AtomicBool>,
    pub(crate) budget: Arc<ActiveBudget>,
    pub(crate) outbox: Arc<Outbox>,
    queues: Queues,
    budget_cooldown: DeadlineCache<CooldownKey>,
    pub(crate) changed: Notify,
    pub(crate) template_changed: Notify,
    /// Publication or a terminal state. Readers must wake even if the driver exits.
    pub(crate) template_updated: Notify,
    pub(crate) work: Notify,
}

impl Store {
    pub(crate) fn with_runtime_workers(
        snapshot: Arc<Snapshot>,
        config: &TxPoolConfig,
        runtime_workers: Option<usize>,
    ) -> Result<Arc<Self>, Error> {
        let limits = Limits::with_runtime_workers(config, snapshot.consensus(), runtime_workers)?;
        Self::with_limits(snapshot, config, limits)
    }

    pub(crate) fn with_limits(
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
            #[cfg(test)]
            resolve_prefetched_calls: std::sync::atomic::AtomicUsize::new(0),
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

    pub(crate) fn state_read(&self) -> RwLockReadGuard<'_, AuthorityState> {
        self.state.read()
    }

    pub(crate) fn try_state_read(&self) -> Option<RwLockReadGuard<'_, AuthorityState>> {
        self.state.try_read()
    }

    pub(crate) fn check_open_with(
        &self,
        allow_stopped: bool,
        fault_context: &'static str,
    ) -> Result<(), Error> {
        if !self.should_continue(fault_context)? && !allow_stopped {
            Err(Error::Closed)
        } else {
            Ok(())
        }
    }

    pub(crate) fn check_open(&self, allow_stopped: bool) -> Result<(), Error> {
        self.check_open_with(allow_stopped, "closed generation")
    }

    pub(crate) fn should_continue(&self, fault_context: &'static str) -> Result<bool, Error> {
        // Sample `stopped` before `faulted` so `Pool::fault()` (`faulted = true`
        // followed by `stopped = true`) can never be observed as a clean stop.
        let stopped = self.is_stopped();
        if self.is_faulted() {
            Err(Error::Fault(fault_context))
        } else {
            Ok(!stopped)
        }
    }

    pub(crate) fn open_state_read(&self) -> Result<RwLockReadGuard<'_, AuthorityState>, Error> {
        let state = self.state.read();
        self.check_open(true)?;
        Ok(state)
    }

    pub(crate) fn is_tx_budget_cooled_down(&self, tx: &TransactionView, now: Instant) -> bool {
        self.budget_cooldown.has_active(now)
            && self.budget_cooldown.is_active(
                &(hash_key(tx.hash_ref()), hash_key(&tx.witness_hash())),
                now,
            )
    }

    #[cfg(test)]
    pub(crate) fn pace_peer(&self, peer: PeerIndex, delay: Duration) {
        self.queues.pace_peer(peer, delay);
    }

    #[cfg(test)]
    pub(crate) fn take_pace_events(&self) -> Vec<(PeerIndex, bool)> {
        self.queues.take_pace_events()
    }

    pub(crate) fn view(&self) -> u64 {
        self.state.read().view
    }

    pub(crate) fn snapshot(&self) -> (u64, Arc<Snapshot>) {
        let state = self.state.read();
        (state.view, Arc::clone(&state.snapshot))
    }

    pub(crate) fn next_arrival(&self) -> Result<u64, Error> {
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
    pub(in crate::core) fn mark_faulted(&self) {
        if !self.faulted.swap(true, Ordering::SeqCst) {
            crate::metrics::record_failure(crate::metrics::FailureBoundary::TypedFault);
        }
    }

    pub(crate) fn fault(&self) {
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
    pub(crate) fn arrival_counter_for_test(&self) -> u64 {
        self.arrival.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn track_live_resolved(&self) -> super::entry::LiveResolvedGuard {
        super::entry::LiveResolvedGuard::new(&self.live_resolved)
    }

    #[cfg(test)]
    pub(crate) fn live_resolved_for_test(&self) -> usize {
        self.live_resolved.load(Ordering::SeqCst)
    }

    pub(crate) fn is_faulted(&self) -> bool {
        self.faulted.load(Ordering::SeqCst)
    }

    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.work.notify_waiters();
        self.changed.notify_waiters();
        self.template_changed.notify_waiters();
        self.template_updated.notify_waiters();
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    pub(crate) fn is_current(&self, entry: &Arc<Entry>) -> bool {
        self.state.read().is_owner(entry)
    }

    pub(crate) fn get(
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
    pub(crate) fn observe_resolution(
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

    pub(crate) fn observe_point_premises(
        &self,
        key: OutPointKey,
        premises: &mut Premises,
    ) -> Result<Option<Arc<Entry>>, Error> {
        Ok(observe_point(&self.state.read(), key, premises)?.cloned())
    }

    /// Observe spender/producer under one short read lock, then copy detached payload off-lock.
    pub(crate) fn resolve_pool_cell(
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
    pub(crate) fn check_premises(&self, view: u64, premises: &Premises) -> Result<(), Error> {
        self.open_state_read()?.validate_premises(view, premises)
    }

    pub(crate) fn validate_preview_premises(
        &self,
        view: u64,
        premises: &Premises,
    ) -> Result<(), Error> {
        #[cfg(test)]
        self.run_before_commit();
        self.open_state_read()?.validate_premises(view, premises)
    }

    pub(crate) fn snapshot_checked(
        &self,
        view: u64,
        premises: &Premises,
    ) -> Result<Arc<Snapshot>, Error> {
        let state = self.open_state_read()?;
        state.validate_premises(view, premises)?;
        Ok(Arc::clone(&state.snapshot))
    }

    pub(crate) fn check_accepted_revision(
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

    fn validate_template_guard<R>(
        state: &AuthorityState,
        source: &TemplateSource,
        publish: impl FnOnce() -> R,
    ) -> Result<R, Error> {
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

    /// Validate a `TemplateSource` under one short blocking read guard and run
    /// `publish`. O(1) when `accepted_detach_revision` is unchanged.
    pub(crate) fn read_template_at<R>(
        &self,
        source: &TemplateSource,
        publish: impl FnOnce() -> R,
    ) -> Result<R, Error> {
        let state = self.open_state_read()?;
        Self::validate_template_guard(&state, source, publish)
    }

    /// Non-blocking template validation fast path returning `None` when
    /// `state` is write-contended so runtime callers can offload only on contention.
    pub(crate) fn try_read_template_at<R>(
        &self,
        source: &TemplateSource,
        publish: impl FnOnce() -> R,
    ) -> Option<Result<R, Error>> {
        let state = self.state.try_read()?;
        Some(
            self.check_open(false)
                .and_then(|()| Self::validate_template_guard(&state, source, publish)),
        )
    }

    /// Pure-sync deadline-bounded template validation for contended callers
    /// (invoked inside `block_offload` by `runtime::template`).
    pub(crate) fn read_template_at_until<R>(
        &self,
        source: &TemplateSource,
        deadline: tokio::time::Instant,
        publish: impl FnOnce() -> R,
    ) -> Result<R, Error> {
        let state =
            read_rwlock_until_sync(&self.state, deadline, "template refresh timeout", || {
                self.check_open(false)
            })?;
        Self::validate_template_guard(&state, source, publish)
    }

    pub(crate) fn capture_all(&self) -> Captured {
        self.capture(false)
    }

    pub(crate) fn capture_accepted(&self) -> Captured {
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

    pub(crate) fn install_unproposed_ranks(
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
    pub(crate) fn publish_metrics(&self) {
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

    pub(crate) fn has_queued_work(&self) -> bool {
        !self.queues.is_empty()
    }

    pub(crate) fn queued_len(&self) -> usize {
        self.queues.queued_len()
    }

    pub(crate) fn has_verify_work(&self) -> bool {
        self.queues.has_verify_work()
    }

    pub(crate) fn pop(
        self: &Arc<Self>,
        stage: WorkStage,
        selection: WorkSelection,
    ) -> Result<Option<WorkClaim>, Error> {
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
        Ok(view.map(|view| WorkClaim::new(Arc::clone(self), entry, view, permit)))
    }

    pub(crate) fn wake_page(&self, cursor: &mut Option<OutPointKey>) -> Option<WakePageSnapshot> {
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

    pub(crate) fn expired(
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
        let mut accepted = cyclic_expired(&state.accepted_times, cursors.accepted, |at| {
            at < accepted_before
        });
        let mut deadlines = cyclic_expired(&state.deadlines, cursors.deadline, |at| at <= now);
        fill_expired(
            &mut accepted,
            &mut cursors.accepted,
            &state.owners,
            &mut results,
            max.div_ceil(2),
        );
        fill_expired(
            &mut deadlines,
            &mut cursors.deadline,
            &state.owners,
            &mut results,
            max,
        );
        fill_expired(
            &mut accepted,
            &mut cursors.accepted,
            &state.owners,
            &mut results,
            max,
        );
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
    pub(crate) fn run_preview_observer(&self, hash: &Byte32) {
        let hook = self.preview_observer.lock().clone();
        if let Some(hook) = hook {
            hook(hash);
        }
    }

    #[cfg(test)]
    pub(crate) fn record_resolve_prefetched(&self) {
        self.resolve_prefetched_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn resolve_prefetched_calls(&self) -> usize {
        self.resolve_prefetched_calls
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}
