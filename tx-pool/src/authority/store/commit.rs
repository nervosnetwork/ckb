//! Single-writer commit boundary, `ReorgGate` priority preemption, and
//! post-lock effect activation for [`Store`].

use super::{BUDGET_COOLDOWN_TTL, Store};
use crate::authority::{
    budget::Limits,
    model::{Entry, Error, OutPointKey, Source},
    notice::{Batch, Class, Effect, PreparedBatch},
    state::{AuthorityState, CommitOutcome, EditBatch, LifecycleProposals, OwnerEdit},
};
use ckb_network::PeerIndex;
use ckb_snapshot::Snapshot;
use ckb_types::core::{BlockView, TransactionView};
use ckb_util::parking_lot::{Condvar, Mutex};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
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

/// Exclusive single-writer transaction context inside [`Store::commit_with`].
///
/// `state` stays private so every mutation passes through a verified capability
/// method (`preflight_edits -> outbox.commit -> apply_edits`), making bypassed
/// preflight or unlogged index writes unrepresentable outside this module.
pub(in crate::authority) struct Commit<'a> {
    store: &'a Store,
    state: &'a mut AuthorityState,
    now: Instant,
    batch: Option<Arc<Batch>>,
    outcome: CommitOutcome,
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

    fn reserve_prepared(&mut self, prepared: &mut Option<PreparedBatch>) -> Result<(), Error> {
        if prepared.is_none() {
            return Ok(());
        }
        if self.batch.is_some() {
            return Err(Error::Fault("duplicate commit notice batch"));
        }
        self.batch = self.store.outbox.commit_prepared(prepared)?;
        Ok(())
    }

    fn reserve_effects(&mut self, effects: Vec<Effect>, class: Class) -> Result<(), Error> {
        let mut prepared = PreparedBatch::new(effects, class)?;
        self.reserve_prepared(&mut prepared)
    }

    fn commit_batch_with_notice(
        &mut self,
        edits: EditBatch,
        wake_keys: Vec<OutPointKey>,
        reserve: impl FnOnce(&mut Self) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let usage = if !edits.is_empty() || !wake_keys.is_empty() {
            Some(self.state.preflight_edits(
                edits.as_slice(),
                self.limits(),
                self.now,
                &wake_keys,
            )?)
        } else {
            None
        };
        reserve(self)?;
        if let Some(usage) = usage {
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

    pub(in crate::authority) fn commit_batch(
        &mut self,
        edits: EditBatch,
        wake_keys: Vec<OutPointKey>,
        effects: Vec<Effect>,
        class: Class,
    ) -> Result<(), Error> {
        self.commit_batch_with_notice(edits, wake_keys, |tx| tx.reserve_effects(effects, class))
    }

    pub(in crate::authority) fn commit_single_prepared(
        &mut self,
        edit: OwnerEdit,
        notice: &mut Option<PreparedBatch>,
    ) -> Result<(), Error> {
        self.commit_batch_with_notice(EditBatch::one(edit), Vec::new(), |tx| {
            tx.reserve_prepared(notice)
        })
    }

    pub(in crate::authority) fn commit_edits(
        &mut self,
        edits: Vec<OwnerEdit>,
        wake_keys: Vec<OutPointKey>,
        effects: Vec<Effect>,
        class: Class,
    ) -> Result<(), Error> {
        self.commit_batch(EditBatch::many(edits), wake_keys, effects, class)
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

    pub(in crate::authority) fn commit_single(
        &mut self,
        edit: OwnerEdit,
        effects: Vec<Effect>,
        class: Class,
    ) -> Result<(), Error> {
        self.commit_batch(EditBatch::one(edit), Vec::new(), effects, class)
    }

    pub(in crate::authority) fn commit_effects(
        &mut self,
        effects: Vec<Effect>,
        class: Class,
    ) -> Result<(), Error> {
        self.reserve_effects(effects, class)
    }

    pub(in crate::authority) fn apply_lifecycle(
        &mut self,
        next_snapshot: Arc<Snapshot>,
        proposals: &LifecycleProposals,
        attached_blocks: &[Arc<BlockView>],
    ) -> Result<(), Error> {
        self.state
            .apply_lifecycle(next_snapshot, proposals, attached_blocks, &mut self.outcome)
    }

    pub(in crate::authority) fn replace_generation(
        &mut self,
        next_snapshot: Arc<Snapshot>,
    ) -> Result<(), Error> {
        let next_view = self.state.next_view()?;
        self.reserve_effects(vec![Effect::reset()], Class::Critical)?;
        self.state.replace_generation(
            next_snapshot,
            next_view,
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
        mut apply: impl FnMut(&mut Commit<'_>, P) -> Result<T, Error>,
    ) -> Result<(T, Option<Arc<Batch>>), Error> {
        let mut priority_guard = None;
        loop {
            let planned = match plan() {
                Ok(planned) => planned,
                Err(error) => {
                    if matches!(error, Error::Fault(_)) {
                        self.fault();
                    }
                    return Err(error);
                }
            };
            match self.commit_inner(
                |tx| apply(tx, planned),
                Some(&mut priority_guard),
                CommitMode::Reorg,
            ) {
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
