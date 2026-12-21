//! Causal parents determine proposal and package membership. Only the
//! selected transactions constrain one another's execution order.

mod cache;
mod graph;
mod ordering;
mod run;
mod traversal;

pub(super) use cache::Cache;
pub(super) use ordering::executable;

use super::model::{self, Accepted, Error, Status};
use super::store::DependencyFacts;
use crate::component::{
    entry::TxEntry,
    sort_key::{AncestorRank, AncestorsScoreSortKey, TransactionPriority},
};
use ckb_snapshot::Snapshot;
use ckb_types::{
    core::{Capacity, Cycle, tx_pool::get_transaction_weight},
    packed::{Byte32, ProposalShortId, ProposalShortIdReader},
    prelude::Reader,
};
use graph::{Graph, Links};
use ordering::CausalOrder;
use run::PackingRun;
use std::{cmp::Reverse, collections::BinaryHeap, sync::Arc};
use traversal::Traversal;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PackingError {
    Arithmetic,
    Projection,
    CausalCycle,
}
impl From<PackingError> for Error {
    fn from(error: PackingError) -> Self {
        match error {
            PackingError::Arithmetic => Error::Full("template arithmetic".into()),
            PackingError::Projection | PackingError::CausalCycle => Error::Fault("template graph"),
        }
    }
}

pub(super) struct Candidate<'a> {
    hash: &'a Byte32,
    proposal: ProposalShortIdReader<'a>,
    status: Status,
    arrival: u64,
    owner: &'a Arc<model::Entry>,
    pub(super) accepted: &'a Accepted,
}
impl<'a> Candidate<'a> {
    fn capture(owners: &'a [Arc<model::Entry>], snapshot: &Snapshot) -> Vec<Self> {
        let status = snapshot.proposals().status_lookup(owners.len());
        Self::capture_with(owners, status)
    }

    fn capture_with(
        owners: &'a [Arc<model::Entry>],
        status: impl Fn(ProposalShortIdReader<'_>) -> Status,
    ) -> Vec<Self> {
        owners
            .iter()
            .filter_map(|owner| {
                owner.accepted().map(|accepted| {
                    let proposal = owner.transaction.proposal_short_id_reader();
                    let phase = accepted.status_with(|| status(proposal));
                    Candidate {
                        hash: owner.transaction.hash_ref(),
                        proposal,
                        status: phase,
                        arrival: owner.arrival,
                        owner,
                        accepted,
                    }
                })
            })
            .collect()
    }

    pub(super) fn hash(&self) -> &Byte32 {
        self.hash
    }

    pub(super) fn owner(&self) -> &Arc<model::Entry> {
        self.owner
    }
}

enum SelectionGraph {
    /// Certified parent-free population (`state.children.is_empty()`): zero CSR
    /// edge/topological/ancestor arrays allocated.
    Independent,
    Dag(Arc<Graph>),
}

/// Candidate order is the graph's node order. Construction either compiles that
/// exact population or reuses a cache whose source identities match in order.
pub(super) struct Selection<'a> {
    candidates: Vec<Candidate<'a>>,
    graph: SelectionGraph,
    no_spent_deps: bool,
}
impl<'a> Selection<'a> {
    #[cfg(any(test, feature = "internal"))]
    pub(super) fn new(
        owners: &'a [Arc<model::Entry>],
        snapshot: &Snapshot,
        max_ancestors: usize,
    ) -> Result<Self, Error> {
        Self::new_with_facts(owners, snapshot, max_ancestors, DependencyFacts::default())
    }

    pub(super) fn new_with_facts(
        owners: &'a [Arc<model::Entry>],
        snapshot: &Snapshot,
        max_ancestors: usize,
        dependencies: DependencyFacts,
    ) -> Result<Self, Error> {
        let candidates = Candidate::capture(owners, snapshot);
        let graph = if dependencies.no_pool_parents {
            Graph::check_independent(&candidates, max_ancestors)?;
            SelectionGraph::Independent
        } else {
            SelectionGraph::Dag(Arc::new(Graph::new(&candidates, max_ancestors)?))
        };
        Ok(Self {
            candidates,
            graph,
            no_spent_deps: dependencies.no_spent_deps,
        })
    }

    pub(super) fn candidates(&self) -> &[Candidate<'a>] {
        &self.candidates
    }

    pub(super) fn is_independent(&self) -> bool {
        match &self.graph {
            SelectionGraph::Independent => true,
            SelectionGraph::Dag(graph) => graph.parents.is_empty(),
        }
    }

    fn dag(&self) -> Option<&Graph> {
        match &self.graph {
            SelectionGraph::Independent => None,
            SelectionGraph::Dag(graph) => Some(graph),
        }
    }

    fn priority(&self, status: Option<Status>) -> BinaryHeap<PackageOrderKey<'_>> {
        match &self.graph {
            SelectionGraph::Independent => BinaryHeap::from(
                self.candidates
                    .iter()
                    .enumerate()
                    .filter(|(_, candidate)| status.is_none_or(|status| candidate.status == status))
                    .map(|(index, candidate)| leaf_order_key(index, candidate))
                    .collect::<Vec<_>>(),
            ),
            SelectionGraph::Dag(graph) => BinaryHeap::from(
                self.candidates
                    .iter()
                    .zip(&graph.ancestors)
                    .enumerate()
                    .filter(|(_, (candidate, _))| {
                        status.is_none_or(|status| candidate.status == status)
                    })
                    .map(|(index, (candidate, &ancestors))| {
                        package_order_key(index, candidate, ancestors)
                    })
                    .collect::<Vec<_>>(),
            ),
        }
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "The priority heap contains only indices of this candidate slice."
    )]
    pub(super) fn candidates_by_score(&self) -> impl Iterator<Item = &Candidate<'a>> {
        let mut priority = self.priority(None);
        std::iter::from_fn(move || {
            priority
                .pop()
                .map(|(_, Reverse(index))| &self.candidates[index])
        })
    }

    /// Emit each Pending prerequisite before its consumer along with the
    /// candidate indices of the emitted proposals. Every prefix remains
    /// closed over Pending prerequisites, including after optional byte fitting.
    #[expect(
        clippy::indexing_slicing,
        reason = "Priority and prerequisite indices belong to this captured population."
    )]
    pub(super) fn proposal_short_ids_with_indices(
        &self,
        limit: u64,
    ) -> (Vec<ProposalShortId>, Vec<usize>) {
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        if limit == 0 {
            return (Vec::new(), Vec::new());
        }
        if self.is_independent() {
            let mut pending: Vec<_> = self
                .candidates
                .iter()
                .enumerate()
                .filter(|(_, candidate)| candidate.status == Status::Pending)
                .map(|(index, candidate)| leaf_order_key(index, candidate))
                .collect();
            if pending.is_empty() {
                return (Vec::new(), Vec::new());
            }
            if pending.len() > limit {
                pending.select_nth_unstable_by(limit, |a, b| b.cmp(a));
                pending.truncate(limit);
            }
            pending.sort_unstable_by(|a, b| b.cmp(a));
            let mut proposals = Vec::with_capacity(pending.len());
            let mut indices = Vec::with_capacity(pending.len());
            for (_, Reverse(index)) in pending {
                proposals.push(self.candidates[index].proposal.to_entity());
                indices.push(index);
            }
            return (proposals, indices);
        }
        let Some(graph) = self.dag() else {
            return (Vec::new(), Vec::new());
        };
        let mut priority = self.priority(Some(Status::Pending));
        let cap = limit.min(priority.len());
        let mut proposals = Vec::with_capacity(cap);
        let mut indices = Vec::with_capacity(cap);
        if priority.is_empty() {
            return (proposals, indices);
        }
        let mut visited = vec![false; self.candidates.len()];
        let mut stack = Vec::new();
        while let Some((_, Reverse(index))) = priority.pop() {
            if visited[index] {
                continue;
            }
            visited[index] = true;
            stack.push((index, graph.parents[index].iter()));
            while let Some((index, parents)) = stack.last_mut() {
                if let Some(&parent) = parents.next() {
                    if !visited[parent] {
                        visited[parent] = true;
                        stack.push((parent, graph.parents[parent].iter()));
                    }
                } else {
                    let node = *index;
                    let candidate = &self.candidates[node];
                    stack.pop();
                    // Gap and Proposed need no slot, but their Pending
                    // prerequisites must still be visited. Marks are shared
                    // across roots; each node and edge is traversed at most once.
                    if candidate.status == Status::Pending {
                        proposals.push(candidate.proposal.to_entity());
                        indices.push(node);
                        if proposals.len() == limit {
                            return (proposals, indices);
                        }
                    }
                }
            }
        }
        (proposals, indices)
    }

    /// Derive conditional read-before-spend edges (skipped in O(1) when
    /// `no_spent_deps` holds) and causal package order for block packing.
    pub(super) fn for_block(&self) -> Result<BlockSelection<'_, 'a>, PackingError> {
        let read_before_spend = self.read_before_spend()?;
        let order = if self.is_independent() {
            None
        } else {
            Some(self.causal_order()?)
        };
        Ok(BlockSelection {
            selection: self,
            read_before_spend,
            order,
        })
    }

    #[cfg(test)]
    fn candidate_index(&self) -> Result<std::collections::HashMap<Byte32, usize>, PackingError> {
        Ok(self
            .candidates
            .iter()
            .enumerate()
            .map(|(index, candidate)| (candidate.hash.clone(), index))
            .collect())
    }
}

/// Upper bound on consecutive oversized package attempts before ending greedy
/// block packing so adversarial large-tx tails cannot stall template refreshes.
const MAX_CONSECUTIVE_PACKING_FAILURES: usize = 4_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TemplatePackingLimits {
    serialized_bytes: usize,
    cycles: Cycle,
}
impl TemplatePackingLimits {
    pub(super) const fn new(serialized_bytes: usize, cycles: Cycle) -> Self {
        Self {
            serialized_bytes,
            cycles,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PackageAggregate {
    entries: usize,
    serialized_bytes: usize,
    cycles: Cycle,
    fee: Capacity,
}
impl PackageAggregate {
    fn one(candidate: &Candidate<'_>) -> Self {
        Self {
            entries: 1,
            serialized_bytes: candidate.accepted.size,
            cycles: candidate.accepted.scripts.cycles(),
            fee: candidate.accepted.fee,
        }
    }

    fn checked_add(self, incoming: Self) -> Option<Self> {
        Some(Self {
            entries: self.entries.checked_add(incoming.entries)?,
            serialized_bytes: self
                .serialized_bytes
                .checked_add(incoming.serialized_bytes)?,
            cycles: self.cycles.checked_add(incoming.cycles)?,
            fee: self.fee.safe_add(incoming.fee).ok()?,
        })
    }

    fn checked_sub(self, removed: Self) -> Option<Self> {
        Some(Self {
            entries: self.entries.checked_sub(removed.entries)?,
            serialized_bytes: self
                .serialized_bytes
                .checked_sub(removed.serialized_bytes)?,
            cycles: self.cycles.checked_sub(removed.cycles)?,
            fee: self.fee.safe_sub(removed.fee).ok()?,
        })
    }

    fn fits(self, limits: TemplatePackingLimits) -> bool {
        self.serialized_bytes <= limits.serialized_bytes && self.cycles <= limits.cycles
    }
}

type PackageOrderKey<'a> = (
    TransactionPriority<&'a Byte32, AncestorRank>,
    Reverse<usize>,
);

fn leaf_order_key<'a>(index: usize, candidate: &'a Candidate<'_>) -> PackageOrderKey<'a> {
    let weight =
        get_transaction_weight(candidate.accepted.size, candidate.accepted.scripts.cycles());
    (
        TransactionPriority {
            score: AncestorRank::from_leaf(candidate.accepted.fee, weight),
            arrival: candidate.arrival,
            hash: candidate.hash(),
        },
        Reverse(index),
    )
}

fn package_order_key<'a>(
    index: usize,
    candidate: &'a Candidate<'_>,
    aggregate: PackageAggregate,
) -> PackageOrderKey<'a> {
    let score = if aggregate.entries == 1 {
        let weight =
            get_transaction_weight(candidate.accepted.size, candidate.accepted.scripts.cycles());
        AncestorRank::from_leaf(candidate.accepted.fee, weight)
    } else {
        AncestorsScoreSortKey {
            fee: candidate.accepted.fee,
            weight: get_transaction_weight(
                candidate.accepted.size,
                candidate.accepted.scripts.cycles(),
            ),
            ancestors_fee: aggregate.fee,
            ancestors_weight: get_transaction_weight(aggregate.serialized_bytes, aggregate.cycles),
        }
        .rank()
    };
    (
        TransactionPriority {
            score,
            arrival: candidate.arrival,
            hash: candidate.hash(),
        },
        Reverse(index),
    )
}

/// Packing output with pre-RBS resource usage and completeness metadata for
/// exact `CachedPacked` reuse across shrinking or growing block limits.
pub(super) struct PackedSelection {
    pub(super) transactions: Vec<TxEntry>,
    pub(super) indices: Vec<usize>,
    pub(super) used_bytes: usize,
    pub(super) used_cycles: Cycle,
    pub(super) has_unpacked_proposed: bool,
}

/// Prepared block-packing view over an immutable [`Selection`]. Conditional
/// read-before-spend constraints are applied only after block membership is fixed.
pub(super) struct BlockSelection<'selection, 'owner> {
    selection: &'selection Selection<'owner>,
    order: Option<CausalOrder>,
    read_before_spend: Vec<(usize, usize)>,
}

impl BlockSelection<'_, '_> {
    #[cfg(test)]
    pub(super) fn proposal_short_ids(&self, limit: u64) -> Vec<ProposalShortId> {
        self.selection.proposal_short_ids_with_indices(limit).0
    }

    #[cfg(any(test, feature = "internal"))]
    pub(super) fn pack_transactions(
        self,
        limits: TemplatePackingLimits,
    ) -> Result<Vec<TxEntry>, PackingError> {
        self.pack_transactions_with_indices(limits)
            .map(|packed| packed.transactions)
    }

    pub(super) fn pack_transactions_with_indices(
        self,
        limits: TemplatePackingLimits,
    ) -> Result<PackedSelection, PackingError> {
        self.pack_transactions_bounded(limits, MAX_CONSECUTIVE_PACKING_FAILURES)
    }

    #[cfg(test)]
    fn pack_transactions_with_failure_bound(
        self,
        limits: TemplatePackingLimits,
        max_consecutive_failures: usize,
    ) -> Result<Vec<TxEntry>, PackingError> {
        self.pack_transactions_bounded(limits, max_consecutive_failures)
            .map(|packed| packed.transactions)
    }

    fn pack_transactions_bounded(
        self,
        limits: TemplatePackingLimits,
        max_consecutive_failures: usize,
    ) -> Result<PackedSelection, PackingError> {
        let outcome = if let Some(order) = &self.order {
            let Some(run) = PackingRun::new(self.selection, order, limits)? else {
                return Ok(PackedSelection {
                    transactions: Vec::new(),
                    indices: Vec::new(),
                    used_bytes: 0,
                    used_cycles: 0,
                    has_unpacked_proposed: !order.eligible.is_empty(),
                });
            };
            run.pack(max_consecutive_failures)?
        } else {
            run::pack_independent(self.selection, limits, max_consecutive_failures)?
        };
        let (transactions, indices) = self
            .selection
            .order_selected_with_indices(outcome.selected, self.read_before_spend)?;
        Ok(PackedSelection {
            transactions,
            indices,
            used_bytes: outcome.used_bytes,
            used_cycles: outcome.used_cycles,
            has_unpacked_proposed: outcome.has_unpacked_proposed,
        })
    }
}

#[cfg(test)]
#[path = "tests/packing.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/packing_graph.rs"]
mod graph_tests;

#[cfg(test)]
#[path = "tests/packing_proposals.rs"]
mod proposal_tests;
