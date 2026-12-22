//! Membership decisions executed directly against `AuthorityState`.
//!
//! Expensive payload compaction and base-charge calculation run off-lock;
//! RBF, producer ancestry, late parents, unified capacity eviction, optional
//! replacement history, effects and mutation then settle in one atomic write cut.

mod graph;
mod validation;

pub(super) use graph::{
    Aggregate, NeighborhoodTotals, aggregates, aggregates_slice, entry_snapshot, removal_order,
    visit_ancestors,
};

use super::{
    budget::{Amount, Limits, compute_accepted_base_amount},
    eviction::{self, EvictionKey},
    ingress,
    jobs::Verified,
    model::{Accepted, Entry, Error, OutPointKey, Phase, RecoveryTriggers, Source, Status},
    notice::{Batch, Class, Effect},
    residency::AcceptedResolution,
    state::{AuthorityState, EditBatch, OwnerEdit},
    store::{CommitMode, Store},
};
use crate::{
    constants::MAX_POOL_MUTATION_CANDIDATES,
    error::Reject,
    util::{FastHashMap, FastHashSet, OutPointSet, compact_packed, fast_hash_map},
};
use ckb_app_config::TxPoolConfig;
use ckb_types::packed::Byte32;
use ckb_verification::transaction_depends_on_time;
use graph::{accepted, causal_cycle, overflow, state_ancestors, walk_ancestor_keys};
use std::{collections::BTreeSet, sync::Arc};
use validation::{
    RbfConflicts, enforce_post_verify_min_fee_rate, rbf, resolve_pool_parents,
    validate_family_budget, validate_order, validate_read_before_spend_backing,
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
    let mut keys = BTreeSet::new();
    for cell in &accepted.resolution.inputs {
        let key = OutPointKey::from_out_point(&cell.out_point);
        let producer_lost = cell.transaction_info.is_none() && removed.contains(key.tx_hash());
        if shared_inputs.contains(&key) || producer_lost {
            keys.insert(compact_packed(&cell.out_point));
        }
    }
    // Under symmetric read-before-spend, a surviving spender does not block a
    // pure cell_dep/dep_group reader; only losing the dependency's pool producer does.
    for dep in &accepted.resolution.deps {
        if dep.block_hash.is_none() && removed.contains(dep.out_point.tx_hash()) {
            keys.insert(dep.out_point.to_out_point());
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

/// Membership admission policy. Publication strategy is controlled separately
/// by [`CommitMode`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Admission {
    /// Admit or reject a live submission, retaining replacement history and
    /// emitting external effects.
    Commit,
    /// Validate the same membership decision without changing the pool.
    Preview,
    /// Seed internal fixtures without displacing owners or publishing effects.
    #[cfg(any(test, feature = "internal"))]
    Plug,
}

impl Admission {
    fn is_submission(self) -> bool {
        self == Self::Commit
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

/// Immutable off-lock admission facts bound to one verified candidate and
/// reused across outbox-full commit retries without recomputing compacted
/// dependencies or base resource charges.
pub(super) struct PreparedAdmissionInput<'a> {
    candidate: &'a Arc<Entry>,
    verified: &'a Verified,
    accepted_resolution: Arc<AcceptedResolution>,
    base_charge: Amount,
    context_sensitive: bool,
    compact_hash: Option<Byte32>,
    config: &'a TxPoolConfig,
    admission: Admission,
}

impl<'a> PreparedAdmissionInput<'a> {
    pub(super) fn new(
        candidate: &'a Arc<Entry>,
        verified: &'a Verified,
        config: &'a TxPoolConfig,
        admission: Admission,
    ) -> Result<Self, Error> {
        let resolved = verified.resolved();
        let accepted_resolution = AcceptedResolution::from_resolved(&resolved.transaction);
        let base_charge = compute_accepted_base_amount(
            &candidate.transaction,
            &accepted_resolution,
            verified.serialized_size(),
            verified.cycles(),
        )?;
        let context_sensitive = transaction_depends_on_time(&resolved.transaction);
        let compact_hash = admission
            .is_submission()
            .then(|| compact_packed(candidate.transaction.hash_ref()));
        Ok(Self {
            candidate,
            verified,
            accepted_resolution,
            base_charge,
            context_sensitive,
            compact_hash,
            config,
            admission,
        })
    }

    /// Commit (or preview) this prepared candidate using [`CommitMode::Standard`].
    pub(super) fn commit(
        &self,
        store: &Store,
        before: Option<Arc<Entry>>,
    ) -> Result<(Option<Arc<Batch>>, Option<Reject>), Error> {
        self.commit_with_mode(store, before, CommitMode::Standard)
    }

    /// Commit (or preview) this prepared candidate with an explicit [`CommitMode`].
    pub(super) fn commit_with_mode(
        &self,
        store: &Store,
        before: Option<Arc<Entry>>,
        mode: CommitMode,
    ) -> Result<(Option<Arc<Batch>>, Option<Reject>), Error> {
        let candidate_hash_b32 = self.candidate.hash();
        if self.admission == Admission::Preview {
            let reject = store.preview_with(|state, limits, now| {
                #[cfg(test)]
                store.run_preview_observer(&candidate_hash_b32);
                match plan_admission_transition(state, limits, before, self)? {
                    PlannedAdmission::Rejected(reject) => Ok(Some(reject)),
                    PlannedAdmission::Accepted(edits, _) => {
                        state.preflight_edits(edits.as_slice(), limits, now, &[])?;
                        Ok(None)
                    }
                }
            })?;
            return Ok((None, reject));
        }

        let (reject, batch) = store.commit_with_mode(mode, |tx| {
            let retire = before
                .as_ref()
                .filter(|entry| Arc::ptr_eq(entry, self.candidate))
                .cloned();
            match plan_admission_transition(tx.state, tx.limits, before, self)? {
                PlannedAdmission::Rejected(reject) => {
                    if self.admission.is_submission() {
                        ingress::commit_rejection_locked(
                            tx,
                            retire,
                            &candidate_hash_b32,
                            self.candidate.source,
                            reject.clone(),
                        )?;
                    }
                    Ok(Some(reject))
                }
                PlannedAdmission::Accepted(edits, effects) => {
                    tx.commit_batch(
                        edits,
                        Vec::new(),
                        effects,
                        self.candidate.source.notice_class(),
                    )?;
                    Ok(None)
                }
            }
        })?;
        Ok((batch, reject))
    }
}

struct PreparedAdmission {
    first_pending: Option<EvictionKey>,
    admitted: Arc<Entry>,
    admitted_status: Status,
    admitted_own: Aggregate,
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
    let limit = MAX_POOL_MUTATION_CANDIDATES.saturating_sub(removed.len());
    let mut direct = FastHashSet::default();
    for idx in 0..candidate.transaction.outputs().len() {
        let key = OutPointKey::from_parts(candidate_hash, idx as u32);
        for reader in state
            .accepted_readers(&key)
            .filter(|reader| !removed.contains(reader))
        {
            if direct.insert(reader) && direct.len() > limit {
                return Err(component_limit());
            }
        }
    }
    if direct.is_empty() {
        return Ok(LateReaders {
            direct,
            descendants: FastHashSet::default(),
        });
    }
    let Some(descendants) =
        state.descendants_of_roots(direct.iter().copied(), Some(removed), limit)?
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
    for hash in &late.direct {
        let old = state.owner(hash).ok_or(Error::Stale)?;
        let mut updated = accepted(old)?.clone();
        updated.parents.insert(candidate_hash);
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
    input: &PreparedAdmissionInput<'_>,
) -> Result<PreparedAdmission, Error> {
    if input.admission.enforces_min_fee_rate() {
        enforce_post_verify_min_fee_rate(input.verified, input.config)?;
    }
    let candidate_hash = input.candidate.hash_bytes();
    let conflicts = rbf(state, input.candidate, input.verified, input.config)?;
    let mut removed = conflicts.victims.clone();
    let parents = resolve_pool_parents(state, input.verified, &removed)?;
    let candidate_ancestors = if parents.is_empty() {
        FastHashSet::default()
    } else {
        state_ancestors(
            state,
            parents.iter().copied(),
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
            resolution: Arc::clone(&input.accepted_resolution),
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
    let admitted_accepted = accepted(&admitted)?;
    let admitted_status = admitted_accepted.status(&admitted.transaction, &state.snapshot);
    let admitted_own = Aggregate::one(admitted_accepted);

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
            eviction::EvictionCandidate {
                entry: &admitted,
                status: admitted_status,
                own: admitted_own,
                ancestors: &candidate_ancestors,
            },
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
        admitted_status,
        admitted_own,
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
    let mut edits = Vec::with_capacity(order.len().saturating_add(extra_edit_capacity));
    let mut effects = Vec::new();
    let mut seen = FastHashSet::default();
    let mut stack = Vec::new();
    for hash in order {
        let old = state.owner(hash).ok_or(Error::Stale)?;
        match effect_for(hash, old)? {
            RemovalEffect::Reject(reason) => {
                let totals = state.live_total_with_scratch(
                    hash,
                    old,
                    max_ancestors,
                    &mut seen,
                    &mut stack,
                )?;
                let snap = entry_snapshot(old, totals)?;
                effects.push(Effect::removed(old, reason, Some(snap))?);
            }
            RemovalEffect::WithdrawAnnouncement => {
                if old.accepted().is_some() {
                    effects.push(Effect::withdrawn(*hash));
                }
            }
            RemovalEffect::Silent => {}
        }
        edits.push(OwnerEdit::remove(*hash, Arc::clone(old)));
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
    let precomputed_ancestors = (prepared.late_entries.is_empty()
        && candidate_edit.is_simple_accepted_add()
        && !prepared.candidate_ancestors.is_empty()
        && prepared
            .candidate_ancestors
            .iter()
            .all(|anc| !prepared.removed.contains(anc)))
    .then_some((candidate_edit.hash, prepared.candidate_ancestors));
    for (hash, after) in prepared.late_entries {
        if !prepared.removed.contains(&hash) {
            let old = state.owner(&hash).cloned().ok_or(Error::Stale)?;
            edits.push(OwnerEdit::new(hash, Some(old), Some(after)));
        }
    }
    effects.extend(candidate_effect);
    edits.push(candidate_edit);
    Ok(PlannedAdmission::Accepted(
        EditBatch::many_with_plan(edits, prepared.first_pending, precomputed_ancestors),
        effects,
    ))
}

fn plan_admission_transition(
    state: &AuthorityState,
    limits: &Limits,
    before: Option<Arc<Entry>>,
    input: &PreparedAdmissionInput<'_>,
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
    let compact_hash = input.compact_hash.clone();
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

    let admitted_status = prepared.admitted_status;
    let own = prepared.admitted_own;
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
            EditBatch::one_with_ancestors(candidate_edit, prepared.candidate_ancestors),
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

/// Admit a verified candidate or preview the decision in one shot.
///
/// Compacts resolved dependencies and precomputes the accepted base charge and
/// compact relay hash off-lock. Callers inside retry loops construct
/// [`PreparedAdmissionInput`] once and call [`PreparedAdmissionInput::commit`].
#[cfg(test)]
pub(super) fn commit_admission(
    store: &Store,
    candidate: &Arc<Entry>,
    before: Option<Arc<Entry>>,
    verified: &Verified,
    config: &TxPoolConfig,
    admission: Admission,
) -> Result<(Option<Arc<Batch>>, Option<Reject>), Error> {
    PreparedAdmissionInput::new(candidate, verified, config, admission)?.commit(store, before)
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
                (Some(reason), Some(value)) => {
                    let totals = NeighborhoodTotals {
                        ancestors: tx.state.ancestor_sum(root, config.max_ancestors_count)?,
                        descendants: Aggregate::one(value),
                    };
                    let snap = entry_snapshot(root, totals)?;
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
#[path = "../tests/authority/membership_trim.rs"]
mod trim_tests;
