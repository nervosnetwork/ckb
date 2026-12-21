//! Proposal-window phase deltas and post-edit callback emission for chain reconciliation.

use crate::{
    authority::{
        membership::{self, Aggregate, NeighborhoodTotals},
        model::{Accepted, Entry, Error, Status},
        notice::Effect,
        state::{AuthorityState, OwnerEdit},
    },
    util::{FastHashMap, FastHashSet},
};
use ckb_snapshot::Snapshot;
use ckb_types::packed::ProposalShortId;
use std::sync::Arc;

pub(super) type RawProposalChange = ([u8; ProposalShortId::TOTAL_SIZE], Status, Status);

pub(super) fn proposal_status_changes(
    state: &AuthorityState,
    next_snapshot: &Snapshot,
) -> Option<Vec<RawProposalChange>> {
    state
        .snapshot
        .proposals()
        .status_changes_raw(next_snapshot.proposals(), state.usage.accepted.items)
        .map(Iterator::collect)
}

/// Proposal callbacks describe the accepted graph after the planned edits.
/// Reconciliation can remove accepted owners and parent edges, but cannot
/// add an accepted edge. The live child index therefore covers every survivor.
struct SurvivingGraph<'a> {
    state: &'a AuthorityState,
    edits: FastHashMap<[u8; 32], &'a OwnerEdit>,
    /// True when every accepted-affecting edit removes an isolated owner with
    /// zero parents and zero children, leaving all surviving connected
    /// components and their live descendant aggregates untouched.
    preserves_connected_components: bool,
}

impl<'a> SurvivingGraph<'a> {
    fn new(state: &'a AuthorityState, edits: &'a [OwnerEdit]) -> Self {
        let mut preserves_connected_components = true;
        let mut accepted_edits = FastHashMap::default();
        for edit in edits {
            if !edit.affects_accepted() {
                continue;
            }
            if preserves_connected_components
                && !(edit.after_accepted().is_none()
                    && edit.before_accepted().is_some_and(|a| a.parents.is_empty())
                    && !state.children.contains_key(&edit.hash))
            {
                preserves_connected_components = false;
            }
            accepted_edits.insert(edit.hash, edit);
        }
        Self {
            state,
            edits: accepted_edits,
            preserves_connected_components,
        }
    }

    fn owner(&self, hash: &[u8; 32]) -> Option<(&'a Arc<Entry>, &'a Accepted)> {
        let owner = match self.edits.get(hash) {
            Some(edit) => edit.after.as_ref(),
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

/// Append public Pending <-> Proposed callbacks in deterministic owner-hash order.
pub(super) fn append_proposal_callbacks(
    state: &AuthorityState,
    edits: &[OwnerEdit],
    proposals: Option<&[RawProposalChange]>,
    next_snapshot: &Snapshot,
    max_ancestors: usize,
    effects: &mut Vec<Effect>,
) -> Result<(), Error> {
    if let Some([]) = proposals {
        return Ok(());
    }
    let mut graph: Option<SurvivingGraph<'_>> = None;
    let mut transitions = Vec::new();
    let mut record = |hash: [u8; 32], before: Status, after: Status| {
        let graph = graph.get_or_insert_with(|| SurvivingGraph::new(state, edits));
        if let Some((entry, value)) = graph.owner(&hash) {
            let eff_before = value.status_with(|| before);
            let eff_after = value.status_with(|| after);
            if (eff_before == Status::Proposed) != (eff_after == Status::Proposed) {
                transitions.push((hash, entry, value, eff_after));
            }
        }
    };
    if let Some(changes) = proposals {
        for (id, before, after) in changes {
            if (*before == Status::Proposed) != (*after == Status::Proposed)
                && let Some(original) = state.proposal_owner(id)
            {
                record(original.hash_bytes(), *before, *after);
            }
        }
    } else {
        let count = state.usage.accepted.items;
        let before = state.snapshot.proposals().status_lookup(count);
        let after = next_snapshot.proposals().status_lookup(count);
        for (hash, original) in &state.owners {
            if original.accepted().is_some() {
                let id = original.transaction.proposal_short_id_reader();
                record(*hash, before(id), after(id));
            }
        }
    }
    if transitions.is_empty() {
        return Ok(());
    }
    let Some(graph) = graph else {
        return Ok(());
    };
    transitions.sort_unstable_by_key(|(hash, ..)| *hash);

    let single_totals = |value: &Accepted| {
        let own = Aggregate::one(value);
        NeighborhoodTotals {
            ancestors: own,
            descendants: own,
        }
    };
    if graph.preserves_connected_components && state.certifies_ancestor_limit(max_ancestors) {
        let mut anc_seen = FastHashSet::default();
        let mut anc_stack = Vec::new();
        for (hash, entry, value, after_status) in transitions {
            let totals = if graph.connected(&hash, value) {
                state.live_total_with_scratch(
                    &hash,
                    entry,
                    max_ancestors,
                    &mut anc_seen,
                    &mut anc_stack,
                )?
            } else {
                single_totals(value)
            };
            effects.push(Effect::projected(
                membership::entry_snapshot(entry, totals)?,
                after_status,
            ));
        }
        return Ok(());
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
    Ok(())
}
