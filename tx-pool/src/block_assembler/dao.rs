//! DAO field calculation for block templates.
//!
//! Resolves candidates in block order, retaining successful entries as an
//! order-preserving subsequence for the template and its DAO field.

use super::BlockAssembler;
use super::cell_liveness::{CellLivenessMemo, MemoizedChecker};
use crate::component::entry::TxEntry;
use ckb_dao::DaoCalculator;
use ckb_error::AnyError;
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

/// Strictly increasing positions within `entries` retained by
/// [`BlockAssembler::calc_dao`].
///
/// Zero allocation on the common path where every candidate passes; allocates
/// only the retained `usize` positions when a candidate is dropped, letting
/// DAO calculation, template validity tracking, proof collection, and JSON
/// assembly all index the packed selection by the same coordinate.
pub(crate) enum CheckedPositions {
    All(usize),
    Filtered(Vec<usize>),
}

impl CheckedPositions {
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::All(len) => *len,
            Self::Filtered(kept) => kept.len(),
        }
    }

    pub(crate) fn is_all(&self) -> bool {
        matches!(self, Self::All(_))
    }

    pub(crate) fn iter(&self) -> impl ExactSizeIterator<Item = usize> + Clone + '_ {
        let len = self.len();
        (0..len).map(move |i| match self {
            Self::All(_) => i,
            Self::Filtered(kept) => kept.get(i).copied().unwrap_or(usize::MAX),
        })
    }
}

impl BlockAssembler {
    /// Validate candidate transactions in block order and compute the block DAO
    /// field.
    ///
    /// Internal contract: the returned [`CheckedPositions`] holds strictly
    /// increasing indices into `entries`, letting downstream template assembly
    /// index transactions, owners, and proofs directly without hash matching.
    pub(crate) fn calc_dao(
        snapshot: &Snapshot,
        current_epoch: &EpochExt,
        cellbase: TransactionView,
        entries: &[TxEntry],
        memo: &Mutex<CellLivenessMemo>,
    ) -> Result<(Byte32, CheckedPositions), AnyError> {
        let tip_header = snapshot.tip_header();
        let consensus = snapshot.consensus();
        let kept = if entries.is_empty() {
            CheckedPositions::All(0)
        } else {
            let mut seen_inputs = HashSet::with_capacity(entries.len());
            let mut transactions_checker = TransactionsChecker::new(iter::once(&cellbase));
            let mut filtered: Option<Vec<usize>> = None;
            {
                let mut memo_guard = memo.lock();
                memo_guard.prepare_tip(snapshot);
                let memo_cell = RefCell::new(&mut *memo_guard);

                for (index, entry) in entries.iter().enumerate() {
                    // The chain-snapshot fallback goes through the per-tip
                    // memo; only the in-block overlay is rebuilt per entry.
                    let checker = MemoizedChecker {
                        transactions_checker: &transactions_checker,
                        snapshot,
                        memo: &memo_cell,
                    };
                    if let Err(err) = entry.rtx.check(&mut seen_inputs, &checker, snapshot) {
                        // An unresolved candidate can recur on every template
                        // rebuild. Keep this at debug level to avoid flooding
                        // the error log while its inputs remain unavailable.
                        debug!(
                            "Resolving transactions while building block template, \
                             tip_number: {}, tip_hash: {}, tx_hash: {}, error: {:?}",
                            tip_header.number(),
                            tip_header.hash(),
                            entry.transaction().hash_ref(),
                            err
                        );
                        if filtered.is_none() {
                            let mut positions = Vec::with_capacity(entries.len().saturating_sub(1));
                            positions.extend(0..index);
                            filtered = Some(positions);
                        }
                    } else {
                        transactions_checker.insert(entry.transaction());
                        if let Some(positions) = &mut filtered {
                            positions.push(index);
                        }
                    }
                }
            }
            match filtered {
                Some(positions) => CheckedPositions::Filtered(positions),
                None => CheckedPositions::All(entries.len()),
            }
        };

        let cellbase = ResolvedTransaction::dummy_resolve(cellbase);
        let entries_iter = iter::once(&cellbase).chain(
            kept.iter()
                .filter_map(|pos| entries.get(pos).map(|entry| entry.rtx.as_ref())),
        );

        // Generate DAO fields here
        let dao = DaoCalculator::new(consensus, &snapshot.borrow_as_data_loader())
            .dao_field_with_current_epoch(entries_iter, tip_header, current_epoch)?;

        Ok((dao, kept))
    }
}
