//! Conditional read-before-spend edges, joint executability checks,
//! prioritized topological ordering, and persistence replay ordering.

use super::{GraphError, Links, check_acyclic};
use crate::{
    core::{
        capture::DependencyFacts,
        entry::{Accepted, Entry, Error, OutPointKey},
    },
    util::fast_hash_map,
};
use ckb_types::core::TransactionView;
use std::{cmp::Reverse, collections::BinaryHeap, sync::Arc};

/// Derive read-before-spend edges directly from a lightweight cloneable
/// borrowed view without materializing an intermediate `&Accepted` vector.
pub(crate) fn conditional_edges<'a>(
    members: impl Iterator<Item = Result<(usize, &'a Accepted), GraphError>> + Clone,
) -> Result<Vec<(usize, usize)>, GraphError> {
    let mut inputs = 0usize;
    for member in members.clone() {
        let (_, entry) = member?;
        inputs = inputs
            .checked_add(entry.resolution.inputs.len())
            .ok_or(GraphError::Arithmetic)?;
    }
    let mut spenders = fast_hash_map(inputs);
    for member in members.clone() {
        let (index, entry) = member?;
        // Accepted resolution preserves every input's outpoint and order.
        for input in &entry.resolution.inputs {
            if spenders
                .insert(OutPointKey::from_out_point(&input.out_point), index)
                .is_some()
            {
                return Err(GraphError::Projection);
            }
        }
    }
    let mut edges = Vec::new();
    for member in members {
        let (reader, entry) = member?;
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

/// A multi-parent join or late producer can turn individually valid optional
/// readers and spenders into mandatory ancestors of one transaction. Reject
/// admission whenever the union of causal and read-before-spend edges
/// restricted to `members` contains a cycle.
pub(crate) fn executable(members: &[([u8; 32], &Accepted)]) -> Result<bool, GraphError> {
    let mut edges = conditional_edges(
        members
            .iter()
            .enumerate()
            .map(|(index, (_, accepted))| Ok((index, *accepted))),
    )?;
    if edges.is_empty() {
        return Ok(true);
    }
    let mut indegree = vec![0usize; members.len()];
    for &(from, to) in &edges {
        let degree = indegree.get_mut(to).ok_or(GraphError::Projection)?;
        *degree = degree.checked_add(1).ok_or(GraphError::Arithmetic)?;
        let _ = from;
    }
    let mut indices = fast_hash_map(members.len());
    for (index, (hash, _)) in members.iter().enumerate() {
        indices.insert(*hash, index);
    }
    for (index, (_, member)) in members.iter().enumerate() {
        for parent in &member.parents {
            let parent = *indices.get(parent).ok_or(GraphError::Projection)?;
            edges.push((parent, index));
            let degree = indegree.get_mut(index).ok_or(GraphError::Projection)?;
            *degree = degree.checked_add(1).ok_or(GraphError::Arithmetic)?;
        }
    }
    let graph = Links::from_edges(members.len(), &edges)?;
    graph.kahn_visit(indegree, |_| {})
}

pub(crate) struct TopologicalOrder {
    pub(crate) ordered: Vec<usize>,
    pub(crate) complete: bool,
}

/// Visit every active node in priority order. An unvisited cycle makes the
/// returned order incomplete (`complete == false`).
impl TopologicalOrder {
    pub(crate) fn from_active<K: Ord>(
        len: usize,
        is_active: impl Fn(usize) -> bool,
        children: &Links,
        priority: impl Fn(usize) -> K,
    ) -> Result<Self, GraphError> {
        if children.len() != len {
            return Err(GraphError::Projection);
        }
        let mut indegree = vec![0usize; len];
        let mut remaining = 0usize;
        for (parent, next) in children.iter().enumerate() {
            if !is_active(parent) {
                continue;
            }
            remaining = remaining.saturating_add(1);
            for &child in next {
                if !is_active(child) {
                    continue;
                }
                let degree = indegree.get_mut(child).ok_or(GraphError::Projection)?;
                *degree = degree.checked_add(1).ok_or(GraphError::Arithmetic)?;
            }
        }
        Self::from_indegree(is_active, children, None, indegree, remaining, priority)
    }

    pub(crate) fn from_indegree<K: Ord>(
        is_active: impl Fn(usize) -> bool,
        children: &Links,
        extra: Option<&Links>,
        mut indegree: Vec<usize>,
        mut remaining: usize,
        priority: impl Fn(usize) -> K,
    ) -> Result<Self, GraphError> {
        if indegree.len() != children.len()
            || extra.is_some_and(|other| other.len() != children.len())
        {
            return Err(GraphError::Projection);
        }
        let mut ordered = Vec::with_capacity(remaining);
        let mut ready = Vec::new();
        for (index, &degree) in indegree.iter().enumerate() {
            if degree == 0 && is_active(index) {
                ready.push((priority(index), Reverse(index)));
            }
        }
        let mut ready = BinaryHeap::from(ready);
        while let Some((_, Reverse(index))) = ready.pop() {
            remaining = remaining.checked_sub(1).ok_or(GraphError::Projection)?;
            ordered.push(index);
            let outgoing = children[index]
                .iter()
                .chain(extra.map_or(&[][..], |other| &other[index]).iter());
            for &child in outgoing {
                if !is_active(child) {
                    continue;
                }
                let degree = indegree.get_mut(child).ok_or(GraphError::Projection)?;
                *degree = degree.checked_sub(1).ok_or(GraphError::Projection)?;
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

/// Build persistence replay order directly from accepted owners without
/// computing miner selection ancestor aggregates or dropping conditional cycles.
pub(crate) fn replay_transactions(
    owners: &[Arc<Entry>],
    dependencies: DependencyFacts,
) -> Result<Vec<TransactionView>, Error> {
    let accepted_owners: Vec<(&Arc<Entry>, &Accepted)> = owners
        .iter()
        .filter_map(|owner| owner.accepted().map(|accepted| (owner, accepted)))
        .collect();
    if dependencies.no_pool_parents {
        return Ok(replay_order(
            &accepted_owners,
            None,
            dependencies.no_spent_deps,
        )?);
    }
    let len = accepted_owners.len();
    let mut positions = fast_hash_map(len);
    let mut edge_count = 0usize;
    for (index, (owner, accepted)) in accepted_owners.iter().enumerate() {
        if positions.insert(owner.hash_bytes(), index).is_some() {
            return Err(GraphError::Projection.into());
        }
        edge_count = edge_count
            .checked_add(accepted.parents.len())
            .ok_or(GraphError::Arithmetic)?;
    }
    let mut offsets = Vec::with_capacity(len.saturating_add(1));
    offsets.push(0);
    let mut edges = Vec::with_capacity(edge_count);
    let mut indegree = Vec::with_capacity(len);
    for (_, accepted) in &accepted_owners {
        indegree.push(accepted.parents.len());
        for parent in &accepted.parents {
            edges.push(*positions.get(parent).ok_or(GraphError::Projection)?);
        }
        offsets.push(edges.len());
    }
    drop(positions);
    let parents = Links::from_validated_parts(offsets, edges)?;
    let children = parents.reversed()?;
    Ok(replay_order(
        &accepted_owners,
        Some((&children, indegree)),
        dependencies.no_spent_deps,
    )?)
}

/// Persist every accepted body in dependency order, regardless of proposal
/// phase. All owners participate here, including readers outside the current
/// block. When conditional cycles exist, retain unresolved bodies in causal
/// order for fresh admission rather than applying block-selection eviction.
#[expect(
    clippy::indexing_slicing,
    reason = "Boundary check verifies dag.children.len() == dag.indegree.len() == members.len() and Links invariants bound every index to 0..len."
)]
pub(crate) fn replay_order(
    members: &[(&Arc<Entry>, &Accepted)],
    dag: Option<(&Links, Vec<usize>)>,
    no_spent_deps: bool,
) -> Result<Vec<TransactionView>, GraphError> {
    let len = members.len();
    if let Some((children, indegree)) = &dag
        && (children.len() != len || indegree.len() != len)
    {
        return Err(GraphError::Projection);
    }
    let arrival_of = |index: usize| members[index].0.arrival;
    let collect_txs = |indices: Vec<usize>| -> Result<Vec<TransactionView>, GraphError> {
        indices
            .into_iter()
            .map(|index| {
                members
                    .get(index)
                    .map(|(owner, _)| owner.transaction.as_ref().clone())
                    .ok_or(GraphError::Projection)
            })
            .collect()
    };
    let mut edges = if no_spent_deps {
        Vec::new()
    } else {
        conditional_edges(
            members
                .iter()
                .enumerate()
                .map(|(index, (_, accepted))| Ok((index, *accepted))),
        )?
    };
    if edges.is_empty() && dag.as_ref().is_none_or(|(children, _)| children.is_empty()) {
        let mut ordered: Vec<usize> = (0..len).collect();
        ordered.sort_unstable_by_key(|&index| (arrival_of(index), index));
        return collect_txs(ordered);
    }
    if edges.is_empty()
        && let Some((children, indegree)) = dag
    {
        let result = TopologicalOrder::from_indegree(
            |_| true,
            children,
            None,
            indegree,
            len,
            |index| Reverse(arrival_of(index)),
        )?;
        if !result.complete {
            return Err(GraphError::CausalCycle);
        }
        return collect_txs(result.ordered);
    }
    edges.sort_unstable();
    edges.dedup();
    let conditional = Links::from_edges(len, &edges)?;
    let causal_children = dag.as_ref().map(|(children, _)| *children);
    let result = if let Some((children, mut indegree)) = dag {
        for &(_, to) in &edges {
            let degree = indegree.get_mut(to).ok_or(GraphError::Projection)?;
            *degree = degree.checked_add(1).ok_or(GraphError::Arithmetic)?;
        }
        TopologicalOrder::from_indegree(
            |_| true,
            children,
            Some(&conditional),
            indegree,
            len,
            |index| Reverse(arrival_of(index)),
        )?
    } else {
        TopologicalOrder::from_active(
            len,
            |_| true,
            &conditional,
            |index| Reverse(arrival_of(index)),
        )?
    };
    let mut ordered = result.ordered;
    if !result.complete {
        let mut remaining = vec![true; len];
        for &index in &ordered {
            let slot = remaining.get_mut(index).ok_or(GraphError::Projection)?;
            *slot = false;
        }
        if let Some(children) = causal_children {
            let causal_indegree: Vec<usize> = members
                .iter()
                .map(|(_, accepted)| accepted.parents.len())
                .collect();
            let topological = check_acyclic(children, causal_indegree)?;
            for index in topological {
                if *remaining.get(index).ok_or(GraphError::Projection)? {
                    ordered.push(index);
                }
            }
        } else {
            ordered.extend(
                remaining
                    .iter()
                    .enumerate()
                    .filter_map(|(index, &unresolved)| unresolved.then_some(index)),
            );
        }
    }
    collect_txs(ordered)
}
