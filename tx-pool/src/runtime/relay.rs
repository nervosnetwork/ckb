//! Bounded drain and missing-parent reconstruction from `core::outbox::RelayReceiver`
//! over [`Store`].

use crate::core::{
    entry::hash_key,
    outbox::{RelayReceiver, TxVerificationResult, unknown_parents},
    store::Store,
};
use ckb_types::packed::Byte32;
use ckb_util::Mutex;
use std::{
    ops::Bound::{Excluded, Unbounded},
    sync::{Arc, Weak},
};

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
fn next_missing(store: &Store, cursor: &mut MissingCursor, maximum: usize) -> MissingPage {
    let state = store.state_read();
    if cursor.view != state.view {
        *cursor = MissingCursor::new(state.view);
    }
    let lower = cursor.after.map_or(Unbounded, Excluded);
    let mut scanned = 0usize;
    for hash in state.waiting_owners.range((lower, Unbounded)) {
        cursor.after = Some(*hash);
        scanned = scanned.saturating_add(1);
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
    pub(in crate::runtime) fn new(receiver: RelayReceiver, store: &Arc<Store>) -> Self {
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
        if cursor.is_none() && self.receiver.take_rebuild_request() {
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

#[cfg(test)]
#[path = "../tests/authority/relay.rs"]
mod tests;
