//! Incremental template packing caches owned by the sole template loop:
//! - `CachedProposals`: delta-updated hash map over `ProposalView`.
//! - `CachedGraph`: weak-identity cached causal `Graph`.
//! - `CachedPacked`: O(1) revision-keyed block packing reuse when no `Proposed`
//!   membership changed since the last template build.

use super::{Candidate, Graph, PackedSelection, Selection, SelectionGraph, TemplatePackingLimits};
use crate::{
    authority::{
        model::{self, Error, Status},
        store::{Captured, DependencyFacts},
    },
    component::entry::TxEntry,
    util::FastHashMap,
};
use ckb_proposal_table::ProposalView;
use ckb_snapshot::Snapshot;
use ckb_types::{
    packed::{ProposalShortId, ProposalShortIdReader},
    prelude::Reader,
};
use std::sync::{Arc, Weak};

/// Incremental hash-indexed projection of `ProposalView` owned by the sole
/// template loop. Direct successor transitions apply only changed short IDs
/// via `ProposalView::status_changes_all_raw` without traversing the persistent
/// tree or allocating packed `ProposalShortId` buffers.
#[derive(Default)]
struct CachedProposals {
    view: ProposalView,
    statuses: FastHashMap<[u8; ProposalShortId::TOTAL_SIZE], Status>,
}

impl CachedProposals {
    fn update(&mut self, next: &ProposalView) {
        for (key, _, after) in self.view.status_changes_all_raw(next) {
            if after == Status::Pending {
                self.statuses.remove(&key);
            } else {
                self.statuses.insert(key, after);
            }
        }
        self.view = next.clone();
    }

    fn status(&self, id: ProposalShortIdReader<'_>) -> Status {
        if self.statuses.is_empty() {
            return Status::Pending;
        }
        let mut key = [0u8; ProposalShortId::TOTAL_SIZE];
        key.copy_from_slice(id.as_slice());
        self.statuses.get(&key).copied().unwrap_or(Status::Pending)
    }
}

pub(super) struct CachedGraph {
    pub(super) graph: Arc<Graph>,
    sources: Vec<Weak<model::Entry>>,
    max_ancestors: usize,
}

impl CachedGraph {
    fn matches(&self, candidates: &[Candidate<'_>], max_ancestors: usize) -> bool {
        self.max_ancestors == max_ancestors
            && self.sources.len() == candidates.len()
            && self
                .sources
                .iter()
                .zip(candidates)
                .all(|(source, candidate)| source.as_ptr() == Arc::as_ptr(candidate.owner))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PackedKey {
    view: u64,
    proposed_revision: u64,
    max_ancestors: usize,
}

struct CachedPacked {
    key: PackedKey,
    built_limits: TemplatePackingLimits,
    used_bytes: usize,
    used_cycles: u64,
    has_unpacked_proposed: bool,
    transactions: Vec<TxEntry>,
    owners: Vec<Weak<model::Entry>>,
}

impl CachedPacked {
    /// A cached packing result is exact for `limits` whenever:
    /// - `(view, proposed_revision, max_ancestors)` matches, and either
    /// - `limits` equals `built_limits` exactly, or
    /// - the packed prefix still fits inside `limits` AND either every eligible
    ///   Proposed transaction was already packed or `limits` did not expand
    ///   beyond `built_limits` (so no skipped transaction could newly fit).
    fn matches(&self, key: PackedKey, limits: TemplatePackingLimits) -> bool {
        if self.key != key {
            return false;
        }
        if self.built_limits == limits {
            return true;
        }
        self.used_bytes <= limits.serialized_bytes
            && self.used_cycles <= limits.cycles
            && (!self.has_unpacked_proposed
                || (limits.serialized_bytes <= self.built_limits.serialized_bytes
                    && limits.cycles <= self.built_limits.cycles))
    }
}

/// Owners backing the packed transactions of one template build.
///
/// Cache misses borrow directly from `Selection::candidates` without allocating
/// a cloned `Vec<Arc<Entry>>` or bumping strong refcounts; cache hits hold the
/// upgraded weak identities retained by `CachedPacked`.
pub(in crate::authority) enum PackedOwners<'a> {
    Borrowed {
        candidates: &'a [Candidate<'a>],
        indices: Vec<usize>,
    },
    Upgraded(Vec<Arc<model::Entry>>),
}

pub(in crate::authority) enum PackedOwnersIter<'a> {
    Borrowed {
        candidates: &'a [Candidate<'a>],
        indices: std::slice::Iter<'a, usize>,
    },
    Upgraded(std::slice::Iter<'a, Arc<model::Entry>>),
}

impl<'a> Iterator for PackedOwnersIter<'a> {
    type Item = &'a Arc<model::Entry>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Borrowed {
                candidates,
                indices,
            } => loop {
                let idx = *indices.next()?;
                if let Some(candidate) = candidates.get(idx) {
                    return Some(candidate.owner());
                }
            },
            Self::Upgraded(iter) => iter.next(),
        }
    }
}

impl<'a> PackedOwners<'a> {
    pub(in crate::authority) fn iter(&'a self) -> PackedOwnersIter<'a> {
        match self {
            Self::Borrowed {
                candidates,
                indices,
            } => PackedOwnersIter::Borrowed {
                candidates,
                indices: indices.iter(),
            },
            Self::Upgraded(owners) => PackedOwnersIter::Upgraded(owners.iter()),
        }
    }
}

/// Optional reuse by the sole template loop. Weak source identities retain no
/// retired transaction payload; proposal phase is recomputed for every capture.
#[derive(Default)]
pub(in crate::authority) struct Cache {
    pub(super) graph: Option<CachedGraph>,
    proposals: CachedProposals,
    packed: Option<CachedPacked>,
}

impl Cache {
    #[cfg(test)]
    pub(in crate::authority) fn selection<'a>(
        &mut self,
        owners: &'a [Arc<model::Entry>],
        snapshot: &Snapshot,
        max_ancestors: usize,
    ) -> Result<Selection<'a>, Error> {
        self.selection_with(owners, snapshot, max_ancestors, DependencyFacts::default())
    }

    #[cfg(test)]
    pub(in crate::authority) fn cached_packed(
        &self,
        view: u64,
        proposed_revision: u64,
        max_ancestors: usize,
        limits: TemplatePackingLimits,
    ) -> Option<(Vec<TxEntry>, Vec<Arc<model::Entry>>)> {
        let key = PackedKey {
            view,
            proposed_revision,
            max_ancestors,
        };
        let cached = self
            .packed
            .as_ref()
            .filter(|entry| entry.matches(key, limits))?;
        let owners = cached
            .owners
            .iter()
            .map(Weak::upgrade)
            .collect::<Option<Vec<_>>>()?;
        Some((cached.transactions.clone(), owners))
    }

    /// Return packed proposed transactions and their owning entries, reusing
    /// `CachedPacked` whenever `(view, proposed_revision, max_ancestors)` matches,
    /// the cached result remains exact for `limits`, and every owner is live.
    pub(in crate::authority) fn pack_transactions<'a>(
        &mut self,
        selection: &'a Selection<'a>,
        captured: &Captured,
        max_ancestors: usize,
        limits: TemplatePackingLimits,
    ) -> Result<(Vec<TxEntry>, PackedOwners<'a>), Error> {
        let key = PackedKey {
            view: captured.view,
            proposed_revision: captured.proposed_revision,
            max_ancestors,
        };
        if let Some(cached) = self
            .packed
            .as_ref()
            .filter(|entry| entry.matches(key, limits))
            && let Some(owners) = cached
                .owners
                .iter()
                .map(Weak::upgrade)
                .collect::<Option<Vec<_>>>()
        {
            return Ok((cached.transactions.clone(), PackedOwners::Upgraded(owners)));
        }
        let PackedSelection {
            transactions: selected,
            indices,
            used_bytes,
            used_cycles,
            has_unpacked_proposed,
        } = selection
            .for_block()
            .and_then(|block| block.pack_transactions_with_indices(limits))?;
        let candidates = selection.candidates();
        let weak_owners = indices
            .iter()
            .filter_map(|&idx| candidates.get(idx).map(|c| Arc::downgrade(c.owner())))
            .collect();
        self.packed = Some(CachedPacked {
            key,
            built_limits: limits,
            used_bytes,
            used_cycles,
            has_unpacked_proposed,
            transactions: selected.clone(),
            owners: weak_owners,
        });
        Ok((
            selected,
            PackedOwners::Borrowed {
                candidates,
                indices,
            },
        ))
    }

    pub(in crate::authority) fn selection_captured<'a>(
        &mut self,
        captured: &'a Captured,
        max_ancestors: usize,
    ) -> Result<Selection<'a>, Error> {
        if self.packed.as_ref().is_some_and(|cached| {
            cached.key.view != captured.view
                || cached.key.proposed_revision != captured.proposed_revision
                || cached.key.max_ancestors != max_ancestors
        }) {
            self.packed = None;
        }
        self.selection_with(
            &captured.owners,
            &captured.snapshot,
            max_ancestors,
            captured.dependencies,
        )
    }

    fn selection_with<'a>(
        &mut self,
        owners: &'a [Arc<model::Entry>],
        snapshot: &Snapshot,
        max_ancestors: usize,
        dependencies: DependencyFacts,
    ) -> Result<Selection<'a>, Error> {
        self.proposals.update(snapshot.proposals());
        let candidates = Candidate::capture_with(owners, |id| self.proposals.status(id));
        let graph = if dependencies.no_pool_parents {
            self.graph = None;
            Graph::check_independent(&candidates, max_ancestors)?;
            SelectionGraph::Independent
        } else {
            let dag = match &self.graph {
                Some(cached) if cached.matches(&candidates, max_ancestors) => {
                    Arc::clone(&cached.graph)
                }
                _ => {
                    // Release obsolete derivations before building their replacement.
                    self.graph = None;
                    let dag = Arc::new(Graph::new(&candidates, max_ancestors)?);
                    self.graph = Some(CachedGraph {
                        graph: Arc::clone(&dag),
                        sources: candidates
                            .iter()
                            .map(|candidate| Arc::downgrade(candidate.owner))
                            .collect(),
                        max_ancestors,
                    });
                    dag
                }
            };
            SelectionGraph::Dag(dag)
        };
        Ok(Selection {
            candidates,
            graph,
            no_spent_deps: dependencies.no_spent_deps,
        })
    }
}
