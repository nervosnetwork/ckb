//! Conservative per-owner resource amounts and charge calculations.

use super::{
    AcceptedResolution, Error, OutPointKey, Phase,
    resolution::{accepted_transaction_charge_bytes, resolved_transaction_charge_bytes},
};
use ckb_types::{core::TransactionView, packed::Byte32};
use std::collections::HashSet;

/// Conservative per-index-slot footprint used to size edge budgets and
/// per-owner preaccepted/parent-link charges.
pub(in crate::core) const INDEX_SLOT_BYTES: usize = 160;
pub(in crate::core) const PIPELINE_ITEM_BASE_BYTES: usize = 768;
pub(in crate::core) const ENTRY_BYTES: usize = PIPELINE_ITEM_BASE_BYTES + INDEX_SLOT_BYTES * 5;
pub(in crate::core) const EDGE_BYTES: usize = INDEX_SLOT_BYTES * 7;
pub(in crate::core) const PARENT_EDGE_BYTES: usize = INDEX_SLOT_BYTES;

/// Multi-dimensional resource footprint for one owner or account ledger.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Amount {
    pub(crate) items: usize,
    pub(crate) bytes: usize,
    pub(crate) edges: usize,
    pub(crate) serialized: usize,
    pub(crate) cycles: u64,
}

impl Amount {
    pub(crate) fn checked_add(self, rhs: Self) -> Option<Self> {
        Some(Self {
            items: self.items.checked_add(rhs.items)?,
            bytes: self.bytes.checked_add(rhs.bytes)?,
            edges: self.edges.checked_add(rhs.edges)?,
            serialized: self.serialized.checked_add(rhs.serialized)?,
            cycles: self.cycles.checked_add(rhs.cycles)?,
        })
    }

    pub(crate) fn checked_sub(self, rhs: Self) -> Option<Self> {
        Some(Self {
            items: self.items.checked_sub(rhs.items)?,
            bytes: self.bytes.checked_sub(rhs.bytes)?,
            edges: self.edges.checked_sub(rhs.edges)?,
            serialized: self.serialized.checked_sub(rhs.serialized)?,
            cycles: self.cycles.checked_sub(rhs.cycles)?,
        })
    }

    pub(crate) fn positive_difference(self, rhs: Self) -> Self {
        Self {
            items: self.items.saturating_sub(rhs.items),
            bytes: self.bytes.saturating_sub(rhs.bytes),
            edges: self.edges.saturating_sub(rhs.edges),
            serialized: self.serialized.saturating_sub(rhs.serialized),
            cycles: self.cycles.saturating_sub(rhs.cycles),
        }
    }

    pub(crate) fn fits(self, limit: Self) -> bool {
        self.items <= limit.items
            && self.bytes <= limit.bytes
            && self.edges <= limit.edges
            && self.serialized <= limit.serialized
            && self.cycles <= limit.cycles
    }

    pub(in crate::core) fn retention_share(
        self,
        numerator: usize,
        denominator: usize,
    ) -> Option<Self> {
        // Subquotas partition retained resources; serialized bytes and cycles
        // keep the whole-pool ceilings rather than becoming peer admission policy.
        Some(Self {
            items: self
                .items
                .checked_mul(numerator)?
                .checked_div(denominator)?,
            bytes: self
                .bytes
                .checked_mul(numerator)?
                .checked_div(denominator)?,
            edges: self
                .edges
                .checked_mul(numerator)?
                .checked_div(denominator)?,
            serialized: self.serialized,
            cycles: self.cycles,
        })
    }
}

/// Count unique items without heap allocation when the set fits in `STACK` slots.
fn count_unique<const STACK: usize, T: Eq + std::hash::Hash>(
    iter: impl Iterator<Item = T>,
) -> usize {
    let mut small: [Option<T>; STACK] = std::array::from_fn(|_| None);
    let mut len = 0usize;
    let mut spilled: Option<HashSet<T>> = None;
    for item in iter {
        if let Some(set) = &mut spilled {
            set.insert(item);
            continue;
        }
        if small.get(..len).is_some_and(|slice| {
            slice
                .iter()
                .any(|existing| existing.as_ref() == Some(&item))
        }) {
            continue;
        }
        if let Some(slot) = small.get_mut(len) {
            *slot = Some(item);
            len = len.saturating_add(1);
        } else {
            let mut set = HashSet::with_capacity(STACK.saturating_mul(2));
            for existing in small.iter_mut().filter_map(Option::take) {
                set.insert(existing);
            }
            set.insert(item);
            spilled = Some(set);
        }
    }
    spilled.map_or(len, |set| set.len())
}

fn raw_transaction_edges(tx: &TransactionView) -> Result<usize, Error> {
    tx.inputs()
        .len()
        .checked_add(tx.cell_deps().len())
        .and_then(|n| n.checked_add(tx.header_deps().len()))
        .ok_or(Error::Full("transaction edge arithmetic".into()))
}

fn finish_preaccepted_amount(base_bytes: usize, edges: usize) -> Result<Amount, Error> {
    let bytes = base_bytes
        .checked_add(
            edges
                .checked_mul(EDGE_BYTES)
                .ok_or(Error::Full("edge byte arithmetic".into()))?,
        )
        .ok_or(Error::Full("owner byte arithmetic".into()))?;
    Ok(Amount {
        items: 1,
        bytes,
        edges,
        serialized: 0,
        cycles: 0,
    })
}

/// Charge for a resolved `Phase::Verify` owner without allocating a temporary `Entry`.
pub(in crate::core) fn compute_resolved_amount(
    tx: &TransactionView,
    rtx: &ckb_types::core::cell::ResolvedTransaction,
) -> Result<Amount, Error> {
    let raw_edges = raw_transaction_edges(tx)?;
    let unique_cells = count_unique::<16, OutPointKey>(
        rtx.resolved_inputs
            .iter()
            .chain(&rtx.resolved_cell_deps)
            .chain(&rtx.resolved_dep_groups)
            .map(|cell| OutPointKey::from_out_point(&cell.out_point)),
    );
    let unique_headers = count_unique::<8, Byte32>(tx.header_deps_iter());
    let edges = unique_cells
        .checked_add(unique_headers)
        .ok_or(Error::Full("resolved edge arithmetic".into()))?
        .max(raw_edges);
    let base_bytes = resolved_transaction_charge_bytes(tx.data().total_size(), rtx)
        .checked_add(ENTRY_BYTES)
        .ok_or(Error::Full("resolved byte arithmetic".into()))?;
    finish_preaccepted_amount(base_bytes, edges)
}

/// Charge for an unresolved preaccepted owner (`Resolve`, `Waiting`, or
/// `Replaced`) without allocating a temporary `Entry`.
pub(crate) fn compute_unresolved_amount(
    tx: &TransactionView,
    wait_keys: usize,
) -> Result<Amount, Error> {
    let edges = raw_transaction_edges(tx)?.max(wait_keys);
    let base_bytes = tx
        .data()
        .total_size()
        .checked_add(ENTRY_BYTES)
        .ok_or(Error::Full("transaction byte arithmetic".into()))?;
    finish_preaccepted_amount(base_bytes, edges)
}

/// Base resident charge for an accepted owner with 0 parents, computed off-lock
/// so `commit_admission` only adds `parents.len()` inside `state.write()`.
pub(crate) fn compute_accepted_base_amount(
    tx: &TransactionView,
    resolution: &AcceptedResolution,
    size: usize,
    cycles: u64,
) -> Result<Amount, Error> {
    let unique_cells = count_unique::<16, OutPointKey>(
        resolution
            .inputs
            .iter()
            .map(|cell| OutPointKey::from_out_point(&cell.out_point))
            .chain(resolution.dep_keys()),
    );
    let unique_headers = count_unique::<8, Byte32>(tx.header_deps_iter());
    let edges = unique_cells
        .checked_add(unique_headers)
        .ok_or(Error::Full("accepted edge arithmetic".into()))?;
    let bytes = accepted_transaction_charge_bytes(tx.data().total_size(), tx, resolution);
    Ok(Amount {
        items: 1,
        bytes,
        edges,
        serialized: size,
        cycles,
    })
}

/// Complete an accepted owner's resident charge from its precomputed base
/// charge and final parent count in O(1).
pub(in crate::core) fn finish_accepted_amount(
    base: Amount,
    parent_count: usize,
) -> Result<Amount, Error> {
    let edges = base
        .edges
        .checked_add(parent_count)
        .ok_or(Error::Full("accepted edge arithmetic".into()))?;
    let bytes = base
        .bytes
        .checked_add(
            parent_count
                .checked_mul(PARENT_EDGE_BYTES)
                .ok_or(Error::Full("parent byte arithmetic".into()))?,
        )
        .ok_or(Error::Full("accepted byte arithmetic".into()))?;
    Ok(Amount {
        edges,
        bytes,
        ..base
    })
}

/// Adjust an accepted owner's resident charge in O(1) when only its live pool
/// parent set changes (`old_parents` -> `new_parents`).
pub(in crate::core) fn adjust_parent_charge(
    charge: Amount,
    old_parents: usize,
    new_parents: usize,
) -> Result<Amount, Error> {
    let old_parent_bytes = old_parents
        .checked_mul(PARENT_EDGE_BYTES)
        .ok_or(Error::Full("parent byte arithmetic".into()))?;
    let new_parent_bytes = new_parents
        .checked_mul(PARENT_EDGE_BYTES)
        .ok_or(Error::Full("parent byte arithmetic".into()))?;
    let edges = charge
        .edges
        .checked_sub(old_parents)
        .ok_or(Error::Fault("parent edge arithmetic"))?
        .checked_add(new_parents)
        .ok_or(Error::Full("accepted edge arithmetic".into()))?;
    let bytes = charge
        .bytes
        .checked_sub(old_parent_bytes)
        .ok_or(Error::Fault("parent byte arithmetic"))?
        .checked_add(new_parent_bytes)
        .ok_or(Error::Full("accepted byte arithmetic".into()))?;
    Ok(Amount {
        edges,
        bytes,
        ..charge
    })
}

pub(in crate::core) fn compute_owner_amount(
    tx: &TransactionView,
    phase: &Phase,
) -> Result<Amount, Error> {
    match phase {
        Phase::Accepted(accepted) => {
            let base = compute_accepted_base_amount(
                tx,
                &accepted.resolution,
                accepted.size,
                accepted.scripts.cycles(),
            )?;
            finish_accepted_amount(base, accepted.parents.len())
        }
        Phase::Verify(resolved) => Ok(resolved.charge()),
        Phase::Waiting(keys) => compute_unresolved_amount(tx, keys.len()),
        Phase::Replaced(triggers) => compute_unresolved_amount(tx, triggers.keys().len()),
        Phase::Resolve => compute_unresolved_amount(tx, 0),
    }
}
