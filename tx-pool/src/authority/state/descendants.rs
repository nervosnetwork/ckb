//! Accepted transaction graph traversal and O(1)-read descendant
//! closure aggregate maintenance for [`AuthorityState`].

use super::{AuthorityState, OwnerEdit, ReaderSet};
use crate::authority::{
    membership::{Aggregate, NeighborhoodTotals},
    model::{Accepted, Entry, Error},
};
#[cfg(test)]
use crate::util::FastHashMap;
#[cfg(test)]
use crate::util::fast_hash_map;
use crate::util::{FastHashSet, fast_hash_set};
use std::collections::hash_map::Entry as MapEntry;

pub(super) enum DescendantsUpdate {
    /// Simple single-owner acceptance reusing the strict live ancestors
    /// already discovered during admission evaluation.
    PrecomputedAdd {
        own: Aggregate,
        ancestors: FastHashSet<[u8; 32]>,
    },
    Recompute {
        added: Vec<[u8; 32]>,
        recompute: FastHashSet<[u8; 32]>,
    },
}

/// Unified pre-commit graph impact returned by [`AuthorityState::prepare_descendants_update`]:
/// carries both the post-edit descendant update and whether surviving members'
/// ancestor scores in `unproposed_ranks` are invalidated by the batch.
pub(super) struct PreparedGraphUpdate {
    pub(super) descendants: Option<DescendantsUpdate>,
    pub(super) invalidates_ranks: bool,
}

struct SurvivingRecompute {
    recompute: FastHashSet<[u8; 32]>,
    weight_changed: Vec<([u8; 32], Aggregate, Aggregate)>,
}

impl AuthorityState {
    fn accepted_children(&self, hash: &[u8; 32]) -> Result<Option<&ReaderSet>, Error> {
        if self
            .owners
            .get(hash)
            .is_none_or(|entry| entry.accepted().is_none())
        {
            return Err(Error::Fault("accepted descendant projection"));
        }
        Ok(self.children.get(hash))
    }

    /// Core DFS over accepted descendants of `roots` (excluding `excluded`) up
    /// to `limit` nodes. Returns `Ok(None)` if the closure exceeds `limit`, or
    /// `Ok(Some(visited))` owning the deduplicated closure set directly.
    fn collect_descendants(
        &self,
        roots: impl IntoIterator<Item = [u8; 32]>,
        excluded: Option<&FastHashSet<[u8; 32]>>,
        limit: usize,
        mut on_visit: impl FnMut([u8; 32]),
    ) -> Result<Option<FastHashSet<[u8; 32]>>, Error> {
        let mut seen = FastHashSet::default();
        let mut stack = Vec::new();
        for root in roots {
            if !excluded.is_some_and(|ex| ex.contains(&root)) && seen.insert(root) {
                if seen.len() > limit {
                    return Ok(None);
                }
                stack.push(root);
            }
        }
        while let Some(hash) = stack.pop() {
            let children = self.accepted_children(&hash)?;
            on_visit(hash);
            if let Some(children) = children {
                for &child in children.iter() {
                    if !excluded.is_some_and(|ex| ex.contains(&child)) && seen.insert(child) {
                        if seen.len() > limit {
                            return Ok(None);
                        }
                        stack.push(child);
                    }
                }
            }
        }
        Ok(Some(seen))
    }

    /// Bounded descendant closure of `root`, excluding `excluded`, in DFS visit order.
    pub(in crate::authority) fn descendants_bounded(
        &self,
        root: &[u8; 32],
        excluded: &FastHashSet<[u8; 32]>,
        limit: usize,
    ) -> Result<Option<Vec<[u8; 32]>>, Error> {
        let mut order = Vec::new();
        Ok(self
            .collect_descendants([*root], Some(excluded), limit, |h| order.push(h))?
            .map(|_| order))
    }

    /// Unbounded descendant closure of `root`, excluding `excluded`.
    pub(in crate::authority) fn descendants_unbounded(
        &self,
        root: &[u8; 32],
        excluded: Option<&FastHashSet<[u8; 32]>>,
    ) -> Result<FastHashSet<[u8; 32]>, Error> {
        self.descendants_of_roots([*root], excluded, usize::MAX)?
            .ok_or(Error::Fault("unbounded descendants"))
    }

    /// Return the exact live descendant closure aggregate (including `hash`
    /// itself) for a validated accepted owner in O(1), without re-probing `owners`.
    pub(in crate::authority) fn descendant_aggregate_for(
        &self,
        hash: &[u8; 32],
        value: &Accepted,
    ) -> Aggregate {
        self.descendants
            .get(hash)
            .copied()
            .unwrap_or_else(|| Aggregate::one(value))
    }

    /// Return the exact live descendant closure aggregate (including `hash`
    /// itself) for an accepted owner in O(1).
    pub(in crate::authority) fn descendant_aggregate(
        &self,
        hash: &[u8; 32],
    ) -> Result<Aggregate, Error> {
        if let Some(&aggregate) = self.descendants.get(hash) {
            return Ok(aggregate);
        }
        let entry = self.owners.get(hash).ok_or(Error::Stale)?;
        Ok(Aggregate::one(entry.accepted().ok_or(Error::Stale)?))
    }

    /// Collect all strict live ancestors of an accepted owner (`|anc| <= max_ancestors_count`)
    /// into caller-owned scratch buffers to avoid per-node heap allocations.
    pub(in crate::authority) fn strict_ancestors_into(
        &self,
        hash: &[u8; 32],
        ancestors: &mut FastHashSet<[u8; 32]>,
        stack: &mut Vec<[u8; 32]>,
    ) {
        #[cfg(test)]
        self.strict_ancestor_walks
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        ancestors.clear();
        stack.clear();
        let Some(accepted) = self.owners.get(hash).and_then(|e| e.accepted()) else {
            return;
        };
        if accepted.parents.is_empty() {
            return;
        }
        stack.extend(accepted.parents.iter().copied());
        while let Some(parent) = stack.pop() {
            if parent == *hash {
                continue;
            }
            if let Some(parent_accepted) = self.owners.get(&parent).and_then(|e| e.accepted())
                && ancestors.insert(parent)
            {
                stack.extend(parent_accepted.parents.iter().copied());
            }
        }
    }

    /// Collect all strict live ancestors of an accepted owner (`|anc| <= max_ancestors_count`).
    pub(in crate::authority) fn strict_ancestors(&self, hash: &[u8; 32]) -> FastHashSet<[u8; 32]> {
        let mut ancestors = FastHashSet::default();
        let mut stack = Vec::new();
        self.strict_ancestors_into(hash, &mut ancestors, &mut stack);
        ancestors
    }

    /// Count strict accepted descendants of a validated accepted owner in O(1).
    pub(in crate::authority) fn descendant_count_for(&self, root: &[u8; 32]) -> usize {
        self.descendants
            .get(root)
            .map_or(0, |aggregate| aggregate.count.saturating_sub(1))
    }

    /// Bounded descendant closure of multiple `roots`, excluding `excluded`.
    pub(in crate::authority) fn descendants_of_roots(
        &self,
        roots: impl IntoIterator<Item = [u8; 32]>,
        excluded: Option<&FastHashSet<[u8; 32]>>,
        limit: usize,
    ) -> Result<Option<FastHashSet<[u8; 32]>>, Error> {
        self.collect_descendants(roots, excluded, limit, |_| {})
    }

    /// Every strict ancestor is a key in `descendants`. A current rank
    /// index also bounds ancestry for all accepted owners, including Proposed.
    /// If neither proves the limit, the caller must check the affected graph.
    pub(in crate::authority) fn certifies_ancestor_limit(&self, limit: usize) -> bool {
        self.descendants.len() < limit
            || self
                .unproposed_ranks
                .is_current(self.rank_generation, limit)
    }

    fn ancestor_sum_with_scratch(
        &self,
        hash: &[u8; 32],
        entry: &Entry,
        limit: usize,
        seen: &mut FastHashSet<[u8; 32]>,
        stack: &mut Vec<[u8; 32]>,
    ) -> Result<Aggregate, Error> {
        #[cfg(test)]
        self.ancestor_sum_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let own = entry.accepted().ok_or(Error::Stale)?;
        if own.parents.is_empty() {
            if limit == 0 {
                return Err(crate::error::Reject::ExceededMaximumAncestorsCount.into());
            }
            return Ok(Aggregate::one(own));
        }
        if let Some(sum) = self
            .unproposed_ranks
            .ancestors(self.rank_generation, limit, hash)
        {
            return Ok(sum);
        }
        if limit == 0 {
            return Err(crate::error::Reject::ExceededMaximumAncestorsCount.into());
        }
        seen.clear();
        stack.clear();
        seen.insert(*hash);
        let mut sum = Aggregate::one(own);
        stack.extend(own.parents.iter().copied());
        while let Some(parent) = stack.pop() {
            if parent == *hash {
                return Err(crate::error::Reject::Invalidated(format!(
                    "accepted causal cycle through {:?}",
                    entry.transaction.hash_ref()
                ))
                .into());
            }
            if !seen.insert(parent) {
                continue;
            }
            if seen.len() > limit {
                return Err(crate::error::Reject::ExceededMaximumAncestorsCount.into());
            }
            let value = self
                .owners
                .get(&parent)
                .and_then(|e| e.accepted())
                .ok_or(Error::Stale)?;
            sum = sum
                .checked_add(Aggregate::one(value))
                .ok_or_else(|| Error::Full("membership aggregate arithmetic".into()))?;
            stack.extend(value.parents.iter().copied());
        }
        Ok(sum)
    }

    /// Inclusive ancestor aggregate for one accepted owner, reusing the warm
    /// pending-rank index when current and within `limit`.
    pub(in crate::authority) fn ancestor_sum(
        &self,
        owner: &Entry,
        limit: usize,
    ) -> Result<Aggregate, Error> {
        let hash = owner.hash_bytes();
        let mut seen = FastHashSet::default();
        let mut stack = Vec::new();
        self.ancestor_sum_with_scratch(&hash, owner, limit, &mut seen, &mut stack)
    }

    /// Neighborhood totals for one already-resolved accepted owner, reusing
    /// caller-owned ancestor traversal buffers with zero map lookups.
    pub(in crate::authority) fn live_total_with_scratch(
        &self,
        hash: &[u8; 32],
        entry: &Entry,
        max_ancestors: usize,
        seen: &mut FastHashSet<[u8; 32]>,
        stack: &mut Vec<[u8; 32]>,
    ) -> Result<NeighborhoodTotals, Error> {
        let value = entry.accepted().ok_or(Error::Stale)?;
        let ancestors = self.ancestor_sum_with_scratch(hash, entry, max_ancestors, seen, stack)?;
        let descendants = self.descendant_aggregate_for(hash, value);
        Ok(NeighborhoodTotals {
            ancestors,
            descendants,
        })
    }

    /// Totals for selected owners in the current accepted graph. Reuse the
    /// descendant index and share traversal storage across ancestor walks.
    #[cfg(test)]
    pub(in crate::authority) fn live_totals(
        &self,
        hashes: &[[u8; 32]],
        max_ancestors: usize,
    ) -> Result<FastHashMap<[u8; 32], NeighborhoodTotals>, Error> {
        let mut totals = fast_hash_map(hashes.len());
        let mut seen = FastHashSet::default();
        let mut stack = Vec::new();
        for hash in hashes {
            let entry = self
                .owners
                .get(hash)
                .ok_or(Error::Fault("live total owner"))?;
            totals.insert(
                *hash,
                self.live_total_with_scratch(hash, entry, max_ancestors, &mut seen, &mut stack)?,
            );
        }
        Ok(totals)
    }

    fn subtract_descendant(&mut self, ancestor: &[u8; 32], own: Aggregate) -> Result<(), Error> {
        let MapEntry::Occupied(mut slot) = self.descendants.entry(*ancestor) else {
            return Err(Error::Fault("missing descendant aggregate"));
        };
        let next = slot
            .get()
            .checked_sub(own)
            .ok_or(Error::Fault("aggregate underflow"))?;
        if next.count <= 1 {
            slot.remove();
        } else {
            *slot.get_mut() = next;
        }
        Ok(())
    }

    fn add_descendant(&mut self, ancestor: [u8; 32], own: Aggregate) -> Result<(), Error> {
        match self.descendants.entry(ancestor) {
            MapEntry::Occupied(mut slot) => {
                *slot.get_mut() = slot
                    .get()
                    .checked_add(own)
                    .ok_or(Error::Fault("descendant aggregate overflow"))?;
            }
            MapEntry::Vacant(slot) => {
                let base = Aggregate::one(
                    self.owners
                        .get(&ancestor)
                        .and_then(|e| e.accepted())
                        .ok_or(Error::Fault("descendant ancestor owner"))?,
                );
                slot.insert(
                    base.checked_add(own)
                        .ok_or(Error::Fault("descendant aggregate overflow"))?,
                );
            }
        }
        Ok(())
    }

    pub(super) fn prepare_descendants_update(
        &mut self,
        edit_slice: &[OwnerEdit],
        mut precomputed_ancestors: Option<([u8; 32], FastHashSet<[u8; 32]>)>,
    ) -> Result<PreparedGraphUpdate, Error> {
        if let [edit] = edit_slice
            && let Some(plan) =
                self.prepare_single_descendants_update(edit, &mut precomputed_ancestors)?
        {
            return Ok(plan);
        }
        self.prepare_batch_descendants_update(edit_slice, precomputed_ancestors)
    }

    fn prepare_single_descendants_update(
        &mut self,
        edit: &OwnerEdit,
        precomputed_ancestors: &mut Option<([u8; 32], FastHashSet<[u8; 32]>)>,
    ) -> Result<Option<PreparedGraphUpdate>, Error> {
        if edit.is_noop() {
            return Ok(Some(PreparedGraphUpdate {
                descendants: None,
                invalidates_ranks: false,
            }));
        }
        match (edit.before_accepted(), edit.after_accepted()) {
            (None, None) => Ok(Some(PreparedGraphUpdate {
                descendants: None,
                invalidates_ranks: false,
            })),
            (None, Some(after)) => {
                let has_child = !self.children.is_empty() && self.children.contains_key(&edit.hash);
                if after.parents.is_empty() {
                    return Ok(Some(PreparedGraphUpdate {
                        descendants: None,
                        invalidates_ranks: has_child,
                    }));
                }
                let invalidates_ranks = edit.ancestors.is_none() || has_child;
                if let Some((_, ancestors)) =
                    precomputed_ancestors.take_if(|(hash, _)| *hash == edit.hash)
                {
                    debug_assert!(
                        !ancestors.is_empty() && !ancestors.contains(&edit.hash),
                        "precomputed admission ancestors must be non-empty strict ancestors"
                    );
                    return Ok(Some(PreparedGraphUpdate {
                        descendants: Some(DescendantsUpdate::PrecomputedAdd {
                            own: Aggregate::one(after),
                            ancestors,
                        }),
                        invalidates_ranks,
                    }));
                }
                Ok(Some(PreparedGraphUpdate {
                    descendants: Some(DescendantsUpdate::Recompute {
                        added: vec![edit.hash],
                        recompute: FastHashSet::default(),
                    }),
                    invalidates_ranks,
                }))
            }
            (Some(before), None) if !self.children.contains_key(&edit.hash) => {
                if !before.parents.is_empty() {
                    let own = Aggregate::one(before);
                    for anc in self.strict_ancestors(&edit.hash) {
                        self.subtract_descendant(&anc, own)?;
                    }
                }
                Ok(Some(PreparedGraphUpdate {
                    descendants: None,
                    invalidates_ranks: false,
                }))
            }
            _ => Ok(None),
        }
    }

    /// Verify every owner in `removed` is currently accepted and report whether
    /// `removed` is ancestor-closed (no removed owner has a parent outside
    /// `removed`). By DAG induction, an ancestor-closed removal has no
    /// surviving ancestors, so its descendant index entries can be dropped
    /// directly without ancestor walks.
    fn removed_is_ancestor_closed(&self, removed: &FastHashSet<[u8; 32]>) -> Result<bool, Error> {
        let mut closed = true;
        for hash in removed {
            let old_acc = self
                .owners
                .get(hash)
                .and_then(|e| e.accepted())
                .ok_or(Error::Fault("descendant old owner"))?;
            if closed
                && !old_acc.parents.is_empty()
                && old_acc.parents.iter().any(|p| !removed.contains(p))
            {
                closed = false;
            }
        }
        Ok(closed)
    }

    fn collect_surviving_recompute_roots(
        &self,
        surviving_edits: &[([u8; 32], &Accepted, &Accepted)],
        removed_accepted: &FastHashSet<[u8; 32]>,
        removed_ancestor_closed: bool,
    ) -> Result<SurvivingRecompute, Error> {
        let mut dirty_parent_roots = Vec::new();
        let mut weight_changed = Vec::new();
        let mut anc_scratch = FastHashSet::default();
        let mut stack_scratch = Vec::new();
        for &(hash, old, new) in surviving_edits {
            let old_own = Aggregate::one(old);
            let new_own = Aggregate::one(new);
            if old_own != new_own {
                weight_changed.push((hash, old_own, new_own));
            }
            if old.parents != new.parents {
                let added_parent = new.parents.iter().any(|p| !old.parents.contains(p));
                let removed_live_ancestor = old.parents.iter().any(|p| {
                    if new.parents.contains(p) {
                        return false;
                    }
                    if !removed_accepted.contains(p) {
                        return true;
                    }
                    if removed_ancestor_closed {
                        return false;
                    }
                    self.strict_ancestors_into(p, &mut anc_scratch, &mut stack_scratch);
                    anc_scratch
                        .iter()
                        .any(|anc| !removed_accepted.contains(anc))
                });
                if added_parent || removed_live_ancestor {
                    dirty_parent_roots.push(hash);
                }
            }
        }
        let mut recompute = if dirty_parent_roots.is_empty() {
            FastHashSet::default()
        } else {
            self.descendants_of_roots(dirty_parent_roots, Some(removed_accepted), usize::MAX)?
                .ok_or(Error::Fault("unbounded descendants"))?
        };
        for &(hash, _, _) in &weight_changed {
            recompute.insert(hash);
        }
        Ok(SurvivingRecompute {
            recompute,
            weight_changed,
        })
    }

    /// Decide whether this batch can leave any surviving member's ancestor score
    /// out of sync with per-edit `RankedPriorities::update`. Short-circuits on
    /// every disqualifying condition before allocating any coverage set.
    fn batch_invalidates_ranks(
        &self,
        removed_accepted: &FastHashSet<[u8; 32]>,
        added: &[[u8; 32]],
        surviving_edits: &[([u8; 32], &Accepted, &Accepted)],
        missing_ancestors: bool,
        added_with_child: bool,
    ) -> bool {
        if missing_ancestors || added_with_child {
            return true;
        }
        if !surviving_edits.is_empty() && !added.is_empty() {
            return true;
        }
        let has_surviving_child = |hash: &[u8; 32]| {
            !self.children.is_empty()
                && self
                    .children
                    .get(hash)
                    .is_some_and(|cs| cs.iter().any(|c| !removed_accepted.contains(c)))
        };
        if surviving_edits
            .iter()
            .any(|&(hash, _, new)| !new.parents.is_empty() || has_surviving_child(&hash))
        {
            return true;
        }
        if removed_accepted.is_empty() || self.children.is_empty() {
            return false;
        }
        // Every surviving edit is now proven isolated (no remaining parents or
        // surviving children). Only allocate a lookup set when a removed owner
        // actually leaves a surviving child and the batch has enough isolated
        // edits to benefit from hashing.
        let mut isolated_surviving: Option<FastHashSet<[u8; 32]>> = None;
        removed_accepted.iter().any(|hash| {
            self.children.get(hash).is_some_and(|cs| {
                cs.iter().any(|c| {
                    if removed_accepted.contains(c) {
                        return false;
                    }
                    if surviving_edits.len() <= 4 {
                        !surviving_edits.iter().any(|(h, _, _)| h == c)
                    } else {
                        let set = isolated_surviving.get_or_insert_with(|| {
                            let mut set = fast_hash_set(surviving_edits.len());
                            for &(h, _, _) in surviving_edits {
                                set.insert(h);
                            }
                            set
                        });
                        !set.contains(c)
                    }
                })
            })
        })
    }

    fn prepare_batch_descendants_update(
        &mut self,
        edit_slice: &[OwnerEdit],
        precomputed_ancestors: Option<([u8; 32], FastHashSet<[u8; 32]>)>,
    ) -> Result<PreparedGraphUpdate, Error> {
        let mut removed_accepted = FastHashSet::default();
        let mut added = Vec::new();
        let mut surviving_edits = Vec::new();
        let mut missing_ancestors = false;
        let mut added_with_child = false;
        for edit in edit_slice {
            if edit.is_noop() {
                continue;
            }
            match (edit.before_accepted(), edit.after_accepted()) {
                (None, None) => {}
                (Some(_), None) => {
                    removed_accepted.insert(edit.hash);
                }
                (None, Some(after)) => {
                    if !after.parents.is_empty() {
                        added.push(edit.hash);
                        missing_ancestors |= edit.ancestors.is_none();
                    }
                    added_with_child |=
                        !self.children.is_empty() && self.children.contains_key(&edit.hash);
                }
                (Some(old), Some(new)) => {
                    surviving_edits.push((edit.hash, old, new));
                }
            }
        }
        let invalidates_ranks = self.batch_invalidates_ranks(
            &removed_accepted,
            &added,
            &surviving_edits,
            missing_ancestors,
            added_with_child,
        );
        if removed_accepted.is_empty() && added.is_empty() && surviving_edits.is_empty() {
            return Ok(PreparedGraphUpdate {
                descendants: None,
                invalidates_ranks,
            });
        }

        let removed_ancestor_closed = self.removed_is_ancestor_closed(&removed_accepted)?;
        let SurvivingRecompute {
            recompute,
            weight_changed,
        } = self.collect_surviving_recompute_roots(
            &surviving_edits,
            &removed_accepted,
            removed_ancestor_closed,
        )?;

        let mut anc_scratch = FastHashSet::default();
        let mut stack_scratch = Vec::new();
        let removed_to_walk = (!removed_ancestor_closed)
            .then_some(removed_accepted.iter())
            .into_iter()
            .flatten();
        for hash in removed_to_walk.chain(recompute.iter()) {
            let old_acc = self
                .owners
                .get(hash)
                .and_then(|e| e.accepted())
                .ok_or(Error::Fault("descendant old owner"))?;
            if !old_acc.parents.is_empty() {
                let own = Aggregate::one(old_acc);
                self.strict_ancestors_into(hash, &mut anc_scratch, &mut stack_scratch);
                for &anc in &anc_scratch {
                    if !removed_accepted.contains(&anc) {
                        self.subtract_descendant(&anc, own)?;
                    }
                }
            }
        }
        if !self.descendants.is_empty() {
            for hash in &removed_accepted {
                self.descendants.remove(hash);
            }
        }
        for (hash, old_own, new_own) in weight_changed {
            if let Some(agg) = self.descendants.get_mut(&hash) {
                *agg = agg
                    .checked_sub(old_own)
                    .ok_or(Error::Fault("aggregate underflow"))?
                    .checked_add(new_own)
                    .ok_or(Error::Fault("descendant aggregate overflow"))?;
            }
        }

        if added.is_empty() && recompute.is_empty() {
            return Ok(PreparedGraphUpdate {
                descendants: None,
                invalidates_ranks,
            });
        }
        if let Some((pre_hash, ancestors)) = precomputed_ancestors
            && recompute.is_empty()
            && added.as_slice() == [pre_hash]
            && let Some(after) = edit_slice
                .iter()
                .find(|edit| edit.hash == pre_hash)
                .and_then(OwnerEdit::after_accepted)
        {
            debug_assert!(
                !ancestors.is_empty()
                    && !ancestors.contains(&pre_hash)
                    && ancestors.iter().all(|a| !removed_accepted.contains(a)),
                "precomputed batch admission ancestors must be live strict ancestors"
            );
            return Ok(PreparedGraphUpdate {
                descendants: Some(DescendantsUpdate::PrecomputedAdd {
                    own: Aggregate::one(after),
                    ancestors,
                }),
                invalidates_ranks,
            });
        }
        Ok(PreparedGraphUpdate {
            descendants: Some(DescendantsUpdate::Recompute { added, recompute }),
            invalidates_ranks,
        })
    }

    pub(super) fn finish_descendants_update(
        &mut self,
        update: DescendantsUpdate,
    ) -> Result<(), Error> {
        match update {
            DescendantsUpdate::PrecomputedAdd { own, ancestors } => {
                for anc in ancestors {
                    self.add_descendant(anc, own)?;
                }
            }
            DescendantsUpdate::Recompute { added, recompute } => {
                let mut anc_scratch = FastHashSet::default();
                let mut stack_scratch = Vec::new();
                for hash in added.into_iter().chain(recompute) {
                    let new_acc = self
                        .owners
                        .get(&hash)
                        .and_then(|e| e.accepted())
                        .ok_or(Error::Fault("descendant new owner"))?;
                    if !new_acc.parents.is_empty() {
                        let own = Aggregate::one(new_acc);
                        self.strict_ancestors_into(&hash, &mut anc_scratch, &mut stack_scratch);
                        for &anc in &anc_scratch {
                            self.add_descendant(anc, own)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}
