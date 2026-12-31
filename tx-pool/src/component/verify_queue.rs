//! Top-level VerifyQueue structure.
#![allow(missing_docs)]
extern crate rustc_hash;
extern crate slab;
use super::{
    RemoteTx,
    orphan::{Entry as OrphanEntry, OrphanPool},
};
use ckb_logger::error;
use ckb_network::PeerIndex;
use ckb_systemtime::unix_time_as_millis;
use ckb_types::{
    core::{TransactionView, tx_pool::Reject},
    packed::{Byte32, OutPoint, ProposalShortId},
};
use ckb_util::shrink_to_fit;
use multi_index_map::MultiIndexMap;
use std::sync::Arc;
use tokio::sync::Notify;

// 256mb for total_tx_size limit, default max_tx_pool_size is 180mb
const DEFAULT_MAX_VERIFY_QUEUE_TX_SIZE: usize = 256_000_000;
// Serialized size does not account for the fixed overhead of TransactionView and
// the indexes maintained for every VerifyEntry. Keep a count limit as a second
// line of defense against queues containing a large number of small transactions.
const DEFAULT_MAX_VERIFY_TRANSACTIONS: usize = 100_000;
const SHRINK_THRESHOLD: usize = 100;

/// The verify queue Entry to verify.
#[derive(Debug, Clone, Eq)]
pub struct Entry {
    pub(crate) tx: TransactionView,
    pub(crate) remote: Option<RemoteTx>,
    pub(crate) is_proposal: bool,
}

impl PartialEq for Entry {
    fn eq(&self, other: &Entry) -> bool {
        self.tx == other.tx
    }
}

#[derive(MultiIndexMap, Clone)]
struct VerifyEntry {
    /// The transaction id
    #[multi_index(hashed_unique)]
    id: ProposalShortId,

    /// whether the tx is a large cycle tx
    #[multi_index(hashed_non_unique)]
    is_large_cycle: bool,
    /// Orders proposal txs before non-proposal txs, preserving arrival order within each group.
    #[multi_index(ordered_non_unique)]
    priority_order: (VerifyPriority, u64),

    /// other sort key
    inner: Entry,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
enum VerifyPriority {
    Proposal,
    Normal,
}

/// The verify queue is a priority queue of transactions to verify.
pub(crate) struct VerifyQueue {
    pub(crate) orphans: OrphanPool,
    /// inner tx entry
    inner: MultiIndexVerifyEntryMap,
    /// subscribe this notify to get be notified when there is item in the queue
    ready_rx: Arc<Notify>,
    /// total tx size in the queue, will reject new transaction if exceed the limit
    total_tx_size: usize,
    /// transaction count limit, independent of the serialized-size limit
    max_transactions: usize,
    /// large cycle threshold, from `pool_config.max_tx_verify_cycles`
    large_cycle_threshold: u64,
}

impl VerifyQueue {
    /// Create a new VerifyQueue
    pub(crate) fn new(large_cycle_threshold: u64) -> Self {
        VerifyQueue {
            orphans: OrphanPool::default(),
            inner: MultiIndexVerifyEntryMap::default(),
            ready_rx: Arc::new(Notify::new()),
            total_tx_size: 0,
            max_transactions: DEFAULT_MAX_VERIFY_TRANSACTIONS,
            large_cycle_threshold,
        }
    }

    fn recompute_total_tx_size(&self) -> Option<usize> {
        self.inner.iter().try_fold(0usize, |total, (_, entry)| {
            total.checked_add(entry.inner.tx.data().serialized_size_in_block())
        })
    }

    /// Returns true if the queue contains no txs.
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }

    #[cfg(test)]
    pub fn total_tx_size(&self) -> usize {
        self.total_tx_size
    }

    #[cfg(test)]
    pub(crate) fn set_total_tx_size_for_test(&mut self, total_tx_size: usize) {
        self.total_tx_size = total_tx_size;
    }

    #[cfg(test)]
    pub(crate) fn set_max_transactions_for_test(&mut self, max_transactions: usize) {
        self.max_transactions = max_transactions;
    }

    /// Returns true if the queue is full.
    pub fn is_full(&self, add_tx_size: usize) -> bool {
        self.len() >= self.max_transactions
            || add_tx_size >= DEFAULT_MAX_VERIFY_QUEUE_TX_SIZE - self.total_tx_size
    }

    /// Returns true if the queue contains a tx with the specified id.
    pub fn contains_key(&self, id: &ProposalShortId) -> bool {
        self.inner.get_by_id(id).is_some()
    }

    /// Returns true if the queue contains a tx with the specified id.
    pub fn get_tx_by_id(&self, id: &ProposalShortId) -> Option<&Entry> {
        self.inner.get_by_id(id).map(|e| &e.inner)
    }

    pub fn get_tx_by_hash(&self, tx_hash: &Byte32) -> Option<&Entry> {
        let id = ProposalShortId::from_tx_hash(tx_hash);
        self.get_tx_by_id(&id)
            .filter(|entry| &entry.tx.hash() == tx_hash)
    }

    pub(crate) fn pending_tx(&self, id: &ProposalShortId) -> Option<&TransactionView> {
        self.orphans
            .get(id)
            .map(|entry| &entry.tx)
            .or_else(|| self.get_tx_by_id(id).map(|entry| &entry.tx))
    }

    pub(crate) fn remove_pending_tx(&mut self, hash: &Byte32) -> bool {
        let orphan = self.orphans.remove_orphan_tx_by_hash(hash);
        self.remove_tx_by_hash(hash).is_some() || orphan.is_some()
    }

    /// Claim a small relay orphan for direct verification, or promote it to the worker queue.
    pub(crate) fn retry_orphan(
        &mut self,
        id: &ProposalShortId,
        missing: &OutPoint,
        inline_limit: Option<u64>,
    ) -> Option<OrphanEntry> {
        let entry = self.orphans.get(id)?;
        if entry.missing.as_ref() != Some(missing) {
            return None;
        }
        if !self.contains_key(id)
            && entry
                .remote
                .declared_cycles
                .zip(inline_limit)
                .is_some_and(|(cycles, limit)| cycles <= limit)
        {
            return self.orphans.remove_orphan_tx(id);
        }
        self.orphans.mark_ready(id);
        self.enqueue_orphan(id);
        None
    }

    fn enqueue_orphan(&mut self, id: &ProposalShortId) {
        let Some(entry) = self.orphans.get(id) else {
            return;
        };
        if self.get_tx_by_id(id).is_some_and(|queued| {
            queued.tx.hash() != entry.tx.hash()
                || queued.tx.witness_hash() != entry.tx.witness_hash()
        }) {
            return;
        }
        let remote = entry.remote;
        if self
            .add_tx(
                entry.tx.clone(),
                remote.declared_cycles.is_none(),
                Some(remote),
            )
            .is_ok()
        {
            self.orphans.remove_orphan_tx(id);
        }
    }

    fn refill(&mut self) {
        for id in self.orphans.waiting_on(None) {
            self.enqueue_orphan(&id);
        }
    }

    /// Shrink the capacity of the queue as much as possible.
    pub fn shrink_to_fit(&mut self) {
        shrink_to_fit!(self.inner, SHRINK_THRESHOLD);
    }

    /// get a queue_rx to subscribe the txs count in the queue
    pub fn subscribe(&self) -> Arc<Notify> {
        Arc::clone(&self.ready_rx)
    }

    /// Remove a tx from the queue
    pub fn remove_tx(&mut self, id: &ProposalShortId) -> Option<Entry> {
        let entry = self.take_tx(id)?;
        self.refill();
        Some(entry)
    }

    fn take_tx(&mut self, id: &ProposalShortId) -> Option<Entry> {
        self.inner.remove_by_id(id).map(|e| {
            let tx_size = e.inner.tx.data().serialized_size_in_block();
            if let Some(total_tx_size) = self.total_tx_size.checked_sub(tx_size) {
                self.total_tx_size = total_tx_size;
            } else if let Some(total_tx_size) = self.recompute_total_tx_size() {
                error!(
                    "verify_queue total_tx_size {} underflowed by sub {}, recomputed {}",
                    self.total_tx_size, tx_size, total_tx_size
                );
                self.total_tx_size = total_tx_size;
            } else {
                error!(
                    "verify_queue total_tx_size {} underflowed by sub {}, and recomputing overflowed",
                    self.total_tx_size, tx_size
                );
            }
            self.shrink_to_fit();
            e.inner
        })
    }

    pub fn remove_tx_by_hash(&mut self, tx_hash: &Byte32) -> Option<Entry> {
        let id = self
            .get_tx_by_hash(tx_hash)
            .map(|entry| entry.tx.proposal_short_id())?;
        self.remove_tx(&id)
    }

    /// Remove multiple txs from the queue from a specified peer, returns the removed tx hashes
    pub fn remove_txs_by_peer(&mut self, peer: &PeerIndex) -> Vec<Byte32> {
        let ids: Vec<_> = self
            .inner
            .iter()
            .filter(|&(_cycle, entry)| {
                entry
                    .inner
                    .remote
                    .is_some_and(|remote| remote.peer == *peer)
            })
            .map(|(_cycle, entry)| entry.id.clone())
            .collect();

        let removed = ids
            .iter()
            .filter_map(|id| self.take_tx(id))
            .map(|entry| entry.tx.hash())
            .collect();
        self.refill();
        removed
    }

    /// Returns the first entry in the queue and remove it
    pub fn pop_front(&mut self, only_small_cycle: bool) -> Option<Entry> {
        if let Some(short_id) = self.peek(only_small_cycle) {
            self.remove_tx(&short_id)
        } else {
            None
        }
    }

    /// Returns the first entry in the queue
    pub fn peek(&self, only_small_cycle: bool) -> Option<ProposalShortId> {
        let first_entry = self.inner.iter_by_priority_order().next();
        if let Some(entry) = first_entry
            && matches!(entry.priority_order.0, VerifyPriority::Proposal)
        {
            return Some(entry.inner.tx.proposal_short_id());
        }

        let entry = if only_small_cycle {
            self.inner
                .iter_by_priority_order()
                .find(|e| !e.is_large_cycle)
        } else {
            first_entry
        };

        entry.map(|e| e.inner.tx.proposal_short_id())
    }

    /// If the queue did not have this tx present, true is returned.
    /// If the queue did have this tx present, false is returned.
    pub fn add_tx(
        &mut self,
        tx: TransactionView,
        is_proposal_tx: bool,
        remote: Option<RemoteTx>,
    ) -> Result<bool, Reject> {
        if self.contains_key(&tx.proposal_short_id()) {
            if is_proposal_tx {
                self.take_tx(&tx.proposal_short_id());
            } else {
                return Ok(false);
            }
        }
        let tx_size = tx.data().serialized_size_in_block();
        let is_large_cycle = remote
            .and_then(|remote| remote.declared_cycles)
            .is_some_and(|cycles| cycles > self.large_cycle_threshold);
        let added_time = unix_time_as_millis();
        let priority = if is_proposal_tx {
            VerifyPriority::Proposal
        } else {
            VerifyPriority::Normal
        };
        if self.is_full(tx_size) {
            return Err(Reject::Full(format!(
                "verify_queue count or total_tx_size exceeded, failed to add tx: {:#x}",
                tx.hash()
            )));
        }
        let total_tx_size = self.total_tx_size.checked_add(tx_size).ok_or_else(|| {
            Reject::Full(format!(
                "verify_queue total_tx_size overflowed, failed to add tx: {:#x}",
                tx.hash()
            ))
        })?;
        self.inner.insert(VerifyEntry {
            id: tx.proposal_short_id(),
            inner: Entry {
                tx,
                remote,
                is_proposal: is_proposal_tx,
            },
            is_large_cycle,
            priority_order: (priority, added_time),
        });
        self.total_tx_size = total_tx_size;
        self.ready_rx.notify_one();
        Ok(true)
    }

    /// When OnlySmallCycleTx Worker is wakeup, but found the tx is large cycle tx, notify other workers.
    pub fn re_notify(&self) {
        self.ready_rx.notify_waiters();
    }

    /// Clears the map, removing all elements.
    pub fn clear(&mut self) {
        self.inner.clear();
        self.total_tx_size = 0;
        self.shrink_to_fit();
        self.orphans.remove_ready(None);
    }
}
