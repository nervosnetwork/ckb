//! Compact CSR graph adjacency (`Links`, `SplitLinks`), unified causal-graph
//! builder (`CausalGraph`), and Kahn acyclicity validation shared by admission
//! executability, persistence replay, and packing.

use super::GraphError;
use crate::util::fast_hash_map;
use std::{collections::BTreeSet, ops::Index};

/// Immutable adjacency with every endpoint in `0..len()`. Construction checks
/// external edges; traversal can use their indices in equally sized work arrays.
pub(crate) struct Links {
    offsets: Vec<usize>,
    edges: Vec<usize>,
}

/// Validated immutable causal graph (`parents` CSR, transposed `children` CSR,
/// and exact per-node `indegree`), guaranteed by construction to have matching
/// node counts and all endpoints strictly within `0..len`.
pub(crate) struct CausalGraph {
    pub(crate) parents: Links,
    pub(crate) children: Links,
    pub(crate) indegree: Vec<usize>,
}

impl CausalGraph {
    /// Build a validated causal graph directly from borrowed `(hash, parents)`
    /// views. Rejects duplicate identities, missing parents, and edge-count
    /// overflow in one pass; parent rows retain `BTreeSet` hash order and
    /// transposed child rows retain ascending candidate-index order.
    pub(crate) fn build<'a, T>(
        items: &'a [T],
        hash_of: impl Fn(&'a T) -> [u8; 32],
        parents_of: impl Fn(&'a T) -> &'a BTreeSet<[u8; 32]>,
    ) -> Result<Self, GraphError> {
        let len = items.len();
        let mut positions = fast_hash_map(len);
        let mut edge_count = 0usize;
        for (index, item) in items.iter().enumerate() {
            if positions.insert(hash_of(item), index).is_some() {
                return Err(GraphError::Projection);
            }
            edge_count = edge_count
                .checked_add(parents_of(item).len())
                .ok_or(GraphError::Arithmetic)?;
        }
        let mut offsets = Vec::with_capacity(len.saturating_add(1));
        offsets.push(0);
        let mut edges = Vec::with_capacity(edge_count);
        let mut indegree = Vec::with_capacity(len);
        for item in items {
            let item_parents = parents_of(item);
            indegree.push(item_parents.len());
            for parent in item_parents {
                edges.push(*positions.get(parent).ok_or(GraphError::Projection)?);
            }
            offsets.push(edges.len());
        }
        drop(positions);
        // Construction guarantees offsets[0] == 0, monotonic offsets ending at
        // edges.len(), len == items.len() == indegree.len(), and every edge
        // drawn from `positions` in `0..len`.
        let parents = Links { offsets, edges };
        let children = parents.reversed()?;
        Ok(Self {
            parents,
            children,
            indegree,
        })
    }

    pub(crate) fn check_acyclic(self) -> Result<(Links, Links, Vec<usize>), GraphError> {
        let topological = check_acyclic(&self.children, self.indegree)?;
        Ok((self.parents, self.children, topological))
    }
}

impl Links {
    pub(crate) fn is_empty(&self) -> bool {
        self.edges.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    /// Build compact CSR adjacency directly in place using `offsets` as write
    /// cursors and shifting them right by one slot once filled, avoiding a
    /// temporary `cursors` buffer and third rewind pass. Passing a non-empty
    /// `second` edge slice automatically snapshots the exact split boundary
    /// between primary and secondary edges in each row.
    #[expect(
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects,
        reason = "Endpoints are validated against len; prefix sums and in-place cursors stay strictly within offsets[..=len] and values[..total]."
    )]
    fn build_csr(
        len: usize,
        first: impl Iterator<Item = (usize, usize)> + Clone,
        second: Option<&[(usize, usize)]>,
    ) -> Result<(Self, Option<Vec<usize>>), GraphError> {
        let second = second.filter(|edges| !edges.is_empty());
        let mut offsets = vec![0usize; len.checked_add(1).ok_or(GraphError::Arithmetic)?];
        for (from, to) in first.clone().chain(second.into_iter().flatten().copied()) {
            if from >= len || to >= len {
                return Err(GraphError::Projection);
            }
            offsets[from + 1] = offsets[from + 1]
                .checked_add(1)
                .ok_or(GraphError::Arithmetic)?;
        }
        for index in 0..len {
            offsets[index + 1] = offsets[index + 1]
                .checked_add(offsets[index])
                .ok_or(GraphError::Arithmetic)?;
        }
        let mut values = vec![0usize; offsets[len]];
        for (from, to) in first {
            values[offsets[from]] = to;
            offsets[from] += 1;
        }
        let split = if let Some(second_edges) = second {
            let split = offsets[..len].to_vec();
            for &(from, to) in second_edges {
                values[offsets[from]] = to;
                offsets[from] += 1;
            }
            Some(split)
        } else {
            None
        };
        if len > 0 {
            offsets.copy_within(0..len, 1);
            offsets[0] = 0;
        }
        Ok((
            Self {
                offsets,
                edges: values,
            },
            split,
        ))
    }

    pub(crate) fn from_edges(len: usize, edges: &[(usize, usize)]) -> Result<Self, GraphError> {
        Self::build_csr(len, edges.iter().copied(), None).map(|(links, _)| links)
    }

    /// Transpose all edges into compact adjacency. Incoming rows stay sorted
    /// because source indices are visited in ascending order.
    pub(crate) fn reversed(&self) -> Result<Self, GraphError> {
        let transposed = self
            .iter()
            .enumerate()
            .flat_map(|(parent, children)| children.iter().map(move |&child| (child, parent)));
        Self::build_csr(self.len(), transposed, None).map(|(links, _)| links)
    }

    /// Transpose only edges `(u, v)` whose source `u` is listed in `nodes` and
    /// whose target `v` is active in `in_subset`. Offset tables stay `O(len)`
    /// for direct local-index addressing while edge scanning and storage scale
    /// with `|E(subset)|`.
    #[expect(
        clippy::indexing_slicing,
        reason = "in_subset.len() == self.len() is validated above, and Links construction guarantees every target child < self.len()."
    )]
    pub(crate) fn reversed_subset(
        &self,
        in_subset: &[bool],
        nodes: &[usize],
    ) -> Result<Self, GraphError> {
        let len = self.len();
        if in_subset.len() != len || nodes.iter().any(|&node| node >= len) {
            return Err(GraphError::Projection);
        }
        let transposed = nodes.iter().copied().flat_map(|parent| {
            self[parent]
                .iter()
                .copied()
                .filter(|&child| in_subset[child])
                .map(move |child| (child, parent))
        });
        Self::build_csr(len, transposed, None).map(|(links, _)| links)
    }

    /// Unprioritized Kahn traversal consuming `indegree`. Invokes `visit(node)`
    /// for every emitted node and returns `Ok(true)` iff the graph is acyclic.
    pub(crate) fn kahn_visit(
        &self,
        mut indegree: Vec<usize>,
        mut visit: impl FnMut(usize),
    ) -> Result<bool, GraphError> {
        let len = self.len();
        if indegree.len() != len {
            return Err(GraphError::Projection);
        }
        let mut ready: Vec<usize> = indegree
            .iter()
            .enumerate()
            .filter_map(|(index, &degree)| (degree == 0).then_some(index))
            .collect();
        let mut remaining = len;
        while let Some(index) = ready.pop() {
            remaining = remaining.checked_sub(1).ok_or(GraphError::Projection)?;
            visit(index);
            for &child in &self[index] {
                let slot = indegree.get_mut(child).ok_or(GraphError::Projection)?;
                *slot = slot.checked_sub(1).ok_or(GraphError::Projection)?;
                if *slot == 0 {
                    ready.push(child);
                }
            }
        }
        Ok(remaining == 0)
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "Links construction guarantees offsets.len() == len + 1, monotonic bounds, and offsets[len] == edges.len()."
    )]
    pub(crate) fn iter(&self) -> impl Iterator<Item = &[usize]> + Clone {
        self.offsets
            .windows(2)
            .map(|bounds| &self.edges[bounds[0]..bounds[1]])
    }
}

/// Compact adjacency whose rows store primary (conditional) edges followed by
/// secondary (causal) edges, keeping both relations distinct even when two
/// endpoints share both edge kinds while avoiding duplicate causal adjacency.
pub(crate) struct SplitLinks {
    links: Links,
    causal_starts: Option<Vec<usize>>,
}

impl SplitLinks {
    pub(crate) fn from_parts(
        len: usize,
        conditional: &[(usize, usize)],
        causal: &[(usize, usize)],
    ) -> Result<Self, GraphError> {
        let (links, causal_starts) =
            Links::build_csr(len, conditional.iter().copied(), Some(causal))?;
        debug_assert!(causal_starts.as_ref().is_none_or(|starts| {
            starts.len() == len
                && starts.iter().enumerate().all(|(node, &start)| {
                    links.offsets.get(node).copied() <= Some(start)
                        && Some(start) <= links.offsets.get(node.saturating_add(1)).copied()
                })
        }));
        Ok(Self {
            links,
            causal_starts,
        })
    }

    pub(crate) fn links(&self) -> &Links {
        &self.links
    }

    #[expect(
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects,
        reason = "SplitLinks::from_parts enforces causal_starts.len() == len and offsets[node] <= causal_starts[node] <= offsets[node + 1] <= edges.len(); callers pass validated node indices in 0..len."
    )]
    pub(crate) fn causal_children(&self, node: usize) -> &[usize] {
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
        reason = "Links construction enforces offsets.len() == len + 1 and monotonic bounds within edges; callers pass validated node indices in 0..len."
    )]
    fn index(&self, index: usize) -> &Self::Output {
        &self.edges[self.offsets[index]..self.offsets[index + 1]]
    }
}

/// Validate causal acyclicity via Kahn traversal, returning one topological order.
pub(in crate::core) fn check_acyclic(
    children: &Links,
    indegree: Vec<usize>,
) -> Result<Vec<usize>, GraphError> {
    let mut topological = Vec::with_capacity(children.len());
    if !children.kahn_visit(indegree, |index| topological.push(index))? {
        return Err(GraphError::CausalCycle);
    }
    Ok(topological)
}
