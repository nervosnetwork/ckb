//! Conservative per-owner charge calculations and account routing.

use super::{Account, Amount, EDGE_BYTES, ENTRY_BYTES, PARENT_EDGE_BYTES};
use crate::authority::{
    model::{Entry, Error, OutPointKey, Phase},
    residency::{
        AcceptedResolution, accepted_transaction_charge_bytes, resolved_transaction_charge_bytes,
    },
};
use ckb_types::{core::TransactionView, packed::Byte32};
use std::collections::HashSet;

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
pub(in crate::authority) fn compute_resolved_amount(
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
pub(in crate::authority) fn compute_unresolved_amount(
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
pub(in crate::authority) fn compute_accepted_base_amount(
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
pub(in crate::authority) fn finish_accepted_amount(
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
pub(in crate::authority) fn adjust_parent_charge(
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

pub(in crate::authority) fn compute_owner_amount(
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
        Phase::Verify(resolved) => compute_resolved_amount(tx, &resolved.transaction),
        Phase::Waiting(keys) => compute_unresolved_amount(tx, keys.len()),
        Phase::Replaced(triggers) => compute_unresolved_amount(tx, triggers.keys().len()),
        Phase::Resolve => compute_unresolved_amount(tx, 0),
    }
}

/// One owner charges Accepted, Pipeline+History, or Pipeline plus its remote
/// and peer accounts. Bounded stack routing with zero allocation.
pub(in crate::authority) fn owner_accounts(entry: &Entry) -> [Option<(Account, Amount)>; 3] {
    let amount = entry.charge();
    let charge = |account| Some((account, amount));
    if let Some(peer) = entry.preaccepted_peer() {
        return [
            charge(Account::Pipeline),
            charge(Account::Remote),
            charge(Account::Peer(peer)),
        ];
    }
    match &entry.phase {
        Phase::Accepted(_) => [charge(Account::Accepted), None, None],
        Phase::Replaced(_) => [charge(Account::Pipeline), charge(Account::History), None],
        _ => [charge(Account::Pipeline), None, None],
    }
}
