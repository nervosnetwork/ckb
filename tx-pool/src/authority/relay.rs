//! Bounded handoff from committed tx-pool effects to the relayer projection.
//!
//! Relay state is derived and must never become an authority progress engine.
//! The sole effect publisher therefore performs one nonblocking mailbox publish;
//! a slow or absent relayer cannot retain an effect lease, compute capability,
//! authority guard, or shutdown edge.

use super::{
    model::{Entry, Phase, hash_key},
    store::Store,
};
use crate::{service::TxVerificationResult, util::compact_packed};
use ckb_types::packed::Byte32;
use ckb_util::Mutex;
use std::{
    collections::VecDeque,
    mem::size_of,
    ops::Bound::{Excluded, Unbounded},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::Notify;

/// Position in the bounded reconstruction of current remote waiting owners.
struct MissingCursor {
    view: u64,
    after: Option<[u8; 32]>,
}

impl MissingCursor {
    fn new(view: u64) -> Self {
        Self { view, after: None }
    }
}

enum MissingPage {
    Waiter(TxVerificationResult),
    Incomplete,
    Exhausted,
}

/// Bounded O(waiting) scan of current remote waiting owners for relay reconstruction.
#[expect(
    clippy::arithmetic_side_effects,
    reason = "The scan count advances only within the bounded page."
)]
fn next_missing(store: &Store, cursor: &mut MissingCursor, maximum: usize) -> MissingPage {
    let state = store.state_read();
    if cursor.view != state.view {
        *cursor = MissingCursor::new(state.view);
    }
    let lower = cursor.after.map_or(Unbounded, Excluded);
    let mut scanned = 0usize;
    for hash in state.waiting_owners.range((lower, Unbounded)) {
        cursor.after = Some(*hash);
        scanned += 1;
        if let Some(entry) = state.owners.get(hash)
            && let Some(result) = unknown_parents(entry)
        {
            return MissingPage::Waiter(result);
        }
        if scanned == maximum {
            return MissingPage::Incomplete;
        }
    }
    MissingPage::Exhausted
}

const MIN_RELAY_MAILBOX_ITEMS: usize = 2;
/// Conservative per-slot hash-table metadata overhead charged for `HashSet<Byte32>` capacity.
const RELAY_PARENT_SLOT_OVERHEAD: usize = size_of::<u64>() + (2 * size_of::<usize>());

/// Initial publication and reset reconstruction project the same waiting fact.
pub(super) fn unknown_parents(entry: &Entry) -> Option<TxVerificationResult> {
    let Phase::Waiting(keys) = &entry.phase else {
        return None;
    };
    let peer = entry.source.residency_peer()?;
    Some(TxVerificationResult::UnknownParents {
        peer,
        parents: keys
            .iter()
            .map(|point| compact_packed(&point.tx_hash()))
            .collect(),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RelayMailboxConfigError {
    ItemLimit,
    ByteLimit,
    Allocation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RelayMailboxDisposition {
    Exact,
    Reconciled,
    Unavailable,
    Disconnected,
}

struct RelayMailboxState {
    queue: VecDeque<TxVerificationResult>,
    bytes: usize,
    rebuild_missing: bool,
}

impl RelayMailboxState {
    /// Capacity and the queue ledger change together, or the caller keeps
    /// the original result for reconciliation. The returned flag records a
    /// watermark crossing before insertion.
    fn try_push(
        &mut self,
        result: TxVerificationResult,
        limits: &RelayMailboxInner,
    ) -> Result<bool, TxVerificationResult> {
        let next = relay_result_bytes(&result).and_then(|result_bytes| {
            if self.queue.len() >= limits.max_items {
                return None;
            }
            self.bytes
                .checked_add(result_bytes)
                .filter(|bytes| *bytes <= limits.max_bytes)
        });
        let Some(bytes) = next else {
            return Err(result);
        };
        let crossed_watermark = (self.queue.len() < limits.wake_items
            && self
                .queue
                .len()
                .checked_add(1)
                .is_some_and(|items| items >= limits.wake_items))
            || (self.bytes < limits.wake_bytes && bytes >= limits.wake_bytes);
        self.bytes = bytes;
        self.queue.push_back(result);
        Ok(crossed_watermark)
    }

    fn envelope_bytes(&self) -> usize {
        self.queue
            .len()
            .saturating_mul(size_of::<TxVerificationResult>())
    }

    /// Find a run of invalidations that one reset can replace in place.
    /// Acceptances separate runs because a reset on either side of one has
    /// different effects on the known filter.
    fn reset_range(&self) -> std::ops::Range<usize> {
        let accepted =
            |result: &TxVerificationResult| matches!(result, TxVerificationResult::Ok { .. });
        let mut entries = self.queue.iter();
        // Each reverse search consumes the invalidations and the preceding
        // acceptance, leaving just the older prefix for the next search.
        while entries.len() >= MIN_RELAY_MAILBOX_ITEMS {
            let end = entries.len();
            let start = entries
                .rposition(accepted)
                .map_or(0, |index| index.saturating_add(1));
            if (start..end).len() >= MIN_RELAY_MAILBOX_ITEMS {
                return start..end;
            }
        }

        // No two invalidations are adjacent. Keep the longest prefix
        // through an acceptance that fits beside a reset and the new result.
        let len = self.queue.len();
        let limit = len.saturating_sub(MIN_RELAY_MAILBOX_ITEMS);
        let keep = self
            .queue
            .range(..limit)
            .rposition(accepted)
            .map_or(0, |index| index.saturating_add(1));
        keep..len
    }

    /// An ordered result always fits in one envelope. Make room by
    /// deferring reconstructible hints before sacrificing ordered detail.
    fn reconcile_overflow(&mut self, newest: TxVerificationResult) {
        let len = self.queue.len();
        // Every waiting owner has at least one missing parent. Only their
        // hints carry payloads beyond the envelope.
        if self.bytes > self.envelope_bytes() {
            self.queue
                .retain(|result| !matches!(result, TxVerificationResult::UnknownParents { .. }));
        }
        if self.queue.len() < len {
            self.rebuild_missing = !matches!(newest, TxVerificationResult::GenerationReset);
        } else {
            if let Some(metrics) = ckb_metrics::handle() {
                metrics
                    .ckb_relay_tx_verify_result_queue_resets
                    .capacity
                    .inc();
            }
            self.rebuild_missing = false;
            if matches!(newest, TxVerificationResult::GenerationReset) {
                self.queue.clear();
            } else {
                let range = self.reset_range();
                let start = range.start;
                self.queue.drain(range);
                self.queue
                    .insert(start, TxVerificationResult::GenerationReset);
            }
        }
        self.queue.push_back(newest);
        self.bytes = self.envelope_bytes();
    }

    fn pop_front(&mut self) -> Option<TxVerificationResult> {
        let result = self.queue.pop_front()?;
        // Queued messages are immutable; their constant-time charge needs no
        // second stored copy beside the message.
        let Some(bytes) =
            relay_result_bytes(&result).and_then(|bytes| self.bytes.checked_sub(bytes))
        else {
            return Some(self.reset_after_accounting_mismatch());
        };
        if self.queue.is_empty() != (bytes == 0) {
            return Some(self.reset_after_accounting_mismatch());
        }
        self.bytes = bytes;
        Some(result)
    }

    fn reset_after_accounting_mismatch(&mut self) -> TxVerificationResult {
        // This mailbox is a rebuildable projection. If its private byte
        // ledger ever disagrees with its owned messages, discard the
        // remaining detail and force an authoritative relay rebuild. The
        // empty/zero equivalence detects both undercount and overcount without
        // scanning the queue; never hide either mismatch with saturation.
        if let Some(metrics) = ckb_metrics::handle() {
            metrics
                .ckb_relay_tx_verify_result_queue_resets
                .accounting
                .inc();
        }
        self.queue.clear();
        self.bytes = 0;
        TxVerificationResult::GenerationReset
    }
}

struct RelayMailboxInner {
    state: Mutex<RelayMailboxState>,
    receiver_alive: AtomicBool,
    drain_signal: Notify,
    max_items: usize,
    max_bytes: usize,
    wake_items: usize,
    wake_bytes: usize,
}

/// Move-only, nonblocking publication half owned by the sole effect endpoint.
/// Keeping this capability non-cloneable makes multiple relay publishers
/// unrepresentable even though the bounded mailbox storage is shared with its
/// receiver.
pub(crate) struct RelaySink {
    inner: Arc<RelayMailboxInner>,
}

/// Sole drain half transferred to the relayer projection during assembly.
pub(super) struct RelayReceiver {
    inner: Arc<RelayMailboxInner>,
}

#[cfg(test)]
pub(super) fn authority_relay_mailbox(
    max_items: usize,
    max_bytes: usize,
    max_parents: usize,
) -> Result<(RelaySink, RelayReceiver), RelayMailboxConfigError> {
    let minimum_bytes = minimum_relay_mailbox_bytes(max_parents)?;
    authority_relay_mailbox_with_minimum(max_items, max_bytes, minimum_bytes)
}

fn authority_relay_mailbox_with_minimum(
    max_items: usize,
    max_bytes: usize,
    minimum_bytes: usize,
) -> Result<(RelaySink, RelayReceiver), RelayMailboxConfigError> {
    if max_items < MIN_RELAY_MAILBOX_ITEMS {
        return Err(RelayMailboxConfigError::ItemLimit);
    }
    if max_bytes < minimum_bytes {
        return Err(RelayMailboxConfigError::ByteLimit);
    }
    let mut queue = VecDeque::new();
    queue
        .try_reserve_exact(max_items)
        .map_err(|_| RelayMailboxConfigError::Allocation)?;
    let inner = Arc::new(RelayMailboxInner {
        state: Mutex::new(RelayMailboxState {
            queue,
            bytes: 0,
            rebuild_missing: false,
        }),
        receiver_alive: AtomicBool::new(true),
        drain_signal: Notify::new(),
        max_items,
        max_bytes,
        wake_items: max_items.div_ceil(2),
        wake_bytes: max_bytes.div_ceil(2),
    });
    crate::metrics::relay_queue(0, max_items);
    Ok((
        RelaySink {
            inner: Arc::clone(&inner),
        },
        RelayReceiver { inner },
    ))
}

/// Construct the production mailbox at its exact indivisible payload bound.
///
/// One maximal missing-parent frontier must fit behind an ordered reset. Small
/// outcomes are bounded independently by `max_items`; provisioning additional
/// bytes would not strengthen liveness and would make the derived relay
/// projection compete with transaction residency.
pub(super) fn production_authority_relay_mailbox(
    max_items: usize,
    max_parents: usize,
) -> Result<(RelaySink, RelayReceiver), RelayMailboxConfigError> {
    let minimum_bytes = minimum_relay_mailbox_bytes(max_parents)?;
    authority_relay_mailbox_with_minimum(max_items, minimum_bytes, minimum_bytes)
}

fn minimum_relay_mailbox_bytes(max_parents: usize) -> Result<usize, RelayMailboxConfigError> {
    let parent_frontier_bytes = relay_parent_frontier_bytes(max_parents)?;
    relay_result_bytes(&TxVerificationResult::GenerationReset)
        .and_then(|reset| reset.checked_add(parent_frontier_bytes))
        .ok_or(RelayMailboxConfigError::ByteLimit)
}

/// Conservative upper bound on `HashSet<Byte32>` capacity for `max_parents`
/// matching hashbrown's 7/8 load factor without allocating a temporary set.
fn relay_parent_frontier_bytes(max_parents: usize) -> Result<usize, RelayMailboxConfigError> {
    let capacity = if max_parents == 0 {
        0
    } else {
        let buckets = max_parents
            .checked_mul(8)
            .ok_or(RelayMailboxConfigError::ByteLimit)?
            .div_ceil(7)
            .max(4)
            .checked_next_power_of_two()
            .ok_or(RelayMailboxConfigError::ByteLimit)?;
        buckets.saturating_sub(buckets / 8)
    };
    capacity
        .checked_mul(
            size_of::<Byte32>()
                .checked_add(RELAY_PARENT_SLOT_OVERHEAD)
                .ok_or(RelayMailboxConfigError::ByteLimit)?,
        )
        .ok_or(RelayMailboxConfigError::ByteLimit)?
        .checked_add(size_of::<TxVerificationResult>())
        .ok_or(RelayMailboxConfigError::ByteLimit)
}

impl RelaySink {
    /// Publish one committed relay result without waiting for a consumer.
    ///
    /// Recover dropped parent hints from live waiters. Lost ordered outcomes
    /// invalidate the known filter and require checking pending announcements.
    pub(super) fn publish(&self, result: TxVerificationResult) -> RelayMailboxDisposition {
        if !self.inner.receiver_alive.load(Ordering::SeqCst) {
            return RelayMailboxDisposition::Disconnected;
        }
        let mut state = self.inner.state.lock();
        if !self.inner.receiver_alive.load(Ordering::SeqCst) {
            return RelayMailboxDisposition::Disconnected;
        }
        let prompt = matches!(
            result,
            TxVerificationResult::GenerationReset | TxVerificationResult::UnknownParents { .. }
        );
        let (disposition, wake) = match state.try_push(result, &self.inner) {
            Ok(crossed) => (RelayMailboxDisposition::Exact, prompt || crossed),
            Err(hint @ TxVerificationResult::UnknownParents { .. }) => {
                state.rebuild_missing = true;
                drop(state);
                self.inner.drain_signal.notify_one();
                drop(hint);
                return RelayMailboxDisposition::Unavailable;
            }
            Err(result) => {
                state.reconcile_overflow(result);
                (RelayMailboxDisposition::Reconciled, true)
            }
        };
        crate::metrics::relay_queue(state.queue.len(), self.inner.max_items);
        drop(state);
        if wake {
            self.inner.drain_signal.notify_one();
        }
        disposition
    }
}

impl RelayReceiver {
    pub(super) async fn wait_for_drain(&self) {
        if !self.inner.state.lock().rebuild_missing {
            self.inner.drain_signal.notified().await;
        }
    }

    pub(super) fn try_recv(&self) -> Option<TxVerificationResult> {
        let mut state = self.inner.state.lock();
        let result = state.pop_front();
        if result.is_some() {
            crate::metrics::relay_queue(state.queue.len(), self.inner.max_items);
        }
        result
    }

    /// Reserve outside the mailbox lock, then move one bounded prefix while
    /// holding it once. A concurrent reset may shorten or replace that prefix.
    pub(super) fn drain(&self, limit: usize) -> Vec<TxVerificationResult> {
        let count = self.inner.state.lock().queue.len().min(limit);
        let mut drained = Vec::new();
        if count == 0 || drained.try_reserve(count).is_err() {
            return drained;
        }
        let mut state = self.inner.state.lock();
        for _ in 0..count {
            let Some(result) = state.pop_front() else {
                break;
            };
            drained.push(result);
        }
        if !drained.is_empty() {
            crate::metrics::relay_queue(state.queue.len(), self.inner.max_items);
        }
        drained
    }
}

#[cfg(test)]
impl RelayReceiver {
    pub(in crate::authority) fn observation(&self) -> (usize, usize) {
        let state = self.inner.state.lock();
        (state.queue.len(), state.bytes)
    }

    pub(in crate::authority) fn corrupt_bytes_for_test(&self, bytes: usize) {
        self.inner.state.lock().bytes = bytes;
    }
}

impl Drop for RelayReceiver {
    fn drop(&mut self) {
        self.inner.receiver_alive.store(false, Ordering::SeqCst);
        let mut state = self.inner.state.lock();
        state.queue.clear();
        state.bytes = 0;
        crate::metrics::relay_queue(0, self.inner.max_items);
    }
}

/// A reset may discard an UnknownParents event. Rebuild the still-live waiting
/// levels in bounded pages only when the mailbox has drained; no relay task or
/// extra transaction ownership is required.
pub(crate) struct RelayDrain {
    receiver: RelayReceiver,
    store: Weak<Store>,
    cursor: Mutex<Option<MissingCursor>>,
}
const REBUILD_PAGES_PER_RECEIVE: usize = 4;
const REBUILD_PAGE_SIZE: usize = 64;

enum RecvStep {
    Item(TxVerificationResult),
    Incomplete,
    Idle,
}

impl RelayDrain {
    pub(super) fn new(receiver: RelayReceiver, store: &Arc<Store>) -> Self {
        Self {
            receiver,
            store: Arc::downgrade(store),
            cursor: Mutex::new(None),
        }
    }

    pub(crate) fn retain_stale_announcements(&self, hashes: &mut Vec<Byte32>) {
        let Some(store) = self.store.upgrade() else {
            return;
        };
        // A reset can cover the whole relay LRU. Check in bounded chunks so we
        // neither pin a pool read guard across the full scan nor re-lock per hash.
        let mut write = 0usize;
        let mut read = 0usize;
        while read < hashes.len() {
            let end = read.saturating_add(REBUILD_PAGE_SIZE).min(hashes.len());
            let Ok(state) = store.open_state_read() else {
                break;
            };
            for idx in read..end {
                let Some(hash) = hashes.get(idx) else {
                    break;
                };
                if state
                    .owner(&hash_key(hash))
                    .is_none_or(|entry| entry.accepted().is_none())
                {
                    if write != idx {
                        hashes.swap(write, idx);
                    }
                    write = write.saturating_add(1);
                }
            }
            read = end;
        }
        // If the generation faulted mid-scan, conservatively keep the remaining suffix.
        while read < hashes.len() {
            if write != read {
                hashes.swap(write, read);
            }
            write = write.saturating_add(1);
            read = read.saturating_add(1);
        }
        hashes.truncate(write);
    }

    pub(crate) fn try_recv(&self) -> Option<TxVerificationResult> {
        // Bound reconstruction work even when a page contains no remote waiter,
        // stopping immediately once neither mailbox nor rebuild cursor has work.
        for _ in 0..REBUILD_PAGES_PER_RECEIVE {
            match self.try_recv_page() {
                RecvStep::Item(result) => return Some(result),
                RecvStep::Incomplete => continue,
                RecvStep::Idle => return None,
            }
        }
        None
    }

    fn try_recv_page(&self) -> RecvStep {
        if let Some(result) = self.receiver.try_recv() {
            if matches!(result, TxVerificationResult::GenerationReset) {
                self.reset_cursor();
            }
            return RecvStep::Item(result);
        }
        let Some(store) = self.store.upgrade() else {
            *self.cursor.lock() = None;
            return RecvStep::Idle;
        };
        let mut cursor = self.cursor.lock();
        // Finish the current pass before consuming another request so a
        // busy producer cannot keep rewinding the cursor to its first page.
        if cursor.is_none() && std::mem::take(&mut self.receiver.inner.state.lock().rebuild_missing)
        {
            *cursor = Some(MissingCursor::new(store.view()));
        }
        let Some(current) = cursor.as_mut() else {
            return RecvStep::Idle;
        };
        match next_missing(&store, current, REBUILD_PAGE_SIZE) {
            MissingPage::Waiter(result) => RecvStep::Item(result),
            MissingPage::Incomplete => RecvStep::Incomplete,
            MissingPage::Exhausted => {
                *cursor = None;
                RecvStep::Idle
            }
        }
    }

    fn reset_cursor(&self) {
        *self.cursor.lock() = self
            .store
            .upgrade()
            .map(|store| MissingCursor::new(store.view()));
    }

    pub(crate) fn drain(&self, limit: usize) -> Vec<TxVerificationResult> {
        let mut drained = self.receiver.drain(limit);
        // No reconstruction or external consumer runs within the raw prefix,
        // so only its final reset determines the following rebuild cursor.
        if drained
            .iter()
            .any(|result| matches!(result, TxVerificationResult::GenerationReset))
        {
            self.reset_cursor();
        }
        // One batch gets one receive's page budget, regardless of `limit`.
        for _ in 0..REBUILD_PAGES_PER_RECEIVE {
            if drained.len() == limit {
                break;
            }
            // Reserve before consuming newly arrived data or a rebuild result.
            // Failure leaves every unobserved result with its current owner.
            if drained.try_reserve(1).is_err() {
                break;
            }
            match self.try_recv_page() {
                RecvStep::Item(result) => drained.push(result),
                RecvStep::Incomplete => continue,
                RecvStep::Idle => break,
            }
        }
        drained
    }

    pub(crate) async fn wait_for_drain(&self) {
        if self.cursor.lock().is_some() {
            return;
        }
        self.receiver.wait_for_drain().await;
    }
}

fn relay_result_bytes(result: &TxVerificationResult) -> Option<usize> {
    let envelope = size_of::<TxVerificationResult>();
    match result {
        TxVerificationResult::UnknownParents { parents, .. } => parents
            .capacity()
            .checked_mul(size_of::<Byte32>().checked_add(RELAY_PARENT_SLOT_OVERHEAD)?)?
            .checked_add(envelope),
        TxVerificationResult::Ok { .. }
        | TxVerificationResult::Reject { .. }
        | TxVerificationResult::Withdraw { .. }
        | TxVerificationResult::GenerationReset => Some(envelope),
    }
}
