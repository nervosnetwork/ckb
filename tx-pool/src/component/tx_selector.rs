extern crate slab;
use crate::component::pool_map::PoolMap;
use crate::component::{entry::TxEntry, sort_key::AncestorsScoreSortKey};
use ckb_types::{core::Cycle, packed::ProposalShortId};
use multi_index_map::MultiIndexMap;
use std::collections::HashSet;

// A template data struct used to store modified entries when package txs
#[derive(MultiIndexMap, Clone)]
pub struct ModifiedTx {
    #[multi_index(hashed_unique)]
    pub id: ProposalShortId,
    #[multi_index(ordered_non_unique)]
    pub score: AncestorsScoreSortKey,
    pub inner: TxEntry,
}

impl MultiIndexModifiedTxMap {
    pub fn next_best_entry(&self) -> Option<&TxEntry> {
        self.iter_by_score().last().map(|x| &x.inner)
    }

    pub fn get(&self, id: &ProposalShortId) -> Option<&TxEntry> {
        self.get_by_id(id).map(|x| &x.inner)
    }

    pub fn contains_key(&self, id: &ProposalShortId) -> bool {
        self.get_by_id(id).is_some()
    }

    pub fn insert_entry(&mut self, entry: TxEntry) {
        let score = AncestorsScoreSortKey::from(&entry);
        self.insert(ModifiedTx {
            id: entry.proposal_short_id(),
            score,
            inner: entry,
        });
    }

    pub fn remove(&mut self, id: &ProposalShortId) -> Option<TxEntry> {
        self.remove_by_id(id).map(|x| x.inner)
    }
}

// Stop after a run of packages that cannot fit the remaining block capacity.
const MAX_CONSECUTIVE_FAILURES: usize = 4000;

enum PackageRejection {
    Capacity,
    UnproposedAncestor,
}

/// Selects proposed transactions together with their unselected ancestors.
///
/// The pool index ranks each entry by its own and its ancestor package's fee
/// rate. Selecting ancestors changes the remaining package, so affected
/// descendants use `modified_entries` until selected. Each iteration compares
/// the best modified entry with the next unchanged entry, then checks the
/// complete package's proposal eligibility and remaining size/cycle budget.
pub struct TxSelector<'a> {
    pool_map: &'a PoolMap,
    entries: Vec<TxEntry>,
    // modified_entries will store sorted packages after they are modified
    // because some of their txs are already in the block
    modified_entries: MultiIndexModifiedTxMap,
    // txs that packaged in block
    fetched_txs: HashSet<ProposalShortId>,
    // Keep track of entries that failed inclusion, to avoid duplicate work
    failed_txs: HashSet<ProposalShortId>,
}

impl<'a> TxSelector<'a> {
    pub fn new(pool_map: &'a PoolMap) -> TxSelector<'a> {
        TxSelector {
            entries: Vec::new(),
            pool_map,
            modified_entries: MultiIndexModifiedTxMap::default(),
            fetched_txs: HashSet::default(),
            failed_txs: HashSet::default(),
        }
    }

    /// find txs to commit, return TxEntry vector, total_size and total_cycles.
    pub fn txs_to_commit(
        mut self,
        size_limit: usize,
        cycles_limit: Cycle,
    ) -> (Vec<TxEntry>, usize, Cycle) {
        let mut size: usize = 0;
        let mut cycles: Cycle = 0;
        let mut consecutive_failed = 0;

        let mut iter = self
            .pool_map
            .sorted_proposed_iter()
            .filter(|entry| {
                entry.ancestors_size <= size_limit && entry.ancestors_cycles <= cycles_limit
            })
            .peekable();
        loop {
            let mut using_modified = false;

            if let Some(entry) = iter.peek()
                && self.skip_proposed_entry(&entry.proposal_short_id())
            {
                iter.next();
                continue;
            }

            // First try to find a new transaction in `proposed_pool` to evaluate.
            let tx_entry: TxEntry = match (iter.peek(), self.modified_entries.next_best_entry()) {
                (Some(entry), Some(best_modified)) => {
                    if &best_modified > entry {
                        using_modified = true;
                        best_modified.clone()
                    } else {
                        // worse than `proposed_pool`
                        iter.next().cloned().expect("peek guard")
                    }
                }
                (Some(_), None) => {
                    // Either no entry in `modified_entries`
                    iter.next().cloned().expect("peek guarded")
                }
                (None, Some(best_modified)) => {
                    // We're out of entries in `proposed`; use the entry from `modified_entries`
                    using_modified = true;
                    best_modified.clone()
                }
                (None, None) => {
                    break;
                }
            };

            let short_id = tx_entry.proposal_short_id();
            let package =
                match self.prepare_package(tx_entry, size, cycles, size_limit, cycles_limit) {
                    Ok(package) => package,
                    Err(reason) => {
                        if using_modified {
                            self.modified_entries.remove(&short_id);
                        }
                        self.failed_txs.insert(short_id.clone());
                        if matches!(reason, PackageRejection::UnproposedAncestor) {
                            for desc_id in self.pool_map.calc_descendants(&short_id) {
                                self.modified_entries.remove(&desc_id);
                                self.failed_txs.insert(desc_id);
                            }
                        }
                        // Proposal eligibility says nothing about remaining capacity.
                        if matches!(reason, PackageRejection::Capacity) {
                            consecutive_failed += 1;
                            if consecutive_failed > MAX_CONSECUTIVE_FAILURES {
                                break;
                            }
                        }
                        continue;
                    }
                };

            for (short_id, entry) in &package {
                let is_new = self.fetched_txs.insert(short_id.clone());
                debug_assert!(is_new, "prepared packages contain only unselected entries");
                cycles = cycles.saturating_add(entry.cycles);
                size = size.saturating_add(entry.size);
                self.modified_entries.remove(short_id);
            }

            self.update_modified_entries(&package);
            self.entries
                .extend(package.into_iter().map(|(_, entry)| entry));
            consecutive_failed = 0;
        }
        (self.entries, size, cycles)
    }

    // Check cost and proposal eligibility, then return each unselected member
    // exactly once in ancestor order, before selection mutates state. Keep the
    // prepared short IDs for selection and descendant updates to reuse.
    fn prepare_package(
        &self,
        tx_entry: TxEntry,
        size: usize,
        cycles: Cycle,
        size_limit: usize,
        cycles_limit: Cycle,
    ) -> Result<Vec<(ProposalShortId, TxEntry)>, PackageRejection> {
        let ancestors_ids = self.pool_map.calc_ancestors(&tx_entry.proposal_short_id());
        if ancestors_ids
            .iter()
            .any(|id| !self.pool_map.has_proposed(id))
        {
            return Err(PackageRejection::UnproposedAncestor);
        }

        if size.saturating_add(tx_entry.ancestors_size) > size_limit
            || cycles.saturating_add(tx_entry.ancestors_cycles) > cycles_limit
        {
            return Err(PackageRejection::Capacity);
        }

        let mut ancestors = ancestors_ids
            .iter()
            .filter_map(|id| {
                if self.fetched_txs.contains(id) {
                    None
                } else {
                    let entry = self.retrieve_entry(id);
                    debug_assert!(entry.is_some(), "pool should be consistent");
                    entry.map(|entry| (id.clone(), entry.clone()))
                }
            })
            .collect::<Vec<_>>();

        // Every remaining ancestor has a strictly smaller ancestor set than
        // its descendants. Pool mutations maintain these counts on both sides.
        ancestors.sort_unstable_by_key(|(_, entry)| entry.ancestors_count);
        ancestors.push((tx_entry.proposal_short_id(), tx_entry));
        Ok(ancestors)
    }

    fn retrieve_entry(&self, short_id: &ProposalShortId) -> Option<&TxEntry> {
        self.modified_entries
            .get(short_id)
            .or_else(|| self.pool_map.get_proposed(short_id))
    }

    // Skip entries in `proposed` that are already in a block or are present
    // in `modified_entries` (which implies that the mapTx ancestor state is
    // stale due to ancestor inclusion in the block)
    // Also skip transactions that we've already failed to add.
    fn skip_proposed_entry(&self, short_id: &ProposalShortId) -> bool {
        self.fetched_txs.contains(short_id)
            || self.modified_entries.contains_key(short_id)
            || self.failed_txs.contains(short_id)
    }

    /// Add descendants of given transactions to `modified_entries` with ancestor
    /// state updated assuming given transactions are inBlock.
    fn update_modified_entries(&mut self, already_added: &[(ProposalShortId, TxEntry)]) {
        for (id, entry) in already_added {
            let descendants = self.pool_map.calc_descendants(id);
            for desc_id in descendants.iter().filter(|id| {
                !self.fetched_txs.contains(id)
                    && !self.failed_txs.contains(id)
                    && self.pool_map.has_proposed(id)
            }) {
                if let Some(mut desc) = self
                    .modified_entries
                    .remove(desc_id)
                    .or_else(|| self.pool_map.get(desc_id).cloned())
                {
                    desc.sub_ancestor_weight(entry);
                    self.modified_entries.insert_entry(desc);
                }
            }
        }
    }
}
