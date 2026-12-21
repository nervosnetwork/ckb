//! Proposal eligibility follows causal parents. A cell reader precedes its
//! spender only in an execution order containing both transactions.

use super::{Accepted, Graph, Links, PackingError, Selection, Status, package_order_key};
use crate::authority::model::OutPointKey;
use crate::util::{fast_hash_map, out_point_map};
use ckb_types::core::TransactionView;
use std::{cmp::Reverse, collections::BinaryHeap};

/// Maximum single-drop cycle-breaking rounds before falling back to retaining
/// only the earliest selected root of each remaining cyclic component.
const MAX_CONDITIONAL_CYCLE_ROUNDS: usize = 64;

/// A multi-parent join or late producer can turn individually valid optional
/// readers and spenders into mandatory ancestors of one transaction. Reject
/// admission whenever the union of causal and read-before-spend edges
/// restricted to `members` contains a cycle.
pub(in crate::authority) fn executable(
    members: &[([u8; 32], &Accepted)],
) -> Result<bool, PackingError> {
    let mut edges = conditional_edges(
        members
            .iter()
            .enumerate()
            .map(|(index, (_, accepted))| (index, *accepted)),
    )?;
    if edges.is_empty() {
        return Ok(true);
    }
    let mut indegree = vec![0usize; members.len()];
    for &(from, to) in &edges {
        let degree = indegree.get_mut(to).ok_or(PackingError::Projection)?;
        *degree = degree.checked_add(1).ok_or(PackingError::Arithmetic)?;
        let _ = from;
    }
    let mut indices = fast_hash_map(members.len());
    for (index, (hash, _)) in members.iter().enumerate() {
        indices.insert(*hash, index);
    }
    for (index, (_, member)) in members.iter().enumerate() {
        for parent in &member.parents {
            let parent = *indices.get(parent).ok_or(PackingError::Projection)?;
            edges.push((parent, index));
            let degree = indegree.get_mut(index).ok_or(PackingError::Projection)?;
            *degree = degree.checked_add(1).ok_or(PackingError::Arithmetic)?;
        }
    }
    let graph = Links::from_edges(members.len(), &edges)?;
    let mut ready: Vec<usize> = indegree
        .iter()
        .enumerate()
        .filter_map(|(index, &degree)| (degree == 0).then_some(index))
        .collect();
    let mut remaining = members.len();
    while let Some(index) = ready.pop() {
        remaining = remaining.checked_sub(1).ok_or(PackingError::Projection)?;
        for &child in &graph[index] {
            let degree = indegree.get_mut(child).ok_or(PackingError::Projection)?;
            *degree = degree.checked_sub(1).ok_or(PackingError::Projection)?;
            if *degree == 0 {
                ready.push(child);
            }
        }
    }
    Ok(remaining == 0)
}

fn conditional_edges<'a>(
    members: impl Iterator<Item = (usize, &'a Accepted)> + Clone,
) -> Result<Vec<(usize, usize)>, PackingError> {
    let inputs = members.clone().try_fold(0usize, |count, (_, entry)| {
        count
            .checked_add(entry.resolution.inputs.len())
            .ok_or(PackingError::Arithmetic)
    })?;
    let mut spenders = out_point_map(inputs);
    for (index, entry) in members.clone() {
        // Accepted resolution preserves every input's outpoint and order.
        for input in &entry.resolution.inputs {
            if spenders
                .insert(OutPointKey::from_out_point(&input.out_point), index)
                .is_some()
            {
                return Err(PackingError::Projection);
            }
        }
    }
    let mut edges = Vec::new();
    for (reader, entry) in members {
        for dependency in entry.dep_keys() {
            if let Some(&spender) = spenders.get(&dependency)
                && spender != reader
            {
                edges.push((reader, spender));
            }
        }
    }
    Ok(edges)
}

pub(super) struct CausalOrder {
    positions: Vec<usize>,
    pub(super) eligible: Vec<usize>,
}

impl CausalOrder {
    pub(super) fn order_package(&self, package: &mut [usize]) {
        package.sort_unstable_by_key(|&member| {
            self.positions.get(member).copied().unwrap_or(usize::MAX)
        });
    }
}

impl Selection<'_> {
    /// Persist every accepted body in dependency order, regardless of proposal
    /// phase. All owners participate here, including readers outside the
    /// current block. Raw cell deps cannot reconstruct expanded group members.
    #[expect(
        clippy::indexing_slicing,
        reason = "Both traversals contain only indices from the compiled candidate graph."
    )]
    pub(in crate::authority) fn replay_transactions(
        &self,
    ) -> Result<Vec<TransactionView>, PackingError> {
        let len = self.candidates.len();
        let edges = self.read_before_spend()?;
        if edges.is_empty() && self.is_independent() {
            let mut ordered: Vec<usize> = (0..len).collect();
            ordered.sort_unstable_by_key(|&index| (self.candidates[index].arrival, index));
            return Ok(ordered
                .into_iter()
                .map(|index| self.candidates[index].owner.transaction.as_ref().clone())
                .collect());
        }
        let active = vec![true; len];
        // Persistence ranks every active body, regardless of proposal phase.
        let result = if edges.is_empty()
            && let Some(graph) = self.dag()
        {
            topological_active_order(
                &active,
                &graph.children,
                |_| true,
                |index| Reverse(self.candidates[index].arrival),
            )?
        } else {
            topological_active_order(
                &active,
                &self.execution_graph(edges)?,
                |_| true,
                |index| Reverse(self.candidates[index].arrival),
            )?
        };
        let mut ordered = result.eligible;
        if !result.complete {
            let mut remaining = active;
            for &index in &ordered {
                remaining[index] = false;
            }
            // A conditional cycle has no complete read-before-spend order. Retain
            // those bodies in causal order for fresh admission instead of applying
            // the block selector's eviction policy to the persistence snapshot.
            if let Some(graph) = self.dag() {
                ordered.extend(
                    graph
                        .topological
                        .iter()
                        .copied()
                        .filter(|index| remaining[*index]),
                );
            } else {
                ordered.extend((0..len).filter(|index| remaining[*index]));
            }
        }
        Ok(ordered
            .into_iter()
            .map(|index| self.candidates[index].owner.transaction.as_ref().clone())
            .collect())
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "Graph and candidate slices share checked indices."
    )]
    pub(super) fn causal_order(&self, graph: &Graph) -> Result<CausalOrder, PackingError> {
        let len = self.candidates.len();
        let eligible = topological_active_order(
            &vec![true; len],
            &graph.children,
            |index| self.candidates[index].status == Status::Proposed,
            |index| package_order_key(index, &self.candidates[index], graph.ancestors[index]),
        )?
        .eligible;
        let mut positions = vec![0; len];
        for (position, &index) in eligible.iter().enumerate() {
            positions[index] = position;
        }
        Ok(CausalOrder {
            eligible,
            positions,
        })
    }

    pub(super) fn read_before_spend(&self) -> Result<Vec<(usize, usize)>, PackingError> {
        if self.no_spent_deps {
            return Ok(Vec::new());
        }
        conditional_edges(
            self.candidates
                .iter()
                .enumerate()
                .map(|(index, candidate)| (index, candidate.accepted)),
        )
    }

    fn execution_graph(&self, mut edges: Vec<(usize, usize)>) -> Result<Links, PackingError> {
        if let Some(graph) = self.dag() {
            for (parent, children) in graph.children.iter().enumerate() {
                edges.extend(children.iter().map(|child| (parent, *child)));
            }
        }
        edges.sort_unstable();
        edges.dedup();
        Links::from_edges(self.candidates.len(), &edges)
    }

    /// Keep the selected fee order unless a selected reader would follow its
    /// spender. Conditional edges and the induced execution graph are derived
    /// exclusively over `selected` in local coordinates `0..selected.len()`.
    #[expect(
        clippy::indexing_slicing,
        reason = "Selected indices belong to `self.candidates`; induced graphs use local coordinates `0..selected.len()`."
    )]
    pub(super) fn order_selected_with_indices(
        &self,
        selected: Vec<usize>,
    ) -> Result<(Vec<crate::TxEntry>, Vec<usize>), PackingError> {
        let project = |indices: Vec<usize>| {
            let entries = indices
                .iter()
                .map(|&index| {
                    let candidate = &self.candidates[index];
                    candidate.accepted.projection(&candidate.owner.transaction)
                })
                .collect();
            (entries, indices)
        };
        let count = selected.len();
        if self.no_spent_deps || count < 2 {
            return Ok(project(selected));
        }
        let mut edges = conditional_edges(
            selected
                .iter()
                .enumerate()
                .map(|(pos, &index)| (pos, self.candidates[index].accepted)),
        )?;
        if !edges.iter().any(|&(reader, spender)| reader > spender) {
            return Ok(project(selected));
        }
        let causal_children = if let Some(dag) = self.dag()
            && !dag.parents.is_empty()
        {
            let mut local_pos = fast_hash_map(count);
            for (pos, &index) in selected.iter().enumerate() {
                local_pos.insert(index, pos);
            }
            let mut causal_edges = Vec::new();
            for (pos, &index) in selected.iter().enumerate() {
                for &parent in &dag.parents[index] {
                    let parent_pos = *local_pos.get(&parent).ok_or(PackingError::Projection)?;
                    causal_edges.push((parent_pos, pos));
                    edges.push((parent_pos, pos));
                }
            }
            Some(Links::from_edges(count, &causal_edges)?)
        } else {
            None
        };
        edges.sort_unstable();
        edges.dedup();
        let graph = Links::from_edges(count, &edges)?;
        let mut active = vec![true; count];
        // Up to `MAX_CONDITIONAL_CYCLE_ROUNDS` single-drop passes, plus 1 bulk
        // root-retaining fallback pass and 1 final acyclic verification pass.
        for round in 1..=MAX_CONDITIONAL_CYCLE_ROUNDS + 2 {
            let ordered = topological_active_order(&active, &graph, |_| true, Reverse)?;
            if ordered.complete {
                let indices: Vec<usize> = ordered
                    .eligible
                    .into_iter()
                    .map(|pos| selected[pos])
                    .collect();
                return Ok(project(indices));
            }
            let components = strongly_connected_active(&active, &graph)?;
            let roots = cycle_drop_roots(components, round)?;
            if let Some(children) = &causal_children {
                drop_package_descendants(&mut active, roots, children)?;
            } else {
                for root in roots {
                    active[root] = false;
                }
            }
        }
        Err(PackingError::Projection)
    }
}

/// The selection is already parent-first, so local indices `0..selected.len()`
/// equal greedy selection positions: the largest index in a cycle is a causal
/// leaf within it, and the smallest is a causal root. After the round bound,
/// retaining just that root breaks the entire component.
fn cycle_drop_roots(components: Vec<Vec<usize>>, round: usize) -> Result<Vec<usize>, PackingError> {
    let mut dropped = Vec::new();
    for component in components.into_iter().filter(|members| members.len() > 1) {
        if round > MAX_CONDITIONAL_CYCLE_ROUNDS {
            let first = component
                .iter()
                .copied()
                .min()
                .ok_or(PackingError::Projection)?;
            dropped.extend(component.into_iter().filter(|&pos| pos != first));
        } else {
            dropped.push(
                component
                    .into_iter()
                    .max()
                    .ok_or(PackingError::Projection)?,
            );
        }
    }
    if dropped.is_empty() {
        return Err(PackingError::Projection);
    }
    Ok(dropped)
}

struct TopologicalOrder {
    eligible: Vec<usize>,
    complete: bool,
}

/// Visit the complete active graph while ranking and retaining only nodes whose
/// active prerequisite closure is eligible. An unvisited cycle makes the order
/// incomplete even when no eligible nodes remain.
#[expect(
    clippy::indexing_slicing,
    reason = "Links validates every endpoint; the activity mask is checked against its node count before traversal."
)]
fn topological_active_order<K: Ord>(
    active: &[bool],
    children: &Links,
    eligible: impl Fn(usize) -> bool,
    priority: impl Fn(usize) -> K,
) -> Result<TopologicalOrder, PackingError> {
    if active.len() != children.len() {
        return Err(PackingError::Projection);
    }
    let mut eligible: Vec<_> = (0..active.len()).map(eligible).collect();
    let mut remaining = active.iter().filter(|is_active| **is_active).count();
    let mut ordered = Vec::with_capacity(
        active
            .iter()
            .zip(&eligible)
            .filter(|(active, eligible)| **active && **eligible)
            .count(),
    );
    let mut indegree = vec![0usize; active.len()];
    for (parent, next) in children.iter().enumerate() {
        if !active[parent] {
            continue;
        }
        for child in next {
            if !active[*child] {
                continue;
            }
            let degree = &mut indegree[*child];
            *degree = degree.checked_add(1).ok_or(PackingError::Arithmetic)?;
        }
    }

    // An ineligible prerequisite makes its descendants ineligible too. They
    // still participate in cycle detection, but cannot unlock an eligible node;
    // visiting them first leaves the eligible priority order unchanged.
    let mut ready = Vec::new();
    let mut unranked = Vec::new();
    for (index, is_active) in active.iter().copied().enumerate() {
        if is_active && indegree[index] == 0 {
            if eligible[index] {
                ready.push((priority(index), Reverse(index)));
            } else {
                unranked.push(index);
            }
        }
    }
    let mut ready = BinaryHeap::from(ready);
    while let Some(index) = unranked
        .pop()
        .or_else(|| ready.pop().map(|(_, Reverse(index))| index))
    {
        remaining = remaining.checked_sub(1).ok_or(PackingError::Projection)?;
        if eligible[index] {
            ordered.push(index);
        }
        for child in &children[index] {
            if !active[*child] {
                continue;
            }
            eligible[*child] &= eligible[index];
            let degree = &mut indegree[*child];
            *degree = degree.checked_sub(1).ok_or(PackingError::Projection)?;
            if *degree == 0 {
                if eligible[*child] {
                    ready.push((priority(*child), Reverse(*child)));
                } else {
                    unranked.push(*child);
                }
            }
        }
    }
    Ok(TopologicalOrder {
        eligible: ordered,
        complete: remaining == 0,
    })
}

/// Iterative Kosaraju traversal; template input is attacker-shaped, so no
/// recursive stack growth is permitted. Each component contains unique active indices.
#[expect(
    clippy::indexing_slicing,
    reason = "Links validates every endpoint; the activity mask is checked against its node count before traversal."
)]
fn strongly_connected_active(
    active: &[bool],
    children: &Links,
) -> Result<Vec<Vec<usize>>, PackingError> {
    if active.len() != children.len() {
        return Err(PackingError::Projection);
    }
    let mut visited = vec![false; active.len()];
    let mut finish = Vec::with_capacity(active.len());
    let stack_capacity = active
        .len()
        .checked_mul(2)
        .ok_or(PackingError::Arithmetic)?;
    let mut stack = Vec::with_capacity(stack_capacity);
    for start in 0..active.len() {
        if !active[start] || visited[start] {
            continue;
        }
        stack.push((start, false));
        while let Some((index, expanded)) = stack.pop() {
            if expanded {
                finish.push(index);
                continue;
            }
            let seen = &mut visited[index];
            if *seen {
                continue;
            }
            *seen = true;
            stack.push((index, true));
            for child in children[index].iter().rev() {
                if !active[*child] {
                    continue;
                }
                if !visited[*child] {
                    stack.push((*child, false));
                }
            }
        }
    }

    let parents = children.reversed(active)?;

    visited.fill(false);
    let mut components = Vec::with_capacity(active.iter().filter(|is_active| **is_active).count());
    stack.clear();
    for start in finish.into_iter().rev() {
        if visited[start] {
            continue;
        }
        visited[start] = true;
        stack.push((start, false));
        let mut component = Vec::new();
        while let Some((index, _)) = stack.pop() {
            component.push(index);
            for parent in parents[index].iter().rev() {
                let seen = &mut visited[*parent];
                if !*seen {
                    *seen = true;
                    stack.push((*parent, false));
                }
            }
        }
        component.sort_unstable();
        components.push(component);
    }
    Ok(components)
}

#[expect(
    clippy::indexing_slicing,
    reason = "Links validates every endpoint; the activity mask and all roots are checked before mutation."
)]
fn drop_package_descendants(
    active: &mut [bool],
    mut roots: Vec<usize>,
    package_children: &Links,
) -> Result<(), PackingError> {
    if active.len() != package_children.len()
        || roots.is_empty()
        || roots.iter().any(|root| active.get(*root) != Some(&true))
    {
        return Err(PackingError::Projection);
    }
    // Mark all roots before traversing, then mark each discovered child before
    // pushing so shared descendants queue once.
    for &root in &roots {
        active[root] = false;
    }
    while let Some(index) = roots.pop() {
        for child in &package_children[index] {
            if active[*child] {
                active[*child] = false;
                roots.push(*child);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/authority/packing_ordering.rs"]
mod tests;
