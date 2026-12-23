//! Unified capacity eviction over `AuthorityState`'s global lower-bound index.
//!
//! The index stores only the owner's fee rate and tie-breakers. The proposal
//! window and surviving descendants determine its rank at eviction time.

use super::{
    budget::Amount,
    membership::affected_count,
    model::{Accepted, Aggregate, Entry, Error, Status},
    state::{AuthorityState, OwnerEdit},
};
use crate::{
    constants::MAX_POOL_MUTATION_CANDIDATES,
    error::Reject,
    util::{FastHashMap, FastHashSet, fast_hash_map},
};
use ckb_types::core::{FeeRate, tx_pool::get_transaction_weight};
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

    pub(super) fn at_status(self, status: Status) -> EvictionRank {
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
    pub(super) fn with_descendants(self, descendants: Aggregate) -> Self {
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

/// Pre-derived metadata for the admission candidate being protected and ranked
/// during capacity eviction.
pub(super) struct EvictionCandidate<'a> {
    pub(super) entry: &'a Entry,
    pub(super) status: Status,
    pub(super) own: Aggregate,
    pub(super) ancestors: &'a FastHashSet<[u8; 32]>,
}

/// Impact accounting for virtual removals during one eviction pass.
///
/// Stored as a separate field from `EvictionPlanner::removed` so initial RBF
/// removals and subsequent capacity-evicted members share one authoritative
/// implementation with zero set clones.
///
/// Every protected strict ancestor `A` of the admission candidate `C` shares
/// `C` and all surviving late descendants `L`. Decomposing each protected
/// family into two disjoint sets:
///
///   shared       = C ∪ L
///   exclusive(A) = original_surviving(A) − L
///   family(A)    = exclusive(A) ∪ shared
///
/// lets a late-descendant removal update `C` and every protected ancestor in
/// one O(1) subtraction from `shared`, eliminating per-ancestor resync loops
/// and candidate-rank rescans while keeping the common `L = ∅` path zero-alloc.
struct EvictionAccounting {
    remaining_pending: usize,
    remaining_gap: usize,
    all_pending: bool,
    candidate_bound: EvictionRank,
    /// Cached candidate rank derived from `(candidate_bound, shared)`; updated
    /// strictly inside `EvictionAccounting` whenever `shared` changes so
    /// `EvictionPlanner` never manually synchronizes rank refreshes or
    /// recomputes fee rates on the non-late common path.
    candidate_rank: EvictionRank,
    /// Shared virtual family `C ∪ L` owned once for `C` and all protected
    /// strict ancestors.
    shared: Aggregate,
    /// Strict ancestors of any removed owner whose cached descendant aggregate
    /// must be recomputed from surviving members.
    affected: FastHashSet<[u8; 32]>,
    /// Disjoint exclusive aggregate `original_surviving(A) − L` for each
    /// protected strict ancestor `A`; full virtual total is `exclusive[A] + shared`.
    exclusive: FastHashMap<[u8; 32], Aggregate>,
    anc_scratch: FastHashSet<[u8; 32]>,
    stack_scratch: Vec<[u8; 32]>,
}

impl EvictionAccounting {
    #[expect(
        clippy::too_many_arguments,
        reason = "Private constructor wiring stack-local eviction inputs into one cohesive accounting state."
    )]
    fn new(
        state: &AuthorityState,
        candidate_hash: [u8; 32],
        candidate_bound: EvictionRank,
        candidate_own: Aggregate,
        ancestors: &FastHashSet<[u8; 32]>,
        remaining_pending: usize,
        remaining_gap: usize,
        all_pending: bool,
    ) -> Result<Self, Error> {
        let mut exclusive = fast_hash_map(ancestors.len());
        for &anc in ancestors {
            if anc != candidate_hash {
                exclusive.insert(anc, state.descendant_aggregate(&anc)?);
            }
        }
        Ok(Self {
            remaining_pending,
            remaining_gap,
            all_pending,
            candidate_bound,
            candidate_rank: candidate_bound.with_descendants(candidate_own),
            shared: candidate_own,
            affected: FastHashSet::default(),
            exclusive,
            anc_scratch: FastHashSet::default(),
            stack_scratch: Vec::new(),
        })
    }

    fn minimum_status(&self) -> Status {
        lowest_present_status(self.remaining_pending, self.remaining_gap)
    }

    fn is_affected(&self, hash: &[u8; 32]) -> bool {
        self.affected.contains(hash)
    }

    fn candidate_rank(&self) -> EvictionRank {
        self.candidate_rank
    }

    fn protected_total(&self, hash: &[u8; 32]) -> Result<Option<Aggregate>, Error> {
        let Some(&exclusive) = self.exclusive.get(hash) else {
            return Ok(None);
        };
        exclusive
            .checked_add(self.shared)
            .ok_or_else(|| Error::Full("membership aggregate arithmetic".into()))
            .map(Some)
    }

    fn decrement_status(&mut self, status: Status) -> Result<(), Error> {
        let count = match status {
            Status::Pending => &mut self.remaining_pending,
            Status::Gap => &mut self.remaining_gap,
            Status::Proposed => return Ok(()),
        };
        *count = count
            .checked_sub(1)
            .ok_or(Error::Fault("inconsistent proposal counts"))?;
        Ok(())
    }

    /// Record one removed accepted owner into remaining status counts,
    /// protected family totals (`shared` for late descendants, `exclusive` for
    /// ordinary members), candidate rank, and non-protected `affected` invalidation.
    fn record_removal(
        &mut self,
        state: &AuthorityState,
        hash: &[u8; 32],
        entry: &Entry,
        accepted: &Accepted,
        is_late: bool,
    ) -> Result<(), Error> {
        if !self.all_pending {
            self.decrement_status(accepted.status(&entry.transaction, state.snapshot.as_ref()))?;
        }
        let own = Aggregate::one(accepted);
        if is_late {
            self.shared = self
                .shared
                .checked_sub(own)
                .ok_or(Error::Fault("aggregate underflow"))?;
            self.candidate_rank = self.candidate_bound.with_descendants(self.shared);
        }
        state.strict_ancestors_into(hash, &mut self.anc_scratch, &mut self.stack_scratch);
        for &ancestor in &self.anc_scratch {
            if let Some(total) = self.exclusive.get_mut(&ancestor) {
                if !is_late {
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

    /// Fold all surviving late descendants into `shared`, removing any already
    /// counted overlap from their live protected ancestors' `exclusive` totals,
    /// refresh the cached candidate rank, and verify every protected family's
    /// combined aggregate fits without overflow.
    fn fold_late_descendants(
        &mut self,
        state: &AuthorityState,
        candidate_hash: [u8; 32],
        late_descendants: &FastHashSet<[u8; 32]>,
        removed: &FastHashSet<[u8; 32]>,
    ) -> Result<(), Error> {
        let mut folded = false;
        for desc in late_descendants {
            if removed.contains(desc) || *desc == candidate_hash {
                continue;
            }
            let desc_own = Aggregate::one(state.accepted_owner(desc).ok_or(Error::Stale)?);
            self.shared = self
                .shared
                .checked_add(desc_own)
                .ok_or_else(|| Error::Full("membership aggregate arithmetic".into()))?;
            folded = true;
            if !self.exclusive.is_empty() {
                state.strict_ancestors_into(desc, &mut self.anc_scratch, &mut self.stack_scratch);
                for &anc in &self.anc_scratch {
                    if let Some(total) = self.exclusive.get_mut(&anc) {
                        *total = total
                            .checked_sub(desc_own)
                            .ok_or(Error::Fault("aggregate underflow"))?;
                    }
                }
            }
        }
        if folded {
            self.candidate_rank = self.candidate_bound.with_descendants(self.shared);
        }
        for total in self.exclusive.values() {
            total
                .checked_add(self.shared)
                .ok_or_else(|| Error::Full("membership aggregate arithmetic".into()))?;
        }
        Ok(())
    }
}

/// Stack-local planner holding virtual eviction state across rounds of one
/// admission without allocating persistent indexes.
struct EvictionPlanner<'a> {
    state: &'a AuthorityState,
    candidate_hash: [u8; 32],
    candidate_accepted: &'a Accepted,
    candidate_status: Status,
    late_entries: &'a FastHashMap<[u8; 32], OwnerEdit>,
    late_descendants: &'a FastHashSet<[u8; 32]>,
    removed: &'a mut FastHashSet<[u8; 32]>,
    excess: Amount,
    seek_pending: bool,
    first_pending: Option<&'a EvictionKey>,
    first_possible: Option<&'a EvictionKey>,
    /// Roots whose closure cannot fit in `MAX_POOL_MUTATION_CANDIDATES` stay
    /// unaffordable across later rounds: evicting a descendant moves it into
    /// `removed`, so `|removed ∪ late_descendants ∪ closure|` never shrinks.
    skipped: FastHashSet<[u8; 32]>,
    impact: EvictionAccounting,
    base_touched: usize,
}

fn lowest_present_status(pending: usize, gap: usize) -> Status {
    if pending > 0 {
        Status::Pending
    } else if gap > 0 {
        Status::Gap
    } else {
        Status::Proposed
    }
}

impl<'a> EvictionPlanner<'a> {
    fn new(
        state: &'a AuthorityState,
        candidate: EvictionCandidate<'a>,
        late_entries: &'a FastHashMap<[u8; 32], OwnerEdit>,
        late_descendants: &'a FastHashSet<[u8; 32]>,
        removed: &'a mut FastHashSet<[u8; 32]>,
        excess: Amount,
    ) -> Result<Self, Error> {
        let candidate_hash = candidate.entry.hash_bytes();
        let candidate_accepted = candidate.entry.accepted().ok_or(Error::Stale)?;
        let candidate_status = candidate.status;
        let candidate_own = candidate.own;
        let remaining_pending = state
            .pending_only_count()
            .ok_or(Error::Fault("inconsistent proposal counts"))?;
        let remaining_gap = state.gap_count;
        // Replacements can only raise the minimum. Reject before building families.
        if candidate_status < lowest_present_status(remaining_pending, remaining_gap) {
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

        let impact = EvictionAccounting::new(
            state,
            candidate_hash,
            candidate_bound,
            candidate_own,
            candidate.ancestors,
            remaining_pending,
            remaining_gap,
            all_pending,
        )?;

        let mut planner = Self {
            state,
            candidate_hash,
            candidate_accepted,
            candidate_status,
            late_entries,
            late_descendants,
            removed,
            excess,
            seek_pending,
            first_pending: None,
            first_possible,
            skipped: FastHashSet::default(),
            impact,
            base_touched,
        };
        planner.account_initial_removals()?;
        Ok(planner)
    }

    fn reject(&self) -> Error {
        capacity_rejection(self.candidate_accepted).into()
    }

    fn add_owner(&self, total: Aggregate, hash: &[u8; 32]) -> Result<Aggregate, Error> {
        let accepted = self.state.accepted_owner(hash).ok_or(Error::Stale)?;
        total
            .checked_add(Aggregate::one(accepted))
            .ok_or_else(|| Error::Full("membership aggregate arithmetic".into()))
    }

    fn account_initial_removals(&mut self) -> Result<(), Error> {
        debug_assert!(
            self.state.accepted_owner(&self.candidate_hash).is_none(),
            "eviction candidate cannot already be accepted"
        );
        // RBF victims are absent from both the proposal counts and the
        // protected ancestors' exclusive families. Field-split borrowing lets
        // `self.impact` update while iterating `self.removed` with zero clones.
        for hash in self.removed.iter() {
            let Some(entry) = self.state.owner(hash) else {
                continue;
            };
            let Some(old) = entry.accepted() else {
                continue;
            };
            self.impact
                .record_removal(self.state, hash, entry, old, false)?;
        }
        self.impact.fold_late_descendants(
            self.state,
            self.candidate_hash,
            self.late_descendants,
            self.removed,
        )
    }

    fn is_excluded(&self, hash: &[u8; 32]) -> bool {
        *hash == self.candidate_hash || self.removed.contains(hash) || self.skipped.contains(hash)
    }

    fn exceeds_budget(&self, extra_touched: usize) -> bool {
        self.base_touched.saturating_add(extra_touched) > MAX_POOL_MUTATION_CANDIDATES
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
        if remaining_budget == 0 || self.exceeds_budget(extra_touched) {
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
        let unchanged = !self.impact.is_affected(&bound.hash);
        let unchanged_rank = if unchanged {
            let live_agg = self.state.descendant_aggregate(&bound.hash)?;
            if self.late_descendants.is_empty() && self.exceeds_budget(live_agg.count) {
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
        if self.exceeds_budget(extra_touched) {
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
        let min_status = self.impact.minimum_status();
        if self.candidate_status < min_status {
            return Err(self.reject());
        }
        let mut winner = self.impact.candidate_rank();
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
            let bound = if self.impact.all_pending || min_status == Status::Proposed {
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
            if let Some(total) = self.impact.protected_total(&bound.hash)? {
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

    fn retire_member(&mut self, hash: [u8; 32]) -> Result<(), Error> {
        if !self.removed.insert(hash) {
            return Ok(());
        }
        // Refund the exact projected charge that fed `excess`: a late child
        // counted its updated parent-edge charge in `evaluate_admission` and
        // will not be installed once evicted.
        let entry = self
            .late_entries
            .get(&hash)
            .and_then(OwnerEdit::after)
            .or_else(|| self.state.owners.get(&hash).map(Arc::as_ref))
            .ok_or(Error::Stale)?;
        self.excess = self.excess.positive_difference(entry.charge());
        let accepted = entry.accepted().ok_or(Error::Stale)?;
        let is_late = self.late_descendants.contains(&hash);
        if !is_late {
            self.base_touched = self.base_touched.saturating_add(1);
        }
        if self.excess != Amount::default() {
            self.impact
                .record_removal(self.state, &hash, entry, accepted, is_late)?;
        }
        Ok(())
    }

    fn retire_family(&mut self, family: Vec<[u8; 32]>) -> Result<(), Error> {
        for hash in family {
            self.retire_member(hash)?;
        }
        Ok(())
    }

    fn run(mut self) -> Result<Option<EvictionKey>, Error> {
        while self.excess != Amount::default() {
            let Some(victim) = self.find_next_victim()? else {
                return Err(self.reject());
            };
            match victim {
                SelectedVictim::Leaf(hash) => self.retire_member(hash)?,
                SelectedVictim::UnchangedFamily(root) => {
                    let limit = MAX_POOL_MUTATION_CANDIDATES.saturating_sub(self.base_touched);
                    let family = self
                        .state
                        .descendants_bounded(&root, self.removed, limit)?
                        .ok_or(Error::Fault("unchanged eviction family"))?;
                    self.retire_family(family)?;
                }
                SelectedVictim::Family(family) => self.retire_family(family)?,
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
    late_entries: &FastHashMap<[u8; 32], OwnerEdit>,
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
