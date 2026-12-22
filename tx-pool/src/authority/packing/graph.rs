//! One immutable causal graph compiled from the captured accepted owners.

use super::{Candidate, PackageAggregate, PackingError};
use crate::authority::model::Error;
use crate::error::Reject;
use crate::util::fast_hash_map;
use std::ops::Index;

/// Immutable adjacency with every endpoint in `0..len()`. Construction checks
/// external edges; traversal can use their indices in equally sized work arrays.
pub(super) struct Links {
    offsets: Vec<usize>,
    edges: Vec<usize>,
}

#[expect(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "Endpoints are validated against len; prefix sums, cursors, and private offsets delimit exactly the allocated edge array."
)]
impl Links {
    pub(super) fn is_empty(&self) -> bool {
        self.edges.is_empty()
    }

    pub(super) fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    pub(super) fn from_edges(len: usize, edges: &[(usize, usize)]) -> Result<Self, PackingError> {
        let mut counts = vec![0usize; len];
        for &(from, to) in edges {
            if from >= len || to >= len {
                return Err(PackingError::Projection);
            }
            counts[from] = counts[from]
                .checked_add(1)
                .ok_or(PackingError::Arithmetic)?;
        }
        let mut offsets = Vec::with_capacity(len.saturating_add(1));
        offsets.push(0usize);
        for count in &counts {
            offsets.push(
                offsets
                    .last()
                    .copied()
                    .ok_or(PackingError::Projection)?
                    .checked_add(*count)
                    .ok_or(PackingError::Arithmetic)?,
            );
        }
        let mut values = vec![0; edges.len()];
        counts.copy_from_slice(&offsets[..len]);
        for &(from, to) in edges {
            values[counts[from]] = to;
            counts[from] = counts[from]
                .checked_add(1)
                .ok_or(PackingError::Arithmetic)?;
        }
        Ok(Self {
            offsets,
            edges: values,
        })
    }

    /// Transpose all edges into compact adjacency. Incoming rows stay sorted
    /// because source indices are visited in ascending order.
    pub(super) fn reversed(&self) -> Self {
        let len = self.len();
        let mut offsets = vec![0usize; len + 1];
        for &child in &self.edges {
            offsets[child + 1] += 1;
        }
        for index in 0..len {
            offsets[index + 1] += offsets[index];
        }
        let mut cursors = offsets[..len].to_vec();
        let mut edges = vec![0; self.edges.len()];
        for (parent, children) in self.iter().enumerate() {
            for &child in children {
                edges[cursors[child]] = parent;
                cursors[child] += 1;
            }
        }
        Self { offsets, edges }
    }

    /// Transpose only edges `(u, v)` whose source `u` is listed in `nodes` and
    /// whose target `v` is active in `in_subset`. Edge scanning and allocation
    /// stay proportional to the induced subset rather than the whole graph.
    pub(super) fn reversed_subset(
        &self,
        in_subset: &[bool],
        nodes: &[usize],
    ) -> Result<Self, PackingError> {
        let len = self.len();
        if in_subset.len() != len {
            return Err(PackingError::Projection);
        }
        let mut offsets = vec![0usize; len + 1];
        for &parent in nodes {
            if parent >= len {
                return Err(PackingError::Projection);
            }
            for &child in &self[parent] {
                if in_subset[child] {
                    offsets[child + 1] += 1;
                }
            }
        }
        for index in 0..len {
            offsets[index + 1] += offsets[index];
        }
        let mut cursors = offsets[..len].to_vec();
        let mut edges = vec![0; offsets[len]];
        for &parent in nodes {
            for &child in &self[parent] {
                if in_subset[child] {
                    edges[cursors[child]] = parent;
                    cursors[child] += 1;
                }
            }
        }
        Ok(Self { offsets, edges })
    }

    /// Unprioritized Kahn traversal consuming `indegree`. Invokes `visit(node)`
    /// for every emitted node and returns `Ok(true)` iff the graph is acyclic.
    pub(super) fn kahn_visit(
        &self,
        mut indegree: Vec<usize>,
        mut visit: impl FnMut(usize),
    ) -> Result<bool, PackingError> {
        let len = self.len();
        if indegree.len() != len {
            return Err(PackingError::Projection);
        }
        let mut ready: Vec<usize> = indegree
            .iter()
            .enumerate()
            .filter_map(|(index, &degree)| (degree == 0).then_some(index))
            .collect();
        let mut remaining = len;
        while let Some(index) = ready.pop() {
            remaining = remaining.checked_sub(1).ok_or(PackingError::Projection)?;
            visit(index);
            for &child in &self[index] {
                let slot = indegree.get_mut(child).ok_or(PackingError::Projection)?;
                *slot = slot.checked_sub(1).ok_or(PackingError::Projection)?;
                if *slot == 0 {
                    ready.push(child);
                }
            }
        }
        Ok(remaining == 0)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &[usize]> {
        self.offsets
            .windows(2)
            .map(|bounds| &self.edges[bounds[0]..bounds[1]])
    }

    #[cfg(test)]
    pub(super) fn from_lists(
        lists: impl IntoIterator<Item = Vec<usize>>,
    ) -> Result<Self, PackingError> {
        let lists: Vec<_> = lists.into_iter().collect();
        let edges: Vec<_> = lists
            .iter()
            .enumerate()
            .flat_map(|(from, next)| next.iter().map(move |to| (from, *to)))
            .collect();
        Self::from_edges(lists.len(), &edges)
    }
}

/// Compact adjacency whose rows store primary (conditional) edges followed by
/// secondary (causal) edges, keeping both relations distinct even when two
/// endpoints share both edge kinds while avoiding duplicate causal adjacency.
pub(super) struct SplitLinks {
    links: Links,
    causal_starts: Option<Vec<usize>>,
}

#[expect(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "Endpoints are validated against len; offsets and causal_starts delimit valid row suffixes within links.edges."
)]
impl SplitLinks {
    pub(super) fn from_parts(
        len: usize,
        conditional: &[(usize, usize)],
        causal: &[(usize, usize)],
    ) -> Result<Self, PackingError> {
        if causal.is_empty() {
            return Ok(Self {
                links: Links::from_edges(len, conditional)?,
                causal_starts: None,
            });
        }
        let mut offsets = vec![0usize; len.checked_add(1).ok_or(PackingError::Arithmetic)?];
        for &(from, to) in conditional.iter().chain(causal.iter()) {
            if from >= len || to >= len {
                return Err(PackingError::Projection);
            }
            offsets[from + 1] = offsets[from + 1]
                .checked_add(1)
                .ok_or(PackingError::Arithmetic)?;
        }
        for index in 0..len {
            offsets[index + 1] = offsets[index + 1]
                .checked_add(offsets[index])
                .ok_or(PackingError::Arithmetic)?;
        }
        // Reuse the single per-row write cursor as `causal_starts`: fill
        // conditional edges, fill causal edges, then step back once per causal
        // edge to recover each row's exact conditional/causal boundary without
        // a fourth allocation.
        let mut causal_starts = offsets[..len].to_vec();
        let mut values = vec![0usize; offsets[len]];
        for &(from, to) in conditional {
            values[causal_starts[from]] = to;
            causal_starts[from] += 1;
        }
        for &(from, to) in causal {
            values[causal_starts[from]] = to;
            causal_starts[from] += 1;
        }
        for &(from, _) in causal {
            causal_starts[from] -= 1;
        }
        debug_assert!(
            causal_starts
                .iter()
                .enumerate()
                .all(|(node, &start)| offsets[node] <= start && start <= offsets[node + 1])
        );
        Ok(Self {
            links: Links {
                offsets,
                edges: values,
            },
            causal_starts: Some(causal_starts),
        })
    }

    pub(super) fn links(&self) -> &Links {
        &self.links
    }

    pub(super) fn has_causal(&self) -> bool {
        self.causal_starts.is_some()
    }

    pub(super) fn causal_children(&self, node: usize) -> &[usize] {
        let Some(starts) = &self.causal_starts else {
            return &[];
        };
        &self.links.edges[starts[node]..self.links.offsets[node + 1]]
    }
}

impl Index<usize> for Links {
    type Output = [usize];

    #[expect(
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects,
        reason = "Callers use indices from this graph. Private offsets have len + 1 elements and delimit valid edge slices."
    )]
    fn index(&self, index: usize) -> &Self::Output {
        &self.edges[self.offsets[index]..self.offsets[index + 1]]
    }
}

pub(super) struct Graph {
    pub(super) parents: Links,
    pub(super) children: Links,
    pub(super) ancestors: Vec<PackageAggregate>,
}

impl Graph {
    pub(super) fn check_independent(
        candidates: &[Candidate<'_>],
        max_ancestors: usize,
    ) -> Result<(), Error> {
        if max_ancestors == 0 && !candidates.is_empty() {
            return Err(Reject::ExceededMaximumAncestorsCount.into());
        }
        debug_assert!(
            candidates
                .iter()
                .all(|candidate| candidate.accepted.parents.is_empty()),
            "a parent-free capture cannot have a causal edge"
        );
        Ok(())
    }

    pub(super) fn build_links(
        candidates: &[Candidate<'_>],
    ) -> Result<(Links, Links, Vec<usize>), Error> {
        let len = candidates.len();
        let mut positions = fast_hash_map(len);
        let mut edge_count = 0usize;
        for (index, candidate) in candidates.iter().enumerate() {
            if positions
                .insert(candidate.owner.hash_bytes(), index)
                .is_some()
            {
                return Err(PackingError::Projection.into());
            }
            edge_count = edge_count
                .checked_add(candidate.accepted.parents.len())
                .ok_or(PackingError::Arithmetic)?;
        }
        let mut offsets = Vec::with_capacity(len.saturating_add(1));
        offsets.push(0);
        let mut edges = Vec::with_capacity(edge_count);
        let mut indegree = Vec::with_capacity(len);
        for candidate in candidates {
            indegree.push(candidate.accepted.parents.len());
            for parent in &candidate.accepted.parents {
                edges.push(*positions.get(parent).ok_or(PackingError::Projection)?);
            }
            offsets.push(edges.len());
        }
        drop(positions);
        // Parent rows retain accepted.parents' hash order. Transposition visits
        // children by candidate index, matching the original child row order.
        let parents = Links { offsets, edges };
        let children = parents.reversed();
        Ok((parents, children, indegree))
    }

    pub(super) fn check_acyclic(
        children: &Links,
        indegree: Vec<usize>,
    ) -> Result<Vec<usize>, PackingError> {
        let mut topological = Vec::with_capacity(children.len());
        // Finish a ready branch before starting another. This is only a graph
        // evaluation order; package priority defines the emitted block order.
        if !children.kahn_visit(indegree, |index| topological.push(index))? {
            return Err(PackingError::CausalCycle);
        }
        Ok(topological)
    }

    pub(super) fn build_topology(
        candidates: &[Candidate<'_>],
    ) -> Result<(Links, Links, Vec<usize>), Error> {
        let (parents, children, indegree) = Self::build_links(candidates)?;
        let topological = Self::check_acyclic(&children, indegree)?;
        Ok((parents, children, topological))
    }

    pub(super) fn new(candidates: &[Candidate<'_>], max_ancestors: usize) -> Result<Self, Error> {
        let (parents, children, topological) = Self::build_topology(candidates)?;
        let ancestors = ancestor_totals(candidates, &parents, &topological, max_ancestors)?;
        Ok(Self {
            parents,
            children,
            ancestors,
        })
    }
}

/// Evaluate totals after the whole causal graph has passed its cycle check.
/// One marked closure can survive unrelated single-parent evaluations, allowing
/// a later merge to reuse it without retaining every candidate's ancestor set.
#[expect(
    clippy::indexing_slicing,
    reason = "Graph construction validates every index and completes all parents before evaluating their child's totals."
)]
pub(super) fn ancestor_totals(
    candidates: &[Candidate<'_>],
    parents: &Links,
    topological: &[usize],
    limit: usize,
) -> Result<Vec<PackageAggregate>, Error> {
    let len = candidates.len();
    let mut totals = vec![PackageAggregate::default(); len];
    let mut marks = vec![usize::MAX; len];
    let mut cached: Option<usize> = None;
    // Per-node reverse parent cursor preserves exact DFS evaluation order
    // (and count-vs-arithmetic error priority) while bounding stack depth to O(V).
    let mut stack: Vec<std::slice::Iter<'_, usize>> = Vec::with_capacity(limit.min(len));
    // Every nonempty DAG starts with a root, so zero cannot admit its first
    // member. With a positive limit, singleton seeds fit the count bound.
    if limit == 0 && !topological.is_empty() {
        return Err(Reject::ExceededMaximumAncestorsCount.into());
    }
    // Each addition is one distinct member. Count precedes amount arithmetic.
    let include = |total: PackageAggregate, index: usize| -> Result<PackageAggregate, Error> {
        if total.entries >= limit {
            return Err(Reject::ExceededMaximumAncestorsCount.into());
        }
        total
            .checked_add(PackageAggregate::one(&candidates[index]))
            .ok_or_else(|| PackingError::Arithmetic.into())
    };
    for &index in topological {
        totals[index] = match parents[index] {
            [] => {
                marks[index] = index;
                cached = Some(index);
                PackageAggregate::one(&candidates[index])
            }
            [parent] => {
                let total = include(totals[parent], index)?;
                if cached == Some(parent) {
                    marks[index] = marks[parent];
                    cached = Some(index);
                }
                total
            }
            _ => {
                let (mut total, generation) =
                    match cached.filter(|tip| parents[index].contains(tip)) {
                        Some(tip) => (include(totals[tip], index)?, marks[tip]),
                        None => (PackageAggregate::one(&candidates[index]), index),
                    };
                marks[index] = generation;
                stack.clear();
                stack.push(parents[index].iter());
                while let Some(iter) = stack.last_mut() {
                    let Some(&parent) = iter.next_back() else {
                        stack.pop();
                        continue;
                    };
                    if marks[parent] == generation {
                        continue;
                    }
                    total = include(total, parent)?;
                    marks[parent] = generation;
                    if !parents[parent].is_empty() {
                        stack.push(parents[parent].iter());
                    }
                }
                cached = Some(index);
                total
            }
        };
    }
    Ok(totals)
}
