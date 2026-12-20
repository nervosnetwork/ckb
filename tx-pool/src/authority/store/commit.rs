//! Single-writer commit boundary, `ReorgGate` priority preemption, and
//! post-lock effect activation for [`Store`].

use super::{BUDGET_COOLDOWN_TTL, CooldownKey, Store};
use crate::{
    authority::{
        budget::Limits,
        model::{Entry, Error, OutPointKey, Status},
        notice::{Batch, Class, Effect, Outbox},
        queue::Queues,
        state::{AuthorityState, CommitOutcome, EditBatch, OwnerEdit},
    },
    util::DeadlineCache,
};
use ckb_network::PeerIndex;
use ckb_snapshot::Snapshot;
use ckb_types::{core::BlockView, packed::ProposalShortId};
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
/// Enforces `preflight_edits -> outbox.commit -> apply_edits` on every mutation.
pub(in crate::authority) struct Commit<'a> {
    pub(in crate::authority) state: &'a mut AuthorityState,
    pub(in crate::authority) limits: &'a Limits,
    pub(in crate::authority) now: Instant,
    queues: &'a Queues,
    outbox: &'a Arc<Outbox>,
    budget_cooldown: &'a DeadlineCache<CooldownKey>,
    batch: Option<Arc<Batch>>,
    outcome: CommitOutcome,
}

impl Commit<'_> {
    fn reserve_effects(&mut self, effects: Vec<Effect>, class: Class) -> Result<(), Error> {
        if effects.is_empty() {
            return Ok(());
        }
        if self.batch.is_some() {
            return Err(Error::Fault("duplicate commit notice batch"));
        }
        self.batch = self.outbox.commit(effects, class)?;
        Ok(())
    }

    pub(in crate::authority) fn commit_batch(
        &mut self,
        edits: EditBatch,
        wake_keys: Vec<OutPointKey>,
        effects: Vec<Effect>,
        class: Class,
    ) -> Result<(), Error> {
        self.state
            .preflight_edits(edits.as_slice(), self.limits, self.now, &wake_keys)?;
        self.reserve_effects(effects, class)?;
        if !edits.is_empty() || !wake_keys.is_empty() {
            self.state
                .apply_edits(edits, wake_keys, self.queues, &mut self.outcome)?;
        }
        Ok(())
    }

    pub(in crate::authority) fn commit_edits(
        &mut self,
        edits: Vec<OwnerEdit>,
        wake_keys: Vec<OutPointKey>,
        effects: Vec<Effect>,
        class: Class,
    ) -> Result<(), Error> {
        self.commit_batch(
            EditBatch::Many {
                edits,
                first_pending: None,
            },
            wake_keys,
            effects,
            class,
        )
    }

    pub(in crate::authority) fn commit_single(
        &mut self,
        hash: [u8; 32],
        before: Option<Arc<Entry>>,
        after: Option<Arc<Entry>>,
        effects: Vec<Effect>,
        class: Class,
    ) -> Result<(), Error> {
        self.commit_batch(
            EditBatch::One(OwnerEdit::new(hash, before, after)),
            Vec::new(),
            effects,
            class,
        )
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
        proposals: Option<&[(ProposalShortId, Status, Status)]>,
        attached_blocks: &[Arc<BlockView>],
    ) {
        self.state
            .apply_lifecycle(next_snapshot, proposals, attached_blocks, &mut self.outcome);
    }

    pub(in crate::authority) fn replace_generation(
        &mut self,
        next_snapshot: Arc<Snapshot>,
    ) -> Result<(), Error> {
        self.reserve_effects(vec![Effect::reset()], Class::Critical)?;
        self.state
            .replace_generation(next_snapshot, self.queues, &mut self.outcome);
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
            self.budget_cooldown
                .record((tx_hash, witness_hash), deadline);
        }
    }

    pub(in crate::authority) fn is_budget_cooled_down(
        &self,
        tx_hash: [u8; 32],
        witness_hash: [u8; 32],
    ) -> bool {
        self.budget_cooldown
            .is_active(&(tx_hash, witness_hash), self.now)
    }
}

#[derive(Clone, Copy)]
struct CommitOptions {
    clear_cooldown: bool,
    inline_publish: bool,
}

impl Store {
    pub(in crate::authority) fn enter_reorg_priority(&self) -> ReorgPriorityGuard<'_> {
        self.reorg.enter()
    }

    #[cfg(test)]
    pub(in crate::authority) fn reorg_pending(&self) -> bool {
        self.reorg.pending.load(Ordering::SeqCst) > 0
    }

    #[cfg(test)]
    pub(in crate::authority) fn reorg_parked(&self) -> usize {
        self.reorg.parked.load(Ordering::SeqCst)
    }

    pub(in crate::authority) fn commit_with<T>(
        &self,
        operation: impl FnOnce(&mut Commit<'_>) -> Result<T, Error>,
    ) -> Result<(T, Option<Arc<Batch>>), Error> {
        self.reorg.wait_if_pending();
        self.commit_inner(
            operation,
            None,
            CommitOptions {
                clear_cooldown: false,
                inline_publish: false,
            },
        )
    }

    /// Like [`Store::commit_with`], but activates any committed notice batch via
    /// [`Batch::activate_nonblocking`] so callback-free in-memory effects settle
    /// inline without waking `TxPoolPublisher`.
    pub(in crate::authority) fn commit_with_inline_publish<T>(
        &self,
        operation: impl FnOnce(&mut Commit<'_>) -> Result<T, Error>,
    ) -> Result<(T, Option<Arc<Batch>>), Error> {
        self.reorg.wait_if_pending();
        self.commit_inner(
            operation,
            None,
            CommitOptions {
                clear_cooldown: false,
                inline_publish: true,
            },
        )
    }

    /// Execute a read-only admission preview under `state.read()`, never
    /// taking `state.write()`. Preserves reorg priority and fault propagation.
    pub(in crate::authority) fn preview_with<T>(
        &self,
        operation: impl FnOnce(&AuthorityState, &Limits, Instant) -> Result<T, Error>,
    ) -> Result<T, Error> {
        #[cfg(feature = "profiling")]
        let _span =
            tracing::trace_span!(target: "ckb_tx_pool_profile", "tx_pool.authority.preview")
                .entered();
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
        self.commit_inner(
            operation,
            None,
            CommitOptions {
                clear_cooldown: true,
                inline_publish: false,
            },
        )
    }

    pub(in crate::authority) fn commit_reorg_releasing<T>(
        &self,
        priority_guard: &mut Option<ReorgPriorityGuard<'_>>,
        operation: impl FnOnce(&mut Commit<'_>) -> Result<T, Error>,
    ) -> Result<(T, Option<Arc<Batch>>), Error> {
        self.commit_inner(
            operation,
            Some(priority_guard),
            CommitOptions {
                clear_cooldown: true,
                inline_publish: false,
            },
        )
    }

    fn commit_inner<T>(
        &self,
        operation: impl FnOnce(&mut Commit<'_>) -> Result<T, Error>,
        priority_guard: Option<&mut Option<ReorgPriorityGuard<'_>>>,
        options: CommitOptions,
    ) -> Result<(T, Option<Arc<Batch>>), Error> {
        #[cfg(feature = "profiling")]
        let _span = tracing::trace_span!(target: "ckb_tx_pool_profile", "tx_pool.authority.apply")
            .entered();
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
            if write_wait_start.is_some() {
                write_hold_start = Some(Instant::now());
            }
            if self.is_faulted() {
                return Err(Error::Fault("closed generation"));
            }
            let mut tx = Commit {
                state: &mut state,
                limits: &self.budget.limits,
                now: Instant::now(),
                queues: &self.queues,
                outbox: &self.outbox,
                budget_cooldown: &self.budget_cooldown,
                batch: None,
                outcome: CommitOutcome::default(),
            };
            let committed = operation(&mut tx).map(|value| (value, tx.batch, tx.outcome));
            if options.clear_cooldown && committed.is_ok() {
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
            if options.inline_publish {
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
