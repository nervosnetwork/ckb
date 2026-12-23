//! Membership decisions executed directly against `AuthorityState`.
//!
//! Expensive payload compaction and base-charge calculation run off-lock;
//! RBF, producer ancestry, late parents, unified capacity eviction, optional
//! replacement history, effects and mutation then settle in one atomic write cut.

mod graph;
mod validation;

#[cfg(test)]
pub(crate) use crate::core::graph::aggregates;
use crate::core::graph::{affected_count, entry_snapshot};
pub(crate) use graph::removal_order;

use super::{eviction, ingress};
use crate::{
    constants::MAX_POOL_MUTATION_CANDIDATES,
    core::{
        entry::{
            Accepted, AcceptedResolution, Aggregate, Amount, Entry, Error, NeighborhoodTotals,
            OutPointKey, Phase, RecoveryTriggers, Source, Status, Verified,
            compute_accepted_base_amount,
        },
        graph::{accepted, causal_cycle, overflow, walk_ancestor_keys},
        limits::Limits,
        outbox::{ActivatedBatch, Batch, Class, Effect},
        queue::peer_pacing_for_cpu,
        ranks::{EvictionKey, capacity_rejection},
        state::{AuthorityState, EditBatch, OwnerEdit},
        store::{CommitNotice, Store},
    },
    error::Reject,
    util::{FastHashMap, FastHashSet, compact_packed, fast_hash_map},
};
use ckb_app_config::TxPoolConfig;
use ckb_types::packed::Byte32;
use ckb_verification::transaction_depends_on_time;
use graph::state_ancestors;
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
    shared_inputs: &FastHashSet<OutPointKey>,
    removed: &FastHashSet<[u8; 32]>,
) -> Result<Option<Arc<Entry>>, Error> {
    let accepted = accepted(old)?;
    let mut keys = BTreeSet::new();
    for cell in &accepted.resolution.inputs {
        let key = OutPointKey::from_out_point(&cell.out_point);
        let producer_lost = cell.transaction_info.is_none() && removed.contains(key.tx_hash());
        if shared_inputs.contains(&key) || producer_lost {
            keys.insert(key);
        }
    }
    // Under symmetric read-before-spend, a surviving spender does not block a
    // pure cell_dep/dep_group reader; only losing the dependency's pool producer does.
    for dep in &accepted.resolution.deps {
        if dep.block_hash.is_none() && removed.contains(dep.out_point.tx_hash()) {
            keys.insert(dep.out_point);
        }
    }
    let triggers = if keys.is_empty() {
        keys.extend(
            old.transaction
                .input_pts_iter()
                .map(|p| OutPointKey::from_out_point(&p)),
        );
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

/// Membership admission policy.
#[derive(Clone, Copy)]
enum Admission<'a> {
    /// Admit or reject a live submission, carrying its detached compact relay
    /// hash, retaining replacement history, and emitting external effects.
    Commit { relay_hash: &'a Byte32 },
    /// Validate the same membership decision without changing the pool.
    Preview,
    /// Seed internal fixtures without displacing owners or publishing effects.
    #[cfg(any(test, feature = "internal"))]
    Plug,
}

impl<'a> Admission<'a> {
    fn is_submission(self) -> bool {
        matches!(self, Self::Commit { .. })
    }

    fn relay_hash(self) -> Option<&'a Byte32> {
        match self {
            Self::Commit { relay_hash } => Some(relay_hash),
            Self::Preview => None,
            #[cfg(any(test, feature = "internal"))]
            Self::Plug => None,
        }
    }

    fn enforces_min_fee_rate(self) -> bool {
        #[cfg(any(test, feature = "internal"))]
        if matches!(self, Self::Plug) {
            return false;
        }
        let _ = self;
        true
    }
}

/// Committed membership decision paired with any reserved post-lock notice batch.
#[must_use]
pub(crate) struct AdmissionReceipt<B = Arc<Batch>> {
    pub(crate) verdict: Result<(), Reject>,
    pub(crate) notice: Option<B>,
}

struct AdmissionFacts<'a> {
    candidate: &'a Arc<Entry>,
    verified: &'a Verified,
    accepted_resolution: Arc<AcceptedResolution>,
    base_charge: Amount,
    context_sensitive: bool,
    config: &'a TxPoolConfig,
}

/// Immutable off-lock admission facts bound to one verified candidate and
/// reused across outbox-full commit retries without recomputing compacted
/// dependencies or base resource charges.
pub(crate) struct PreparedAdmissionInput<'a> {
    facts: AdmissionFacts<'a>,
    /// Detached compact hash for relay acceptance notices, initialized lazily
    /// off-lock on the first `Commit` attempt so `preview` and `plug` never
    /// allocate it and retries never re-copy it.
    compact_hash: Option<Byte32>,
}

impl<'a> PreparedAdmissionInput<'a> {
    pub(crate) fn new(
        candidate: &'a Arc<Entry>,
        verified: &'a Verified,
        config: &'a TxPoolConfig,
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
        Ok(Self {
            facts: AdmissionFacts {
                candidate,
                verified,
                accepted_resolution,
                base_charge,
                context_sensitive,
                config,
            },
            compact_hash: None,
        })
    }

    /// Run a read-only membership preview without taking `state.write()`,
    /// allocating notice hashes, or selecting any publication strategy.
    pub(crate) fn preview(
        &self,
        store: &Store,
        before: Option<Arc<Entry>>,
    ) -> Result<Result<(), Reject>, Error> {
        store.preview_with(|state, limits, now| {
            #[cfg(test)]
            store.run_preview_observer(self.facts.candidate.transaction.hash_ref());
            match plan_admission_transition(state, limits, before, &self.facts, Admission::Preview)?
            {
                PlannedAdmission::Rejected(reject) => Ok(Err(reject)),
                PlannedAdmission::Accepted(edits, _) => {
                    state.preflight_edits(edits.as_slice(), limits, now, &[])?;
                    Ok(Ok(()))
                }
            }
        })
    }

    /// Commit this prepared candidate with standard background publication.
    pub(crate) fn commit(
        &mut self,
        store: &Store,
        before: Option<Arc<Entry>>,
    ) -> Result<AdmissionReceipt, Error> {
        let relay_hash = self
            .compact_hash
            .get_or_insert_with(|| compact_packed(self.facts.candidate.transaction.hash_ref()));
        self.facts
            .commit_standard(store, before, Admission::Commit { relay_hash })
    }

    /// Commit this prepared candidate and return an RAII [`ActivatedBatch`]
    /// so `runtime::publisher::Publisher` may attempt inline non-blocking
    /// publication before waking the background publisher.
    pub(crate) fn commit_deferred(
        &mut self,
        store: &Store,
        before: Option<Arc<Entry>>,
    ) -> Result<AdmissionReceipt<ActivatedBatch>, Error> {
        let relay_hash = self
            .compact_hash
            .get_or_insert_with(|| compact_packed(self.facts.candidate.transaction.hash_ref()));
        self.facts
            .commit_deferred(store, before, Admission::Commit { relay_hash })
    }

    /// Seed an internal fixture without displacing existing owners or emitting effects.
    #[cfg(any(test, feature = "internal"))]
    pub(crate) fn plug(
        &self,
        store: &Store,
        before: Option<Arc<Entry>>,
    ) -> Result<AdmissionReceipt, Error> {
        self.facts.commit_standard(store, before, Admission::Plug)
    }
}

impl AdmissionFacts<'_> {
    fn execute_commit(
        &self,
        tx: &mut crate::core::store::Commit<'_>,
        before: Option<Arc<Entry>>,
        admission: Admission<'_>,
        pacing: Option<(ckb_network::PeerIndex, std::time::Duration)>,
    ) -> Result<Result<(), Reject>, Error> {
        let retire = before
            .as_ref()
            .filter(|entry| Arc::ptr_eq(entry, self.candidate))
            .cloned();
        let outcome =
            match plan_admission_transition(tx.state(), tx.limits(), before, self, admission)? {
                PlannedAdmission::Rejected(reject) => {
                    if admission.is_submission() {
                        let target = match &retire {
                            Some(owner) => ingress::RejectTarget::Current(owner),
                            None => ingress::RejectTarget::Incoming {
                                hash: self.candidate.transaction.hash_ref(),
                                source: self.candidate.source,
                            },
                        };
                        ingress::commit_rejection_locked(tx, target, reject.clone())?;
                    }
                    Err(reject)
                }
                PlannedAdmission::Accepted(edits, effects) => {
                    tx.commit(
                        edits,
                        Vec::new(),
                        CommitNotice::Effects(effects, Class::from_source(self.candidate.source)),
                    )?;
                    Ok(())
                }
            };
        if let Some((peer, delay)) = pacing {
            tx.pace_peer(peer, delay);
        }
        Ok(outcome)
    }

    fn pacing(
        &self,
        admission: Admission<'_>,
    ) -> Option<(ckb_network::PeerIndex, std::time::Duration)> {
        admission
            .is_submission()
            .then(|| peer_pacing_for_cpu(self.candidate.source, self.verified.spent_cpu()))
            .flatten()
    }

    fn commit_standard(
        &self,
        store: &Store,
        before: Option<Arc<Entry>>,
        admission: Admission<'_>,
    ) -> Result<AdmissionReceipt, Error> {
        let pacing = self.pacing(admission);
        let (verdict, notice) =
            store.commit_with(|tx| self.execute_commit(tx, before, admission, pacing))?;
        Ok(AdmissionReceipt { verdict, notice })
    }

    fn commit_deferred(
        &self,
        store: &Store,
        before: Option<Arc<Entry>>,
        admission: Admission<'_>,
    ) -> Result<AdmissionReceipt<ActivatedBatch>, Error> {
        let pacing = self.pacing(admission);
        let (verdict, notice) =
            store.commit_deferred(|tx| self.execute_commit(tx, before, admission, pacing))?;
        Ok(AdmissionReceipt { verdict, notice })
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
    late_entries: FastHashMap<[u8; 32], OwnerEdit>,
    late_descendants: FastHashSet<[u8; 32]>,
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
) -> Result<FastHashMap<[u8; 32], OwnerEdit>, Error> {
    let mut late_entries = fast_hash_map(late.direct.len());
    if late.direct.is_empty() {
        return Ok(late_entries);
    }
    let candidate_hash = admitted.hash_bytes();
    for hash in &late.direct {
        let old = state.owner(hash).ok_or(Error::Stale)?;
        let mut parents = accepted(old)?.parents.clone();
        parents.insert(candidate_hash);
        late_entries.insert(
            *hash,
            OwnerEdit::update_accepted_parents(Arc::clone(old), parents)?,
        );
    }
    let projected = |current: &[u8; 32]| {
        if *current == candidate_hash {
            return accepted(admitted);
        }
        if let Some(edit) = late_entries.get(current) {
            return edit.after_accepted().ok_or(Error::Stale);
        }
        state.accepted_owner(current).ok_or(Error::Stale)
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
    admitted: &Entry,
    late_entries: &FastHashMap<[u8; 32], OwnerEdit>,
    removed: &FastHashSet<[u8; 32]>,
) -> Result<(Amount, Amount), Error> {
    let mut released = Amount::default();
    for hash in removed {
        released = released
            .checked_add(state.owner(hash).ok_or(Error::Stale)?.charge())
            .ok_or_else(overflow)?;
    }
    let mut added = admitted.charge();
    for edit in late_entries.values() {
        released = released
            .checked_add(edit.before().ok_or(Error::Stale)?.charge())
            .ok_or_else(overflow)?;
        added = added
            .checked_add(edit.after().ok_or(Error::Stale)?.charge())
            .ok_or_else(overflow)?;
    }
    Ok((released, added))
}

/// Evaluate fee floor, RBF, backing, ancestry, symmetric read-before-spend,
/// late parents, capacity eviction and family budget directly against `state`.
fn evaluate_admission(
    state: &AuthorityState,
    limits: &Limits,
    input: &AdmissionFacts<'_>,
    admission: Admission<'_>,
) -> Result<PreparedAdmission, Error> {
    if admission.enforces_min_fee_rate() {
        enforce_post_verify_min_fee_rate(input.verified, input.config)?;
    }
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
            state.accepted_owner(hash).ok_or(Error::Stale)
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
    let (released, added) = compute_capacity_delta(state, &admitted, &late_entries, &removed)?;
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
        sum.checked_add(Aggregate::one(
            state.accepted_owner(hash).ok_or(Error::Stale)?,
        ))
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

/// One victim owner paired directly with its optional replacement-history
/// record, eliminating parallel vectors and repeated hash-map lookups.
struct PlannedRemoval<'a> {
    owner: &'a Arc<Entry>,
    history: Option<Arc<Entry>>,
}

impl<'a> PlannedRemoval<'a> {
    fn plain(owner: &'a Arc<Entry>) -> Self {
        Self {
            owner,
            history: None,
        }
    }
}

fn build_removal_edits<'a>(
    state: &AuthorityState,
    removals: impl ExactSizeIterator<Item = PlannedRemoval<'a>>,
    max_ancestors: usize,
    extra_edit_capacity: usize,
    mut effect_for: impl FnMut(&[u8; 32], &Entry) -> Result<RemovalEffect, Error>,
) -> Result<(Vec<OwnerEdit>, Vec<Effect>), Error> {
    let mut edits = Vec::with_capacity(removals.len().saturating_add(extra_edit_capacity));
    let mut effects = Vec::new();
    let mut seen = FastHashSet::default();
    let mut stack = Vec::new();
    for PlannedRemoval { owner, history } in removals {
        let hash = owner.hash_bytes();
        match effect_for(&hash, owner)? {
            RemovalEffect::Reject(reason) => {
                let totals = state.live_total_with_scratch(
                    &hash,
                    owner,
                    max_ancestors,
                    &mut seen,
                    &mut stack,
                )?;
                let snap = entry_snapshot(owner, totals)?;
                effects.push(Effect::removed_accepted(owner, reason, snap)?);
            }
            RemovalEffect::WithdrawAnnouncement => {
                if owner.accepted().is_some() {
                    effects.push(Effect::withdrawn(hash));
                }
            }
            RemovalEffect::Silent => {}
        }
        let edit = match history {
            Some(record) => OwnerEdit::replace(Arc::clone(owner), record)?,
            None => OwnerEdit::remove(Arc::clone(owner)),
        };
        edits.push(edit);
    }
    Ok((edits, effects))
}

fn accepted_effect(
    admitted: &Entry,
    compact_hash: Byte32,
    ancestors: Aggregate,
    descendants: Aggregate,
    status: Status,
) -> Result<Effect, Error> {
    let entry_snap = entry_snapshot(
        admitted,
        NeighborhoodTotals {
            ancestors,
            descendants,
        },
    )?;
    Ok(Effect::accepted_with_hash(
        entry_snap,
        compact_hash,
        status,
        admitted.source.residency_peer(),
    ))
}

/// Plan replacement-history records for `removals` together, or leave all victim
/// removals without history. Only prior history may make room, and cleanup
/// shares the admission's mutation bound.
fn plan_replacement_history<'a>(
    state: &'a AuthorityState,
    limits: &Limits,
    prepared: &PreparedAdmission,
    candidate: &OwnerEdit,
    removals: &mut [PlannedRemoval<'a>],
) -> Result<Vec<OwnerEdit>, Error> {
    if removals.is_empty() {
        return Ok(Vec::new());
    }
    // Pure capacity evictions never retire existing history, so skip building
    // victim history entries under `state.write()` whenever item slots are full.
    if prepared.conflicts.victims.is_empty()
        && !state.usage.history_fits(
            Amount {
                items: removals.len(),
                ..Amount::default()
            },
            Amount::default(),
            candidate.before(),
            limits,
        )
    {
        return Ok(Vec::new());
    }
    let clear_history = |removals: &mut [PlannedRemoval<'_>]| {
        for removal in removals {
            removal.history = None;
        }
    };
    let mut added = Amount::default();
    for removal in removals.iter_mut() {
        let record =
            build_history_entry(removal.owner, &prepared.conflicts.inputs, &prepared.removed)?;
        if let Some(entry) = &record {
            let Some(next) = added.checked_add(entry.charge()) else {
                clear_history(removals);
                return Ok(Vec::new());
            };
            added = next;
        }
        removal.history = record;
    }
    if !added.fits(limits.history) || !added.fits(limits.pipeline) {
        clear_history(removals);
        return Ok(Vec::new());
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
    let mut released_history = Amount::default();
    let mut retire = Vec::new();
    while !state
        .usage
        .history_fits(added, released_history, candidate.before(), limits)
    {
        let Some(&(_, hash)) = oldest.next() else {
            clear_history(removals);
            return Ok(Vec::new());
        };
        let old = state.owner(&hash).ok_or(Error::Stale)?;
        let Some(next_released) = released_history.checked_add(old.charge()) else {
            clear_history(removals);
            return Ok(Vec::new());
        };
        released_history = next_released;
        retire.push(OwnerEdit::remove(Arc::clone(old)));
    }
    Ok(retire)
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
    admission: Admission<'_>,
) -> Result<PlannedAdmission, Error> {
    let mut removals: Vec<PlannedRemoval<'_>> = if admission.is_submission() {
        removal_order(state, &prepared.removed)?
            .into_iter()
            .map(PlannedRemoval::plain)
            .collect()
    } else {
        prepared
            .removed
            .iter()
            .map(|hash| {
                state
                    .owner(hash)
                    .ok_or(Error::Stale)
                    .map(PlannedRemoval::plain)
            })
            .collect::<Result<Vec<_>, _>>()?
    };
    let retired_history = if admission.is_submission() {
        plan_replacement_history(state, limits, &prepared, &candidate_edit, &mut removals)?
    } else {
        Vec::new()
    };
    let (mut edits, mut effects) = build_removal_edits(
        state,
        removals.into_iter(),
        config.max_ancestors_count,
        retired_history
            .len()
            .saturating_add(prepared.late_entries.len())
            .saturating_add(1),
        |hash, old| {
            if !admission.is_submission() {
                return Ok(RemovalEffect::Silent);
            }
            let reason = if prepared.conflicts.victims.contains(hash) {
                Reject::RBFRejected(format!("replaced by tx {}", prepared.admitted.hash()))
            } else {
                capacity_rejection(accepted(old)?)
            };
            Ok(RemovalEffect::Reject(reason))
        },
    )?;
    edits.extend(retired_history);
    for (hash, edit) in prepared.late_entries {
        if !prepared.removed.contains(&hash) {
            edits.push(edit);
        }
    }
    effects.extend(candidate_effect);
    edits.push(candidate_edit);
    Ok(PlannedAdmission::Accepted(
        EditBatch::many_with_first_pending(edits, prepared.first_pending),
        effects,
    ))
}

fn plan_admission_transition(
    state: &AuthorityState,
    limits: &Limits,
    before: Option<Arc<Entry>>,
    input: &AdmissionFacts<'_>,
    admission: Admission<'_>,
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
    if before.as_deref().and_then(Entry::accepted).is_some() {
        return Ok(PlannedAdmission::Rejected(Reject::Duplicated(
            input.candidate.hash(),
        )));
    }
    let config = input.config;
    #[cfg(any(test, feature = "internal"))]
    if matches!(admission, Admission::Plug) && before.is_some() {
        return Ok(PlannedAdmission::Rejected(Reject::Full(
            "internal insertion would displace an owner".into(),
        )));
    }
    let mut prepared = match evaluate_admission(state, limits, input, admission) {
        Ok(prepared) => prepared,
        Err(Error::Rejected(reject)) => return Ok(PlannedAdmission::Rejected(reject)),
        Err(error) => return Err(error),
    };

    #[cfg(any(test, feature = "internal"))]
    if matches!(admission, Admission::Plug) && !prepared.removed.is_empty() {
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
    let candidate_effect = admission
        .relay_hash()
        .map(|hash| {
            accepted_effect(
                &prepared.admitted,
                hash.clone(),
                ancestors_agg,
                descendants_agg,
                admitted_status,
            )
        })
        .transpose()?;
    let strict_ancestors = (prepared.late_entries.is_empty()
        && !prepared.candidate_ancestors.is_empty()
        && prepared
            .candidate_ancestors
            .iter()
            .all(|anc| !prepared.removed.contains(anc)))
    .then(|| std::mem::take(&mut prepared.candidate_ancestors));
    let candidate_edit = OwnerEdit::admit(
        before,
        Arc::clone(&prepared.admitted),
        ancestors_agg,
        admitted_status,
        strict_ancestors,
    )?;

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

/// Remove a live owner (and its accepted descendants, leaf-first) atomically.
pub(crate) fn commit_removal(
    store: &Store,
    root: &Arc<Entry>,
    config: &TxPoolConfig,
    reason: Option<Reject>,
) -> Result<Option<Arc<Batch>>, Error> {
    let root_hash = root.hash_bytes();
    let (_, batch) = store.commit_with(|tx| {
        if !tx.state().is_owner(root) {
            return Err(Error::Stale);
        }
        if root.accepted().is_none() || !tx.state().children.contains_key(&root_hash) {
            let effects: Vec<Effect> = match (&reason, root.accepted()) {
                (Some(reason), Some(value)) => {
                    let totals = NeighborhoodTotals {
                        ancestors: tx.state().ancestor_sum(root, config.max_ancestors_count)?,
                        descendants: Aggregate::one(value),
                    };
                    let snap = entry_snapshot(root, totals)?;
                    vec![Effect::removed_accepted(root, reason.clone(), snap)?]
                }
                (None, Some(_)) => vec![Effect::withdrawn(root_hash)],
                _ => Vec::new(),
            };
            return tx.commit(
                OwnerEdit::remove(Arc::clone(root)),
                Vec::new(),
                CommitNotice::Effects(effects, Class::Trusted),
            );
        }
        let removed = tx.state().descendants_unbounded(&root_hash, None)?;
        let mut order = removal_order(tx.state(), &removed)?;
        if reason.is_some() {
            order.truncate(MAX_POOL_MUTATION_CANDIDATES);
        }
        let (edits, effects) = build_removal_edits(
            tx.state(),
            order.into_iter().map(PlannedRemoval::plain),
            config.max_ancestors_count,
            0,
            |_, _| {
                Ok(match &reason {
                    Some(reason) => RemovalEffect::Reject(reason.clone()),
                    None => RemovalEffect::WithdrawAnnouncement,
                })
            },
        )?;
        tx.commit(
            edits,
            Vec::new(),
            CommitNotice::Effects(effects, Class::Trusted),
        )
    })?;
    Ok(batch)
}

#[cfg(test)]
#[path = "../../tests/authority/membership_trim.rs"]
mod trim_tests;
