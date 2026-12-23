//! One immutable causal graph compiled from the captured accepted owners,
//! paired with inclusive ancestor [`PackageAggregate`] totals for miner
//! package selection.

use super::{Candidate, PackageAggregate, PackingError};
use crate::{
    core::{
        entry::Error,
        graph::{Links, check_acyclic},
    },
    error::Reject,
    util::fast_hash_map,
};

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
        let parents = Links::from_validated_parts(offsets, edges)?;
        let children = parents.reversed()?;
        Ok((parents, children, indegree))
    }

    pub(super) fn check_acyclic(
        children: &Links,
        indegree: Vec<usize>,
    ) -> Result<Vec<usize>, PackingError> {
        check_acyclic(children, indegree)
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
