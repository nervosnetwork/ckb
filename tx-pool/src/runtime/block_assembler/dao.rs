//! DAO field calculation for block templates.
//!
//! Resolves candidates in block order on demand, retaining successful owners
//! as an order-preserving subsequence for the template and its DAO field.

use super::BlockAssembler;
use super::cell_liveness::{CellLivenessMemo, MemoizedChecker};
use crate::core::entry::Entry;
use ckb_dao::DaoCalculator;
use ckb_error::{AnyError, InternalErrorKind};
use ckb_logger::debug;
use ckb_snapshot::Snapshot;
use ckb_store::ChainStore;
use ckb_types::{
    core::{
        EpochExt, TransactionView,
        cell::{ResolvedTransaction, TransactionsChecker},
    },
    packed::Byte32,
};
use ckb_util::Mutex;
use std::cell::RefCell;
use std::collections::HashSet;
use std::iter;
use std::sync::Arc;

impl BlockAssembler {
    /// Validate packed accepted owners in block order, compact `owners` in
    /// place to the order-preserving subsequence that passed liveness checks,
    /// and compute the block DAO field.
    ///
    /// Materializes [`ResolvedTransaction`] transiently only for this check and
    /// DAO calculation, avoiding persistent resolved projections in the packing
    /// cache and allocating zero extra owner vectors even when candidates fail.
    pub(in crate::runtime) fn calc_dao(
        snapshot: &Snapshot,
        current_epoch: &EpochExt,
        cellbase: TransactionView,
        owners: &mut Vec<Arc<Entry>>,
        memo: &Mutex<CellLivenessMemo>,
    ) -> Result<Byte32, AnyError> {
        let tip_header = snapshot.tip_header();
        let consensus = snapshot.consensus();
        let mut kept_rtx = Vec::with_capacity(owners.len());

        if !owners.is_empty() {
            let mut seen_inputs = HashSet::with_capacity(owners.len());
            let mut transactions_checker = TransactionsChecker::new(iter::once(&cellbase));
            let mut memo_guard = memo.lock();
            memo_guard.prepare_tip(snapshot);
            let memo_cell = RefCell::new(&mut *memo_guard);

            let mut kept = 0usize;
            for read in 0..owners.len() {
                let rtx = owners
                    .get(read)
                    .and_then(|owner| owner.resolved_for_template())
                    .ok_or_else(|| {
                        InternalErrorKind::Other
                            .other("selected template transaction is not accepted")
                    })?;
                // The chain-snapshot fallback goes through the per-tip memo;
                // only the in-block overlay is rebuilt per entry.
                let checker = MemoizedChecker {
                    transactions_checker: &transactions_checker,
                    snapshot,
                    memo: &memo_cell,
                };
                if let Err(err) = rtx.check(&mut seen_inputs, &checker, snapshot) {
                    // An unresolved candidate can recur on every template
                    // rebuild. Keep this at debug level to avoid flooding
                    // the error log while its inputs remain unavailable.
                    debug!(
                        "Resolving transactions while building block template, \
                         tip_number: {}, tip_hash: {}, tx_hash: {}, error: {:?}",
                        tip_header.number(),
                        tip_header.hash(),
                        rtx.transaction.hash_ref(),
                        err
                    );
                } else {
                    transactions_checker.insert(&rtx.transaction);
                    kept_rtx.push(rtx);
                    if kept != read {
                        owners.swap(kept, read);
                    }
                    kept = kept.saturating_add(1);
                }
            }
            owners.truncate(kept);
        }

        let cellbase = ResolvedTransaction::dummy_resolve(cellbase);
        let entries_iter = iter::once(&cellbase).chain(kept_rtx.iter());
        let dao = DaoCalculator::new(consensus, &snapshot.borrow_as_data_loader())
            .dao_field_with_current_epoch(entries_iter, tip_header, current_epoch)?;

        Ok(dao)
    }
}
