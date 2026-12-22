//! Direct ingress, resolution settlement, capacity refusal and peer revocation
//! committed atomically against `AuthorityState`.

use super::{
    jobs::Resolution,
    model::{
        Entry, Error, FullReason, Phase, Premises, RemoteOrigin, Resolved, Source, hash_key,
        proposal_key,
    },
    notice::{Batch, Effect, RelayRejectPolicy},
    state::{AuthorityState, OwnerEdit},
    store::{Commit, Store},
};
use crate::{error::Reject, util::FastHashSet, verification::non_contextual_verify};
use ckb_chain_spec::consensus::{Consensus, MAX_BLOCK_INTERVAL};
use ckb_network::PeerIndex;
use ckb_types::{
    core::{Cycle, TransactionView},
    packed::{Byte32, ProposalShortId},
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

/// Unaccepted remote transactions expire after 100 maximum block intervals.
const REMOTE_TX_EXPIRY_BLOCK_INTERVALS: u64 = 100;
const REMOTE_TX_EXPIRY_DURATION: Duration =
    Duration::from_secs(REMOTE_TX_EXPIRY_BLOCK_INTERVALS * MAX_BLOCK_INTERVAL);

pub(super) fn remote_deadline() -> Result<Instant, Error> {
    Instant::now()
        .checked_add(REMOTE_TX_EXPIRY_DURATION)
        .ok_or(Error::Fault("remote deadline"))
}

pub(super) fn remote_source_at(peer: PeerIndex, cycles: Cycle, deadline: Instant) -> Source {
    Source::Remote {
        origin: RemoteOrigin { peer, deadline },
        cycles: Some(cycles),
    }
}

pub(super) fn remote_source(peer: PeerIndex, cycles: Cycle) -> Result<Source, Error> {
    Ok(remote_source_at(peer, cycles, remote_deadline()?))
}

fn validate_ingress_tx(
    consensus: &Consensus,
    transaction: &TransactionView,
    source: Source,
) -> Result<(), Reject> {
    let max_cycles = consensus.max_block_cycles();
    if source
        .declared_cycles()
        .is_some_and(|cycles| cycles > max_cycles)
    {
        return Err(Reject::Malformed(
            "remote declared cycles".into(),
            format!("declared cycles exceed consensus maximum {max_cycles}"),
        ));
    }
    non_contextual_verify(consensus, transaction)
}

/// Maximum fresh transactions committed per single write-lock acquisition in a
/// network relay or proposal batch, balancing lock amortization with reorg preemption.
pub(super) const INGRESS_BATCH_CHUNK: usize = 32;

fn is_fresh_unbanned(
    state: &AuthorityState,
    now: Instant,
    peer: Option<PeerIndex>,
    hash: [u8; 32],
    seen_proposals: &mut FastHashSet<[u8; ProposalShortId::TOTAL_SIZE]>,
) -> bool {
    // `proposal_key(&hash)` is `hash[..10]`, so tracking proposal keys already
    // rejects both duplicate full hashes and short-ID collisions in one set.
    state.is_fresh_for_peer(now, peer, hash) && seen_proposals.insert(proposal_key(&hash))
}

/// Fast-path chunked ingress for fresh, valid transactions in a uniform-source
/// network relay or proposal batch (all items share one notice class and at
/// most one remote peer).
///
/// Pre-screens the fresh, unbanned prefix under one read lock, runs
/// non-contextual consensus checks and `Entry` construction off-lock, then
/// installs the longest within-budget prefix under one write lock.
pub(super) fn commit_ingress_chunk(
    store: &Store,
    items: &[(Arc<TransactionView>, Source)],
) -> Result<usize, Error> {
    if items.is_empty() {
        return Ok(0);
    }
    let (snapshot, fresh_prefix) = {
        let state = store.state_read();
        let now = Instant::now();
        let mut seen_proposals = FastHashSet::default();
        let count = items
            .iter()
            .take_while(|(tx, source)| {
                let hash = hash_key(tx.hash_ref());
                !(matches!(source, Source::Remote { .. })
                    && store.is_tx_budget_cooled_down(tx, now))
                    && is_fresh_unbanned(
                        &state,
                        now,
                        source.residency_peer(),
                        hash,
                        &mut seen_proposals,
                    )
            })
            .count();
        (Arc::clone(&state.snapshot), count)
    };
    let Some(fresh_items) = items.get(..fresh_prefix).filter(|slice| !slice.is_empty()) else {
        return Ok(0);
    };
    let mut prepared = Vec::with_capacity(fresh_items.len());
    for (transaction, source) in fresh_items {
        if validate_ingress_tx(snapshot.consensus(), transaction, *source).is_err() {
            break;
        }
        let Ok(entry) = Entry::try_new(
            Arc::clone(transaction),
            store.next_arrival()?,
            *source,
            Phase::Resolve,
        ) else {
            break;
        };
        if store.budget.limits.fits_per_job(&entry).is_err() {
            break;
        }
        prepared.push(entry);
    }
    if prepared.is_empty() {
        return Ok(0);
    }
    let (committed, _) = store.commit_with(|tx| Ok(tx.commit_fresh_resolve_prefix(&prepared)))?;
    Ok(committed)
}

/// Rejection authority boundary distinguishing an unowned candidate refusal
/// from retiring a live pool owner.
///
/// Encoding ownership directly makes mismatched `(owner, hash, source)` pairs
/// and accidental removal of an incumbent owner unrepresentable at compile time.
#[derive(Clone, Copy)]
pub(super) enum RejectTarget<'a> {
    /// Reject an incoming submission or direct request without removing an
    /// incumbent owner on ordinary refusals (remote malformed rejections still
    /// revoke that peer's preaccepted cohort).
    Incoming { hash: &'a Byte32, source: Source },
    /// Retire the exact live pool owner (`Arc::ptr_eq` checked inside the lock).
    Current(&'a Arc<Entry>),
}

impl<'a> RejectTarget<'a> {
    fn hash(self) -> &'a Byte32 {
        match self {
            Self::Incoming { hash, .. } => hash,
            Self::Current(owner) => owner.transaction.hash_ref(),
        }
    }

    fn hash_bytes(self) -> [u8; 32] {
        match self {
            Self::Incoming { hash, .. } => hash_key(hash),
            Self::Current(owner) => owner.hash_bytes(),
        }
    }

    fn source(self) -> Source {
        match self {
            Self::Incoming { source, .. } => source,
            Self::Current(owner) => owner.source,
        }
    }

    fn owner(self) -> Option<&'a Arc<Entry>> {
        match self {
            Self::Incoming { .. } => None,
            Self::Current(owner) => Some(owner),
        }
    }

    /// Determine whether rejecting this target may emit a hash-keyed relay
    /// `Reject`. Retiring the live owner always emits; incoming refusals
    /// suppress emission when a live accepted owner remains at the same hash.
    fn relay_policy(self, state: &AuthorityState) -> RelayRejectPolicy {
        match self {
            Self::Current(_) => RelayRejectPolicy::EmitIfRemote,
            Self::Incoming { hash, .. } => candidate_relay_policy(state, &hash_key(hash)),
        }
    }
}

/// Suppress hash-keyed relay `Reject` whenever a live accepted owner remains at
/// `hash` so duplicate remote requests never revoke its pending announcement.
fn candidate_relay_policy(state: &AuthorityState, hash: &[u8; 32]) -> RelayRejectPolicy {
    if state
        .owner(hash)
        .is_none_or(|owner| owner.accepted().is_none())
    {
        RelayRejectPolicy::EmitIfRemote
    } else {
        RelayRejectPolicy::Suppress
    }
}

/// Validate a received transaction off-lock, then retain, acknowledge or
/// promote its live owner atomically under one short write guard.
pub(super) fn commit_ingress(
    store: &Store,
    transaction: Arc<TransactionView>,
    source: Source,
) -> Result<Option<Arc<Batch>>, Error> {
    let (_, snapshot) = store.snapshot();
    let validity = validate_ingress_tx(snapshot.consensus(), &transaction, source);
    let hash = transaction.hash();
    let hash_bytes = hash_key(&hash);
    let effect_class = source.notice_class();

    let (_, batch) = store.commit_with(|tx| {
        if let Source::Remote { origin, .. } = source {
            let banned = tx.state().is_peer_banned(origin.peer, tx.now());
            let cooled_down = !banned && tx.is_tx_budget_cooled_down(&transaction);
            if cooled_down {
                crate::metrics::record_verify_budget_cooldown_hit();
            }
            if banned || cooled_down {
                if candidate_relay_policy(tx.state(), &hash_bytes) == RelayRejectPolicy::Suppress {
                    return Ok(());
                }
                return tx.commit_effects(vec![Effect::relay_reject(hash_bytes)], effect_class);
            }
        }
        if let Err(reject) = validity {
            return commit_rejection_locked(
                tx,
                RejectTarget::Incoming {
                    hash: &hash,
                    source,
                },
                reject,
            );
        }
        let current = tx.state().owner(&hash_bytes).cloned();
        let (next_source, phase) = match (current.as_deref(), source) {
            (Some(old), _) if old.can_resubmit() => (source, Phase::Resolve),
            (Some(old), Source::Remote { origin, .. }) => {
                let effect = if old.accepted().is_some() {
                    Effect::relay_ok(Some(origin.peer), hash_bytes)
                } else {
                    Effect::relay_reject(hash_bytes)
                };
                return tx.commit_effects(vec![effect], effect_class);
            }
            (Some(old), _) if old.accepted().is_some() => return Ok(()),
            (Some(old), Source::Proposal { .. }) => {
                // The proposal identifies the raw transaction, not its witnesses.
                // Promote only the exact remote body already being processed.
                if !matches!(old.source, Source::Remote { .. })
                    || old.transaction.witness_hash() != transaction.witness_hash()
                {
                    return Ok(());
                }
                let phase = match &old.phase {
                    Phase::Verify(resolved) if resolved.view == tx.state().view => {
                        Phase::Verify(Arc::clone(resolved))
                    }
                    _ => Phase::Resolve,
                };
                (old.source.promote_remote(), phase)
            }
            (None, Source::Proposal { .. }) => (Source::Proposal { remote: None }, Phase::Resolve),
            (_, source) => (source, Phase::Resolve),
        };
        let arrival = match &current {
            Some(old) => old.arrival,
            None => store.next_arrival()?,
        };
        let after = Entry::try_new(transaction, arrival, next_source, phase)?;
        tx.limits().fits_per_job(&after)?;
        let edit = match current {
            Some(before) => OwnerEdit::replace(before, after)?,
            None => OwnerEdit::insert(after),
        };
        tx.commit_single(edit, Vec::new(), effect_class)
    })?;
    Ok(batch)
}

/// Off-lock prepared state transition for one background resolution outcome,
/// built once before `commit_attempt` so `state.write()` does no owner sizing,
/// `Premises` cloning, or waiting-effect `HashSet` allocation.
pub(super) enum PreparedResolution {
    Ready {
        view: u64,
        before: Arc<Entry>,
        after: Arc<Entry>,
        resolved: Arc<Resolved>,
    },
    Waiting {
        view: u64,
        before: Arc<Entry>,
        after: Arc<Entry>,
        premises: Premises,
        waiting_effects: Option<Vec<Effect>>,
    },
    Rejected {
        view: u64,
        before: Arc<Entry>,
        premises: Premises,
        reject: Reject,
    },
}

fn check_resolution_target(
    tx: &Commit<'_>,
    before: &Arc<Entry>,
    view: u64,
    premises: &Premises,
) -> Result<(), Error> {
    if !tx.state().is_owner(before) {
        return Err(Error::Stale);
    }
    tx.state().validate_premises(view, premises)
}

impl PreparedResolution {
    pub(super) fn prepare(
        before: &Arc<Entry>,
        view: u64,
        result: Resolution,
    ) -> Result<Self, Error> {
        match result {
            Resolution::Rejected(reject, premises) => Ok(Self::Rejected {
                view,
                before: Arc::clone(before),
                premises,
                reject,
            }),
            Resolution::Ready(resolved) => {
                let after = before.try_with_phase(Phase::Verify(Arc::clone(&resolved)))?;
                Ok(Self::Ready {
                    view,
                    before: Arc::clone(before),
                    after,
                    resolved,
                })
            }
            Resolution::Waiting(keys, premises) => {
                let after = before.try_with_phase(Phase::Waiting(keys))?;
                let waiting_effects = Some(Effect::waiting(&after).into_iter().collect());
                Ok(Self::Waiting {
                    view,
                    before: Arc::clone(before),
                    after,
                    premises,
                    waiting_effects,
                })
            }
        }
    }

    pub(super) fn commit(&mut self, store: &Store) -> Result<Option<Arc<Batch>>, Error> {
        match self {
            Self::Rejected {
                view,
                before,
                premises,
                reject,
            } => {
                let (_, batch) = store.commit_with(|tx| {
                    check_resolution_target(tx, before, *view, premises)?;
                    commit_rejection_locked(tx, RejectTarget::Current(before), reject.clone())
                })?;
                Ok(batch)
            }
            Self::Ready {
                view,
                before,
                after,
                resolved,
            } => {
                let (_, batch) = store.commit_with(|tx| {
                    check_resolution_target(tx, before, *view, &resolved.premises)?;
                    let edit = OwnerEdit::replace(Arc::clone(before), Arc::clone(after))?;
                    tx.commit_single(edit, Vec::new(), before.source.notice_class())
                })?;
                Ok(batch)
            }
            Self::Waiting {
                view,
                before,
                after,
                premises,
                waiting_effects,
            } => {
                // Take prebuilt waiting effects off-lock so `state.write()`
                // performs zero `HashSet` cloning; rebuild off-lock only if an
                // earlier outbox-full retry already moved them.
                let mut effects = waiting_effects
                    .take()
                    .unwrap_or_else(|| Effect::waiting(after).into_iter().collect());
                let result = store.commit_with(|tx| {
                    check_resolution_target(tx, before, *view, premises)?;
                    let edit = OwnerEdit::replace(Arc::clone(before), Arc::clone(after))?;
                    tx.commit_single(
                        edit,
                        std::mem::take(&mut effects),
                        before.source.notice_class(),
                    )
                });
                // Drop any unmoved effects strictly outside `state.write()`.
                drop(effects);
                result.map(|(_, batch)| batch)
            }
        }
    }
}

/// Record a capacity refusal without removing any existing owner.
pub(super) fn commit_capacity_refusal(
    store: &Store,
    hash: &Byte32,
    source: Source,
    reason: FullReason,
) -> Result<Option<Arc<Batch>>, Error> {
    let hash_bytes = hash_key(hash);
    let (_, batch) = store.commit_with(|tx| {
        let relay_policy = candidate_relay_policy(tx.state(), &hash_bytes);
        let effect = Effect::capacity_refused(
            hash,
            reason,
            source,
            &tx.state().usage,
            tx.limits(),
            relay_policy,
        );
        tx.commit_effects(vec![effect], source.notice_class())
    })?;
    Ok(batch)
}

/// Validate premises and commit a rejection (retiring `Current` if owned, or
/// revoking the entire preaccepted peer cohort on a remote malformed tx).
pub(super) fn commit_rejection(
    store: &Store,
    view: u64,
    premises: &Premises,
    target: RejectTarget<'_>,
    reject: Reject,
) -> Result<Option<Arc<Batch>>, Error> {
    let hash_bytes = target.hash_bytes();
    let cooldown_witness = (matches!(reject, Reject::ExcessiveVerifyTime)
        && matches!(target.source(), Source::Remote { .. }))
    .then(|| {
        target
            .owner()
            .map(|entry| hash_key(&entry.transaction.witness_hash()))
    })
    .flatten();
    let (_, batch) = store.commit_with(|tx| {
        tx.state().validate_premises(view, premises)?;
        if let RejectTarget::Current(expected) = target
            && !tx.state().is_owner(expected)
        {
            return Err(Error::Stale);
        }
        commit_rejection_locked(tx, target, reject)?;
        // Record remote CPU-budget cooldown only after view/premises/owner
        // validation and rejection commit all succeed in the same write lock,
        // so stale verification results from a previous view can never pollute
        // the new view's cooldown table.
        if let Some(witness_hash) = cooldown_witness {
            tx.record_budget_cooldown(hash_bytes, witness_hash);
        }
        Ok(())
    })?;
    Ok(batch)
}

fn ban_malformed_peer_locked(
    tx: &mut Commit<'_>,
    peer: PeerIndex,
    hash: &Byte32,
    reject: Reject,
    effect_class: super::notice::Class,
) -> Result<(), Error> {
    let peer_hashes: Vec<[u8; 32]> = tx
        .state()
        .peer_members
        .get(&peer)
        .map(|members| members.iter().copied().collect())
        .unwrap_or_default();
    let deadline = tx
        .now()
        .checked_add(Duration::from_secs(
            crate::constants::MALFORMED_TX_BAN_SECONDS,
        ))
        .ok_or(Error::Fault("ban deadline"))?;
    let hash_bytes = hash_key(hash);
    // An ingress failure can precede ownership. Leave a different owner's
    // relay state intact, including an already accepted witness.
    let unowned = tx.state().owner(&hash_bytes).is_none();
    let individual_effect_count = peer_hashes
        .len()
        .saturating_add(usize::from(unowned))
        .saturating_add(1);
    let individual_relay_effects =
        individual_effect_count <= crate::constants::MAX_POOL_MUTATION_CANDIDATES + 1;
    let mut effects = if individual_relay_effects {
        let mut effects = Vec::with_capacity(individual_effect_count);
        effects.push(Effect::banned(hash, reject, peer, deadline)?);
        if unowned {
            effects.push(Effect::relay_reject(hash_bytes));
        }
        effects
    } else {
        // When a banned peer owns more preaccepted entries than one bounded
        // remote notice batch can carry individually, emit a single
        // `GenerationReset` so the relayer reconciles all revoked entries
        // without exceeding `remote_batch.effects`.
        vec![
            Effect::banned(hash, reject, peer, deadline)?,
            Effect::reset(),
        ]
    };
    let mut edits = Vec::with_capacity(peer_hashes.len());
    for member_hash in peer_hashes {
        let entry = tx
            .state()
            .owner(&member_hash)
            .filter(|entry| entry.preaccepted_peer() == Some(peer))
            .cloned()
            .ok_or(Error::Fault("peer projection"))?;
        if individual_relay_effects {
            effects.push(Effect::relay_reject(member_hash));
        }
        edits.push(OwnerEdit::remove(entry));
    }
    tx.commit_edits(edits, Vec::new(), effects, effect_class)?;
    tx.apply_ban(peer, deadline);
    Ok(())
}

/// Shared locked rejection helper used by ingress, resolution, worker failure
/// and membership admission rejections.
pub(super) fn commit_rejection_locked(
    tx: &mut Commit<'_>,
    target: RejectTarget<'_>,
    reject: Reject,
) -> Result<(), Error> {
    let source = target.source();
    let hash = target.hash();
    let effect_class = source.notice_class();
    if reject.is_malformed_tx()
        && let Source::Remote {
            origin,
            cycles: Some(_),
        } = source
    {
        return ban_malformed_peer_locked(tx, origin.peer, hash, reject, effect_class);
    }

    let relay_policy = target.relay_policy(tx.state());
    let effect = Effect::candidate_rejected(
        hash,
        reject,
        source,
        target.owner().map(Arc::as_ref),
        &tx.state().usage,
        tx.limits(),
        relay_policy,
    )?;
    match target {
        RejectTarget::Current(before) => tx.commit_single(
            OwnerEdit::remove(Arc::clone(before)),
            vec![effect],
            effect_class,
        ),
        RejectTarget::Incoming { .. } => tx.commit_effects(vec![effect], effect_class),
    }
}

#[cfg(test)]
#[path = "../tests/authority/ingress.rs"]
mod tests;
