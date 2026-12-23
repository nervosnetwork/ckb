//! Bounded non-blocking relay mailbox owned by `core::outbox` and drained by
//! `runtime::relay::RelayDrain`.
//!
//! Keeps the pure relay projection types and bounded FIFO mailbox completely
//! decoupled from `Store` and runtime threads.

use super::super::entry::{Entry, Phase};
use ckb_network::PeerIndex;
use ckb_types::packed::Byte32;
use ckb_util::Mutex;
use std::{
    collections::{HashSet, VecDeque},
    mem::size_of,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::Notify;

/// Committed verification and membership outcome consumed by sync's
/// known-transaction and pending-announcement projections.
#[derive(Clone, Debug)]
pub enum TxVerificationResult {
    /// Verification completed and the transaction became accepted and eligible for announcement.
    Ok {
        /// Remote peer that originally supplied the transaction, when any.
        original_peer: Option<PeerIndex>,
        /// Canonical hash of the verified transaction.
        tx_hash: Byte32,
    },
    /// Verification cannot proceed until the listed parents are available.
    UnknownParents {
        /// Peer that supplied the transaction with missing parents.
        peer: PeerIndex,
        /// Canonical hashes of the unavailable parent transactions.
        parents: HashSet<Byte32>,
    },
    /// Verification or pool policy rejected the transaction; clear known-tx
    /// tracking and cancel any pending announcement.
    Reject {
        /// Canonical hash of the rejected transaction.
        tx_hash: Byte32,
    },
    /// A previously accepted transaction exited broadcast-eligible membership
    /// without a rejection verdict (such as manual removal or reorg demotion);
    /// cancel any pending announcement while preserving known-tx history.
    Withdraw {
        /// Canonical hash of the withdrawn transaction.
        tx_hash: Byte32,
    },
    /// Invalidate known hashes and recheck pending announcements against
    /// accepted membership after committed detail was lost or superseded.
    GenerationReset,
}

const MIN_RELAY_MAILBOX_ITEMS: usize = 2;
/// Conservative per-slot hash-table metadata overhead charged for `HashSet<Byte32>` capacity.
const RELAY_PARENT_SLOT_OVERHEAD: usize = size_of::<u64>() + (2 * size_of::<usize>());

/// Initial publication and reset reconstruction project the same waiting fact.
pub(crate) fn unknown_parents(entry: &Entry) -> Option<TxVerificationResult> {
    let Phase::Waiting(keys) = &entry.phase else {
        return None;
    };
    let peer = entry.source.residency_peer()?;
    Some(TxVerificationResult::UnknownParents {
        peer,
        parents: keys.iter().map(|key| Byte32::new(*key.tx_hash())).collect(),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RelayMailboxConfigError {
    ItemLimit,
    ByteLimit,
    Allocation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RelayMailboxDisposition {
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
pub(crate) struct RelayReceiver {
    inner: Arc<RelayMailboxInner>,
}

pub(crate) fn authority_relay_mailbox_with_minimum(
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
pub(crate) fn production_authority_relay_mailbox(
    max_items: usize,
    max_parents: usize,
) -> Result<(RelaySink, RelayReceiver), RelayMailboxConfigError> {
    let minimum_bytes = minimum_relay_mailbox_bytes(max_parents)?;
    authority_relay_mailbox_with_minimum(max_items, minimum_bytes, minimum_bytes)
}

pub(crate) fn minimum_relay_mailbox_bytes(
    max_parents: usize,
) -> Result<usize, RelayMailboxConfigError> {
    let parent_frontier_bytes = relay_parent_frontier_bytes(max_parents)?;
    relay_result_bytes(&TxVerificationResult::GenerationReset)
        .and_then(|reset| reset.checked_add(parent_frontier_bytes))
        .ok_or(RelayMailboxConfigError::ByteLimit)
}

fn parent_frontier_bytes(capacity: usize) -> Option<usize> {
    capacity
        .checked_mul(size_of::<Byte32>().checked_add(RELAY_PARENT_SLOT_OVERHEAD)?)?
        .checked_add(size_of::<TxVerificationResult>())
}

fn relay_parent_frontier_bytes(max_parents: usize) -> Result<usize, RelayMailboxConfigError> {
    let capacity = crate::util::hash_set_max_capacity(max_parents)
        .ok_or(RelayMailboxConfigError::ByteLimit)?;
    parent_frontier_bytes(capacity).ok_or(RelayMailboxConfigError::ByteLimit)
}

impl RelaySink {
    /// Publish one committed relay result without waiting for a consumer.
    ///
    /// Recover dropped parent hints from live waiters. Lost ordered outcomes
    /// invalidate the known filter and require checking pending announcements.
    pub(crate) fn publish(&self, result: TxVerificationResult) -> RelayMailboxDisposition {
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
    pub(crate) async fn wait_for_drain(&self) {
        if !self.inner.state.lock().rebuild_missing {
            self.inner.drain_signal.notified().await;
        }
    }

    pub(crate) fn take_rebuild_request(&self) -> bool {
        std::mem::take(&mut self.inner.state.lock().rebuild_missing)
    }

    pub(crate) fn try_recv(&self) -> Option<TxVerificationResult> {
        let mut state = self.inner.state.lock();
        let result = state.pop_front();
        if result.is_some() {
            crate::metrics::relay_queue(state.queue.len(), self.inner.max_items);
        }
        result
    }

    /// Reserve outside the mailbox lock, then move one bounded prefix while
    /// holding it once. A concurrent reset may shorten or replace that prefix.
    pub(crate) fn drain(&self, limit: usize) -> Vec<TxVerificationResult> {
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

    #[cfg(test)]
    pub(crate) fn observation(&self) -> (usize, usize) {
        let state = self.inner.state.lock();
        (state.queue.len(), state.bytes)
    }

    #[cfg(test)]
    pub(crate) fn corrupt_bytes_for_test(&self, bytes: usize) {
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

pub(in crate::core) fn relay_result_bytes(result: &TxVerificationResult) -> Option<usize> {
    match result {
        TxVerificationResult::UnknownParents { parents, .. } => {
            parent_frontier_bytes(parents.capacity())
        }
        TxVerificationResult::Ok { .. }
        | TxVerificationResult::Reject { .. }
        | TxVerificationResult::Withdraw { .. }
        | TxVerificationResult::GenerationReset => Some(size_of::<TxVerificationResult>()),
    }
}
