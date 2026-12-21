//! Pure parent-first ordering for transaction cohorts.
//!
//! Reorg recovery and persisted startup replay share this algorithm. It owns
//! no pool state and performs no I/O, so neither service path has to depend on
//! the other's mutable authority merely to establish deterministic ordering.

use ckb_snapshot::Snapshot;
use ckb_store::ChainStore;
use ckb_types::{
    bytes::Bytes,
    core::{DepType, TransactionView, cell::parse_dep_group_data},
    packed::{Byte32, OutPoint},
    prelude::*,
};
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, hash_map::Entry as MapEntry},
};

/// Matches `ckb_types::core::cell::MAX_DEP_EXPANSION_LIMIT` so hostile or
/// oversized persisted dep-group payloads cannot cause unbounded edge growth.
const MAX_DEP_EXPANSION_LIMIT: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DependencySortError {
    Allocation(&'static str),
}

impl std::fmt::Display for DependencySortError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Allocation(context) => {
                write!(formatter, "dependency-sort allocation failed: {context}")
            }
        }
    }
}

impl std::error::Error for DependencySortError {}

/// Read cell data for a live on-chain cell from `snapshot`.
pub(crate) fn snapshot_live_cell_data(snapshot: &Snapshot, point: &OutPoint) -> Option<Bytes> {
    snapshot
        .have_cell(point)
        .then(|| snapshot.get_cell_data(point).map(|(data, _)| data))
        .flatten()
}

#[cfg(test)]
pub(crate) fn sort_transactions(
    transactions: &mut [TransactionView],
) -> Result<(), DependencySortError> {
    sort_by_dependencies(transactions, |transaction| transaction)
}

/// Topologically sort transaction-bearing items, preferring the earliest input
/// among ready entries. Already ordered input keeps its order, including any
/// read-before-spend precedence carried by a legacy snapshot. A cyclic input
/// keeps its original order; callers still revalidate every transaction during
/// replay. All fallible preparation finishes before the items are permuted.
#[cfg(test)]
pub(crate) fn sort_by_dependencies<T>(
    items: &mut [T],
    transaction: impl Fn(&T) -> &TransactionView,
) -> Result<(), DependencySortError> {
    sort_by_dependencies_with_cell_data(items, transaction, |_| None)
}

/// Like [`sort_by_dependencies`], additionally expanding `DepType::DepGroup`
/// cell dependencies against in-batch producers and `external_cell_data`
/// (such as an already-ordered accepted partition or live chain snapshot) so
/// dep-group member producers sort ahead of readers.
pub(crate) fn sort_by_dependencies_with_cell_data<T>(
    items: &mut [T],
    transaction: impl Fn(&T) -> &TransactionView,
    external_cell_data: impl Fn(&OutPoint) -> Option<Bytes>,
) -> Result<(), DependencySortError> {
    if items.len() <= 1 {
        return Ok(());
    }

    let Some(mut sorted) = dependency_order(items, transaction, external_cell_data)? else {
        return Ok(());
    };

    // sorted[destination] is its original source. Walk each permutation cycle,
    // placing that source and marking the destination complete as we go. The
    // final source is already in place after the preceding swaps. No item is
    // cloned, dropped or temporarily removed from the caller's slice.
    #[expect(
        clippy::indexing_slicing,
        reason = "A complete topological order is a permutation of the item indices, each emitted once."
    )]
    for start in 0..sorted.len() {
        let mut destination = start;
        loop {
            let source = std::mem::replace(&mut sorted[destination], destination);
            if source == start {
                break;
            }
            debug_assert_ne!(
                source, destination,
                "topological order revisited a completed index"
            );
            items.swap(destination, source);
            destination = source;
        }
    }
    Ok(())
}

struct DependencyGraph {
    in_degree: Vec<usize>,
    children: Vec<Vec<usize>>,
}

/// Complete all fallible ordering work before the caller permutes its items.
fn dependency_order<T>(
    items: &[T],
    transaction: impl Fn(&T) -> &TransactionView,
    external_cell_data: impl Fn(&OutPoint) -> Option<Bytes>,
) -> Result<Option<Vec<usize>>, DependencySortError> {
    let Some(graph) = build_dependency_graph(items, transaction, external_cell_data)? else {
        return Ok(None);
    };
    kahn_topological_order(graph.in_degree, &graph.children)
}

#[expect(
    clippy::indexing_slicing,
    reason = "Every parent and child index comes from `0..items.len()`, matching `in_degree` and `children`."
)]
fn build_dependency_graph<T>(
    items: &[T],
    transaction: impl Fn(&T) -> &TransactionView,
    external_cell_data: impl Fn(&OutPoint) -> Option<Bytes>,
) -> Result<Option<DependencyGraph>, DependencySortError> {
    // Canonical raw hashes identify the complete output vector. Keep the last
    // cohort member for duplicate hashes, including different witnesses.
    let mut producers: HashMap<Byte32, (usize, usize)> = HashMap::new();
    producers
        .try_reserve(items.len())
        .map_err(|_| DependencySortError::Allocation("producer index"))?;
    for (index, item) in items.iter().enumerate() {
        let tx = transaction(item);
        let outputs = tx.outputs().len();
        if outputs != 0 {
            producers.insert(tx.hash(), (index, outputs));
        }
    }
    let producer = |point: &OutPoint| {
        let output: u32 = point.index().unpack();
        producers
            .get(&point.tx_hash())
            .filter(|(_, outputs)| (output as usize) < *outputs)
            .map(|(index, _)| *index)
    };
    let batch_cell_data = |point: &OutPoint| -> Option<Bytes> {
        let parent = producer(point)?;
        let output: u32 = point.index().unpack();
        transaction(&items[parent])
            .outputs_data()
            .get(output as usize)
            .map(|bytes| bytes.raw_data())
    };

    // Allocate adjacency buffers lazily on the first discovered edge so
    // parent-free cohorts skip both graph buffers and Kahn's heap entirely.
    let mut graph: Option<DependencyGraph> = None;
    let dep_group_type = DepType::DepGroup.into();
    // Memoize expanded DepGroup member producer indices so shared dep-groups
    // (such as the genesis secp256k1 dep-group referenced by every transaction)
    // are read from `external_cell_data` and Molecule-parsed at most once.
    let mut dep_group_cache: HashMap<OutPoint, Vec<usize>> = HashMap::new();
    for (index, item) in items.iter().enumerate() {
        let tx = transaction(item);
        for point in tx.input_pts_iter() {
            if let Some(parent) = producer(&point)
                && parent != index
            {
                register_edge(&mut graph, items.len(), parent, index)?;
            }
        }
        let mut remaining_dep_slots = MAX_DEP_EXPANSION_LIMIT;
        for dep in tx.cell_deps_iter() {
            let point = dep.out_point();
            if let Some(parent) = producer(&point)
                && parent != index
            {
                register_edge(&mut graph, items.len(), parent, index)?;
            }
            if dep.dep_type() == dep_group_type && remaining_dep_slots > 0 {
                let member_parents = match dep_group_cache.entry(point) {
                    MapEntry::Occupied(entry) => entry.into_mut(),
                    MapEntry::Vacant(slot) => {
                        let expanded = batch_cell_data(slot.key())
                            .or_else(|| external_cell_data(slot.key()))
                            .and_then(|data| parse_dep_group_data(&data).ok())
                            .map(|members| {
                                members
                                    .into_iter()
                                    .take(MAX_DEP_EXPANSION_LIMIT)
                                    .filter_map(|member| producer(&member))
                                    .collect()
                            })
                            .unwrap_or_default();
                        slot.insert(expanded)
                    }
                };
                for &member_parent in member_parents.iter().take(remaining_dep_slots) {
                    remaining_dep_slots = remaining_dep_slots.saturating_sub(1);
                    if member_parent != index {
                        register_edge(&mut graph, items.len(), member_parent, index)?;
                    }
                }
            }
        }
    }

    // Both lookup tables drop on return before Kahn's sort allocates its buffers.
    Ok(graph)
}

#[expect(
    clippy::indexing_slicing,
    reason = "Every node and edge index was constructed within `0..in_degree.len()`."
)]
#[expect(
    clippy::arithmetic_side_effects,
    reason = "Each edge decrements `in_degree[child]` once, matching its earlier increment."
)]
fn kahn_topological_order(
    mut in_degree: Vec<usize>,
    children: &[Vec<usize>],
) -> Result<Option<Vec<usize>>, DependencySortError> {
    let mut ready = BinaryHeap::new();
    ready
        .try_reserve(in_degree.len())
        .map_err(|_| DependencySortError::Allocation("ready queue"))?;
    ready.extend(
        (0..in_degree.len())
            .filter(|&index| in_degree[index] == 0)
            .map(Reverse),
    );
    let mut sorted = Vec::new();
    sorted
        .try_reserve_exact(in_degree.len())
        .map_err(|_| DependencySortError::Allocation("sorted indexes"))?;
    while let Some(Reverse(index)) = ready.pop() {
        sorted.push(index);
        for &child in &children[index] {
            in_degree[child] -= 1;
            if in_degree[child] == 0 {
                ready.push(Reverse(child));
            }
        }
    }

    Ok((sorted.len() == in_degree.len()).then_some(sorted))
}

#[expect(
    clippy::indexing_slicing,
    reason = "Callers pass valid indices in `0..in_degree.len()`."
)]
#[expect(
    clippy::arithmetic_side_effects,
    reason = "In-degree equals the number of pushed child edges, bounded by available memory."
)]
fn register_edge(
    graph: &mut Option<DependencyGraph>,
    len: usize,
    parent: usize,
    child: usize,
) -> Result<(), DependencySortError> {
    let graph = match graph {
        Some(graph) => graph,
        None => {
            let mut in_degree = Vec::new();
            in_degree
                .try_reserve_exact(len)
                .map_err(|_| DependencySortError::Allocation("indegree"))?;
            in_degree.resize(len, 0usize);
            let mut children: Vec<Vec<usize>> = Vec::new();
            children
                .try_reserve_exact(len)
                .map_err(|_| DependencySortError::Allocation("child lists"))?;
            children.resize_with(len, Vec::new);
            graph.insert(DependencyGraph {
                in_degree,
                children,
            })
        }
    };
    graph.children[parent]
        .try_reserve(1)
        .map_err(|_| DependencySortError::Allocation("child-list growth"))?;
    graph.children[parent].push(child);
    graph.in_degree[child] += 1;
    Ok(())
}

#[cfg(test)]
#[path = "tests/dependency_sort.rs"]
mod tests;
