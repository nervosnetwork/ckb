//! Incremental template packing caches owned by the sole template loop:
//! - `CachedProposals`: delta-updated hash map over `ProposalView`.
//! - `CachedGraph`: weak-identity cached causal `Graph`.
//! - `CachedPacked`: O(1) revision-keyed weak-owner block packing reuse when no
//!   `Proposed` membership changed since the last template build.

use super::{
    Candidate, Graph, PackOutcome, PackingCompleteness, Selection, SelectionGraph,
    TemplatePackingLimits,
};
use crate::{
    authority::{
        model::{self, Error, Status},
        store::{Captured, DependencyFacts},
    },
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
/// packed transactions without filtering.
struct ValidatedDao {
    cellbase_hash: [u8; 32],
    dao: Byte32,
}

impl ValidatedDao {
    fn new(cellbase_hash: [u8; 32], dao: Byte32) -> Self {
        Self { cellbase_hash, dao }
    }

    fn dao_for(&self, cellbase_hash: [u8; 32]) -> Option<Byte32> {
        (self.cellbase_hash == cellbase_hash).then(|| self.dao.clone())
    }
}

struct CachedPacked {
    key: PackedKey,
    built_limits: TemplatePackingLimits,
    completeness: PackingCompleteness,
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
}

/// Optional reuse by the sole template loop. Weak source identities retain no
/// retired transaction payload; proposal phase is recomputed for every capture.
#[derive(Default)]
pub(in crate::authority) struct Cache {
    pub(super) graph: Option<CachedGraph>,
    proposals: CachedProposals,
    packed: Option<CachedPacked>,
}

/// Scoped template-packing session borrowing [`Cache`] for one [`Captured`] cut.
///
/// Encapsulates proposal selection, `CachedPacked` lookup/update, and
/// `ValidatedDao` caching behind one cohesive boundary so callers never manage
/// cache keys or DAO invalidation manually.
pub(in crate::authority) struct PackingSession<'cache, 'captured> {
    selection: Selection<'captured>,
    key: PackedKey,
    packed: &'cache mut Option<CachedPacked>,
}

impl<'captured> PackingSession<'_, 'captured> {
    pub(in crate::authority) fn proposals(
        &self,
        limit: usize,
    ) -> Vec<&'captured Arc<model::Entry>> {
        self.selection.proposals(limit)
    }

    /// Pack eligible `Proposed` owners within `limits` and resolve their block
    /// DAO field, reusing both cached packed owners and any validated DAO
    /// computed for `cellbase_hash` on this `(view, proposed_revision)` cut.
    /// Records the DAO only when `calc_dao` retains every packed owner.
    pub(in crate::authority) fn pack_with_dao<E: From<Error>>(
        &mut self,
        limits: TemplatePackingLimits,
        cellbase_hash: [u8; 32],
        calc_dao: impl FnOnce(&mut Vec<Arc<model::Entry>>) -> Result<Byte32, E>,
    ) -> Result<(Vec<Arc<model::Entry>>, Byte32), E> {
        let (mut owners, validated_dao) = self.pack_owners(limits).map_err(E::from)?;
        if let Some(dao) = validated_dao
            .as_ref()
            .and_then(|cached| cached.dao_for(cellbase_hash))
        {
            return Ok((owners, dao));
        }
        let original_len = owners.len();
        let dao = calc_dao(&mut owners)?;
        if owners.len() == original_len {
            *validated_dao = Some(ValidatedDao::new(cellbase_hash, dao.clone()));
        }
        Ok((owners, dao))
    }

    fn pack_owners(
        &mut self,
        limits: TemplatePackingLimits,
    ) -> Result<(Vec<Arc<model::Entry>>, &mut Option<ValidatedDao>), Error> {
        if let Some(owners) = self
            .packed
            .as_ref()
            .and_then(|cached| cached.upgrade_owners(self.key, limits))
        {
            let cached = self.packed.as_mut().ok_or(Error::Fault("packed cache"))?;
            return Ok((owners, &mut cached.validated_dao));
        }
        let PackOutcome {
            selected,
            completeness,
        } = self.selection.pack_indices(limits)?;
        let candidates = self.selection.candidates();
        let mut owners = Vec::with_capacity(selected.len());
        let mut weak_owners = Vec::with_capacity(selected.len());
        for idx in selected {
            let owner = candidates
                .get(idx)
                .ok_or(Error::Fault("packed candidate index"))?
                .owner();
            owners.push(Arc::clone(owner));
            weak_owners.push(Arc::downgrade(owner));
        }
        let cached = self.packed.insert(CachedPacked {
            key: self.key,
            built_limits: limits,
            completeness,
            owners: weak_owners,
            validated_dao: None,
        });
        Ok((owners, &mut cached.validated_dao))
    }
}

impl Cache {
    /// Start one scoped packing session for `captured`, updating incremental
    /// proposal statuses and invalidating stale packed/DAO entries automatically.
    pub(in crate::authority) fn begin<'cache, 'captured>(
        &'cache mut self,
        captured: &'captured Captured,
        max_ancestors: usize,
    ) -> Result<PackingSession<'cache, 'captured>, Error> {
        let key = PackedKey::from_captured(captured, max_ancestors);
        if self.packed.as_ref().is_some_and(|cached| cached.key != key) {
            self.packed = None;
        }
        let selection = Self::build_selection(
            &mut self.graph,
            &mut self.proposals,
            &captured.owners,
            &captured.snapshot,
            max_ancestors,
            captured.dependencies,
        )?;
        Ok(PackingSession {
            selection,
            key,
            packed: &mut self.packed,
        })
    }

    #[cfg(test)]
    pub(in crate::authority) fn selection<'a>(
        &mut self,
        owners: &'a [Arc<model::Entry>],
        snapshot: &Snapshot,
        max_ancestors: usize,
    ) -> Result<Selection<'a>, Error> {
        Self::build_selection(
            &mut self.graph,
            &mut self.proposals,
            owners,
            snapshot,
            max_ancestors,
            DependencyFacts::default(),
        )
    }

    #[cfg(test)]
    pub(in crate::authority) fn cached_packed(
        &self,
        view: u64,
        proposed_revision: u64,
        max_ancestors: usize,
        limits: TemplatePackingLimits,
    ) -> Option<Vec<Arc<model::Entry>>> {
        let key = PackedKey {
            view,
            proposed_revision,
            max_ancestors,
        };
        self.packed.as_ref()?.upgrade_owners(key, limits)
    }

    #[cfg(test)]
    pub(in crate::authority) fn pack_owners(
        &mut self,
        selection: &Selection<'_>,
        captured: &Captured,
        max_ancestors: usize,
        limits: TemplatePackingLimits,
    ) -> Result<Vec<Arc<model::Entry>>, Error> {
        let key = PackedKey::from_captured(captured, max_ancestors);
        if let Some(owners) = self
            .packed
            .as_ref()
            .and_then(|cached| cached.upgrade_owners(key, limits))
        {
            return Ok(owners);
        }
        let PackOutcome {
            selected,
            completeness,
        } = selection.pack_indices(limits)?;
        let candidates = selection.candidates();
        let mut owners = Vec::with_capacity(selected.len());
        let mut weak_owners = Vec::with_capacity(selected.len());
        for idx in selected {
            let owner = candidates
                .get(idx)
                .ok_or(Error::Fault("packed candidate index"))?
                .owner();
            owners.push(Arc::clone(owner));
            weak_owners.push(Arc::downgrade(owner));
        }
        self.packed = Some(CachedPacked {
            key,
            built_limits: limits,
            completeness,
            owners: weak_owners,
            validated_dao: None,
        });
        Ok(owners)
    }

    #[cfg(test)]
    pub(in crate::authority) fn selection_captured<'a>(
        &mut self,
        captured: &'a Captured,
        max_ancestors: usize,
    ) -> Result<Selection<'a>, Error> {
        let key = PackedKey::from_captured(captured, max_ancestors);
        if self.packed.as_ref().is_some_and(|cached| cached.key != key) {
            self.packed = None;
        }
        Self::build_selection(
            &mut self.graph,
            &mut self.proposals,
            &captured.owners,
            &captured.snapshot,
            max_ancestors,
            captured.dependencies,
        )
    }

    fn build_selection<'a>(
        cached_graph: &mut Option<CachedGraph>,
        proposals: &mut CachedProposals,
        owners: &'a [Arc<model::Entry>],
        snapshot: &Snapshot,
        max_ancestors: usize,
        dependencies: DependencyFacts,
    ) -> Result<Selection<'a>, Error> {
        proposals.update(snapshot.proposals());
        let candidates = Candidate::capture_with(owners, |id| proposals.status(id));
        let graph = if dependencies.no_pool_parents {
            *cached_graph = None;
            Graph::check_independent(&candidates, max_ancestors)?;
            SelectionGraph::Independent
        } else {
            let dag = match cached_graph {
                Some(cached) if cached.matches(&candidates, max_ancestors) => {
                    Arc::clone(&cached.graph)
                }
                _ => {
                    // Release obsolete derivations before building their replacement.
                    *cached_graph = None;
                    let dag = Arc::new(Graph::new(&candidates, max_ancestors)?);
                    *cached_graph = Some(CachedGraph {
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
