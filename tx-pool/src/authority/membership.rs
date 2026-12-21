//! Membership decisions executed directly against `AuthorityState`.
//!
//! Expensive payload compaction and base-charge calculation run off-lock;
//! RBF, producer ancestry, late parents, unified capacity eviction, optional
//! replacement history, effects and mutation then settle in one atomic write cut.

mod graph;
mod validation;

pub(super) use graph::{
    Aggregate, NeighborhoodTotals, aggregates, entry_snapshot, removal_order, visit_ancestors,
};

use super::{
    budget::{Amount, Limits, compute_accepted_base_amount},
    eviction::{self, EvictionKey},
    ingress,
    jobs::Verified,
    model::{
        Accepted, Entry, Error, OutPointKey, Phase, RecoveryTriggers, Source, Status, hash_key,
    },
    notice::{Batch, Class, Effect},
    residency,
    state::{AuthorityState, EditBatch, OwnerEdit},
    store::Store,
};
use crate::{
    component::entry::TxEntrySnapshot,
    constants::MAX_POOL_MUTATION_CANDIDATES,
    error::Reject,
    util::{FastHashMap, FastHashSet, OutPointSet, compact_packed, fast_hash_map},
};
use ckb_app_config::TxPoolConfig;
use ckb_types::{core::cell::ResolvedTransaction, packed::Byte32};
use ckb_verification::transaction_depends_on_time;
use graph::{accepted, causal_cycle, overflow, state_ancestors, walk_ancestor_keys};
use std::{collections::BTreeSet, sync::Arc};
use validation::{
    RbfConflicts, enforce_post_verify_min_fee_rate, rbf, validate_family_budget, validate_order,
    validate_pool_backing, validate_read_before_spend_backing,
};

fn component_limit() -> Error {
    Reject::Full(format!(
        "pool mutation exceeds the per-transition limit of {MAX_POOL_MUTATION_CANDIDATES}"
    ))
    .into()
}

fn updated_usage(usage: Amount, released: Amount, added: Amount) -> Result<Amount, Error> {
    usage
        .checked_sub(released)
        .ok_or(Error::Stale)?
        .checked_add(added)
        .ok_or_else(overflow)
}

fn build_history_entry(
    old: &Entry,
    shared_inputs: &OutPointSet<OutPointKey>,
    removed: &FastHashSet<[u8; 32]>,
) -> Result<Option<Arc<Entry>>, Error> {
    let accepted = accepted(old)?;
    let producer_lost = |cell: &ckb_types::core::cell::CellMeta| {
        cell.transaction_info.is_none() && removed.contains(&hash_key(&cell.out_point.tx_hash()))
    };
    let mut keys = BTreeSet::new();
    for cell in &accepted.transaction.resolved_inputs {
        let key = OutPointKey::from_out_point(&cell.out_point);
        if shared_inputs.contains(&key) || producer_lost(cell) {
            keys.insert(compact_packed(&cell.out_point));
        }
    }
    // Under symmetric read-before-spend, a surviving spender does not block a
    // pure cell_dep/dep_group reader; only losing the dependency's pool producer does.
    for cell in accepted
        .transaction
        .resolved_cell_deps
        .iter()
        .chain(&accepted.transaction.resolved_dep_groups)
    {
        if producer_lost(cell) {
            keys.insert(compact_packed(&cell.out_point));
        }
    }
    let triggers = if keys.is_empty() {
        keys.extend(old.transaction.input_pts_iter().map(|p| compact_packed(&p)));
        RecoveryTriggers::RetryInputs(keys)
    } else {
        RecoveryTriggers::BlockedDependencies(keys)
    };
    if triggers.keys().is_empty() {
        return Ok(None);
    }
    Ok(Some(Entry::try_new(
        Arc::clone(&old.transaction),
        old.arrival,
        Source::Recovery,
        Phase::Replaced(triggers),
    )?))
}

/// Only submissions retain replacement history and publish effects.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Admission {
    Commit,
    /// Also try publishing callback-free effects on the submitting thread.
    CommitInline,
    /// Validate the same membership decision without changing the pool.
    Preview,
    /// Seed internal fixtures without displacing owners or publishing effects.
    #[cfg(any(test, feature = "internal"))]
    Plug,
}

impl Admission {
    fn is_submission(self) -> bool {
        matches!(self, Self::Commit | Self::CommitInline)
    }

    fn enforces_min_fee_rate(self) -> bool {
        #[cfg(any(test, feature = "internal"))]
        if self == Self::Plug {
            return false;
        }
        let _ = self;
        true
    }
}

/// Precomputed off-lock admission context moved by value into preview or commit
/// so single-owner commits avoid cloning `accepted_rtx` or `compact_hash` under
/// `state.write()`.
struct AdmissionInput<'a> {
    candidate: &'a Arc<Entry>,
    verified: &'a Verified,
    accepted_rtx: Arc<ResolvedTransaction>,
    base_charge: Amount,
    context_sensitive: bool,
    compact_hash: Option<Byte32>,
    config: &'a TxPoolConfig,
    admission: Admission,
}

struct PreparedAdmission {
    first_pending: Option<EvictionKey>,
    admitted: Arc<Entry>,
    candidate_ancestors: FastHashSet<[u8; 32]>,
    conflicts: RbfConflicts,
    removed: FastHashSet<[u8; 32]>,
    late_entries: FastHashMap<[u8; 32], Arc<Entry>>,
    late_descendants: FastHashSet<[u8; 32]>,
}

/// Late descendants share the mutation budget with victims. Removing a
/// late descendant never releases a slot during the same admission.
pub(super) fn affected_count(
    removed: &FastHashSet<[u8; 32]>,
    late_descendants: &FastHashSet<[u8; 32]>,
) -> usize {
    removed
        .len()
        .saturating_add(late_descendants.difference(removed).count())
}

/// Discover surviving accepted pool parents from `resolved.pool_cells`.
/// Independent on-chain transactions (`pool_cells.is_empty()`) skip `state.owners`.
fn collect_pool_parents(
    state: &AuthorityState,
    verified: &Verified,
    removed: &FastHashSet<[u8; 32]>,
) -> (BTreeSet<Byte32>, Vec<[u8; 32]>) {
    let mut parents = BTreeSet::new();
    let mut parent_keys = Vec::new();
    for point in &verified.resolved().pool_cells {
        let producer = *OutPointKey::from_out_point(point).tx_hash();
        if !removed.contains(&producer)
            && state
                .owner(&producer)
                .is_some_and(|e| e.accepted().is_some())
            && parents.insert(Byte32::new(producer))
        {
            parent_keys.push(producer);
        }
    }
    (parents, parent_keys)
}

struct LateReaders {
    direct: FastHashSet<[u8; 32]>,
    descendants: FastHashSet<[u8; 32]>,
}

/// Collect already-accepted readers of `candidate`'s outputs (out-of-order late
/// parent arrival) and their surviving descendant closure, rejecting causal cycles.
fn collect_late_descendants(
    state: &AuthorityState,
    candidate: &Entry,
    candidate_ancestors: &FastHashSet<[u8; 32]>,
    removed: &FastHashSet<[u8; 32]>,
) -> Result<LateReaders, Error> {
    let candidate_hash = candidate.hash_bytes();
    let mut direct = FastHashSet::default();
    let mut readers_buf = Vec::new();
    for idx in 0..candidate.transaction.outputs().len() {
        readers_buf.clear();
        state.accepted_readers(
            &OutPointKey::from_parts(candidate_hash, idx as u32),
            &mut readers_buf,
        );
        direct.extend(readers_buf.iter().copied().filter(|r| !removed.contains(r)));
    }
    if direct.is_empty() {
        return Ok(LateReaders {
            direct,
            descendants: FastHashSet::default(),
        });
    }
    let Some(descendants) = state.descendants_of_roots(
        direct.iter().copied(),
        Some(removed),
        MAX_POOL_MUTATION_CANDIDATES.saturating_sub(removed.len()),
    )?
    else {
        return Err(component_limit());
    };
    if descendants.contains(&candidate_hash) {
        return Err(causal_cycle(&candidate.hash()));
    }
    if let Some(cycle) = descendants.intersection(candidate_ancestors).next() {
        return Err(causal_cycle(&Byte32::from(cycle)));
    }
    Ok(LateReaders {
        direct,
        descendants,
    })
}

/// Link `admitted` as a parent of each direct late reader and validate ancestor
/// count and causal/read-before-spend executability for every affected descendant.
fn link_late_readers(
    state: &AuthorityState,
    admitted: &Arc<Entry>,
    late: &LateReaders,
    removed: &FastHashSet<[u8; 32]>,
    max_ancestors: usize,
) -> Result<FastHashMap<[u8; 32], Arc<Entry>>, Error> {
    let mut late_entries = fast_hash_map(late.direct.len());
    if late.direct.is_empty() {
        return Ok(late_entries);
    }
    let candidate_hash = admitted.hash_bytes();
    let candidate_hash_b32 = compact_packed(&admitted.hash());
    for hash in &late.direct {
        let old = state.owner(hash).ok_or(Error::Stale)?;
        let mut updated = accepted(old)?.clone();
        updated.parents.insert(candidate_hash_b32.clone());
        late_entries.insert(*hash, old.try_with_phase(Phase::Accepted(updated))?);
    }
    let projected = |current: &[u8; 32]| {
        if *current == candidate_hash {
            return accepted(admitted);
        }
        let owner = late_entries
            .get(current)
            .or_else(|| state.owner(current))
            .ok_or(Error::Stale)?;
        accepted(owner)
    };
    // Every non-leaf in `late.descendants` has its ancestor closure strictly
    // contained in at least one leaf's closure, so validating only leaves is
    // both necessary and sufficient (avoiding O(k^2) walks).
    for &hash in &late.descendants {
        let has_late_child = state
            .children
            .get(&hash)
            .is_some_and(|children| children.iter().any(|c| late.descendants.contains(c)));
        if has_late_child {
            continue;
        }
        let family = walk_ancestor_keys([hash], Some(removed), max_ancestors, |key| {
            Ok(&projected(key)?.parents)
        })?;
        validate_order(&family, projected)?;
    }
    Ok(late_entries)
}

fn compute_capacity_delta(
    state: &AuthorityState,
    candidate_hash: [u8; 32],
    admitted: &Entry,
    late_entries: &FastHashMap<[u8; 32], Arc<Entry>>,
    removed: &FastHashSet<[u8; 32]>,
) -> Result<(Amount, Amount), Error> {
    let mut released = Amount::default();
    for hash in removed {
        released = released
            .checked_add(state.owner(hash).ok_or(Error::Stale)?.charge())
            .ok_or_else(overflow)?;
    }
    if !removed.contains(&candidate_hash)
        && let Some(prev) = state
            .owner(&candidate_hash)
            .filter(|e| e.accepted().is_some())
    {
        released = released.checked_add(prev.charge()).ok_or_else(overflow)?;
    }
    let mut added = admitted.charge();
    for (hash, updated) in late_entries {
        released = released
            .checked_add(state.owner(hash).ok_or(Error::Stale)?.charge())
            .ok_or_else(overflow)?;
        added = added.checked_add(updated.charge()).ok_or_else(overflow)?;
    }
    Ok((released, added))
}

/// Evaluate fee floor, RBF, backing, ancestry, symmetric read-before-spend,
/// late parents, capacity eviction and family budget directly against `state`.
fn evaluate_admission(
    state: &AuthorityState,
    limits: &Limits,
    input: AdmissionInput<'_>,
) -> Result<PreparedAdmission, Error> {
    if input.admission.enforces_min_fee_rate() {
        enforce_post_verify_min_fee_rate(input.verified, input.config)?;
    }
    let candidate_hash = input.candidate.hash_bytes();
    let conflicts = rbf(state, input.candidate, input.verified, input.config)?;
    let mut removed = conflicts.victims.clone();
    validate_pool_backing(input.verified, &removed)?;

    let (parents, parent_keys) = collect_pool_parents(state, input.verified, &removed);
    let candidate_ancestors = if parent_keys.is_empty() {
        FastHashSet::default()
    } else {
        state_ancestors(
            state,
            parent_keys,
            Some(&removed),
            input.config.max_ancestors_count.saturating_sub(1),
        )?
    };
    if candidate_ancestors.len().saturating_add(1) > input.config.max_ancestors_count {
        return Err(Reject::ExceededMaximumAncestorsCount.into());
    }
    let late = collect_late_descendants(state, input.candidate, &candidate_ancestors, &removed)?;
    validate_read_before_spend_backing(
        state,
        input.verified,
        &candidate_ancestors,
        &late.descendants,
    )?;
    if parents.len() > 1 && state.spent_deps_count != 0 {
        validate_order(&candidate_ancestors, |hash| {
            accepted(state.owner(hash).ok_or(Error::Stale)?)
        })?;
    }

    let admitted = input.candidate.try_with_accepted(
        Accepted {
            transaction: input.accepted_rtx,
            scripts: input.verified.scripts(),
            fee: input.verified.resolved().fee,
            size: input.verified.serialized_size(),
            timestamp: input.verified.timestamp(),
            parents,
            context_sensitive: input.context_sensitive,
            #[cfg(any(test, feature = "internal"))]
            forced_status: input.verified.forced_status(),
        },
        input.base_charge,
    )?;

    let late_entries = link_late_readers(
        state,
        &admitted,
        &late,
        &removed,
        input.config.max_ancestors_count,
    )?;
    let (released, added) =
        compute_capacity_delta(state, candidate_hash, &admitted, &late_entries, &removed)?;
    let excess =
        updated_usage(state.usage.accepted, released, added)?.positive_difference(limits.accepted);
    let mut first_pending = None;
    if excess != Amount::default() {
        first_pending = eviction::select_victims(
            state,
            &admitted,
            &candidate_ancestors,
            &late_entries,
            &late.descendants,
            &mut removed,
            excess,
        )?;
    }
    validate_family_budget(state, &candidate_ancestors, &late.descendants, &removed)?;

    Ok(PreparedAdmission {
        first_pending,
        admitted,
        candidate_ancestors,
        conflicts,
        removed,
        late_entries,
        late_descendants: late.descendants,
    })
}

fn sum_owners<'a>(
    state: &AuthorityState,
    initial: Aggregate,
    mut hashes: impl Iterator<Item = &'a [u8; 32]>,
) -> Result<Aggregate, Error> {
    hashes.try_fold(initial, |sum, hash| {
        sum.checked_add(Aggregate::one(accepted(
            state.owner(hash).ok_or(Error::Stale)?,
        )?))
        .ok_or_else(overflow)
    })
}

fn single_owner_totals(
    state: &AuthorityState,
    hash: &[u8; 32],
    entry: &Entry,
    max_ancestors: usize,
) -> Result<NeighborhoodTotals, Error> {
    Ok(NeighborhoodTotals {
        ancestors: state.ancestor_sum(entry, max_ancestors)?,
        descendants: state.descendant_aggregate(hash)?,
    })
}

fn removal_snapshot(
    state: &AuthorityState,
    hash: &[u8; 32],
    old: &Entry,
    batch_totals: Option<&FastHashMap<[u8; 32], NeighborhoodTotals>>,
    max_ancestors: usize,
) -> Result<TxEntrySnapshot, Error> {
    let totals = match batch_totals {
        Some(totals) => *totals.get(hash).ok_or(Error::Stale)?,
        None => single_owner_totals(state, hash, old, max_ancestors)?,
    };
    entry_snapshot(old, totals)
}

enum RemovalEffect {
    /// Rejection-driven retirement (RBF, capacity eviction, expiry): emit full
    /// rejection callback, recent-reject record and relay reconciliation.
    Reject(Reject),
    /// Non-rejection retirement of an accepted owner (manual local removal):
    /// withdraw any pending relay announcement while preserving known-tx history.
    WithdrawAnnouncement,
    /// Dry-run or internal insertion that emits no external effects.
    Silent,
}

fn build_removal_edits(
    state: &AuthorityState,
    order: &[[u8; 32]],
    max_ancestors: usize,
    extra_edit_capacity: usize,
    mut effect_for: impl FnMut(&[u8; 32], &Entry) -> Result<RemovalEffect, Error>,
) -> Result<(Vec<OwnerEdit>, Vec<Effect>), Error> {
    let mut needs_totals = false;
    let mut effect_count = 0usize;
    let mut dispositions = Vec::with_capacity(order.len());
    for hash in order {
        let old = state.owner(hash).ok_or(Error::Stale)?;
        let disposition = effect_for(hash, old)?;
        match &disposition {
            RemovalEffect::Reject(_) => {
                needs_totals = true;
                effect_count = effect_count.saturating_add(1);
            }
            RemovalEffect::WithdrawAnnouncement => {
                effect_count = effect_count.saturating_add(1);
            }
            RemovalEffect::Silent => {}
        }
        dispositions.push(disposition);
    }
    let removed_totals = (needs_totals && order.len() > 1)
        .then(|| state.live_totals(order, max_ancestors))
        .transpose()?;
    let mut effects = if effect_count > 0 {
        Vec::with_capacity(effect_count.saturating_add(1))
    } else {
        Vec::new()
    };
    let mut edits = Vec::with_capacity(order.len().saturating_add(extra_edit_capacity));
    for (hash, disposition) in order.iter().zip(dispositions) {
        let old = state.owner(hash).cloned().ok_or(Error::Stale)?;
        match disposition {
            RemovalEffect::Reject(reason) => {
                let snap =
                    removal_snapshot(state, hash, &old, removed_totals.as_ref(), max_ancestors)?;
                effects.push(Effect::removed(&old, reason, Some(snap))?);
            }
            RemovalEffect::WithdrawAnnouncement => {
                if old.accepted().is_some() {
                    effects.push(Effect::withdrawn(*hash));
                }
            }
            RemovalEffect::Silent => {}
        }
        edits.push(OwnerEdit::remove(*hash, old));
    }
    Ok((edits, effects))
}

fn accepted_effect(
    admitted: &Entry,
    compact_hash: Option<Byte32>,
    ancestors: Aggregate,
    descendants: Aggregate,
    status: Status,
) -> Result<Option<Effect>, Error> {
    let Some(compact_hash) = compact_hash else {
        return Ok(None);
    };
    let entry_snap = entry_snapshot(
        admitted,
        NeighborhoodTotals {
            ancestors,
            descendants,
        },
    )?;
    Ok(Some(Effect::accepted_with_hash(
        entry_snap,
        compact_hash,
        status,
        admitted.source.residency_peer(),
    )))
}

/// Retain the victims together or leave their removals unchanged. Only prior
/// history may make room, and cleanup shares the admission's mutation bound.
fn retain_replacement_history(
    state: &AuthorityState,
    limits: &Limits,
    prepared: &PreparedAdmission,
    candidate: &OwnerEdit,
    victims: &mut Vec<OwnerEdit>,
) -> Result<(), Error> {
    if victims.is_empty() {
        return Ok(());
    }
    // Pure capacity evictions never retire existing history, so skip building
    // victim history entries under `state.write()` whenever item slots are full.
    if prepared.conflicts.victims.is_empty()
        && !state.usage.history_fits(
            Amount {
                items: victims.len(),
                ..Amount::default()
            },
            candidate.before.as_deref(),
            limits,
        )
    {
        return Ok(());
    }
    let mut added = Amount::default();
    let mut records = Vec::with_capacity(victims.len());
    for edit in victims.iter() {
        let old = edit.before.as_deref().ok_or(Error::Stale)?;
        let record = build_history_entry(old, &prepared.conflicts.inputs, &prepared.removed)?;
        if let Some(entry) = &record {
            let Some(next) = added.checked_add(entry.charge()) else {
                return Ok(());
            };
            added = next;
        }
        records.push(record);
    }
    if !added.fits(limits.history) || !added.fits(limits.pipeline) {
        return Ok(());
    }

    // Pure capacity evictions may use spare history space. Only conflicting
    // replacements can retire older records and their wake registrations.
    let remaining = if prepared.conflicts.victims.is_empty() {
        0
    } else {
        MAX_POOL_MUTATION_CANDIDATES.saturating_sub(affected_count(
            &prepared.removed,
            &prepared.late_descendants,
        ))
    };
    let mut oldest = state
        .history_by_arrival
        .iter()
        .filter(|(_, hash)| *hash != candidate.hash)
        .take(remaining);
    let mut retire = Vec::new();
    while !state
        .usage
        .history_fits(added, candidate.before.as_deref(), limits)
    {
        let Some(&(_, hash)) = oldest.next() else {
            return Ok(());
        };
        let old = state.owner(&hash).ok_or(Error::Stale)?;
        added = added.positive_difference(old.charge());
        retire.push(OwnerEdit::remove(hash, Arc::clone(old)));
    }
    for (edit, record) in victims.iter_mut().zip(records) {
        edit.after = record;
    }
    victims.extend(retire);
    Ok(())
}

enum PlannedAdmission {
    Rejected(Reject),
    Accepted(EditBatch, Vec<Effect>),
}

fn plan_multi_edit_admission(
    state: &AuthorityState,
    limits: &Limits,
    candidate_edit: OwnerEdit,
    candidate_effect: Option<Effect>,
    prepared: PreparedAdmission,
    config: &TxPoolConfig,
    admission: Admission,
) -> Result<PlannedAdmission, Error> {
    let order = if admission.is_submission() {
        removal_order(state, &prepared.removed)?
    } else {
        prepared.removed.iter().copied().collect()
    };
    let (mut edits, mut effects) = build_removal_edits(
        state,
        &order,
        config.max_ancestors_count,
        prepared.late_entries.len().saturating_add(1),
        |hash, old| {
            if !admission.is_submission() {
                return Ok(RemovalEffect::Silent);
            }
            let reason = if prepared.conflicts.victims.contains(hash) {
                Reject::RBFRejected(format!("replaced by tx {}", prepared.admitted.hash()))
            } else {
                eviction::capacity_rejection(accepted(old)?)
            };
            Ok(RemovalEffect::Reject(reason))
        },
    )?;
    if admission.is_submission() {
        retain_replacement_history(state, limits, &prepared, &candidate_edit, &mut edits)?;
    }
    for (hash, after) in prepared.late_entries {
        if !prepared.removed.contains(&hash) {
            let old = state.owner(&hash).cloned().ok_or(Error::Stale)?;
            edits.push(OwnerEdit::new(hash, Some(old), Some(after)));
        }
    }
    effects.extend(candidate_effect);
    edits.push(candidate_edit);
    Ok(PlannedAdmission::Accepted(
        EditBatch::Many {
            edits,
            first_pending: prepared.first_pending,
        },
        effects,
    ))
}

fn plan_admission_transition(
    state: &AuthorityState,
    limits: &Limits,
    before: Option<Arc<Entry>>,
    mut input: AdmissionInput<'_>,
) -> Result<PlannedAdmission, Error> {
    let resolved = input.verified.resolved();
    let candidate_hash = input.candidate.hash_bytes();
    state.validate_premises(resolved.view, &resolved.premises)?;
    let matches_before = match (&before, state.owner(&candidate_hash)) {
        (Some(expected), Some(actual)) => Arc::ptr_eq(expected, actual),
        (None, None) => true,
        _ => false,
    };
    if !matches_before {
        return Err(Error::Stale);
    }
    let compact_hash = input.compact_hash.take();
    let config = input.config;
    let admission = input.admission;
    #[cfg(any(test, feature = "internal"))]
    if admission == Admission::Plug && before.is_some() {
        return Ok(PlannedAdmission::Rejected(Reject::Full(
            "internal insertion would displace an owner".into(),
        )));
    }
    let prepared = match evaluate_admission(state, limits, input) {
        Ok(prepared) => prepared,
        Err(Error::Rejected(reject)) => return Ok(PlannedAdmission::Rejected(reject)),
        Err(error) => return Err(error),
    };

    #[cfg(any(test, feature = "internal"))]
    if admission == Admission::Plug && !prepared.removed.is_empty() {
        return Ok(PlannedAdmission::Rejected(Reject::Full(
            "internal insertion would displace an owner".into(),
        )));
    }

    let admitted_accepted = accepted(&prepared.admitted)?;
    let admitted_status = admitted_accepted.status(&state.snapshot);
    let own = Aggregate::one(admitted_accepted);
    let ancestors_agg = sum_owners(state, own, prepared.candidate_ancestors.iter())?;
    let descendants_agg = sum_owners(
        state,
        own,
        prepared
            .late_descendants
            .iter()
            .filter(|h| !prepared.removed.contains(*h)),
    )?;
    let candidate_effect = accepted_effect(
        &prepared.admitted,
        compact_hash,
        ancestors_agg,
        descendants_agg,
        admitted_status,
    )?;
    let candidate_edit = OwnerEdit::admit(
        candidate_hash,
        before,
        Arc::clone(&prepared.admitted),
        ancestors_agg,
        admitted_status,
    );

    if prepared.removed.is_empty() && prepared.late_entries.is_empty() {
        return Ok(PlannedAdmission::Accepted(
            EditBatch::One(candidate_edit),
            candidate_effect.into_iter().collect(),
        ));
    }

    plan_multi_edit_admission(
        state,
        limits,
        candidate_edit,
        candidate_effect,
        prepared,
        config,
        admission,
    )
}

/// Admit a verified candidate or preview the decision.
///
/// Compacts resolved dependencies and precomputes the accepted base charge and
/// compact relay hash off-lock. Dry-run previews (`test_accept_tx`) validate
/// completely under `state.read()` without acquiring the single-writer lock;
/// commits validate premises, evaluate RBF/ancestry/eviction, reserve outbox
/// notices and commit atomically under `state.write()`.
pub(super) fn commit_admission(
    store: &Store,
    candidate: &Arc<Entry>,
    before: Option<Arc<Entry>>,
    verified: &Verified,
    config: &TxPoolConfig,
    admission: Admission,
) -> Result<(Option<Arc<Batch>>, Option<Reject>), Error> {
    #[cfg(test)]
    store
        .admission_attempts
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

    let resolved = verified.resolved();
    let accepted_rtx = residency::accepted_resolution(&resolved.transaction);
    let base_charge = compute_accepted_base_amount(
        &candidate.transaction,
        &accepted_rtx,
        verified.serialized_size(),
        verified.cycles(),
    )?;
    let context_sensitive = transaction_depends_on_time(&resolved.transaction);
    let candidate_hash_b32 = candidate.hash();
    let compact_hash = admission
        .is_submission()
        .then(|| compact_packed(&candidate_hash_b32));
    let input = AdmissionInput {
        candidate,
        verified,
        accepted_rtx,
        base_charge,
        context_sensitive,
        compact_hash,
        config,
        admission,
    };

    if admission == Admission::Preview {
        let reject = store.preview_with(|state, limits, now| {
            #[cfg(test)]
            store.run_preview_observer(&candidate_hash_b32);
            match plan_admission_transition(state, limits, before, input)? {
                PlannedAdmission::Rejected(reject) => Ok(Some(reject)),
                PlannedAdmission::Accepted(edits, _) => {
                    state.preflight_edits(edits.as_slice(), limits, now, &[])?;
                    Ok(None)
                }
            }
        })?;
        return Ok((None, reject));
    }

    let commit_op = |tx: &mut super::store::Commit<'_>| {
        let retire = before
            .as_ref()
            .filter(|entry| Arc::ptr_eq(entry, candidate))
            .cloned();
        match plan_admission_transition(tx.state, tx.limits, before, input)? {
            PlannedAdmission::Rejected(reject) => {
                if admission.is_submission() {
                    ingress::commit_rejection_locked(
                        tx,
                        retire,
                        &candidate_hash_b32,
                        candidate.source,
                        reject.clone(),
                    )?;
                }
                Ok(Some(reject))
            }
            PlannedAdmission::Accepted(edits, effects) => {
                tx.commit_batch(edits, Vec::new(), effects, candidate.source.notice_class())?;
                Ok(None)
            }
        }
    };
    let (reject, batch) = if admission == Admission::CommitInline {
        store.commit_with_inline_publish(commit_op)?
    } else {
        store.commit_with(commit_op)?
    };
    Ok((batch, reject))
}

/// Remove a live owner (and its accepted descendants, leaf-first) atomically.
pub(super) fn commit_removal(
    store: &Store,
    root: &Arc<Entry>,
    config: &TxPoolConfig,
    reason: Option<Reject>,
) -> Result<Option<Arc<Batch>>, Error> {
    let root_hash = root.hash_bytes();
    let (_, batch) = store.commit_with(|tx| {
        if !tx
            .state
            .owner(&root_hash)
            .is_some_and(|current| Arc::ptr_eq(current, root))
        {
            return Err(Error::Stale);
        }
        if root.accepted().is_none() || !tx.state.children.contains_key(&root_hash) {
            let effects: Vec<Effect> = match (&reason, root.accepted()) {
                (Some(reason), Some(_)) => {
                    let snap = removal_snapshot(
                        tx.state,
                        &root_hash,
                        root,
                        None,
                        config.max_ancestors_count,
                    )?;
                    vec![Effect::removed(root, reason.clone(), Some(snap))?]
                }
                (None, Some(_)) => vec![Effect::withdrawn(root_hash)],
                _ => Vec::new(),
            };
            return tx.commit_single(
                root_hash,
                Some(Arc::clone(root)),
                None,
                effects,
                Class::Trusted,
            );
        }
        let removed = tx.state.descendants_unbounded(&root_hash, None)?;
        let mut order = removal_order(tx.state, &removed)?;
        if reason.is_some() {
            order.truncate(MAX_POOL_MUTATION_CANDIDATES);
        }
        let (edits, effects) =
            build_removal_edits(tx.state, &order, config.max_ancestors_count, 0, |_, _| {
                Ok(match &reason {
                    Some(reason) => RemovalEffect::Reject(reason.clone()),
                    None => RemovalEffect::WithdrawAnnouncement,
                })
            })?;
        tx.commit_edits(edits, Vec::new(), effects, Class::Trusted)
    })?;
    Ok(batch)
}

#[cfg(test)]
#[path = "tests/membership_trim.rs"]
mod trim_tests;
