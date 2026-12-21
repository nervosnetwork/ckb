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

/// Order-preserving subsequence of candidate transactions retained by
/// [`BlockAssembler::calc_dao`].
///
/// Borrows the original slice with zero allocation on the common path where
/// every candidate passes, allocating a filtered pointer list only when a
/// candidate is dropped.
pub(crate) enum CheckedEntries<'a> {
    All(&'a [TxEntry]),
    Filtered(Vec<&'a TxEntry>),
}

#[derive(Clone)]
enum CheckedEntriesIter<'a, 'b> {
    All(std::slice::Iter<'a, TxEntry>),
    Filtered(std::slice::Iter<'b, &'a TxEntry>),
}

impl<'a> Iterator for CheckedEntriesIter<'a, '_> {
    type Item = &'a TxEntry;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::All(iter) => iter.next(),
            Self::Filtered(iter) => iter.next().copied(),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::All(iter) => iter.size_hint(),
            Self::Filtered(iter) => iter.size_hint(),
        }
    }
}

impl ExactSizeIterator for CheckedEntriesIter<'_, '_> {}

impl<'a> CheckedEntries<'a> {
    pub(crate) fn iter(&self) -> impl ExactSizeIterator<Item = &'a TxEntry> + Clone + '_ {
        match self {
            Self::All(all) => CheckedEntriesIter::All(all.iter()),
            Self::Filtered(kept) => CheckedEntriesIter::Filtered(kept.iter()),
        }
    }
}

impl BlockAssembler {
    /// Validate candidate transactions in block order and compute the block DAO
    /// field.
    ///
    /// Internal contract: the returned [`CheckedEntries`] is strictly an
    /// order-preserving subsequence of `entries`, enabling linear two-pointer
    /// matching against packed owners without hash-set reconstruction.
    pub(crate) fn calc_dao<'a>(
        snapshot: &Snapshot,
        current_epoch: &EpochExt,
        cellbase: TransactionView,
        entries: &'a [TxEntry],
        memo: &Mutex<CellLivenessMemo>,
    ) -> Result<(Byte32, CheckedEntries<'a>), AnyError> {
        let tip_header = snapshot.tip_header();
        let consensus = snapshot.consensus();
        let checked_entries = if entries.is_empty() {
            CheckedEntries::All(entries)
        } else {
            let mut seen_inputs = HashSet::with_capacity(entries.len());
            let mut transactions_checker = TransactionsChecker::new(iter::once(&cellbase));
            let mut filtered: Option<Vec<&'a TxEntry>> = None;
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
                            let mut kept = Vec::with_capacity(entries.len().saturating_sub(1));
                            if let Some(prefix) = entries.get(..index) {
                                kept.extend(prefix.iter());
                            }
                            filtered = Some(kept);
                        }
                    } else {
                        transactions_checker.insert(entry.transaction());
                        if let Some(kept) = &mut filtered {
                            kept.push(entry);
                        }
                    }
                }
            }
            match filtered {
                Some(kept) => CheckedEntries::Filtered(kept),
                None => CheckedEntries::All(entries),
            }
        };

        let cellbase = ResolvedTransaction::dummy_resolve(cellbase);
        let entries_iter =
            iter::once(&cellbase).chain(checked_entries.iter().map(|entry| entry.rtx.as_ref()));

        // Generate DAO fields here
        let dao = DaoCalculator::new(consensus, &snapshot.borrow_as_data_loader())
            .dao_field_with_current_epoch(entries_iter, tip_header, current_epoch)?;

        Ok((dao, checked_entries))
    }
}
