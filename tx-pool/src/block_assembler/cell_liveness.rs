//! Per-tip memoization of chain-cell liveness for block-template building;
//! see [`CellLivenessMemo`].

use crate::util::{OutPointBuildHasher, OutPointKey};
use ckb_snapshot::Snapshot;
use ckb_types::{
    core::cell::{CellChecker, TransactionsChecker},
    packed::{Byte32, OutPoint},
};
use lru::LruCache;
use std::cell::RefCell;

/// Default block-byte budget (1 MiB) for standalone `CellLivenessMemo::default()`.
const DEFAULT_MEMO_BLOCK_BYTES: usize = 1 << 20;

/// Per-tip memo of chain-cell liveness results, shared across block-template
/// updates.
///
/// `calc_dao` checks every candidate transaction's inputs against the chain
/// snapshot on every template update, and those lookups can hit RocksDB. The
/// snapshot is immutable within a tip, so the results are memoized here and
/// reused until the tip changes (detected automatically via the tip-hash
/// stamp, no explicit invalidation is required).
///
/// Only the chain-snapshot fallback is memoized: the in-block overlay
/// (`TransactionsChecker`) changes on every update and is always evaluated
/// fresh.
pub(crate) struct CellLivenessMemo {
    tip_hash: Option<Byte32>,
    /// The entry cap follows the block byte limit. Refreshing hits and evicting
    /// one least-recently-used key preserves hot lookups through bounded churn.
    /// Inline 36-byte keys own no transaction buffer; values include cached
    /// unknown results.
    inner: LruCache<OutPointKey, Option<bool>, OutPointBuildHasher>,
}

impl CellLivenessMemo {
    pub(crate) fn for_block_bytes(max_block_bytes: usize) -> Self {
        // Set the bound without eagerly reserving a maximum-sized hash table.
        let mut inner = LruCache::with_hasher(0, OutPointBuildHasher::default());
        inner.resize(max_block_bytes.div_ceil(OutPoint::TOTAL_SIZE).max(1));
        Self {
            tip_hash: None,
            inner,
        }
    }

    pub(crate) fn prepare_tip(&mut self, snapshot: &Snapshot) {
        let tip_hash = snapshot.tip_hash();
        if self.tip_hash.as_ref() != Some(&tip_hash) {
            self.tip_hash = Some(tip_hash);
            self.inner.clear();
        }
    }

    pub(crate) fn get_or_load_for_current_tip(
        &mut self,
        snapshot: &Snapshot,
        out_point: &OutPoint,
    ) -> Option<bool> {
        let key = OutPointKey::from_out_point(out_point);
        if let Some(&live) = self.inner.get(&key) {
            return live;
        }
        let live = snapshot.is_live(out_point);
        self.inner.put(key, live);
        live
    }

    #[cfg(test)]
    pub(crate) fn get_or_load(
        &mut self,
        snapshot: &Snapshot,
        out_point: &OutPoint,
    ) -> Option<bool> {
        self.prepare_tip(snapshot);
        self.get_or_load_for_current_tip(snapshot, out_point)
    }
}

impl Default for CellLivenessMemo {
    fn default() -> Self {
        // Tests and standalone helpers get a useful bounded memo. Production
        // constructs it from the active consensus block-byte limit.
        Self::for_block_bytes(DEFAULT_MEMO_BLOCK_BYTES)
    }
}

/// Cell checker that memoizes the chain-snapshot fallback per tip while
/// evaluating the in-block overlay fresh on every call. Callers acquire the
/// memo lock and call [`CellLivenessMemo::prepare_tip`] once per template build.
pub(crate) struct MemoizedChecker<'a, 'b> {
    pub(crate) transactions_checker: &'a TransactionsChecker,
    pub(crate) snapshot: &'a Snapshot,
    pub(crate) memo: &'a RefCell<&'b mut CellLivenessMemo>,
}

impl CellChecker for MemoizedChecker<'_, '_> {
    fn is_live(&self, out_point: &OutPoint) -> Option<bool> {
        // Overlay first, matching `OverlayCellChecker` semantics: in-block
        // producers/consumers change on every update and are never memoized.
        if let Some(live) = self.transactions_checker.is_live(out_point) {
            return Some(live);
        }
        self.memo
            .borrow_mut()
            .get_or_load_for_current_tip(self.snapshot, out_point)
    }
}

#[cfg(test)]
#[path = "../tests/block_assembler/cell_liveness.rs"]
mod tests;
