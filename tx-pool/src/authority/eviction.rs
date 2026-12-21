//! Unified capacity eviction over `AuthorityState`'s global lower-bound index.
//!
//! The index stores only the owner's fee rate and tie-breakers. The proposal
//! window and surviving descendants determine its rank at eviction time.

use super::{
    budget::Amount,
    membership::{Aggregate, affected_count},
    model::{Accepted, Entry, Error, Status},
    state::AuthorityState,
};
use crate::{
    constants::MAX_POOL_MUTATION_CANDIDATES,
    error::Reject,
    util::{FastHashMap, FastHashSet, fast_hash_map},
};
use ckb_types::core::{FeeRate, tx_pool::get_transaction_weight};
#[cfg(test)]
use ckb_types::{packed::Byte32, prelude::Unpack};
use std::ops::Bound::{Included, Unbounded};
use std::sync::Arc;

/// The stable part of the order. At any fixed status a leaf has this rank
/// relative to other leaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct EvictionKey {
    fee: FeeRate,
    arrival: u64,
    pub(super) hash: [u8; 32],
}

impl EvictionKey {
    pub(super) fn new(value: &Accepted, arrival: u64, hash: [u8; 32]) -> Self {
        Self {
            fee: own_fee_rate(value),
            arrival,
            hash,
        }
    }

    fn at_status(self, status: Status) -> EvictionRank {
        EvictionRank {
            status,
            fee: self.fee,
            descendants: 1,
            arrival: self.arrival,
            hash: self.hash,
        }
    }

    fn in_view(self, state: &AuthorityState) -> Result<EvictionRank, Error> {
        let owner = state
            .owner(&self.hash)
            .ok_or(Error::Fault("eviction bound missing owner"))?;
        let status = owner
            .accepted()
            .ok_or(Error::Stale)?
            .status(&owner.transaction, &state.snapshot);
        Ok(self.at_status(status))
    }
}

/// Smaller ranks are evicted first: pending before gap before proposed, then
/// lower fee rate, fewer descendants, earlier arrival and smaller hash.
/// Capacity trimming selects the minimum eligible family.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct EvictionRank {
    pub(super) status: Status,
    pub(super) fee: FeeRate,
    pub(super) descendants: usize,
    pub(super) arrival: u64,
    pub(super) hash: [u8; 32],
}

impl EvictionRank {
    #[cfg(test)]
    pub(super) fn for_accepted(
        value: &Accepted,
        status: Status,
        descendants: Aggregate,
        arrival: u64,
        hash: &Byte32,
    ) -> Self {
        EvictionKey::new(value, arrival, hash.unpack())
            .at_status(status)
            .with_descendants(descendants)
    }

    fn with_descendants(self, descendants: Aggregate) -> Self {
        let descendants_rate = FeeRate::calculate(
            descendants.fee(),
            get_transaction_weight(descendants.bytes, descendants.cycles),
        );
        Self {
            fee: self.fee.max(descendants_rate),
            descendants: descendants.count,
            ..self
        }
    }
}

/// The minimum advances as cheaper statuses leave the virtual pool.
/// Proposed is already the last status, so its population is immaterial.
struct RemainingStatuses {
    pending: usize,
    gap: usize,
}

impl RemainingStatuses {
    fn new(state: &AuthorityState) -> Result<Self, Error> {
        let pending = state
            .pending_count()
            .ok_or(Error::Fault("inconsistent proposal counts"))?;
        Ok(Self {
            pending,
            gap: state.gap_count,
        })
    }

    fn minimum(&self) -> Status {
        if self.pending > 0 {
            Status::Pending
        } else if self.gap > 0 {
            Status::Gap
        } else {
            Status::Proposed
        }
    }

    fn remove(&mut self, status: Status) -> Result<(), Error> {
        let count = match status {
            Status::Pending => &mut self.pending,
            Status::Gap => &mut self.gap,
            Status::Proposed => return Ok(()),
        };
        *count = count
            .checked_sub(1)
            .ok_or(Error::Fault("inconsistent proposal counts"))?;
        Ok(())
    }
}

pub(super) fn own_fee_rate(value: &Accepted) -> FeeRate {
    FeeRate::calculate(
        value.fee,
        get_transaction_weight(value.size, value.scripts.cycles()),
    )
}

/// Capacity refusals report the owner's own rate, even when its family
/// determined the eviction order.
pub(super) fn capacity_rejection(value: &Accepted) -> Reject {
    let rate = own_fee_rate(value);
    Reject::Full(format!("the fee_rate for this transaction is: {rate}"))
}

enum SelectedVictim {
    Leaf([u8; 32]),
    /// An unchanged family whose live closure already satisfied both rank and
    /// budget; members are materialized only if it wins the round.
    UnchangedFamily([u8; 32]),
    Family(Vec<[u8; 32]>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProtectedUpdate {
    Subtract,
    Keep,
}

/// Pre-derived metadata for the admission candidate being protected and ranked
/// during capacity eviction.
pub(super) struct EvictionCandidate<'a> {
    pub(super) entry: &'a Entry,
    pub(super) status: Status,
    pub(super) own: Aggregate,
    pub(super) ancestors: &'a FastHashSet<[u8; 32]>,
}

/// Stack-local planner holding virtual eviction state across rounds of one
/// admission without allocating persistent indexes.
struct EvictionPlanner<'a> {
    state: &'a AuthorityState,
    candidate_hash: [u8; 32],
    candidate_accepted: &'a Accepted,
    candidate_status: Status,
    candidate_bound: EvictionRank,
    candidate_own: Aggregate,
    candidate_rank: EvictionRank,
    late_entries: &'a FastHashMap<[u8; 32], Arc<Entry>>,
    late_descendants: &'a FastHashSet<[u8; 32]>,
    removed: &'a mut FastHashSet<[u8; 32]>,
    excess: Amount,
    remaining: RemainingStatuses,
    all_pending: bool,
    seek_pending: bool,
    first_pending: Option<&'a EvictionKey>,
    first_possible: Option<&'a EvictionKey>,
    /// Roots whose closure cannot fit in `MAX_POOL_MUTATION_CANDIDATES` stay
    /// unaffordable across later rounds: evicting a descendant moves it into
    /// `removed`, so `|removed ∪ late_descendants ∪ closure|` never shrinks.
    skipped: FastHashSet<[u8; 32]>,
    /// Strict ancestors of any removed owner whose cached descendant aggregate
    /// must be recomputed from surviving members.
    affected: FastHashSet<[u8; 32]>,
    /// Exact virtual descendant aggregates for every protected ancestor; lookup
    /// per candidate is O(1) while retirement updates walk strict ancestors.
    protected_totals: FastHashMap<[u8; 32], Aggregate>,
    base_touched: usize,
    anc_scratch: FastHashSet<[u8; 32]>,
    stack_scratch: Vec<[u8; 32]>,
}

impl<'a> EvictionPlanner<'a> {
    fn new(
        state: &'a AuthorityState,
        candidate: EvictionCandidate<'a>,
        late_entries: &'a FastHashMap<[u8; 32], Arc<Entry>>,
        late_descendants: &'a FastHashSet<[u8; 32]>,
        removed: &'a mut FastHashSet<[u8; 32]>,
        excess: Amount,
    ) -> Result<Self, Error> {
        let candidate_hash = candidate.entry.hash_bytes();
        let candidate_accepted = candidate.entry.accepted().ok_or(Error::Stale)?;
        let candidate_status = candidate.status;
        let candidate_own = candidate.own;
        let remaining = RemainingStatuses::new(state)?;
        // Replacements can only raise the minimum. Reject before building families.
        if candidate_status < remaining.minimum() {
            return Err(capacity_rejection(candidate_accepted).into());
        }
        let candidate_bound =
            EvictionKey::new(candidate_accepted, candidate.entry.arrival, candidate_hash)
                .at_status(candidate_status);
        let all_pending = state.gap_count == 0 && state.proposed_count == 0;
        let seek_pending = !all_pending && candidate_status == Status::Pending;
        let first_possible = if seek_pending {
            state.pending_eviction_start.as_ref()
        } else {
            None
        };
        let base_touched = affected_count(removed, late_descendants);

        let mut protected_totals = fast_hash_map(candidate.ancestors.len());
        for &anc in candidate.ancestors {
            if anc != candidate_hash {
                let total = state
                    .descendant_aggregate(&anc)?
                    .checked_add(candidate_own)
                    .ok_or_else(|| Error::Full("membership aggregate arithmetic".into()))?;
                protected_totals.insert(anc, total);
            }
        }

        let mut planner = Self {
            state,
            candidate_hash,
            candidate_accepted,
            candidate_status,
            candidate_bound,
            candidate_own,
            candidate_rank: candidate_bound,
            late_entries,
            late_descendants,
            removed,
            excess,
            remaining,
            all_pending,
            seek_pending,
            first_pending: None,
            first_possible,
            skipped: FastHashSet::default(),
            affected: FastHashSet::default(),
            protected_totals,
            base_touched,
            anc_scratch: FastHashSet::default(),
            stack_scratch: Vec::new(),
        };
        planner.candidate_rank = planner.compute_candidate_rank()?;
        planner.account_initial_removals_and_late_descendants()?;
        Ok(planner)
    }

    fn reject(&self) -> Error {
        capacity_rejection(self.candidate_accepted).into()
    }

    fn add_owner(&self, total: Aggregate, hash: &[u8; 32]) -> Result<Aggregate, Error> {
        let entry = self.state.owners.get(hash).ok_or(Error::Stale)?;
        total
            .checked_add(Aggregate::one(entry.accepted().ok_or(Error::Stale)?))
            .ok_or_else(|| Error::Full("membership aggregate arithmetic".into()))
    }

    fn compute_candidate_rank(&self) -> Result<EvictionRank, Error> {
        let total = self
            .late_descendants
            .iter()
            .filter(|hash| !self.removed.contains(*hash))
            .try_fold(self.candidate_own, |sum, hash| self.add_owner(sum, hash))?;
        Ok(self.candidate_bound.with_descendants(total))
    }

    fn invalidate_ancestors(
        &mut self,
        hash: &[u8; 32],
        own: Aggregate,
        protected: ProtectedUpdate,
    ) -> Result<(), Error> {
        self.state
            .strict_ancestors_into(hash, &mut self.anc_scratch, &mut self.stack_scratch);
        for &ancestor in &self.anc_scratch {
            if let Some(total) = self.protected_totals.get_mut(&ancestor) {
                if protected == ProtectedUpdate::Subtract {
                    *total = total
                        .checked_sub(own)
                        .ok_or(Error::Fault("aggregate underflow"))?;
                }
            } else {
                self.affected.insert(ancestor);
            }
        }
        Ok(())
    }

    fn account_initial_removals_and_late_descendants(&mut self) -> Result<(), Error> {
        // RBF victims and any prior owner of this hash are absent from both
        // the proposal counts and the protected ancestors' virtual families.
        let snapshot = self.state.snapshot.as_ref();
        if !self.all_pending || !self.protected_totals.is_empty() || !self.removed.is_empty() {
            let previous = (!self.removed.contains(&self.candidate_hash)
                && self
                    .state
                    .owner(&self.candidate_hash)
                    .and_then(|entry| entry.accepted())
                    .is_some())
            .then_some(self.candidate_hash);
            if previous.is_some() || !self.removed.is_empty() {
                let initial: Vec<[u8; 32]> = previous
                    .into_iter()
                    .chain(self.removed.iter().copied())
                    .collect();
                for hash in initial {
                    let Some(entry) = self.state.owner(&hash) else {
                        continue;
                    };
                    let Some(old) = entry.accepted() else {
                        continue;
                    };
                    if !self.all_pending {
                        self.remaining
                            .remove(old.status(&entry.transaction, snapshot))?;
                    }
                    self.invalidate_ancestors(
                        &hash,
                        Aggregate::one(old),
                        ProtectedUpdate::Subtract,
                    )?;
                }
            }
        }
        if !self.protected_totals.is_empty() {
            for desc in self.late_descendants {
                if self.removed.contains(desc) || *desc == self.candidate_hash {
                    continue;
                }
                let desc_own = Aggregate::one(
                    self.state
                        .owners
                        .get(desc)
                        .ok_or(Error::Stale)?
                        .accepted()
                        .ok_or(Error::Stale)?,
                );
                self.state.strict_ancestors_into(
                    desc,
                    &mut self.anc_scratch,
                    &mut self.stack_scratch,
                );
                for (&anc, total) in &mut self.protected_totals {
                    if anc != *desc && !self.anc_scratch.contains(&anc) {
                        *total = total
                            .checked_add(desc_own)
                            .ok_or_else(|| Error::Full("membership aggregate arithmetic".into()))?;
                    }
                }
            }
        }
        Ok(())
    }

    fn is_excluded(&self, hash: &[u8; 32]) -> bool {
        *hash == self.candidate_hash || self.removed.contains(hash) || self.skipped.contains(hash)
    }

    fn try_select_leaf(
        &mut self,
        bound: EvictionRank,
        min_status: Status,
        remaining_budget: usize,
        winner: &mut EvictionRank,
        selected: &mut Option<SelectedVictim>,
    ) -> bool {
        let extra_touched = usize::from(!self.late_descendants.contains(&bound.hash));
        if remaining_budget == 0
            || self.base_touched.saturating_add(extra_touched) > MAX_POOL_MUTATION_CANDIDATES
        {
            self.skipped.insert(bound.hash);
            return false;
        }
        *selected = Some(SelectedVictim::Leaf(bound.hash));
        // A leaf in the lowest remaining status attains its lower bound immediately.
        if bound.status == min_status {
            return true;
        }
        *winner = bound;
        false
    }

    fn try_select_family(
        &mut self,
        bound: EvictionRank,
        remaining_budget: usize,
        winner: &mut EvictionRank,
        selected: &mut Option<SelectedVictim>,
    ) -> Result<(), Error> {
        let unchanged = !self.affected.contains(&bound.hash);
        let unchanged_rank = if unchanged {
            let live_agg = self.state.descendant_aggregate(&bound.hash)?;
            if self.late_descendants.is_empty()
                && self.base_touched.saturating_add(live_agg.count) > MAX_POOL_MUTATION_CANDIDATES
            {
                self.skipped.insert(bound.hash);
                return Ok(());
            }
            let live_rank = bound.with_descendants(live_agg);
            if live_rank >= *winner {
                return Ok(());
            }
            if self.late_descendants.is_empty() {
                *winner = live_rank;
                *selected = Some(SelectedVictim::UnchangedFamily(bound.hash));
                return Ok(());
            }
            Some(live_rank)
        } else {
            None
        };

        let family_limit = if self.late_descendants.is_empty() {
            MAX_POOL_MUTATION_CANDIDATES.saturating_sub(self.base_touched)
        } else {
            remaining_budget
        };
        let Some(family) =
            self.state
                .descendants_bounded(&bound.hash, self.removed, family_limit)?
        else {
            self.skipped.insert(bound.hash);
            return Ok(());
        };
        let extra_touched = if self.late_descendants.is_empty() {
            family.len()
        } else {
            family
                .iter()
                .filter(|hash| !self.late_descendants.contains(*hash))
                .count()
        };
        if self.base_touched.saturating_add(extra_touched) > MAX_POOL_MUTATION_CANDIDATES {
            self.skipped.insert(bound.hash);
            return Ok(());
        }

        let rank = match unchanged_rank {
            Some(rank) => rank,
            None => {
                let total = family
                    .iter()
                    .try_fold(Aggregate::default(), |sum, hash| self.add_owner(sum, hash))?;
                bound.with_descendants(total)
            }
        };
        if rank < *winner {
            *winner = rank;
            *selected = Some(SelectedVictim::Family(family));
        }
        Ok(())
    }

    fn find_next_victim(&mut self) -> Result<Option<SelectedVictim>, Error> {
        let min_status = self.remaining.minimum();
        if self.candidate_status < min_status {
            return Err(self.reject());
        }
        let mut winner = self.candidate_rank;
        let mut selected: Option<SelectedVictim> = None;
        let remaining_budget = MAX_POOL_MUTATION_CANDIDATES.saturating_sub(self.removed.len());

        let start = self.first_possible.take().map_or(Unbounded, Included);
        for key in self.state.eviction_bounds.range((start, Unbounded)) {
            let lower = key.at_status(min_status);
            if lower >= winner {
                break;
            }
            // An excluded owner can still define the next admission's start.
            let learn_start = self.seek_pending && self.first_pending.is_none();
            if !learn_start && self.is_excluded(&key.hash) {
                continue;
            }
            let bound = if self.all_pending || min_status == Status::Proposed {
                lower
            } else {
                key.in_view(self.state)?
            };
            if bound.status > self.candidate_status {
                continue;
            }
            if learn_start {
                self.first_pending = Some(key);
                if self.is_excluded(&key.hash) {
                    continue;
                }
            }
            // A surviving family's score can change after each removal.
            self.first_possible.get_or_insert(key);
            if bound >= winner {
                continue;
            }
            if let Some(&total) = self.protected_totals.get(&bound.hash) {
                let rank = bound.with_descendants(total);
                if rank < winner {
                    winner = rank;
                    selected = None;
                }
                continue;
            }
            if !self.state.children.contains_key(&bound.hash) {
                if self.try_select_leaf(
                    bound,
                    min_status,
                    remaining_budget,
                    &mut winner,
                    &mut selected,
                ) {
                    break;
                }
            } else {
                self.try_select_family(bound, remaining_budget, &mut winner, &mut selected)?;
            }
        }
        Ok(selected)
    }

    fn retire_member(&mut self, hash: [u8; 32]) -> Result<bool, Error> {
        if !self.removed.insert(hash) {
            return Ok(false);
        }
        // Refund the exact projected charge that fed `excess`: a late child
        // counted its updated parent-edge charge in `evaluate_admission` and
        // will not be installed once evicted.
        let entry = self
            .late_entries
            .get(&hash)
            .or_else(|| self.state.owners.get(&hash))
            .ok_or(Error::Stale)?;
        self.excess = self.excess.positive_difference(entry.charge());
        let accepted = entry.accepted().ok_or(Error::Stale)?;
        if !self.all_pending && self.excess != Amount::default() {
            self.remaining
                .remove(accepted.status(&entry.transaction, self.state.snapshot.as_ref()))?;
        }
        let is_late = self.late_descendants.contains(&hash);
        if !is_late {
            self.base_touched = self.base_touched.saturating_add(1);
        }
        if self.excess != Amount::default() {
            let own = Aggregate::one(accepted);
            // A late descendant belongs to every protected family,
            // including ancestors it did not have in the live graph.
            let protected_update = if is_late {
                for total in self.protected_totals.values_mut() {
                    *total = total
                        .checked_sub(own)
                        .ok_or(Error::Fault("aggregate underflow"))?;
                }
                ProtectedUpdate::Keep
            } else {
                ProtectedUpdate::Subtract
            };
            self.invalidate_ancestors(&hash, own, protected_update)?;
        }
        Ok(is_late)
    }

    fn run(mut self) -> Result<Option<EvictionKey>, Error> {
        while self.excess != Amount::default() {
            let Some(victim) = self.find_next_victim()? else {
                return Err(self.reject());
            };
            let late_changed = match victim {
                SelectedVictim::Leaf(hash) => self.retire_member(hash)?,
                SelectedVictim::UnchangedFamily(root) => {
                    let limit = MAX_POOL_MUTATION_CANDIDATES.saturating_sub(self.base_touched);
                    let family = self
                        .state
                        .descendants_bounded(&root, self.removed, limit)?
                        .ok_or(Error::Fault("unchanged eviction family"))?;
                    let mut changed = false;
                    for hash in family {
                        changed |= self.retire_member(hash)?;
                    }
                    changed
                }
                SelectedVictim::Family(family) => {
                    let mut changed = false;
                    for hash in family {
                        changed |= self.retire_member(hash)?;
                    }
                    changed
                }
            };
            if late_changed {
                self.candidate_rank = self.compute_candidate_rank()?;
            }
        }
        Ok(self.first_pending.copied())
    }
}

/// Select complete victim closures directly from `AuthorityState` until every
/// over-limit coordinate in `excess` is released.
///
/// `removed` initially contains RBF victims and is extended in place with all
/// capacity-evicted victims. Protected ancestors (including `candidate`) are
/// never bypassed to evict a higher-ranked transaction; if a protected ancestor
/// has the lowest rank, admission is rejected with `Reject::Full`.
///
/// In a mixed view, a pending candidate also discovers a lower bound for
/// future pending scans. Only the committed batch installs that bound.
pub(super) fn select_victims(
    state: &AuthorityState,
    candidate: EvictionCandidate<'_>,
    late_entries: &FastHashMap<[u8; 32], Arc<Entry>>,
    late_descendants: &FastHashSet<[u8; 32]>,
    removed: &mut FastHashSet<[u8; 32]>,
    excess: Amount,
) -> Result<Option<EvictionKey>, Error> {
    if excess == Amount::default() {
        return Ok(None);
    }
    EvictionPlanner::new(
        state,
        candidate,
        late_entries,
        late_descendants,
        removed,
        excess,
    )?
    .run()
}
