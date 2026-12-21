//! Accepted transaction graph aggregates, ancestor traversals, public entry
//! snapshots, and deterministic leaf-first removal ordering.

use crate::{
    authority::{
        model::{Accepted, Entry, Error},
        state::AuthorityState,
    },
    component::entry::TxEntrySnapshot,
    error::Reject,
    util::{FastHashMap, FastHashSet, fast_hash_map},
};
use ckb_types::{core::Capacity, packed::Byte32};
use std::{collections::BTreeSet, ops::Deref, sync::Arc};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::authority) struct Aggregate {
    pub(in crate::authority) count: usize,
    pub(in crate::authority) bytes: usize,
    pub(in crate::authority) cycles: u64,
    pub(in crate::authority) fee: u128,
}

/// Both neighborhoods include the accepted owner itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::authority) struct NeighborhoodTotals {
    pub(in crate::authority) ancestors: Aggregate,
    pub(in crate::authority) descendants: Aggregate,
}

pub(super) fn overflow() -> Error {
    Reject::Full("accepted pool aggregate capacity overflow".into()).into()
}

pub(super) fn accepted(entry: &Entry) -> Result<&Accepted, Error> {
    entry.accepted().ok_or(Error::Stale)
}

pub(super) fn causal_cycle(hash: &Byte32) -> Error {
    Reject::Invalidated(format!(
        "candidate would create a causal cycle through {hash:?}"
    ))
    .into()
}

impl Aggregate {
    pub(in crate::authority) fn one(entry: &Accepted) -> Self {
        Self {
            count: 1,
            bytes: entry.size,
            cycles: entry.scripts.cycles(),
            fee: u128::from(entry.fee.as_u64()),
        }
    }

    pub(in crate::authority) fn checked_add(self, rhs: Self) -> Option<Self> {
        Some(Self {
            count: self.count.checked_add(rhs.count)?,
            bytes: self.bytes.checked_add(rhs.bytes)?,
            cycles: self.cycles.checked_add(rhs.cycles)?,
            fee: self.fee.checked_add(rhs.fee)?,
        })
    }

    pub(in crate::authority) fn checked_sub(self, rhs: Self) -> Option<Self> {
        Some(Self {
            count: self.count.checked_sub(rhs.count)?,
            bytes: self.bytes.checked_sub(rhs.bytes)?,
            cycles: self.cycles.checked_sub(rhs.cycles)?,
            fee: self.fee.checked_sub(rhs.fee)?,
        })
    }

    pub(in crate::authority) fn fee(self) -> Capacity {
        Capacity::shannons(self.fee.min(u128::from(u64::MAX)) as u64)
    }
}

/// Visit each owner with its distinct ancestors, including itself.
#[expect(
    clippy::indexing_slicing,
    reason = "Positions, traversal marks and totals use ordinals from the same entry slice."
)]
pub(in crate::authority) fn visit_ancestors<T: Deref<Target = Entry>>(
    entries: &[T],
    max_ancestors: usize,
    mut visit: impl FnMut(usize, &[usize], Aggregate) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut traversal = None;
    let mut ancestors = Vec::new();
    let mut stack: Vec<&[u8; 32]> = Vec::new();
    for (root, entry) in entries.iter().enumerate() {
        let entry: &Entry = entry;
        let hash = entry.hash_bytes();
        let own = accepted(entry)?;
        if own.parents.is_empty() {
            if max_ancestors == 0 {
                return Err(Reject::ExceededMaximumAncestorsCount.into());
            }
            visit(root, std::slice::from_ref(&root), Aggregate::one(own))?;
            continue;
        }
        if own.parents.contains(&hash) {
            return Err(causal_cycle(entry.transaction.hash_ref()));
        }
        if max_ancestors == 0 {
            return Err(Reject::ExceededMaximumAncestorsCount.into());
        }
        let (positions, seen) = traversal.get_or_insert_with(|| {
            let positions: FastHashMap<[u8; 32], usize> = entries
                .iter()
                .enumerate()
                .map(|(index, entry)| (entry.hash_bytes(), index))
                .collect();
            (positions, vec![usize::MAX; entries.len()])
        });
        seen[root] = root;
        ancestors.clear();
        ancestors.push(root);
        let mut sum = Aggregate::one(own);
        stack.extend(own.parents.iter());
        while let Some(parent) = stack.pop() {
            if *parent == hash {
                return Err(causal_cycle(entry.transaction.hash_ref()));
            }
            let index = positions.get(parent).copied();
            if index.is_some_and(|index| seen[index] == root) {
                continue;
            }
            if ancestors.len() >= max_ancestors {
                return Err(Reject::ExceededMaximumAncestorsCount.into());
            }
            let index = index.ok_or(Error::Stale)?;
            let parent_acc = accepted(&entries[index])?;
            sum = sum
                .checked_add(Aggregate::one(parent_acc))
                .ok_or_else(overflow)?;
            seen[index] = root;
            ancestors.push(index);
            stack.extend(parent_acc.parents.iter());
        }
        visit(root, &ancestors, sum)?;
    }
    Ok(())
}

/// Both neighborhoods aligned by ordinal with `entries`, avoiding a full-pool
/// hash map when callers iterate members in slice order.
#[expect(
    clippy::indexing_slicing,
    reason = "The visitor supplies ordinals from entries."
)]
pub(in crate::authority) fn aggregates_slice<T: Deref<Target = Entry>>(
    entries: &[T],
    max_ancestors: usize,
) -> Result<Vec<NeighborhoodTotals>, Error> {
    let mut totals = vec![NeighborhoodTotals::default(); entries.len()];
    visit_ancestors(entries, max_ancestors, |root, ancestors, sum| {
        totals[root].ancestors = sum;
        let own = Aggregate::one(accepted(&entries[root])?);
        for &index in ancestors {
            totals[index].descendants = totals[index]
                .descendants
                .checked_add(own)
                .ok_or_else(overflow)?;
        }
        Ok(())
    })?;
    Ok(totals)
}

/// Both neighborhoods, keyed for callers that look up members after evaluation.
pub(in crate::authority) fn aggregates<'a>(
    members: impl Iterator<Item = &'a Arc<Entry>>,
    max_ancestors: usize,
) -> Result<FastHashMap<[u8; 32], NeighborhoodTotals>, Error> {
    let entries: Vec<&Entry> = members.map(Arc::as_ref).collect();
    let totals = aggregates_slice(&entries, max_ancestors)?;
    Ok(entries
        .into_iter()
        .map(Entry::hash_bytes)
        .zip(totals)
        .collect())
}

pub(in crate::authority) fn entry_snapshot(
    entry: &Entry,
    totals: NeighborhoodTotals,
) -> Result<TxEntrySnapshot, Error> {
    let accepted = accepted(entry)?;
    let NeighborhoodTotals {
        ancestors,
        descendants,
    } = totals;
    let ancestors_fee = u64::try_from(ancestors.fee)
        .map(Capacity::shannons)
        .map_err(|_| overflow())?;
    Ok(TxEntrySnapshot {
        transaction: entry.transaction.as_ref().clone(),
        cycles: accepted.scripts.cycles(),
        size: accepted.size,
        fee: accepted.fee,
        ancestors_size: ancestors.bytes,
        ancestors_fee,
        ancestors_cycles: ancestors.cycles,
        ancestors_count: ancestors.count,
        descendants_fee: descendants.fee(),
        descendants_size: descendants.bytes,
        descendants_cycles: descendants.cycles,
        descendants_count: descendants.count,
        timestamp: accepted.timestamp,
    })
}

pub(super) fn walk_ancestor_keys<'a>(
    roots: impl IntoIterator<Item = [u8; 32]>,
    excluded: Option<&FastHashSet<[u8; 32]>>,
    limit: usize,
    parents_of: impl Fn(&[u8; 32]) -> Result<&'a BTreeSet<[u8; 32]>, Error>,
) -> Result<FastHashSet<[u8; 32]>, Error> {
    let mut result = FastHashSet::default();
    let mut stack: Vec<[u8; 32]> = roots.into_iter().collect();
    while let Some(hash) = stack.pop() {
        if excluded.is_some_and(|ex| ex.contains(&hash)) || !result.insert(hash) {
            continue;
        }
        if result.len() > limit {
            return Err(Reject::ExceededMaximumAncestorsCount.into());
        }
        stack.extend(parents_of(&hash)?.iter().copied());
    }
    Ok(result)
}

pub(super) fn state_ancestors(
    state: &AuthorityState,
    roots: impl IntoIterator<Item = [u8; 32]>,
    excluded: Option<&FastHashSet<[u8; 32]>>,
    limit: usize,
) -> Result<FastHashSet<[u8; 32]>, Error> {
    walk_ancestor_keys(roots, excluded, limit, |hash| {
        Ok(&accepted(state.owner(hash).ok_or(Error::Stale)?)?.parents)
    })
}

/// Descendant-before-parent topological order over `removed`, breaking ties by
/// smallest full hash so removal callbacks remain deterministic.
pub(in crate::authority) fn removal_order(
    state: &AuthorityState,
    removed: &FastHashSet<[u8; 32]>,
) -> Result<Vec<[u8; 32]>, Error> {
    if removed.len() <= 1 {
        return Ok(removed.iter().copied().collect());
    }
    let mut counts: FastHashMap<[u8; 32], usize> = fast_hash_map(removed.len());
    for hash in removed {
        counts.insert(*hash, 0);
    }
    for hash in removed {
        let entry = state.owner(hash).ok_or(Error::Stale)?;
        for parent in &accepted(entry)?.parents {
            if let Some(count) = counts.get_mut(parent) {
                *count = count
                    .checked_add(1)
                    .ok_or(Error::Fault("removal order count"))?;
            }
        }
    }
    let mut leaves: BTreeSet<[u8; 32]> = counts
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(hash, _)| *hash)
        .collect();
    let mut order = Vec::with_capacity(removed.len());
    while let Some(hash) = leaves.pop_first() {
        let entry = state.owner(&hash).ok_or(Error::Stale)?;
        for &parent in &accepted(entry)?.parents {
            if let Some(count) = counts.get_mut(&parent) {
                *count = count
                    .checked_sub(1)
                    .ok_or(Error::Fault("removal order count"))?;
                if *count == 0 {
                    leaves.insert(parent);
                }
            }
        }
        order.push(hash);
    }
    if order.len() != removed.len() {
        return Err(Error::Fault("accepted parent cycle"));
    }
    Ok(order)
}
