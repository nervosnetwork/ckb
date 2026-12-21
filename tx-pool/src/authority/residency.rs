//! Retained-payload materialization and conservative resident-byte charges.

use super::model::{Entry, Error, OutPointKey, hash_key};
use crate::{component::entry::TxEntry, util::compact_packed};
use ckb_types::{
    bytes::Bytes,
    core::{
        TransactionView,
        cell::{CellMeta, CellMetaBuilder, ResolvedTransaction},
    },
    packed::{Byte32, CellOutput, OutPoint},
    prelude::Entity,
};
use std::sync::Arc;

/// Conservative metadata overhead charged when copying a pool cell off-lock.
const POOL_CELL_META_OVERHEAD_BYTES: usize = 256;

/// Minimal post-verification dependency record retained for accepted owners.
///
/// Only the outpoint, optional on-chain block hash (for reorg invalidation and
/// pool-producer detection), and dep-group flag are needed after VM verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CompactDep {
    pub(super) out_point: OutPointKey,
    pub(super) block_hash: Option<[u8; 32]>,
    pub(super) is_dep_group: bool,
}

impl CompactDep {
    fn from_cell_meta(cell: &CellMeta, is_dep_group: bool) -> Self {
        Self {
            out_point: OutPointKey::from_out_point(&cell.out_point),
            block_hash: cell
                .transaction_info
                .as_ref()
                .map(|info| hash_key(&info.block_hash)),
            is_dep_group,
        }
    }
}

/// Compact post-verification resolution owned by an accepted entry.
///
/// Avoids duplicating `Entry.transaction` and replaces ~192-byte empty
/// `CellMeta` dependency shells with inline 70-byte [`CompactDep`] records.
/// Full [`ResolvedTransaction`] values are reconstructed on demand only for
/// the bounded subset of transactions packed into a block template.
#[derive(Clone, Debug)]
pub(super) struct AcceptedResolution {
    pub(super) inputs: Box<[CellMeta]>,
    pub(super) deps: Box<[CompactDep]>,
}

impl AcceptedResolution {
    pub(super) fn from_resolved(resolved: &ResolvedTransaction) -> Arc<Self> {
        let inputs = resolved.resolved_inputs.clone().into_boxed_slice();
        let mut deps = Vec::with_capacity(
            resolved
                .resolved_cell_deps
                .len()
                .saturating_add(resolved.resolved_dep_groups.len()),
        );
        for cell in &resolved.resolved_cell_deps {
            deps.push(CompactDep::from_cell_meta(cell, false));
        }
        for cell in &resolved.resolved_dep_groups {
            deps.push(CompactDep::from_cell_meta(cell, true));
        }
        Arc::new(Self {
            inputs,
            deps: deps.into_boxed_slice(),
        })
    }

    pub(super) fn dep_keys(&self) -> impl Iterator<Item = OutPointKey> + '_ {
        self.deps.iter().map(|dep| dep.out_point)
    }

    /// Reconstruct a [`ResolvedTransaction`] for block-template `check` and
    /// `DaoCalculator` evaluation. Neither reads dependency metadata beyond
    /// each dependency cell's `out_point`.
    pub(super) fn to_resolved_transaction(
        &self,
        transaction: &TransactionView,
    ) -> ResolvedTransaction {
        let mut resolved_cell_deps = Vec::with_capacity(self.deps.len());
        let mut resolved_dep_groups = Vec::new();
        for dep in &self.deps {
            let cell = CellMeta {
                out_point: dep.out_point.to_out_point(),
                ..CellMeta::default()
            };
            if dep.is_dep_group {
                resolved_dep_groups.push(cell);
            } else {
                resolved_cell_deps.push(cell);
            }
        }
        ResolvedTransaction {
            transaction: transaction.clone(),
            resolved_inputs: self.inputs.to_vec(),
            resolved_cell_deps,
            resolved_dep_groups,
        }
    }
}

/// Copy one accepted pool cell output/data within `byte_limit` outside any lock.
pub(super) fn materialize_pool_cell(
    owner: &Entry,
    point: &OutPoint,
    index: u32,
    byte_limit: usize,
) -> Result<Option<CellMeta>, Error> {
    let Some((output, data)) = owner.transaction.output_with_data(index as usize) else {
        return Ok(None);
    };
    let bytes = output
        .total_size()
        .checked_add(data.len())
        .and_then(|b| b.checked_add(POOL_CELL_META_OVERHEAD_BYTES))
        .ok_or(Error::Full("pool cell arithmetic".into()))?;
    if bytes > byte_limit {
        return Err(Error::Full("pool cell materialization".into()));
    }
    Ok(Some(
        CellMetaBuilder::from_cell_output(
            CellOutput::new_unchecked(Bytes::copy_from_slice(output.as_slice())),
            Bytes::copy_from_slice(&data),
        )
        .out_point(compact_packed(point))
        .build(),
    ))
}

/// Detach cell views supplied by the test/internal verified-entry fixture.
///
/// This fixture bypasses Provider's bounded materialization boundary and may
/// supply slices backed by complete producer transactions or blocks.
#[cfg(any(test, feature = "internal"))]
pub(super) fn compact_fixture_resolution(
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

/// Construct only the compact post-verification resolution. The active result
/// owns its full cells until admission finishes, without an intermediate clone
/// of dependency scripts or data.
pub(super) fn accepted_resolution(resolved: &ResolvedTransaction) -> Arc<AcceptedResolution> {
    AcceptedResolution::from_resolved(resolved)
}

fn cell_meta_payload_bytes(cell: &CellMeta) -> usize {
    cell.cell_output
        .as_slice()
        .len()
        .saturating_add(cell.out_point.as_slice().len())
        .saturating_add(
            cell.transaction_info
                .as_ref()
                .map_or(0, |_| Byte32::TOTAL_SIZE),
        )
        .saturating_add(cell.mem_cell_data.as_ref().map_or(0, |data| data.len()))
        .saturating_add(
            cell.mem_cell_data_hash
                .as_ref()
                .map_or(0, |_| Byte32::TOTAL_SIZE),
        )
}

/// Conservative resident-byte charge for a resolved transaction.
///
/// This counts logical ownership, so shared `Bytes` are charged to each entry
/// that can independently extend their lifetime. Saturation turns impossible
/// arithmetic overflow into a value that every finite residency budget
/// rejects, rather than wrapping into an undercharge.
pub(crate) fn resolved_transaction_charge_bytes(
    tx_size: usize,
    rtx: &ResolvedTransaction,
) -> usize {
    let mut bytes = std::mem::size_of::<TxEntry>()
        .saturating_add(std::mem::size_of::<ResolvedTransaction>())
        .saturating_add(tx_size)
        // `TransactionView` retains raw and witness hashes outside the packed
        // transaction backing bytes counted by `tx_size`.
        .saturating_add(64);

    for cells in [
        &rtx.resolved_inputs,
        &rtx.resolved_cell_deps,
        &rtx.resolved_dep_groups,
    ] {
        bytes = bytes.saturating_add(
            cells
                .capacity()
                .saturating_mul(std::mem::size_of::<CellMeta>()),
        );
        for cell in cells {
            bytes = bytes.saturating_add(cell_meta_payload_bytes(cell));
        }
    }
    bytes
}

// Accepted owners retain compact resolved data and derived index memberships.
// These conservative weights cover owner records and per-input, expanded-dep
// and header footprints on 64-bit targets; they are not allocator-exact byte
// measurements. Keeping them explicit makes admission independent of the
// current collection representation and charges compact dep-group references
// for their expanded retained footprint.
pub(super) const ACCEPTED_ENTRY_INDEX_BASE_CHARGE: usize = 1_024;
const ACCEPTED_INPUT_INDEX_CHARGE: usize = 256;
const ACCEPTED_DEP_INDEX_CHARGE: usize = 384;
const ACCEPTED_HEADER_INDEX_CHARGE: usize = 128;

/// Conservative resident-byte charge after a transaction becomes accepted.
///
/// Besides the compact verified resolved payload, the owner contributes to
/// expiry and dependency projections. Inputs and expanded deps carry
/// conservative per-footprint weights; header weights remain part of residency
/// accounting without requiring a separate header reverse index. Counts use
/// actual expanded resolved deps, so a tiny serialized dep-group reference
/// cannot hide its retained footprint.
pub(super) fn accepted_transaction_charge_bytes(
    tx_size: usize,
    tx: &TransactionView,
    resolution: &AcceptedResolution,
) -> usize {
    let input_count = tx.inputs().len();
    let dep_count = resolution.deps.len();
    let header_count = tx.header_deps().len();

    let mut bytes = std::mem::size_of::<AcceptedResolution>()
        .saturating_add(tx_size)
        // `TransactionView` retains raw and witness hashes outside the packed
        // transaction backing bytes counted by `tx_size`.
        .saturating_add(64)
        .saturating_add(
            resolution
                .inputs
                .len()
                .saturating_mul(std::mem::size_of::<CellMeta>()),
        )
        .saturating_add(dep_count.saturating_mul(std::mem::size_of::<CompactDep>()));
    for cell in &resolution.inputs {
        bytes = bytes.saturating_add(cell_meta_payload_bytes(cell));
    }

    bytes
        .saturating_add(ACCEPTED_ENTRY_INDEX_BASE_CHARGE)
        .saturating_add(std::mem::size_of::<super::model::VerifiedScripts>())
        .saturating_add(input_count.saturating_mul(ACCEPTED_INPUT_INDEX_CHARGE))
        .saturating_add(dep_count.saturating_mul(ACCEPTED_DEP_INDEX_CHARGE))
        .saturating_add(header_count.saturating_mul(ACCEPTED_HEADER_INDEX_CHARGE))
}
