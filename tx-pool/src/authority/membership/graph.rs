//! Accepted transaction graph aggregates, ancestor traversals, public entry
//! snapshots, and deterministic leaf-first removal ordering.

use crate::{
    authority::{
        model::{Accepted, Entry, Error, hash_key},
        state::AuthorityState,
    },
    component::entry::TxEntrySnapshot,
    error::Reject,
    util::{FastHashMap, FastHashSet, fast_hash_map},
};
use ckb_types::{core::Capacity, packed::Byte32};
use std::{collections::BTreeSet, sync::Arc};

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

    pub(in crate::authority) fn checked_add(self, rhs: Self) -> Result<Self, Error> {
        Ok(Self {
            count: self.count.checked_add(rhs.count).ok_or_else(overflow)?,
            bytes: self.bytes.checked_add(rhs.bytes).ok_or_else(overflow)?,
            cycles: self.cycles.checked_add(rhs.cycles).ok_or_else(overflow)?,
            fee: self.fee.checked_add(rhs.fee).ok_or_else(overflow)?,
        })
    }

    pub(in crate::authority) fn checked_sub(self, rhs: Self) -> Result<Self, Error> {
        let underflow = || Error::Fault("aggregate underflow");
        Ok(Self {
            count: self.count.checked_sub(rhs.count).ok_or_else(underflow)?,
            bytes: self.bytes.checked_sub(rhs.bytes).ok_or_else(underflow)?,
            cycles: self.cycles.checked_sub(rhs.cycles).ok_or_else(underflow)?,
            fee: self.fee.checked_sub(rhs.fee).ok_or_else(underflow)?,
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
pub(in crate::authority) fn visit_ancestors(
    entries: &[&Entry],
    max_ancestors: usize,
    mut visit: impl FnMut(usize, &[usize], Aggregate) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut traversal = None;
    let mut ancestors = Vec::new();
    let mut stack = Vec::new();
    for (root, entry) in entries.iter().enumerate() {
        let hash = entry.transaction.hash_ref();
        let own = accepted(entry)?;
        if own.parents.is_empty() {
            if max_ancestors == 0 {
                return Err(Reject::ExceededMaximumAncestorsCount.into());
            }
            visit(root, std::slice::from_ref(&root), Aggregate::one(own))?;
            continue;
        }
        if own.parents.contains(hash) {
            return Err(causal_cycle(hash));
        }
        if max_ancestors == 0 {
            return Err(Reject::ExceededMaximumAncestorsCount.into());
        }
        let (positions, seen) = traversal.get_or_insert_with(|| {
            let positions: FastHashMap<_, _> = entries
                .iter()
                .enumerate()
                .map(|(index, entry)| (entry.transaction.hash_ref(), index))
                .collect();
            (positions, vec![usize::MAX; entries.len()])
        });
        seen[root] = root;
        ancestors.clear();
        ancestors.push(root);
        stack.extend(own.parents.iter());
        while let Some(parent) = stack.pop() {
            if parent == hash {
                return Err(causal_cycle(hash));
            }
            let index = positions.get(parent).copied();
            if index.is_some_and(|index| seen[index] == root) {
                continue;
            }
            if ancestors.len() >= max_ancestors {
                return Err(Reject::ExceededMaximumAncestorsCount.into());
            }
            let index = index.ok_or(Error::Stale)?;
            seen[index] = root;
            ancestors.push(index);
            stack.extend(accepted(entries[index])?.parents.iter());
        }
        let sum = ancestors
            .iter()
            .try_fold(Aggregate::default(), |sum, index| {
                sum.checked_add(Aggregate::one(accepted(entries[*index])?))
            })?;
        visit(root, &ancestors, sum)?;
    }
    Ok(())
}

/// Both neighborhoods, keyed for callers that look up members after evaluation.
#[expect(
    clippy::indexing_slicing,
    reason = "The visitor supplies ordinals from entries."
)]
pub(in crate::authority) fn aggregates<'a>(
    members: impl Iterator<Item = &'a Arc<Entry>>,
    max_ancestors: usize,
) -> Result<FastHashMap<[u8; 32], NeighborhoodTotals>, Error> {
    let entries: Vec<_> = members.map(Arc::as_ref).collect();
    let mut totals = vec![NeighborhoodTotals::default(); entries.len()];
    visit_ancestors(&entries, max_ancestors, |root, ancestors, sum| {
        totals[root].ancestors = sum;
        let own = Aggregate::one(accepted(entries[root])?);
        for &index in ancestors {
            totals[index].descendants = totals[index].descendants.checked_add(own)?;
        }
        Ok(())
    })?;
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
    parents_of: impl Fn(&[u8; 32]) -> Result<&'a BTreeSet<Byte32>, Error>,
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
        for parent in parents_of(&hash)? {
            stack.push(hash_key(parent));
        }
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
            if let Some(count) = counts.get_mut(&hash_key(parent)) {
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
        for parent in &accepted(entry)?.parents {
            let parent_key = hash_key(parent);
            if let Some(count) = counts.get_mut(&parent_key) {
                *count = count
                    .checked_sub(1)
                    .ok_or(Error::Fault("removal order count"))?;
                if *count == 0 {
                    leaves.insert(parent_key);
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
