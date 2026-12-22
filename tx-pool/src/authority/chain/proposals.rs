//! Proposal-window phase deltas and post-edit callback emission for chain reconciliation.

use crate::{
    authority::{
        membership,
        model::{Accepted, Aggregate, Entry, Error, NeighborhoodTotals, Status},
        notice::Effect,
        state::{AuthorityState, LifecycleProposals, OwnerEdit},
    },
    error::Reject,
    util::{FastHashMap, FastHashSet},
};
use ckb_snapshot::Snapshot;
use std::sync::Arc;

/// Proposal callbacks describe the accepted graph after the planned edits.
/// Reconciliation can remove accepted owners and parent edges, but cannot
/// add an accepted edge. The live child index therefore covers every survivor.
struct SurvivingGraph<'a> {
    state: &'a AuthorityState,
    edits: FastHashMap<[u8; 32], &'a OwnerEdit>,
    /// True when every removed accepted owner's parents are also removed and
    /// any remaining accepted edits are parent-edge removals, proving every
    /// surviving owner's live `state.descendants` aggregate is unchanged.
    removed_is_ancestor_closed: bool,
    /// True when any surviving accepted owner lost confirmed parent edges,
    /// meaning ancestor totals must walk `SurvivingGraph` rather than reading
    /// pre-edit `state.unproposed_ranks`.
    has_parent_updates: bool,
}

impl<'a> SurvivingGraph<'a> {
    fn new(state: &'a AuthorityState, edits: &'a [OwnerEdit]) -> Self {
        let mut accepted_edits = FastHashMap::default();
        let mut has_parent_updates = false;
        for edit in edits {
            if !edit.affects_accepted() {
                continue;
            }
            has_parent_updates |= edit.is_parent_update();
            accepted_edits.insert(edit.hash, edit);
        }
        let removed_is_ancestor_closed = accepted_edits.values().all(|edit| {
            if edit.is_parent_update() {
                true
            } else if edit.after_accepted().is_none() {
                edit.before_accepted().is_some_and(|before| {
                    before.parents.iter().all(|parent| {
                        accepted_edits
                            .get(parent)
                            .is_some_and(|parent_edit| parent_edit.after_accepted().is_none())
                    })
                })
            } else {
                false
            }
        });
        Self {
            state,
            edits: accepted_edits,
            removed_is_ancestor_closed,
            has_parent_updates,
        }
    }

    fn owner(&self, hash: &[u8; 32]) -> Option<(&'a Arc<Entry>, &'a Accepted)> {
        let owner = match self.edits.get(hash) {
            Some(edit) => edit.after_arc(),
            None => self.state.owner(hash),
        }?;
        Some((owner, owner.accepted()?))
    }

    fn connected(&self, hash: &[u8; 32], value: &Accepted) -> bool {
        !value.parents.is_empty()
            || self
                .state
                .children
                .get(hash)
                .is_some_and(|children| children.iter().any(|child| self.owner(child).is_some()))
    }

    fn ancestor_sum_with_scratch(
        &self,
        hash: &[u8; 32],
        value: &Accepted,
        max_ancestors: usize,
        seen: &mut FastHashSet<[u8; 32]>,
        stack: &mut Vec<[u8; 32]>,
    ) -> Result<Aggregate, Error> {
        if max_ancestors == 0 {
            return Err(Reject::ExceededMaximumAncestorsCount.into());
        }
        if value.parents.is_empty() {
            return Ok(Aggregate::one(value));
        }
        seen.clear();
        stack.clear();
        seen.insert(*hash);
        let mut sum = Aggregate::one(value);
        stack.extend(value.parents.iter().copied());
        while let Some(parent) = stack.pop() {
            if !seen.insert(parent) {
                continue;
            }
            if seen.len() > max_ancestors {
                return Err(Reject::ExceededMaximumAncestorsCount.into());
            }
            let (_, parent_acc) = self.owner(&parent).ok_or(Error::Stale)?;
            sum = sum
                .checked_add(Aggregate::one(parent_acc))
                .ok_or_else(|| Reject::Full("accepted pool aggregate capacity overflow".into()))?;
            stack.extend(parent_acc.parents.iter().copied());
        }
        Ok(sum)
    }

    fn component_totals(
        &self,
        roots: Vec<[u8; 32]>,
        max_ancestors: usize,
    ) -> Result<FastHashMap<[u8; 32], NeighborhoodTotals>, Error> {
        if roots.is_empty() {
            return Ok(FastHashMap::default());
        }
        // Validate every surviving member of the affected components,
        // including owners that did not change proposal status.
        let mut seen: FastHashSet<_> = roots.iter().copied().collect();
        let mut stack = roots;
        let mut component = Vec::new();
        while let Some(hash) = stack.pop() {
            let Some((entry, value)) = self.owner(&hash) else {
                continue;
            };
            let parents = value.parents.iter().copied();
            let children = self
                .state
                .children
                .get(&hash)
                .into_iter()
                .flat_map(|c| c.iter().copied());
            for neighbor in parents.chain(children) {
                if seen.insert(neighbor) {
                    stack.push(neighbor);
                }
            }
            component.push(entry);
        }
        membership::aggregates(component.into_iter(), max_ancestors)
    }
}

/// Compute proposal-window transitions once under `state.read()`, append public
/// Pending <-> Proposed callbacks in deterministic owner-hash order, and return
/// the exact [`LifecycleProposals`] delta for `AuthorityState::apply_lifecycle`.
pub(super) fn prepare_proposal_updates(
    state: &AuthorityState,
    edits: &[OwnerEdit],
    next_snapshot: &Snapshot,
    max_ancestors: usize,
    effects: &mut Vec<Effect>,
) -> Result<LifecycleProposals, Error> {
    let raw = state
        .snapshot
        .proposals()
        .status_changes_raw(next_snapshot.proposals(), state.usage.accepted.items)
        .map(Iterator::collect::<Vec<_>>);
    let mut graph: Option<SurvivingGraph<'_>> = None;
    let mut transitions = Vec::new();
    let lifecycle_proposals = if let Some(changes) = raw {
        for &(id, before, after) in &changes {
            if (before == Status::Proposed) != (after == Status::Proposed)
                && let Some(original) = state.proposal_owner(&id)
            {
                let hash = original.hash_bytes();
                let graph = graph.get_or_insert_with(|| SurvivingGraph::new(state, edits));
                if let Some((entry, value)) = graph.owner(&hash) {
                    let eff_before = value.status_with(|| before);
                    let eff_after = value.status_with(|| after);
                    if (eff_before == Status::Proposed) != (eff_after == Status::Proposed) {
                        transitions.push((hash, entry, value, eff_after));
                    }
                }
            }
        }
        LifecycleProposals::Raw(changes)
    } else {
        let count = state.usage.accepted.items;
        let before = state.snapshot.proposals().status_lookup(count);
        let after = next_snapshot.proposals().status_lookup(count);
        let mut owner_changes = Vec::new();
        for (&hash, original) in &state.owners {
            if original.accepted().is_none() {
                continue;
            }
            let graph = graph.get_or_insert_with(|| SurvivingGraph::new(state, edits));
            let Some((entry, value)) = graph.owner(&hash) else {
                continue;
            };
            let id = entry.transaction.proposal_short_id_reader();
            let eff_before = value.status_with(|| before(id));
            let eff_after = value.status_with(|| after(id));
            if eff_before != eff_after {
                owner_changes.push((hash, eff_before, eff_after));
                if (eff_before == Status::Proposed) != (eff_after == Status::Proposed) {
                    transitions.push((hash, entry, value, eff_after));
                }
            }
        }
        LifecycleProposals::Owners(owner_changes)
    };
    if transitions.is_empty() {
        return Ok(lifecycle_proposals);
    }
    let Some(graph) = graph else {
        return Ok(lifecycle_proposals);
    };
    transitions.sort_unstable_by_key(|(hash, ..)| *hash);

    let single_totals = |value: &Accepted| {
        let own = Aggregate::one(value);
        NeighborhoodTotals {
            ancestors: own,
            descendants: own,
        }
    };
    if graph.removed_is_ancestor_closed && state.certifies_ancestor_limit(max_ancestors) {
        let mut anc_seen = FastHashSet::default();
        let mut anc_stack = Vec::new();
        for (hash, entry, value, after_status) in transitions {
            let totals = if graph.connected(&hash, value) {
                if graph.has_parent_updates {
                    NeighborhoodTotals {
                        ancestors: graph.ancestor_sum_with_scratch(
                            &hash,
                            value,
                            max_ancestors,
                            &mut anc_seen,
                            &mut anc_stack,
                        )?,
                        descendants: state.descendant_aggregate_for(&hash, value),
                    }
                } else {
                    state.live_total_with_scratch(
                        &hash,
                        entry,
                        max_ancestors,
                        &mut anc_seen,
                        &mut anc_stack,
                    )?
                }
            } else {
                single_totals(value)
            };
            effects.push(Effect::projected(
                membership::entry_snapshot(entry, totals)?,
                after_status,
            ));
        }
        return Ok(lifecycle_proposals);
    }

    let connected = transitions
        .iter()
        .filter(|(hash, _, value, _)| graph.connected(hash, value))
        .map(|(hash, ..)| *hash)
        .collect();
    let component_totals = graph.component_totals(connected, max_ancestors)?;

    for (hash, entry, value, after_status) in transitions {
        let totals = component_totals
            .get(&hash)
            .copied()
            .unwrap_or_else(|| single_totals(value));
        effects.push(Effect::projected(
            membership::entry_snapshot(entry, totals)?,
            after_status,
        ));
    }
    Ok(lifecycle_proposals)
}
