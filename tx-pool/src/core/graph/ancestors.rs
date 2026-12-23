//! Accepted transaction ancestor traversals, neighborhood aggregates, and
//! public entry snapshots over immutable owner slices.

use super::super::entry::{Accepted, Aggregate, Entry, Error, NeighborhoodTotals};
use crate::{
    component::entry::TxEntrySnapshot,
    error::Reject,
    util::{FastHashMap, FastHashSet},
};
use ckb_types::{core::Capacity, packed::Byte32};
use std::{collections::BTreeSet, ops::Deref, sync::Arc};

pub(crate) fn overflow() -> Error {
    Reject::Full("accepted pool aggregate capacity overflow".into()).into()
}

pub(crate) fn accepted(entry: &Entry) -> Result<&Accepted, Error> {
    entry.accepted().ok_or(Error::Stale)
}

pub(crate) fn causal_cycle(hash: &Byte32) -> Error {
    Reject::Invalidated(format!(
        "candidate would create a causal cycle through {hash:?}"
    ))
    .into()
}

/// Visit each owner with its distinct ancestors, including itself.
pub(in crate::core) fn visit_ancestors<T: Deref<Target = Entry>>(
    entries: &[T],
    max_ancestors: usize,
    mut visit: impl FnMut(usize, &Entry, &Accepted, &[usize], Aggregate) -> Result<(), Error>,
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
            visit(
                root,
                entry,
                own,
                std::slice::from_ref(&root),
                Aggregate::one(own),
            )?;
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
        *seen
            .get_mut(root)
            .ok_or(Error::Fault("ancestor traversal ordinal"))? = root;
        ancestors.clear();
        ancestors.push(root);
        let mut sum = Aggregate::one(own);
        stack.extend(own.parents.iter());
        while let Some(parent) = stack.pop() {
            if *parent == hash {
                return Err(causal_cycle(entry.transaction.hash_ref()));
            }
            let index = positions.get(parent).copied();
            if index.is_some_and(|index| seen.get(index) == Some(&root)) {
                continue;
            }
            if ancestors.len() >= max_ancestors {
                return Err(Reject::ExceededMaximumAncestorsCount.into());
            }
            let index = index.ok_or(Error::Stale)?;
            let parent_acc = accepted(entries.get(index).ok_or(Error::Stale)?)?;
            sum = sum
                .checked_add(Aggregate::one(parent_acc))
                .ok_or_else(overflow)?;
            *seen
                .get_mut(index)
                .ok_or(Error::Fault("ancestor traversal ordinal"))? = root;
            ancestors.push(index);
            stack.extend(parent_acc.parents.iter());
        }
        visit(root, entry, own, &ancestors, sum)?;
    }
    Ok(())
}

/// Both neighborhoods aligned by ordinal with `entries`, avoiding a full-pool
/// hash map when callers iterate members in slice order.
pub(crate) fn aggregates_slice<T: Deref<Target = Entry>>(
    entries: &[T],
    max_ancestors: usize,
) -> Result<Vec<NeighborhoodTotals>, Error> {
    let mut totals = vec![NeighborhoodTotals::default(); entries.len()];
    visit_ancestors(entries, max_ancestors, |root, _, own, ancestors, sum| {
        totals.get_mut(root).ok_or(Error::Stale)?.ancestors = sum;
        let own_agg = Aggregate::one(own);
        for &index in ancestors {
            let cell = totals.get_mut(index).ok_or(Error::Stale)?;
            cell.descendants = cell.descendants.checked_add(own_agg).ok_or_else(overflow)?;
        }
        Ok(())
    })?;
    Ok(totals)
}

/// Both neighborhoods, keyed for callers that look up members after evaluation.
pub(crate) fn aggregates<'a>(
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

pub(crate) fn entry_snapshot(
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

pub(crate) fn walk_ancestor_keys<'a>(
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
