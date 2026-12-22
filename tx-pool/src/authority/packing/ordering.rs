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

/// Persist every accepted body in dependency order, regardless of proposal
/// phase. All owners participate here, including readers outside the current
/// block. Raw cell deps cannot reconstruct expanded group members.
#[expect(
    clippy::indexing_slicing,
    reason = "Both traversals contain only indices from the compiled candidate graph."
)]
pub(super) fn replay_order(
    candidates: &[super::Candidate<'_>],
    dag: Option<(&Links, Vec<usize>)>,
    no_spent_deps: bool,
) -> Result<Vec<TransactionView>, PackingError> {
    let len = candidates.len();
    let mut edges = if no_spent_deps {
        Vec::new()
    } else {
        conditional_edges(
            candidates
                .iter()
                .enumerate()
                .map(|(index, candidate)| (index, candidate.accepted)),
        )?
    };
    if edges.is_empty() && dag.as_ref().is_none_or(|(children, _)| children.is_empty()) {
        let mut ordered: Vec<usize> = (0..len).collect();
        ordered.sort_unstable_by_key(|&index| (candidates[index].arrival, index));
        return Ok(ordered
            .into_iter()
            .map(|index| candidates[index].owner.transaction.as_ref().clone())
            .collect());
    }
    let active = vec![true; len];
    if edges.is_empty()
        && let Some((children, indegree)) = dag
    {
        // Pure causal DAG: one arrival-priority Kahn pass validates acyclicity
        // using precomputed parent counts and produces the final replay order.
        let result =
            TopologicalOrder::from_indegree(&active, children, None, indegree, len, |index| {
                Reverse(candidates[index].arrival)
            })?;
        if !result.complete {
            return Err(PackingError::CausalCycle);
        }
        return Ok(result
            .ordered
            .into_iter()
            .map(|index| candidates[index].owner.transaction.as_ref().clone())
            .collect());
    }
    // Conditional edges present: build compact adjacency only for conditional
    // edges and compose it directly with the existing causal `Links` and
    // indegrees. An acyclic merged pass proves the causal subgraph acyclic;
    // only cyclic merges validate causal acyclicity for fallback ordering.
    edges.sort_unstable();
    edges.dedup();
    let conditional = Links::from_edges(len, &edges)?;
    let causal_children = dag.as_ref().map(|(children, _)| *children);
    let result = if let Some((children, mut indegree)) = dag {
        for &(_, to) in &edges {
            let degree = &mut indegree[to];
            *degree = degree.checked_add(1).ok_or(PackingError::Arithmetic)?;
        }
        TopologicalOrder::from_indegree(
            &active,
            children,
            Some(&conditional),
            indegree,
            len,
            |index| Reverse(candidates[index].arrival),
        )?
    } else {
        TopologicalOrder::from_active(&active, &conditional, |index| {
            Reverse(candidates[index].arrival)
        })?
    };
    let mut ordered = result.ordered;
    if !result.complete {
        let mut remaining = active;
        for &index in &ordered {
            remaining[index] = false;
        }
        // A conditional cycle has no complete read-before-spend order. Validate
        // causal acyclicity now and retain unresolved bodies in causal order for
        // fresh admission instead of applying block-selection eviction.
        if let Some(children) = causal_children {
            let causal_indegree: Vec<usize> = candidates
                .iter()
                .map(|candidate| candidate.accepted.parents.len())
                .collect();
            let topological = Graph::check_acyclic(children, causal_indegree)?;
            ordered.extend(topological.into_iter().filter(|index| remaining[*index]));
        } else {
            ordered.extend((0..len).filter(|index| remaining[*index]));
        }
    }
    Ok(ordered
        .into_iter()
        .map(|index| candidates[index].owner.transaction.as_ref().clone())
        .collect())
}

impl Selection<'_> {
    /// Rank `Proposed` candidates whose entire causal ancestor closure is
    /// `Proposed`. Because `graph` is an acyclic causal DAG, non-`Proposed`
    /// parents never enter `ready` and keep every descendant's indegree
    /// positive.
    #[expect(
        clippy::indexing_slicing,
        reason = "Graph and candidate slices share checked indices."
    )]
    pub(super) fn causal_order(&self, graph: &Graph) -> Result<CausalOrder, PackingError> {
        let len = self.candidates.len();
        let mut indegree: Vec<usize> = graph.parents.iter().map(<[usize]>::len).collect();
        let mut ready = Vec::new();
        let mut proposed_count = 0usize;
        for (index, candidate) in self.candidates.iter().enumerate() {
            if candidate.status == Status::Proposed {
                proposed_count = proposed_count.saturating_add(1);
                if indegree[index] == 0 {
                    ready.push(package_order_key(index, candidate, graph.ancestors[index]));
                }
            }
        }
        let mut ready = BinaryHeap::from(ready);
        let mut eligible = Vec::with_capacity(proposed_count);
        let mut positions = vec![0; len];
        while let Some((_, Reverse(index))) = ready.pop() {
            positions[index] = eligible.len();
            eligible.push(index);
            for &child in &graph.children[index] {
                indegree[child] = indegree[child]
                    .checked_sub(1)
                    .ok_or(PackingError::Projection)?;
                if indegree[child] == 0 && self.candidates[child].status == Status::Proposed {
                    ready.push(package_order_key(
                        child,
                        &self.candidates[child],
                        graph.ancestors[child],
                    ));
                }
            }
        }
        Ok(CausalOrder {
            eligible,
            positions,
        })
    }

    #[cfg(test)]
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
        // Deduplicate conditional edges first so projected causal edges form a
        // contiguous suffix reusable for lazy `causal_children` construction if
        // cycle breaking is needed, allowing `local_pos` to drop immediately.
        edges.sort_unstable();
        edges.dedup();
        let causal_start = edges.len();
        if let Some(dag) = self.dag().filter(|dag| !dag.parents.is_empty()) {
            let mut local_pos = fast_hash_map(count);
            for (pos, &index) in selected.iter().enumerate() {
                local_pos.insert(index, pos);
            }
            for (pos, &index) in selected.iter().enumerate() {
                for &parent in &dag.parents[index] {
                    let parent_pos = *local_pos.get(&parent).ok_or(PackingError::Projection)?;
                    edges.push((parent_pos, pos));
                }
            }
        }
        let graph = Links::from_edges(count, &edges)?;
        let causal_edges = &edges[causal_start..];
        let mut active = vec![true; count];
        let mut reversed_graph: Option<Links> = None;
        let mut causal_children: Option<Links> = None;
        // Up to `MAX_CONDITIONAL_CYCLE_ROUNDS` single-drop passes, plus 1 bulk
        // root-retaining fallback pass and 1 final acyclic verification pass.
        for round in 1..=MAX_CONDITIONAL_CYCLE_ROUNDS + 2 {
            let ordered = TopologicalOrder::from_active(&active, &graph, Reverse)?;
            if ordered.complete {
                let indices: Vec<usize> = ordered
                    .ordered
                    .into_iter()
                    .map(|pos| selected[pos])
                    .collect();
                return Ok(project(indices));
            }
            let parents = reversed_graph.get_or_insert_with(|| graph.reversed());
            let roots = strongly_connected_drop_roots(&active, &graph, parents, round)?;
            if causal_edges.is_empty() {
                for root in roots {
                    active[root] = false;
                }
            } else {
                let children = match &causal_children {
                    Some(children) => children,
                    None => causal_children.insert(Links::from_edges(count, causal_edges)?),
                };
                drop_package_descendants(&mut active, roots, children)?;
            }
        }
        Err(PackingError::Projection)
    }
}

struct TopologicalOrder {
    ordered: Vec<usize>,
    complete: bool,
}

/// Visit every active node in priority order. An unvisited cycle makes the
/// returned order incomplete (`complete == false`).
#[expect(
    clippy::indexing_slicing,
    reason = "Links validates every endpoint; active and indegree lengths are checked against children.len() before traversal."
)]
impl TopologicalOrder {
    fn from_active<K: Ord>(
        active: &[bool],
        children: &Links,
        priority: impl Fn(usize) -> K,
    ) -> Result<Self, PackingError> {
        if active.len() != children.len() {
            return Err(PackingError::Projection);
        }
        let remaining = active.iter().filter(|is_active| **is_active).count();
        let mut indegree = vec![0usize; active.len()];
        for (parent, next) in children.iter().enumerate() {
            if !active[parent] {
                continue;
            }
            for &child in next {
                if !active[child] {
                    continue;
                }
                let degree = &mut indegree[child];
                *degree = degree.checked_add(1).ok_or(PackingError::Arithmetic)?;
            }
        }
        Self::from_indegree(active, children, None, indegree, remaining, priority)
    }

    fn from_indegree<K: Ord>(
        active: &[bool],
        children: &Links,
        extra: Option<&Links>,
        mut indegree: Vec<usize>,
        mut remaining: usize,
        priority: impl Fn(usize) -> K,
    ) -> Result<Self, PackingError> {
        if active.len() != children.len()
            || indegree.len() != children.len()
            || extra.is_some_and(|other| other.len() != children.len())
        {
            return Err(PackingError::Projection);
        }
        let mut ordered = Vec::with_capacity(remaining);
        let mut ready = Vec::new();
        for (index, is_active) in active.iter().copied().enumerate() {
            if is_active && indegree[index] == 0 {
                ready.push((priority(index), Reverse(index)));
            }
        }
        let mut ready = BinaryHeap::from(ready);
        while let Some((_, Reverse(index))) = ready.pop() {
            remaining = remaining.checked_sub(1).ok_or(PackingError::Projection)?;
            ordered.push(index);
            let outgoing = children[index]
                .iter()
                .chain(extra.map_or(&[][..], |other| &other[index]).iter());
            for &child in outgoing {
                if !active[child] {
                    continue;
                }
                let degree = &mut indegree[child];
                *degree = degree.checked_sub(1).ok_or(PackingError::Projection)?;
                if *degree == 0 {
                    ready.push((priority(child), Reverse(child)));
                }
            }
        }
        Ok(Self {
            ordered,
            complete: remaining == 0,
        })
    }
}

/// Iterative Kosaraju traversal extracting cycle drop roots directly without
/// materializing `Vec<Vec<usize>>` or sorting singleton components.
///
/// The selection is already parent-first, so local indices `0..active.len()`
/// equal greedy selection positions: the largest index in a cycle is a causal
/// leaf within it, and the smallest is a causal root. Within `MAX_CONDITIONAL_CYCLE_ROUNDS`
/// we drop the largest index of each nontrivial SCC; after that bound we retain
/// only the smallest index of each nontrivial SCC.
#[expect(
    clippy::indexing_slicing,
    reason = "Links validates every endpoint; the activity mask is checked against its node count before traversal."
)]
fn strongly_connected_drop_roots(
    active: &[bool],
    children: &Links,
    parents: &Links,
    round: usize,
) -> Result<Vec<usize>, PackingError> {
    if active.len() != children.len() || active.len() != parents.len() {
        return Err(PackingError::Projection);
    }
    let mut visited = vec![false; active.len()];
    let mut finish = Vec::with_capacity(active.len());
    // Per-node neighbor cursor bounds the Pass-1 DFS stack strictly to O(V)
    // even on dense conditional-dependency graphs.
    let mut dfs_stack = Vec::with_capacity(active.len());
    for start in 0..active.len() {
        if !active[start] || visited[start] {
            continue;
        }
        visited[start] = true;
        dfs_stack.push((start, children[start].iter()));
        while let Some((index, edges)) = dfs_stack.last_mut() {
            let node = *index;
            if let Some(&child) = edges.find(|&&child| active[child] && !visited[child]) {
                visited[child] = true;
                dfs_stack.push((child, children[child].iter()));
            } else {
                dfs_stack.pop();
                finish.push(node);
            }
        }
    }

    let keep_root_only = round > MAX_CONDITIONAL_CYCLE_ROUNDS;

    visited.fill(false);
    let mut dropped = Vec::new();
    let mut component = Vec::new();
    let mut stack = Vec::with_capacity(active.len());
    for start in finish.into_iter().rev() {
        if visited[start] {
            continue;
        }
        visited[start] = true;
        stack.push(start);
        component.clear();
        let mut count = 0usize;
        let mut min_node = start;
        let mut max_node = start;
        while let Some(index) = stack.pop() {
            count = count.saturating_add(1);
            min_node = min_node.min(index);
            max_node = max_node.max(index);
            if keep_root_only {
                component.push(index);
            }
            for &parent in parents[index].iter().rev() {
                if !active[parent] {
                    continue;
                }
                let seen = &mut visited[parent];
                if !*seen {
                    *seen = true;
                    stack.push(parent);
                }
            }
        }
        if count > 1 {
            if keep_root_only {
                dropped.extend(component.iter().copied().filter(|&pos| pos != min_node));
            } else {
                dropped.push(max_node);
            }
        }
    }
    if dropped.is_empty() {
        return Err(PackingError::Projection);
    }
    Ok(dropped)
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
