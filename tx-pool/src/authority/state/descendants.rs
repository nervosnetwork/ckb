//! Accepted transaction graph traversal and O(1)-read descendant
//! closure aggregate maintenance for [`AuthorityState`].

use super::{AuthorityState, OwnerEdit, ReaderSet};
use crate::authority::{
    membership::{Aggregate, NeighborhoodTotals},
    model::{Accepted, Entry, Error, hash_key},
};
use crate::util::{FastHashMap, FastHashSet, fast_hash_map};
use std::{collections::hash_map::Entry as MapEntry, sync::Arc};

pub(super) struct DescendantsUpdate {
    added: Vec<[u8; 32]>,
    recompute: FastHashSet<[u8; 32]>,
}

enum SingleDescendantsResult {
    Done,
    Finish(DescendantsUpdate),
    FallbackBatch,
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
    /// to `limit` nodes. Returns `Ok(false)` if the closure exceeds `limit`.
    pub(super) fn visit_descendants(
        &self,
        roots: impl IntoIterator<Item = [u8; 32]>,
        excluded: Option<&FastHashSet<[u8; 32]>>,
        limit: usize,
        mut on_visit: impl FnMut([u8; 32]),
    ) -> Result<bool, Error> {
        let mut seen = FastHashSet::default();
        let mut stack = Vec::new();
        for root in roots {
            if !excluded.is_some_and(|ex| ex.contains(&root)) && seen.insert(root) {
                if seen.len() > limit {
                    return Ok(false);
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
                            return Ok(false);
                        }
                        stack.push(child);
                    }
                }
            }
        }
        Ok(true)
    }

    /// Bounded descendant closure of `root`, excluding `excluded`.
    pub(in crate::authority) fn descendants_bounded(
        &self,
        root: &[u8; 32],
        excluded: &FastHashSet<[u8; 32]>,
        limit: usize,
    ) -> Result<Option<Vec<[u8; 32]>>, Error> {
        let mut order = Vec::new();
        let ok = self.visit_descendants([*root], Some(excluded), limit, |h| order.push(h))?;
        Ok(ok.then_some(order))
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
        ancestors.clear();
        stack.clear();
        let Some(accepted) = self.owners.get(hash).and_then(|e| e.accepted()) else {
            return;
        };
        if accepted.parents.is_empty() {
            return;
        }
        stack.extend(accepted.parents.iter().map(hash_key));
        while let Some(parent) = stack.pop() {
            if parent == *hash {
                continue;
            }
            if let Some(parent_accepted) = self.owners.get(&parent).and_then(|e| e.accepted())
                && ancestors.insert(parent)
            {
                stack.extend(parent_accepted.parents.iter().map(hash_key));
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

    /// Count strict accepted descendants of an accepted `root` in O(1).
    pub(in crate::authority) fn descendant_count(&self, root: &[u8; 32]) -> Result<usize, Error> {
        if self.owners.get(root).is_none_or(|e| e.accepted().is_none()) {
            return Err(Error::Stale);
        }
        Ok(self
            .descendants
            .get(root)
            .map_or(0, |aggregate| aggregate.count.saturating_sub(1)))
    }

    /// Bounded descendant closure of multiple `roots`, excluding `excluded`.
    pub(in crate::authority) fn descendants_of_roots(
        &self,
        roots: impl IntoIterator<Item = [u8; 32]>,
        excluded: Option<&FastHashSet<[u8; 32]>>,
        limit: usize,
    ) -> Result<Option<FastHashSet<[u8; 32]>>, Error> {
        let mut out = FastHashSet::default();
        let ok = self.visit_descendants(roots, excluded, limit, |h| {
            out.insert(h);
        })?;
        Ok(ok.then_some(out))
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
        stack.extend(own.parents.iter().map(hash_key));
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
            stack.extend(value.parents.iter().map(hash_key));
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

    /// Totals for selected owners in the current accepted graph. Reuse the
    /// descendant index and share traversal storage across ancestor walks.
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
            let ancestors =
                self.ancestor_sum_with_scratch(hash, entry, max_ancestors, &mut seen, &mut stack)?;
            let descendants = self.descendant_aggregate(hash)?;
            totals.insert(
                *hash,
                NeighborhoodTotals {
                    ancestors,
                    descendants,
                },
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
    ) -> Result<Option<DescendantsUpdate>, Error> {
        if let [edit] = edit_slice {
            match self.prepare_single_descendants_update(edit)? {
                SingleDescendantsResult::Done => return Ok(None),
                SingleDescendantsResult::Finish(update) => return Ok(Some(update)),
                SingleDescendantsResult::FallbackBatch => {}
            }
        }
        self.prepare_batch_descendants_update(edit_slice)
    }

    fn prepare_single_descendants_update(
        &mut self,
        edit: &OwnerEdit,
    ) -> Result<SingleDescendantsResult, Error> {
        if let (Some(old), Some(new)) = (&edit.before, &edit.after)
            && Arc::ptr_eq(old, new)
        {
            return Ok(SingleDescendantsResult::Done);
        }
        match (
            edit.before.as_deref().and_then(Entry::accepted),
            edit.after.as_deref().and_then(Entry::accepted),
        ) {
            (None, None) => Ok(SingleDescendantsResult::Done),
            (None, Some(after)) => {
                if after.parents.is_empty() {
                    return Ok(SingleDescendantsResult::Done);
                }
                Ok(SingleDescendantsResult::Finish(DescendantsUpdate {
                    added: vec![edit.hash],
                    recompute: FastHashSet::default(),
                }))
            }
            (Some(before), None) if !self.children.contains_key(&edit.hash) => {
                if !before.parents.is_empty() {
                    let own = Aggregate::one(before);
                    for anc in self.strict_ancestors(&edit.hash) {
                        self.subtract_descendant(&anc, own)?;
                    }
                }
                Ok(SingleDescendantsResult::Done)
            }
            _ => Ok(SingleDescendantsResult::FallbackBatch),
        }
    }

    fn collect_surviving_recompute_roots(
        &self,
        surviving_edits: &[([u8; 32], &Accepted, &Accepted)],
        removed_accepted: &FastHashSet<[u8; 32]>,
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
                    let key = hash_key(p);
                    if !removed_accepted.contains(&key) {
                        return true;
                    }
                    self.strict_ancestors_into(&key, &mut anc_scratch, &mut stack_scratch);
                    anc_scratch
                        .iter()
                        .any(|anc| !removed_accepted.contains(anc))
                });
                if added_parent || removed_live_ancestor {
                    dirty_parent_roots.push(hash);
                }
            }
        }
        let mut recompute = FastHashSet::default();
        if !dirty_parent_roots.is_empty() {
            self.visit_descendants(
                dirty_parent_roots,
                Some(removed_accepted),
                usize::MAX,
                |hash| {
                    recompute.insert(hash);
                },
            )?;
        }
        for &(hash, _, _) in &weight_changed {
            recompute.insert(hash);
        }
        Ok(SurvivingRecompute {
            recompute,
            weight_changed,
        })
    }

    fn prepare_batch_descendants_update(
        &mut self,
        edit_slice: &[OwnerEdit],
    ) -> Result<Option<DescendantsUpdate>, Error> {
        let mut removed_accepted = FastHashSet::default();
        let mut added = Vec::new();
        let mut surviving_edits = Vec::new();
        for edit in edit_slice {
            if let (Some(old), Some(new)) = (&edit.before, &edit.after)
                && Arc::ptr_eq(old, new)
            {
                continue;
            }
            match (
                edit.before.as_deref().and_then(Entry::accepted),
                edit.after.as_deref().and_then(Entry::accepted),
            ) {
                (None, None) => {}
                (Some(_), None) => {
                    removed_accepted.insert(edit.hash);
                }
                (None, Some(_)) => {
                    added.push(edit.hash);
                }
                (Some(old), Some(new)) => {
                    surviving_edits.push((edit.hash, old, new));
                }
            }
        }
        if removed_accepted.is_empty() && added.is_empty() && surviving_edits.is_empty() {
            return Ok(None);
        }

        let SurvivingRecompute {
            recompute,
            weight_changed,
        } = self.collect_surviving_recompute_roots(&surviving_edits, &removed_accepted)?;

        let mut anc_scratch = FastHashSet::default();
        let mut stack_scratch = Vec::new();
        for hash in removed_accepted.iter().chain(recompute.iter()) {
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
        for hash in &removed_accepted {
            self.descendants.remove(hash);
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
            Ok(None)
        } else {
            Ok(Some(DescendantsUpdate { added, recompute }))
        }
    }

    pub(super) fn finish_descendants_update(
        &mut self,
        update: DescendantsUpdate,
    ) -> Result<(), Error> {
        let mut anc_scratch = FastHashSet::default();
        let mut stack_scratch = Vec::new();
        for hash in update.added.into_iter().chain(update.recompute) {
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
        Ok(())
    }
}
