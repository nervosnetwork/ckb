//! `AuthorityState`-backed ancestor lookups and deterministic leaf-first
//! removal ordering for membership transitions.

use crate::{
    core::{
        entry::{Entry, Error},
        graph::{accepted, walk_ancestor_keys},
        state::{AuthorityState, ReaderSet},
    },
    util::{FastHashMap, FastHashSet},
};
use std::{collections::BTreeSet, sync::Arc};

pub(super) fn state_ancestors(
    state: &AuthorityState,
    roots: impl IntoIterator<Item = [u8; 32]>,
    excluded: Option<&FastHashSet<[u8; 32]>>,
    limit: usize,
) -> Result<FastHashSet<[u8; 32]>, Error> {
    walk_ancestor_keys(roots, excluded, limit, |hash| {
        Ok(&state.accepted_owner(hash).ok_or(Error::Stale)?.parents)
    })
}

/// Descendant-before-parent topological order over a descendant-closed `removed`
/// set, returning borrowed owners directly using `state.children` counts and
/// breaking ties by smallest full hash so removal callbacks stay deterministic.
pub(in crate::policy) fn removal_order<'a>(
    state: &'a AuthorityState,
    removed: &FastHashSet<[u8; 32]>,
) -> Result<Vec<&'a Arc<Entry>>, Error> {
    if removed.len() <= 1 {
        return removed
            .iter()
            .map(|hash| state.owner(hash).ok_or(Error::Stale))
            .collect();
    }
    let mut counts: FastHashMap<[u8; 32], usize> = FastHashMap::default();
    let mut leaves = BTreeSet::new();
    for &hash in removed {
        let children = state.children.get(&hash);
        debug_assert!(
            children.is_none_or(|set| set.iter().all(|child| removed.contains(child))),
            "removal_order requires a descendant-closed set"
        );
        let count = children.map_or(0, ReaderSet::len);
        if count == 0 {
            leaves.insert(hash);
        } else {
            counts.insert(hash, count);
        }
    }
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
        order.push(entry);
    }
    if order.len() != removed.len() {
        return Err(Error::Fault("accepted parent cycle"));
    }
    Ok(order)
}
