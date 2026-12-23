//! Single-writer commit boundary, `ReorgGate` priority preemption, and
//! post-lock effect activation for [`Store`].

use super::{BUDGET_COOLDOWN_TTL, Store};
use crate::authority::{
    budget::{AccountUsage, Limits},
    model::{Entry, Error, OutPointKey, Source, proposal_key},
    notice::{Batch, Class, Effect, PreparedBatch},
    state::{
        AuthorityState, CommitOutcome, EditBatch, LifecycleProposals, OwnerEdit, RecoverySeed,
    },
};
use crate::util::FastHashSet;
use ckb_network::PeerIndex;
use ckb_snapshot::Snapshot;
use ckb_types::core::{BlockView, TransactionView};
use ckb_util::parking_lot::{Condvar, Mutex};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

/// Priority preemption barrier ensuring authoritative chain transitions never
/// starve behind ordinary transaction floods or heavy full-pool scans.
#[derive(Default)]
pub(super) struct ReorgGate {
    pub(super) pending: AtomicUsize,
    #[cfg(test)]
    pub(super) parked: AtomicUsize,
    wait: Mutex<()>,
    clear: Condvar,
}

impl ReorgGate {
    pub(super) fn wait_if_pending(&self) {
        if self.pending.load(Ordering::SeqCst) == 0 {
            return;
        }
        crate::metrics::record_reorg_gate_wait();
        let mut guard = self.wait.lock();
        while self.pending.load(Ordering::SeqCst) > 0 {
            #[cfg(test)]
            self.parked.fetch_add(1, Ordering::SeqCst);
            self.clear.wait(&mut guard);
            #[cfg(test)]
            self.parked.fetch_sub(1, Ordering::SeqCst);
        }
    }

    pub(super) fn enter(&self) -> ReorgPriorityGuard<'_> {
        self.pending.fetch_add(1, Ordering::SeqCst);
        ReorgPriorityGuard { gate: self }
    }
}

pub(in crate::authority) struct ReorgPriorityGuard<'a> {
    gate: &'a ReorgGate,
}

impl Drop for ReorgPriorityGuard<'_> {
    fn drop(&mut self) {
        if self.gate.pending.fetch_sub(1, Ordering::SeqCst) == 1 {
            // Take the gate mutex before notifying so a waiter between checking
            // `pending > 0` and entering `clear.wait` cannot miss the wake.
            let _guard = self.gate.wait.lock();
            self.gate.clear.notify_all();
        }
    }
}

/// Notice payload attached to a single-writer commit.
///
/// Pre-built [`PreparedBatch`]es stay owned by the caller across `Error::Full`
/// and `Error::Stale` retries so heavy effect payloads are neither rebuilt nor
/// dropped while holding `AuthorityState`'s write lock.
pub(in crate::authority) enum CommitNotice<'a> {
    None,
    Effects(Vec<Effect>, Class),
    Prepared(&'a mut Option<PreparedBatch>),
}

#[cfg(test)]
thread_local! {
    static IN_STATE_WRITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Test-only drop probe asserting that heavy prepared plans are never dropped
/// while the calling thread still holds `AuthorityState`'s write lock.
#[cfg(test)]
pub(in crate::authority) struct OffLockDropGuard;

#[cfg(test)]
impl OffLockDropGuard {
    pub(in crate::authority) fn new() -> Self {
        Self
    }
}

#[cfg(test)]
impl Drop for OffLockDropGuard {
    fn drop(&mut self) {
        assert!(
            !IN_STATE_WRITE.with(std::cell::Cell::get),
            "reorg plan must drop strictly after releasing state.write()"
        );
    }
}

#[cfg(test)]
pub(in crate::authority) fn in_state_write_for_test() -> bool {
    IN_STATE_WRITE.with(std::cell::Cell::get)
}

/// Exclusive single-writer transaction context inside [`Store::commit_with`].
///
/// `state` stays private so every mutation passes through a verified capability
/// method (`preflight -> reserve -> apply`), making bypassed preflight or
/// unlogged index writes unrepresentable outside this module.
pub(in crate::authority) struct Commit<'a> {
    store: &'a Store,
    state: &'a mut AuthorityState,
    now: Instant,
    batch: Option<Arc<Batch>>,
    outcome: CommitOutcome,
}

enum PendingEdits<'a> {
    Owned(EditBatch, Vec<OutPointKey>),
    Borrowed(&'a mut Vec<OwnerEdit>, &'a mut Vec<OutPointKey>),
}

impl PendingEdits<'_> {
    fn as_slices(&self) -> (&[OwnerEdit], &[OutPointKey]) {
        match self {
            Self::Owned(edits, wake_keys) => (edits.as_slice(), wake_keys.as_slice()),
            Self::Borrowed(edits, wake_keys) => (edits.as_slice(), wake_keys.as_slice()),
        }
    }

    fn take(self) -> (EditBatch, Vec<OutPointKey>) {
        match self {
            Self::Owned(edits, wake_keys) => (edits, wake_keys),
            Self::Borrowed(edits, wake_keys) => (
                EditBatch::many(std::mem::take(edits)),
                std::mem::take(wake_keys),
            ),
        }
    }
}

impl Commit<'_> {
    pub(in crate::authority) fn state(&self) -> &AuthorityState {
        self.state
    }

    #[cfg(test)]
    pub(in crate::authority) fn state_mut(&mut self) -> &mut AuthorityState {
        self.state
    }

    pub(in crate::authority) fn limits(&self) -> &Limits {
        &self.store.budget.limits
    }

    pub(in crate::authority) fn now(&self) -> Instant {
        self.now
    }

    fn reserve(&mut self, notice: CommitNotice<'_>) -> Result<(), Error> {
        let mut transient;
        let prepared = match notice {
            CommitNotice::None => return Ok(()),
            CommitNotice::Prepared(prepared) => {
                if prepared.is_none() {
                    return Ok(());
                }
                prepared
            }
            CommitNotice::Effects(effects, class) => {
                transient = PreparedBatch::new(effects, class)?;
                if transient.is_none() {
                    return Ok(());
                }
                &mut transient
            }
        };
        if self.batch.is_some() {
            return Err(Error::Fault("duplicate commit notice batch"));
        }
        self.batch = self.store.outbox.commit_prepared(prepared)?;
        Ok(())
    }

    /// Single authoritative edit-commit protocol shared by ordinary and
    /// lifecycle commits:
    /// 1. Preflight borrowed edits and wake keys (retryable `Stale`/`Full`/`Rejected`
    ///    leaves all buffers and live state untouched).
    /// 2. Reserve outbox notice capacity (retryable `Full` leaves all buffers and
    ///    live state untouched).
    /// 3. Consume ownership and install state/queue transitions (any internal
    ///    failure after this point returns unrecoverable `Error::Fault` and
    ///    faults the generation).
    fn commit_edits_inner(
        &mut self,
        pending: PendingEdits<'_>,
        notice: CommitNotice<'_>,
    ) -> Result<(), Error> {
        let (edits, wake_keys) = pending.as_slices();
        let usage = if !edits.is_empty() || !wake_keys.is_empty() {
            Some(
                self.state
                    .preflight_edits(edits, self.limits(), self.now, wake_keys)?,
            )
        } else {
            None
        };
        self.reserve(notice)?;
        if let Some(usage) = usage {
            let (edits, wake_keys) = pending.take();
            self.state.apply_edits(
                edits,
                wake_keys,
                usage,
                &self.store.queues,
                &mut self.outcome,
            )?;
        }
        Ok(())
    }

    /// Preflight owner edits, reserve outbox notice capacity, and apply all
    /// state and queue transitions under this single-writer lock.
    ///
    /// Pre-commit errors (`Stale`, `Full`, `Rejected`) return before mutating
    /// live state; internal errors during state installation return
    /// unrecoverable `Error::Fault`.
    pub(in crate::authority) fn commit(
        &mut self,
        edits: impl Into<EditBatch>,
        wake_keys: Vec<OutPointKey>,
        notice: CommitNotice<'_>,
    ) -> Result<(), Error> {
        self.commit_edits_inner(PendingEdits::Owned(edits.into(), wake_keys), notice)
    }

    /// Install the longest contiguous fresh, unbanned, within-budget
    /// `Phase::Resolve` prefix directly under this write lock and one
    /// resolve-lane mutex, leaving uncommitted tail entries for off-lock drop.
    pub(in crate::authority) fn commit_fresh_resolve_prefix(
        &mut self,
        prepared: &[Arc<Entry>],
    ) -> usize {
        let store = self.store;
        let now = self.now;
        self.state.install_fresh_resolve_prefix(
            prepared,
            &store.budget.limits,
            now,
            |entry| {
                !(matches!(entry.source, Source::Remote { .. })
                    && store.is_tx_budget_cooled_down(&entry.transaction, now))
            },
            &store.queues,
            &mut self.outcome,
        )
    }

    pub(in crate::authority) fn commit_effects(
        &mut self,
        effects: Vec<Effect>,
        class: Class,
    ) -> Result<(), Error> {
        self.reserve(CommitNotice::Effects(effects, class))
    }

    /// Validate `next_view`, run the shared preflight/reserve/apply commit
    /// protocol on borrowed plan buffers, and install the new lifecycle
    /// snapshot.
    ///
    /// Any pre-commit failure (`Stale`, `Full`, `Rejected`) leaves `edits`,
    /// `wake_keys`, and `notice` intact for off-lock drop or retry; internal
    /// errors once state installation begins return unrecoverable `Error::Fault`.
    pub(in crate::authority) fn commit_lifecycle(
        &mut self,
        edits: &mut Vec<OwnerEdit>,
        wake_keys: &mut Vec<OutPointKey>,
        notice: CommitNotice<'_>,
        next_snapshot: Arc<Snapshot>,
        proposals: &LifecycleProposals,
        attached_blocks: &[Arc<BlockView>],
    ) -> Result<(), Error> {
        let next_view = self.state.next_view()?;
        self.commit_edits_inner(PendingEdits::Borrowed(edits, wake_keys), notice)?;
        self.state.apply_lifecycle(
            next_snapshot,
            next_view,
            proposals,
            attached_blocks,
            &mut self.outcome,
        )
    }

    /// Replace the entire generation with an empty state while advancing `view`.
    pub(in crate::authority) fn replace_generation(
        &mut self,
        next_snapshot: Arc<Snapshot>,
        notice: CommitNotice<'_>,
    ) -> Result<(), Error> {
        let next_view = self.state.next_view()?;
        self.reserve(notice)?;
        self.state.replace_generation(
            next_snapshot,
            next_view,
            None,
            &self.store.queues,
            &mut self.outcome,
        );
        Ok(())
    }

    /// Replace the generation for bounded fork recovery: preserve the committed
    /// hash cache and peer pacing, record `attached_blocks`, filter `candidates`
    /// in place into a surviving order-preserving prefix (leaving rejected
    /// payloads in the tail for off-lock drop), and bulk-install that prefix.
    pub(in crate::authority) fn replace_generation_for_recovery(
        &mut self,
        next_snapshot: Arc<Snapshot>,
        attached_blocks: &[Arc<BlockView>],
        candidates: &mut [Arc<Entry>],
        notice: CommitNotice<'_>,
    ) -> Result<(), Error> {
        let next_view = self.state.next_view()?;
        self.reserve(notice)?;
        let mut usage = AccountUsage::default();
        let mut selected_len = 0usize;
        if !candidates.is_empty() {
            let mut seen_proposals = FastHashSet::default();
            for index in 0..candidates.len() {
                let Some(entry) = candidates.get(index) else {
                    break;
                };
                let keep = !entry
                    .preaccepted_peer()
                    .is_some_and(|peer| self.state.is_peer_banned(peer, self.now))
                    && seen_proposals.insert(proposal_key(&entry.hash_bytes()))
                    && usage.try_add_entry(entry, self.limits());
                if keep {
                    candidates.swap(selected_len, index);
                    selected_len = selected_len.saturating_add(1);
                }
            }
        }
        let (selected, _) = candidates
            .split_at_checked(selected_len)
            .ok_or(Error::Fault("recovery prefix"))?;
        self.state.replace_generation(
            next_snapshot,
            next_view,
            Some(RecoverySeed {
                attached_blocks,
                entries: selected,
                usage,
            }),
            &self.store.queues,
            &mut self.outcome,
        );
        Ok(())
    }

    pub(in crate::authority) fn advance_wake(
        &mut self,
        key: &OutPointKey,
        pass: u64,
        after: Option<[u8; 32]>,
    ) {
        self.state.advance_wake(key, pass, after);
    }

    pub(in crate::authority) fn apply_ban(&mut self, peer: PeerIndex, deadline: Instant) {
        self.state.apply_ban(peer, deadline, self.now);
    }

    /// Record work-conserving soft pacing for `peer` atomically under this
    /// commit's write lock so full generation resets linearize cleanly with
    /// pacing updates.
    pub(in crate::authority) fn pace_peer(&mut self, peer: PeerIndex, delay: Duration) {
        self.store.queues.pace_peer_at(peer, delay, self.now);
    }

    pub(in crate::authority) fn record_budget_cooldown(
        &mut self,
        tx_hash: [u8; 32],
        witness_hash: [u8; 32],
    ) {
        if let Some(deadline) = self.now.checked_add(BUDGET_COOLDOWN_TTL) {
            self.store
                .budget_cooldown
                .record((tx_hash, witness_hash), deadline);
        }
    }

    pub(in crate::authority) fn is_tx_budget_cooled_down(&self, tx: &TransactionView) -> bool {
        self.store.is_tx_budget_cooled_down(tx, self.now)
    }
}

/// Post-lock publication mode exposed to ordinary authority mutations.
///
/// Reorg execution stays private to `Store::commit_reorg*` so admission
/// callers cannot bypass reorg waiting or clear budget cooldowns.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::authority) enum PublishMode {
    /// Activate outbox via the background publisher.
    Standard,
    /// Settle non-blocking batches inline on the submitting thread.
    Inline,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CommitMode {
    Ordinary(PublishMode),
    Reorg,
}

impl Store {
    pub(in crate::authority) fn enter_reorg_priority(&self) -> ReorgPriorityGuard<'_> {
        self.reorg.enter()
    }

    pub(in crate::authority) fn commit_with<T>(
        &self,
        operation: impl FnOnce(&mut Commit<'_>) -> Result<T, Error>,
    ) -> Result<(T, Option<Arc<Batch>>), Error> {
        self.commit_with_publish(PublishMode::Standard, operation)
    }

    pub(in crate::authority) fn commit_with_publish<T>(
        &self,
        publish: PublishMode,
        operation: impl FnOnce(&mut Commit<'_>) -> Result<T, Error>,
    ) -> Result<(T, Option<Arc<Batch>>), Error> {
        self.reorg.wait_if_pending();
        self.commit_inner(operation, None, CommitMode::Ordinary(publish))
    }

    /// Execute a read-only admission preview under `state.read()`, never
    /// taking `state.write()`. Preserves reorg priority and fault propagation.
    pub(in crate::authority) fn preview_with<T>(
        &self,
        operation: impl FnOnce(&AuthorityState, &Limits, Instant) -> Result<T, Error>,
    ) -> Result<T, Error> {
        if self.is_faulted() {
            return Err(Error::Fault("closed generation"));
        }
        self.reorg.wait_if_pending();
        #[cfg(test)]
        self.run_before_commit();
        let result = {
            let state = self.open_state_read()?;
            operation(&state, &self.budget.limits, Instant::now())
        };
        if matches!(result, Err(Error::Fault(_))) {
            self.fault();
        }
        result
    }

    pub(in crate::authority) fn commit_reorg<T>(
        &self,
        operation: impl FnOnce(&mut Commit<'_>) -> Result<T, Error>,
    ) -> Result<(T, Option<Arc<Batch>>), Error> {
        self.commit_inner(operation, None, CommitMode::Reorg)
    }

    pub(in crate::authority) fn commit_reorg_retry<P, T>(
        &self,
        mut plan: impl FnMut() -> Result<P, Error>,
        mut apply: impl FnMut(&mut Commit<'_>, &mut P) -> Result<T, Error>,
    ) -> Result<(T, Option<Arc<Batch>>), Error> {
        let mut priority_guard = None;
        loop {
            let mut planned = match plan() {
                Ok(planned) => planned,
                Err(error) => {
                    if matches!(error, Error::Fault(_)) {
                        self.fault();
                    }
                    return Err(error);
                }
            };
            let result = self.commit_inner(
                |tx| apply(tx, &mut planned),
                Some(&mut priority_guard),
                CommitMode::Reorg,
            );
            // Release any unconsumed or leftover plan payloads strictly after
            // `state.write()` has unlocked.
            drop(planned);
            match result {
                Err(Error::Stale) => {
                    if priority_guard.is_none() {
                        priority_guard = Some(self.enter_reorg_priority());
                    }
                }
                result => return result,
            }
        }
    }

    fn commit_inner<T>(
        &self,
        operation: impl FnOnce(&mut Commit<'_>) -> Result<T, Error>,
        priority_guard: Option<&mut Option<ReorgPriorityGuard<'_>>>,
        mode: CommitMode,
    ) -> Result<(T, Option<Arc<Batch>>), Error> {
        if self.is_faulted() {
            return Err(Error::Fault("closed generation"));
        }
        #[cfg(test)]
        self.run_before_commit();
        let write_wait_start = ckb_metrics::handle().is_some().then(Instant::now);
        let mut write_hold_start = None;
        let mut descendants_len = 0usize;
        let result = {
            let mut state = self.state.write();
            #[cfg(test)]
            let _write_flag = {
                IN_STATE_WRITE.with(|flag| flag.set(true));
                crate::util::OnDrop::new(|| IN_STATE_WRITE.with(|flag| flag.set(false)))
            };
            let now = Instant::now();
            if write_wait_start.is_some() {
                write_hold_start = Some(now);
            }
            if self.is_faulted() {
                return Err(Error::Fault("closed generation"));
            }
            let mut tx = Commit {
                store: self,
                state: &mut state,
                now,
                batch: None,
                outcome: CommitOutcome::default(),
            };
            let committed = operation(&mut tx).map(|value| (value, tx.batch, tx.outcome));
            if matches!(committed, Err(Error::Fault(_))) {
                // Publish `faulted` before releasing `state.write()` so no
                // concurrent reader or writer can observe partially mutated state.
                self.mark_faulted();
            }
            if mode == CommitMode::Reorg && committed.is_ok() {
                // Clear cooldown inside `state.write()` so view transitions and
                // same-view cooldown writes serialize atomically.
                self.budget_cooldown.clear();
            }
            if write_wait_start.is_some() {
                descendants_len = state.descendants.len();
            }
            committed
        };
        if result.is_ok()
            && let Some(guard) = priority_guard
        {
            // Release ReorgGate immediately after unlocking `state.write()` so
            // writers resume before post-lock outbox activation and retired
            // payload deallocation.
            drop(guard.take());
        }
        if let (Some(wait_start), Some(hold_start)) = (write_wait_start, write_hold_start) {
            let hold_end = Instant::now();
            crate::metrics::record_authority_write(
                hold_start.saturating_duration_since(wait_start),
                hold_end.saturating_duration_since(hold_start),
                descendants_len,
            );
        }
        let (value, batch, outcome) = match result {
            Ok(committed) => committed,
            Err(error) => {
                if matches!(error, Error::Fault(_)) {
                    self.fault();
                }
                return Err(error);
            }
        };
        if let Some(batch) = &batch {
            if mode == CommitMode::Ordinary(PublishMode::Inline) {
                batch.activate_nonblocking(&self.outbox);
            } else {
                batch.activate(&self.outbox);
            }
        }
        if outcome.template_changed {
            self.template_changed.notify_waiters();
        }
        if outcome.maintenance_ready {
            self.changed.notify_waiters();
        }
        if outcome.work_ready {
            self.work.notify_waiters();
        }
        drop(outcome.retired);
        if self.is_faulted() {
            return Err(Error::Fault("committed projection"));
        }
        Ok((value, batch))
    }
}
