//! Unified capacity eviction over `AuthorityState`'s global lower-bound index.
//!
//! Index the cheapest possible rank (pending, no descendants). Changes to the
//! proposal window need no index edits. At eviction, the current snapshot and
//! each surviving family determine the exact rank.

use super::{
    budget::Amount,
    membership::Aggregate,
    model::{Accepted, Entry, Error, Status},
    state::{AuthorityState, FastHashMap},
};
use crate::{constants::MAX_POOL_MUTATION_CANDIDATES, error::Reject};
use ckb_snapshot::Snapshot;
use ckb_types::{
    core::{FeeRate, tx_pool::get_transaction_weight},
    packed::Byte32,
    prelude::Unpack,
};
use std::collections::{HashMap, HashSet};
use std::ops::Bound::{Included, Unbounded};
use std::sync::Arc;

/// Smaller ranks are evicted first: pending before gap before proposed, then
/// lower fee rate, fewer descendants, earlier arrival and smaller hash.
/// Capacity trimming selects the minimum; packing's cycle fallback retains the
/// maximum among eligible package roots.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct EvictionRank {
    pub(super) status: Status,
    pub(super) fee: FeeRate,
    pub(super) descendants: usize,
    pub(super) arrival: u64,
    pub(super) hash: [u8; 32],
}

pub(super) fn own_fee_rate(value: &Accepted) -> FeeRate {
    FeeRate::calculate(
        value.fee,
        get_transaction_weight(value.size, value.scripts.cycles()),
    )
}

impl EvictionRank {
    pub(super) fn lower_bound(owner: &Entry) -> Option<Self> {
        Some(Self::singleton(
            owner.accepted()?,
            Status::Pending,
            owner.arrival,
            owner.hash_bytes(),
        ))
    }

    fn singleton(value: &Accepted, status: Status, arrival: u64, hash: [u8; 32]) -> Self {
        Self {
            status,
            fee: own_fee_rate(value),
            descendants: 1,
            arrival,
            hash,
        }
    }

    pub(super) fn for_entry(
        entry: &Entry,
        descendants: Aggregate,
        snapshot: &Snapshot,
    ) -> Result<Self, Error> {
        let value = entry.accepted().ok_or(Error::Stale)?;
        Ok(Self::for_accepted(
            value,
            value.status(snapshot),
            descendants,
            entry.arrival,
            entry.transaction.hash_ref(),
        ))
    }

    pub(super) fn for_accepted(
        value: &Accepted,
        status: Status,
        descendants: Aggregate,
        arrival: u64,
        hash: &Byte32,
    ) -> Self {
        Self::singleton(value, status, arrival, hash.unpack()).with_descendants(descendants)
    }

    fn in_view(self, state: &AuthorityState) -> Result<Self, Error> {
        let owner = state
            .owners
            .get(&self.hash)
            .ok_or(Error::Fault("eviction bound missing owner"))?;
        let status = owner
            .accepted()
            .ok_or(Error::Stale)?
            .status(&state.snapshot);
        Ok(Self { status, ..self })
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

/// The index is ordered as if every owner were pending. Raise that lower
/// bound as each cheaper proposal status disappears from the virtual pool.
/// Proposed is already the last status, so its population is immaterial.
struct RemainingStatuses {
    pending: usize,
    gap: usize,
}

impl RemainingStatuses {
    fn new(state: &AuthorityState) -> Result<Self, Error> {
        let gap = state.gap_count;
        let pending = state
            .usage
            .accepted
            .items
            .checked_sub(gap)
            .and_then(|n| n.checked_sub(state.proposed_count))
            .ok_or(Error::Fault("inconsistent proposal counts"))?;
        Ok(Self { pending, gap })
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

fn protected_eviction(candidate_rate: FeeRate) -> Error {
    Reject::Full(format!(
        "the fee_rate for this transaction is: {candidate_rate}"
    ))
    .into()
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
    candidate: &Entry,
    candidate_ancestors: &HashSet<[u8; 32]>,
    late_entries: &HashMap<[u8; 32], Arc<Entry>>,
    late_descendants: &HashSet<[u8; 32]>,
    removed: &mut HashSet<[u8; 32]>,
    mut excess: Amount,
) -> Result<Option<EvictionRank>, Error> {
    if excess == Amount::default() {
        return Ok(None);
    }
    let snapshot = state.snapshot.as_ref();
    let candidate_hash = candidate.hash_bytes();
    let candidate_accepted = candidate.accepted().ok_or(Error::Stale)?;
    let candidate_bound = EvictionRank::singleton(
        candidate_accepted,
        candidate_accepted.status(snapshot),
        candidate.arrival,
        candidate_hash,
    );
    let mut remaining = RemainingStatuses::new(state)?;
    // Replacements can only raise the minimum. Reject before building families.
    if candidate_bound.status < remaining.minimum() {
        return Err(protected_eviction(candidate_bound.fee));
    }
    let candidate_own = Aggregate::one(candidate_accepted);

    // Roots whose closure cannot fit in MAX_POOL_MUTATION_CANDIDATES stay
    // unaffordable across later rounds: evicting a descendant moves it into
    // `removed`, so `|removed ∪ late_descendants ∪ closure|` never shrinks.
    let mut skipped = HashSet::<[u8; 32]>::new();

    // Base count of `|removed ∪ late_descendants|`, updated as `removed` grows.
    let mut base_touched = removed.len().saturating_add(
        late_descendants
            .iter()
            .filter(|hash| !removed.contains(*hash))
            .count(),
    );

    let add_owner = |total: Aggregate, hash: &[u8; 32]| -> Result<Aggregate, Error> {
        let entry = state.owners.get(hash).ok_or(Error::Stale)?;
        total.add(Aggregate::one(entry.accepted().ok_or(Error::Stale)?))
    };

    let compute_candidate_rank = |removed: &HashSet<[u8; 32]>| -> Result<EvictionRank, Error> {
        let total = late_descendants
            .iter()
            .filter(|hash| !removed.contains(*hash))
            .try_fold(candidate_own, add_owner)?;
        Ok(candidate_bound.with_descendants(total))
    };

    let mut candidate_rank = compute_candidate_rank(removed)?;

    // Track exact virtual descendant aggregates for every protected ancestor in
    // O(1) per eviction round without walking unbounded descendant subtrees.
    let mut protected_totals: FastHashMap<[u8; 32], Aggregate> =
        FastHashMap::with_capacity_and_hasher(candidate_ancestors.len(), Default::default());
    for &anc in candidate_ancestors {
        if anc != candidate_hash {
            let total = state.descendant_aggregate(&anc)?.add(candidate_own)?;
            protected_totals.insert(anc, total);
        }
    }

    // RBF victims and any prior owner of this hash are absent from both
    // the proposal counts and the protected ancestors' virtual families.
    let all_pending = state.gap_count == 0 && state.proposed_count == 0;
    if !all_pending || !protected_totals.is_empty() {
        let previous = (!removed.contains(&candidate_hash)).then_some(&candidate_hash);
        for hash in previous.into_iter().chain(removed.iter()) {
            let Some(old) = state.owner(hash).and_then(|entry| entry.accepted()) else {
                continue;
            };
            if !all_pending {
                remaining.remove(old.status(snapshot))?;
            }
            if !protected_totals.is_empty() {
                let own = Aggregate::one(old);
                for anc in state.strict_ancestors(hash) {
                    if let Some(total) = protected_totals.get_mut(&anc) {
                        *total = total.checked_sub(own)?;
                    }
                }
            }
        }
    }
    if !protected_totals.is_empty() {
        for desc in late_descendants {
            if removed.contains(desc) || *desc == candidate_hash {
                continue;
            }
            let desc_own = Aggregate::one(
                state
                    .owners
                    .get(desc)
                    .ok_or(Error::Stale)?
                    .accepted()
                    .ok_or(Error::Stale)?,
            );
            let old_anc = state.strict_ancestors(desc);
            for (&anc, total) in &mut protected_totals {
                if anc != *desc && !old_anc.contains(&anc) {
                    *total = total.add(desc_own)?;
                }
            }
        }
    }

    enum SelectedVictim {
        Leaf([u8; 32]),
        Family(Vec<[u8; 32]>),
    }

    let seek_pending = !all_pending && candidate_rank.status == Status::Pending;
    let mut first_pending = None;
    let mut first_possible = if seek_pending {
        state.pending_eviction_start.as_ref()
    } else {
        None
    };
    while excess != Amount::default() {
        let min_status = remaining.minimum();
        if candidate_rank.status < min_status {
            return Err(protected_eviction(candidate_bound.fee));
        }
        let mut winner = candidate_rank;
        let mut selected: Option<SelectedVictim> = None;
        let remaining_budget = MAX_POOL_MUTATION_CANDIDATES.saturating_sub(removed.len());

        let start = first_possible.take().map_or(Unbounded, Included);
        for key in state.eviction_bounds.range((start, Unbounded)) {
            let lower = EvictionRank {
                status: min_status,
                ..*key
            };
            if lower >= winner {
                break;
            }
            // An excluded owner can still define the next admission's start.
            let learn_start = seek_pending && first_pending.is_none();
            let excluded = || {
                key.hash == candidate_hash
                    || removed.contains(&key.hash)
                    || skipped.contains(&key.hash)
            };
            if !learn_start && excluded() {
                continue;
            }
            let bound = if all_pending || min_status == Status::Proposed {
                lower
            } else {
                key.in_view(state)?
            };
            if bound.status > candidate_rank.status {
                continue;
            }
            if learn_start {
                first_pending = Some(key);
                if excluded() {
                    continue;
                }
            }
            // A surviving family's score can change after each removal.
            first_possible.get_or_insert(key);
            if bound >= winner {
                continue;
            }
            if let Some(&total) = protected_totals.get(&bound.hash) {
                let rank = bound.with_descendants(total);
                if rank < winner {
                    winner = rank;
                    selected = None;
                }
                continue;
            }

            if !state.children.contains_key(&bound.hash) {
                let extra_touched = usize::from(!late_descendants.contains(&bound.hash));
                if remaining_budget == 0
                    || base_touched.saturating_add(extra_touched) > MAX_POOL_MUTATION_CANDIDATES
                {
                    skipped.insert(bound.hash);
                    continue;
                }
                selected = Some(SelectedVictim::Leaf(bound.hash));
                // A leaf in the lowest remaining status attains its bound.
                if bound.status == min_status {
                    break;
                }
                winner = bound;
                continue;
            }

            let live_agg = state.descendant_aggregate(&bound.hash)?;
            if live_agg.count.saturating_sub(removed.len()) > remaining_budget {
                skipped.insert(bound.hash);
                continue;
            }
            if removed.is_empty() {
                if late_descendants.is_empty()
                    && base_touched.saturating_add(live_agg.count) > MAX_POOL_MUTATION_CANDIDATES
                {
                    skipped.insert(bound.hash);
                    continue;
                }
                let rank = bound.with_descendants(live_agg);
                if rank >= winner {
                    continue;
                }
            }

            let Some(family) = state.descendants_bounded(&bound.hash, removed, remaining_budget)?
            else {
                skipped.insert(bound.hash);
                continue;
            };
            let extra_touched = if late_descendants.is_empty() {
                family.len()
            } else {
                family
                    .iter()
                    .filter(|hash| !late_descendants.contains(*hash))
                    .count()
            };
            if base_touched.saturating_add(extra_touched) > MAX_POOL_MUTATION_CANDIDATES {
                skipped.insert(bound.hash);
                continue;
            }

            let total = if removed.is_empty() {
                live_agg
            } else {
                family.iter().try_fold(Aggregate::default(), add_owner)?
            };
            let rank = bound.with_descendants(total);
            if rank < winner {
                winner = rank;
                selected = Some(SelectedVictim::Family(family));
            }
        }

        let Some(victim) = selected else {
            return Err(protected_eviction(candidate_bound.fee));
        };
        let mut late_changed = false;
        let mut mark_removed = |hash: [u8; 32]| -> Result<(), Error> {
            // Refund the exact projected charge that fed `excess`: a late child
            // counted its updated parent-edge charge in `evaluate_admission` and
            // will not be installed once evicted.
            let entry = late_entries
                .get(&hash)
                .or_else(|| state.owners.get(&hash))
                .ok_or(Error::Stale)?;
            excess = excess.positive_difference(entry.charge());
            if removed.insert(hash) {
                if !all_pending && excess != Amount::default() {
                    remaining.remove(entry.accepted().ok_or(Error::Stale)?.status(snapshot))?;
                }
                let is_late = late_descendants.contains(&hash);
                if is_late {
                    late_changed = true;
                } else {
                    base_touched = base_touched.saturating_add(1);
                }
                if !protected_totals.is_empty() {
                    let victim_own = Aggregate::one(
                        state
                            .owners
                            .get(&hash)
                            .ok_or(Error::Stale)?
                            .accepted()
                            .ok_or(Error::Stale)?,
                    );
                    if is_late {
                        for total in protected_totals.values_mut() {
                            *total = total.checked_sub(victim_own)?;
                        }
                    } else {
                        for anc in state.strict_ancestors(&hash) {
                            if let Some(total) = protected_totals.get_mut(&anc) {
                                *total = total.checked_sub(victim_own)?;
                            }
                        }
                    }
                }
            }
            Ok(())
        };
        match victim {
            SelectedVictim::Leaf(hash) => mark_removed(hash)?,
            SelectedVictim::Family(family) => {
                for hash in family {
                    mark_removed(hash)?;
                }
            }
        }
        if late_changed {
            candidate_rank = compute_candidate_rank(removed)?;
        }
    }

    Ok(first_pending.copied())
}
