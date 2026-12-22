//! Single-writer transaction-pool store, priority-aware lock boundary and post-lock publication.
//!
//! `Store` pairs one short-hold `RwLock<AuthorityState>` with a `ReorgGate`
//! priority barrier, `ActiveBudget`, runnable work `Queues`, and the ordered
//! `Outbox`. All I/O, VM verification, template construction, callbacks and
//! payload drops happen outside the lock.

mod commit;

pub(super) use super::residency::materialize_pool_cell;
pub(super) use commit::{Commit, CommitMode};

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
    ops::Bound::{Excluded, Unbounded},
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
impl WakePageSnapshot {
    pub(super) fn key(&self) -> OutPointKey {
        self.key
    }

    pub(super) fn pass(&self) -> u64 {
        self.pass
    }

    pub(super) fn hashes(&self) -> Vec<[u8; 32]> {
        self.entries
            .iter()
            .map(|entry| entry.hash_bytes())
            .collect()
    }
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
    #[cfg(test)]
    pub(super) fn new(snapshot: Arc<Snapshot>, config: &TxPoolConfig) -> Result<Arc<Self>, Error> {
        Self::with_runtime_workers(snapshot, config, None)
    }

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

    pub(super) fn open_state_read(&self) -> Result<RwLockReadGuard<'_, AuthorityState>, Error> {
        let state = self.state.read();
        if self.is_faulted() {
            return Err(Error::Fault("closed generation"));
        }
        Ok(state)
    }

    /// Acquire `state.read()` bounded by `deadline`, checking fault/stop and
    /// virtual/wall-clock expiry if a writer holds the lock.
    fn open_state_read_until(
        &self,
        deadline: tokio::time::Instant,
    ) -> Result<RwLockReadGuard<'_, AuthorityState>, Error> {
        read_rwlock_until(&self.state, deadline, "template refresh timeout", || {
            if self.is_faulted() {
                Err(Error::Fault("closed generation"))
            } else if self.is_stopped() {
                Err(Error::Closed)
            } else {
                Ok(())
            }
        })
    }

    #[cfg(test)]
    pub(super) fn state_write(
        &self,
    ) -> ckb_util::parking_lot::RwLockWriteGuard<'_, AuthorityState> {
        self.state.write()
    }

    #[cfg(test)]
    pub(super) fn record_budget_cooldown(&self, tx_hash: [u8; 32], witness_hash: [u8; 32]) {
        if let Some(deadline) = Instant::now().checked_add(BUDGET_COOLDOWN_TTL) {
            self.budget_cooldown
                .record((tx_hash, witness_hash), deadline);
        }
    }

    #[cfg(test)]
    pub(super) fn is_budget_cooled_down(
        &self,
        tx_hash: [u8; 32],
        witness_hash: [u8; 32],
        now: Instant,
    ) -> bool {
        self.budget_cooldown
            .is_active(&(tx_hash, witness_hash), now)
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

    pub(super) fn fault(&self) {
        if !self.faulted.swap(true, Ordering::SeqCst) {
            crate::metrics::record_failure(crate::metrics::FailureBoundary::TypedFault);
        }
        self.changed.notify_waiters();
        self.template_changed.notify_waiters();
        self.template_updated.notify_waiters();
        self.work.notify_waiters();
        self.outbox.failed.notify_waiters();
        self.outbox.changed.notify_waiters();
        self.outbox.room.notify_waiters();
        self.outbox.notify_publisher();
        self.budget.active_changed.notify_waiters();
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

    #[cfg(test)]
    pub(super) fn point(&self, hash: &Byte32) -> (Arc<Snapshot>, Option<Arc<Entry>>) {
        let state = self.state.read();
        (
            Arc::clone(&state.snapshot),
            state.owners.get(&hash_key(hash)).cloned(),
        )
    }

    pub(super) fn is_current(&self, entry: &Arc<Entry>) -> bool {
        self.state
            .read()
            .owners
            .get(&entry.hash_bytes())
            .is_some_and(|current| Arc::ptr_eq(current, entry))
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
        self.check_premises(view, premises)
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

    /// Validate a `TemplateSource` under one short read guard and run `publish`.
    /// O(1) when `accepted_detach_revision` is unchanged since template capture.
    pub(super) fn read_template<R>(
        &self,
        source: &TemplateSource,
        publish: impl FnOnce() -> R,
    ) -> Result<R, Error> {
        let state = self.open_state_read()?;
        Self::validate_template_source(&state, source)?;
        Ok(publish())
    }

    /// Validate a `TemplateSource` bounded by `deadline` so cache validation
    /// cannot hang past the request deadline when a writer holds `state`.
    pub(super) fn read_template_until<R>(
        &self,
        source: &TemplateSource,
        deadline: tokio::time::Instant,
        publish: impl FnOnce() -> R,
    ) -> Result<R, Error> {
        let state = self.open_state_read_until(deadline)?;
        Self::validate_template_source(&state, source)?;
        Ok(publish())
    }

    fn validate_template_source(
        state: &AuthorityState,
        source: &TemplateSource,
    ) -> Result<(), Error> {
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
        Ok(())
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
        generation: u64,
        ranks: RankedPriorities,
    ) {
        self.reorg.wait_if_pending();
        let retired = {
            let mut state = self.state.write();
            if state.view == view
                && state.accepted_revision == accepted_revision
                && state.rank_generation == generation
            {
                std::mem::replace(&mut state.unproposed_ranks, ranks)
            } else {
                // Move stale ranks out so deallocation happens strictly off-lock.
                ranks
            }
        };
        drop(retired);
    }

    pub(super) fn publish_entry_metrics(&self) {
        if ckb_metrics::handle().is_none() {
            return;
        }
        let (pending, gap, proposed, accepted) = {
            let state = self.state.read();
            (
                state.pending_count(),
                state.gap_count,
                state.proposed_count,
                state.usage.accepted.items,
            )
        };
        let Some(pending) = pending else {
            ckb_logger::error!(
                "Inconsistent tx-pool entry metrics: accepted={}, gap={}, proposed={}",
                accepted,
                gap,
                proposed,
            );
            return;
        };
        crate::metrics::EntryUsage {
            pending,
            gap,
            proposed,
        }
        .publish();
    }

    pub(super) fn publish_budget_metrics(&self) {
        if ckb_metrics::handle().is_none() {
            return;
        }
        let (pipeline, remote, history) = {
            let state = self.state.read();
            (
                state.usage.pipeline,
                state.usage.remote,
                state.usage.history,
            )
        };
        crate::metrics::PipelineResidencyUsage {
            total_entries: pipeline.items,
            total_bytes: pipeline.bytes,
            remote_entries: remote.items,
            remote_bytes: remote.bytes,
            conflict_entries: history.items,
            conflict_bytes: history.bytes,
            active_work: self.budget.active_total(),
        }
        .publish();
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
            state
                .owners
                .get(&entry.hash_bytes())
                .is_some_and(|current| Arc::ptr_eq(current, &entry))
                .then_some(state.view)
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
    ) -> Vec<Arc<Entry>> {
        if max == 0 {
            return Vec::new();
        }
        let state = self.state.read();
        let hashes = state
            .deadlines
            .iter()
            .take_while(|(at, _)| *at <= now)
            .map(|(_, hash)| hash)
            .chain(
                state
                    .accepted_times
                    .iter()
                    .take_while(|(at, _)| *at < accepted_before)
                    .map(|(_, hash)| hash),
            );
        hashes
            .filter_map(|hash| state.owners.get(hash).cloned())
            .take(max)
            .collect()
    }

    #[cfg(test)]
    fn run_before_commit(&self) {
        thread_local! {
            static IN_BEFORE_COMMIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                IN_BEFORE_COMMIT.with(|flag| flag.set(false));
            }
        }
        if IN_BEFORE_COMMIT.with(|flag| flag.replace(true)) {
            return;
        }
        let _reset = Reset;
        let hook = self.before_commit.lock().clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(any(test, feature = "internal"))]
    pub(super) fn verify_observer_task(&self, hash: &Byte32) -> Option<Box<dyn FnOnce() + Send>> {
        let hook = self.verify_observer.lock().clone()?;
        let hash = hash.clone();
        Some(Box::new(move || hook(&hash)))
    }

    #[cfg(any(test, feature = "internal"))]
    pub(super) fn run_verify_observer(&self, hash: &Byte32) {
        let hook = self.verify_observer.lock().clone();
        if let Some(hook) = hook {
            hook(hash);
        }
    }

    #[cfg(test)]
    pub(super) fn run_preview_observer(&self, hash: &Byte32) {
        let hook = self.preview_observer.lock().clone();
        if let Some(hook) = hook {
            hook(hash);
        }
    }

    #[cfg(test)]
    pub(super) fn owner_usage(&self) -> super::budget::OwnerUsage {
        self.state.read().usage.to_owner_usage()
    }

    #[cfg(test)]
    pub(super) fn accepted_usage(&self) -> super::budget::Amount {
        self.state.read().usage.accepted
    }

    #[cfg(test)]
    pub(super) fn peer_banned(&self, peer: PeerIndex) -> bool {
        self.state.read().is_peer_banned(peer, Instant::now())
    }

    #[cfg(test)]
    pub(super) fn spender(
        &self,
        point: &OutPoint,
        premises: &mut Premises,
    ) -> Result<Option<Byte32>, Error> {
        let key = OutPointKey::from_out_point(point);
        let spender = self.state.read().spenders.get(&key).copied();
        premises.observe_spender_key(key, spender)?;
        Ok(spender.map(Byte32::new))
    }
}
