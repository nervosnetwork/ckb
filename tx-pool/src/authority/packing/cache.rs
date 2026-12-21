//! Incremental template packing caches owned by the sole template loop:
//! - `CachedProposals`: delta-updated hash map over `ProposalView`.
//! - `CachedGraph`: weak-identity cached causal `Graph`.
//! - `CachedPacked`: O(1) revision-keyed block packing reuse when no `Proposed`
//!   membership changed since the last template build.

use super::{
    Candidate, Graph, PackedSelection, PackingCompleteness, Selection, SelectionGraph,
    TemplatePackingLimits,
};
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
    packed::{Byte32, ProposalShortId, ProposalShortIdReader},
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

impl PackedKey {
    fn from_captured(captured: &Captured, max_ancestors: usize) -> Self {
        Self {
            view: captured.view,
            proposed_revision: captured.proposed_revision,
            max_ancestors,
        }
    }
}

/// Validated block DAO field paired with the exact cellbase identity it was
/// computed against. Recorded only when `BlockAssembler::calc_dao` retains all
/// packed transactions (`CheckedEntries::All`).
struct ValidatedDao {
    cellbase_hash: [u8; 32],
    dao: Byte32,
}

struct CachedPacked {
    key: PackedKey,
    built_limits: TemplatePackingLimits,
    completeness: PackingCompleteness,
    transactions: Vec<TxEntry>,
    owners: Vec<Weak<model::Entry>>,
    validated_dao: Option<ValidatedDao>,
}

impl CachedPacked {
    /// A cached packing result is exact for `limits` whenever `(view,
    /// proposed_revision, max_ancestors)` matches and either `limits` equals
    /// `built_limits` or the packing run proved `AllEligiblePacked` with
    /// `used <= limits`.
    fn matches(&self, key: PackedKey, limits: TemplatePackingLimits) -> bool {
        self.key == key
            && (self.built_limits == limits || self.completeness.matches_other_limits(limits))
    }

    fn upgrade_owners(
        &self,
        key: PackedKey,
        limits: TemplatePackingLimits,
    ) -> Option<Vec<Arc<model::Entry>>> {
        self.matches(key, limits)
            .then(|| {
                self.owners
                    .iter()
                    .map(Weak::upgrade)
                    .collect::<Option<Vec<_>>>()
            })
            .flatten()
    }

    fn dao_for(&self, cellbase_hash: [u8; 32]) -> Option<Byte32> {
        self.validated_dao
            .as_ref()
            .filter(|validated| validated.cellbase_hash == cellbase_hash)
            .map(|validated| validated.dao.clone())
    }
}

/// Owners backing the packed transactions of one template build.
///
/// Cache misses borrow directly from `Selection::candidates` using the already
/// validated selected indices without allocating a second owner vector or
/// bumping strong refcounts; cache hits hold the upgraded weak identities
/// retained by `CachedPacked`.
pub(in crate::authority) enum PackedOwners<'a> {
    Borrowed {
        candidates: &'a [Candidate<'a>],
        indices: Vec<usize>,
    },
    Upgraded(Vec<Arc<model::Entry>>),
}

impl PackedOwners<'_> {
    #[expect(
        clippy::indexing_slicing,
        reason = "Every borrowed index is bounds-checked against `candidates` when `PackedOwners` is constructed."
    )]
    pub(in crate::authority) fn iter(&self) -> impl Iterator<Item = &Arc<model::Entry>> {
        let len = match self {
            Self::Borrowed { indices, .. } => indices.len(),
            Self::Upgraded(owners) => owners.len(),
        };
        (0..len).map(move |pos| match self {
            Self::Borrowed {
                candidates,
                indices,
            } => candidates[indices[pos]].owner(),
            Self::Upgraded(owners) => &owners[pos],
        })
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
    ) -> Option<(&[TxEntry], Vec<Arc<model::Entry>>)> {
        let key = PackedKey {
            view,
            proposed_revision,
            max_ancestors,
        };
        let cached = self.packed.as_ref()?;
        let owners = cached.upgrade_owners(key, limits)?;
        Some((&cached.transactions, owners))
    }

    /// Return packed proposed transactions, an optional validated DAO field for
    /// `cellbase_hash` (when all cached transactions previously passed
    /// `calc_dao` untouched), and their owning entries.
    pub(in crate::authority) fn pack_transactions<'cache, 'sel>(
        &'cache mut self,
        selection: &'sel Selection<'sel>,
        captured: &Captured,
        max_ancestors: usize,
        limits: TemplatePackingLimits,
        cellbase_hash: [u8; 32],
    ) -> Result<(&'cache [TxEntry], Option<Byte32>, PackedOwners<'sel>), Error> {
        let key = PackedKey::from_captured(captured, max_ancestors);
        if let Some(owners) = self
            .packed
            .as_ref()
            .and_then(|cached| cached.upgrade_owners(key, limits))
        {
            let cached = self.packed.as_ref().ok_or(Error::Fault("packed cache"))?;
            return Ok((
                &cached.transactions,
                cached.dao_for(cellbase_hash),
                PackedOwners::Upgraded(owners),
            ));
        }
        let PackedSelection {
            transactions,
            indices,
            completeness,
        } = selection
            .for_block()
            .and_then(|block| block.pack_transactions_with_indices(limits))?;
        let candidates = selection.candidates();
        let mut weak_owners = Vec::with_capacity(indices.len());
        for &idx in &indices {
            let owner = candidates
                .get(idx)
                .ok_or(Error::Fault("packed candidate index"))?
                .owner();
            weak_owners.push(Arc::downgrade(owner));
        }
        let cached = self.packed.insert(CachedPacked {
            key,
            built_limits: limits,
            completeness,
            transactions,
            owners: weak_owners,
            validated_dao: None,
        });
        Ok((
            &cached.transactions,
            None,
            PackedOwners::Borrowed {
                candidates,
                indices,
            },
        ))
    }

    /// Record a validated all-pass `calc_dao` result on the active `CachedPacked`
    /// entry so subsequent `Pending`-only or uncle refreshes reuse both packed
    /// transactions and DAO without re-running `TransactionsChecker` or
    /// `DaoCalculator`.
    pub(in crate::authority) fn record_validated_dao(
        &mut self,
        captured: &Captured,
        max_ancestors: usize,
        cellbase_hash: [u8; 32],
        dao: Byte32,
    ) {
        let key = PackedKey::from_captured(captured, max_ancestors);
        if let Some(cached) = self.packed.as_mut().filter(|cached| cached.key == key) {
            cached.validated_dao = Some(ValidatedDao { cellbase_hash, dao });
        }
    }

    pub(in crate::authority) fn selection_captured<'a>(
        &mut self,
        captured: &'a Captured,
        max_ancestors: usize,
    ) -> Result<Selection<'a>, Error> {
        let key = PackedKey::from_captured(captured, max_ancestors);
        if self.packed.as_ref().is_some_and(|cached| cached.key != key) {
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
