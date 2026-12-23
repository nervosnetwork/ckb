//! Pure `core::entry` verified-entry fixture builders shared across unit tests
//! and `--features internal` cross-crate fixtures without depending on `runtime`.

use super::{Error, OutPointKey, Premises, Resolved, Status, Verified};
use crate::{TxEntry, util::compact_packed};
use ckb_types::{
    bytes::Bytes,
    core::{TransactionView, cell::ResolvedTransaction},
    packed::CellOutput,
    prelude::Entity,
};
use std::{collections::BTreeSet, sync::Arc};

/// Detach cell views supplied by the test/internal verified-entry fixture.
///
/// This fixture bypasses Provider's bounded materialization boundary and may
/// supply slices backed by complete producer transactions or blocks.
pub(crate) fn compact_fixture_resolution(
    mut resolved: ResolvedTransaction,
) -> Arc<ResolvedTransaction> {
    for cell in resolved
        .resolved_inputs
        .iter_mut()
        .chain(resolved.resolved_cell_deps.iter_mut())
        .chain(resolved.resolved_dep_groups.iter_mut())
    {
        cell.cell_output =
            CellOutput::new_unchecked(Bytes::copy_from_slice(cell.cell_output.as_slice()));
        cell.out_point = compact_packed(&cell.out_point);
        if let Some(info) = &mut cell.transaction_info {
            info.block_hash = compact_packed(&info.block_hash);
        }
        if let Some(data) = &cell.mem_cell_data {
            cell.mem_cell_data = Some(Bytes::copy_from_slice(data));
        }
        if let Some(hash) = &cell.mem_cell_data_hash {
            cell.mem_cell_data_hash = Some(compact_packed(hash));
        }
    }
    Arc::new(resolved)
}

pub(crate) fn verified_fixture(
    view: u64,
    entry: &TxEntry,
    transaction: Arc<TransactionView>,
    premises: Premises,
    pool_cells: BTreeSet<OutPointKey>,
    status: Option<Status>,
) -> Result<Verified, Error> {
    let mut resolved = entry.rtx.as_ref().clone();
    resolved.transaction = transaction.as_ref().clone();
    let compact = compact_fixture_resolution(resolved);
    let resolved = Resolved::try_new(
        compact,
        entry.fee,
        view,
        premises,
        pool_cells,
        #[cfg(test)]
        None,
    )?;
    Ok(Verified::from_fixture(
        resolved,
        entry.cycles,
        entry.timestamp,
        status,
        entry.size,
    ))
}
