//! Shared pure transaction-graph algorithms: CSR adjacency, Kahn acyclicity,
//! ancestor closure traversal, conditional read-before-spend edges, joint
//! executability, and persistence replay ordering.
//!
//! Operates exclusively on immutable [`super::entry`] facts with zero
//! dependence on live `AuthorityState`, packing strategy, or SCC cycle breaking.

mod ancestors;
mod links;
mod ordering;

pub(in crate::core) use ancestors::visit_ancestors;
pub(crate) use ancestors::{
    accepted, aggregates, aggregates_slice, causal_cycle, entry_snapshot, overflow,
    walk_ancestor_keys,
};
pub(in crate::core) use links::check_acyclic;
pub(crate) use links::{CausalGraph, Links, SplitLinks};
#[cfg(test)]
pub(crate) use ordering::replay_order;
pub(crate) use ordering::{TopologicalOrder, conditional_edges, executable, replay_transactions};

use super::entry::Error;
use crate::util::FastHashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GraphError {
    Arithmetic,
    Projection,
    CausalCycle,
}

impl From<GraphError> for Error {
    fn from(error: GraphError) -> Self {
        match error {
            GraphError::Arithmetic => Error::Full("template arithmetic".into()),
            GraphError::Projection | GraphError::CausalCycle => Error::Fault("template graph"),
        }
    }
}

/// Cardinality of `removed ∪ late_descendants`, shared by admission validation
/// and eviction mutation-budget checks.
pub(crate) fn affected_count(
    removed: &FastHashSet<[u8; 32]>,
    late_descendants: &FastHashSet<[u8; 32]>,
) -> usize {
    removed
        .len()
        .saturating_add(late_descendants.difference(removed).count())
}
