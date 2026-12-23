//! Direct ingress, resolution settlement, capacity refusal and peer revocation
//! committed atomically against `AuthorityState`.

use crate::{
    core::{
        entry::{
            Entry, Error, FullReason, Phase, Premises, RemoteOrigin, Resolution, Resolved, Source,
            hash_key, proposal_key,
        },
        outbox::{Batch, Class, Effect, PreparedBatch, RelayRejectPolicy},
        queue::peer_pacing_for_timeout,
        state::{AuthorityState, OwnerEdit},
        store::{Commit, CommitNotice, Store, WorkClaim},
    },
    error::Reject,
    util::FastHashSet,
};
use ckb_chain_spec::consensus::{Consensus, MAX_BLOCK_INTERVAL};
use ckb_network::PeerIndex;
use ckb_types::{
    core::{Cycle, TransactionView, tx_pool::TRANSACTION_SIZE_LIMIT},
    packed::{Byte32, ProposalShortId},
};
use ckb_verification::NonContextualTransactionVerifier;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

/// Size-checked and memory-compacted transaction admitted across the service
/// boundary before entering policy or runtime work.
#[derive(Debug)]
pub(crate) struct BoundedTransaction {
    transaction: Arc<TransactionView>,
}

#[derive(Debug)]
pub(crate) enum BoundedTransactionError {
    TooLarge { actual: u64, maximum: u64 },
    Allocation,
}

impl BoundedTransaction {
    pub(crate) fn try_new(transaction: TransactionView) -> Result<Self, BoundedTransactionError> {
        let actual = u64::try_from(transaction.data().serialized_size_in_block())
            .map_err(|_| BoundedTransactionError::Allocation)?;
        if actual > TRANSACTION_SIZE_LIMIT {
            return Err(BoundedTransactionError::TooLarge {
                actual,
                maximum: TRANSACTION_SIZE_LIMIT,
            });
        }
        let transaction = transaction
            .try_into_compact()
            .map_err(|_| BoundedTransactionError::Allocation)?;
        Ok(Self {
            transaction: Arc::new(transaction),
        })
    }

    pub(crate) fn into_transaction(self) -> Arc<TransactionView> {
        self.transaction
    }

    pub(crate) fn as_transaction(&self) -> &Arc<TransactionView> {
        &self.transaction
    }
}

/// Canonical non-contextual validation plus tx-pool single-transaction limits
/// (512 KB serialized size limit and forbidding loose cellbase transactions),
/// shared by both local RPC submission and network ingress.
pub(crate) fn non_contextual_verify(
    consensus: &Consensus,
    tx: &TransactionView,
) -> Result<(), Reject> {
    NonContextualTransactionVerifier::new(tx, consensus)
        .verify()
        .map_err(Reject::Verification)?;

    // Apply the pool's individual transaction size limit in addition to
    // canonical verification; a loose transaction must remain packable.
    let tx_size = tx.data().serialized_size_in_block() as u64;
    if tx_size > TRANSACTION_SIZE_LIMIT {
        return Err(Reject::ExceededTransactionSizeLimit(
            tx_size,
            TRANSACTION_SIZE_LIMIT,
        ));
    }
    // cellbase is only valid in a block, not as a loose transaction
    if tx.is_cellbase() {
        return Err(Reject::Malformed(
            "cellbase like".to_owned(),
            Default::default(),
        ));
    }

    Ok(())
}

/// Unaccepted remote transactions expire after 100 maximum block intervals.
const REMOTE_TX_EXPIRY_BLOCK_INTERVALS: u64 = 100;
const REMOTE_TX_EXPIRY_DURATION: Duration =
    Duration::from_secs(REMOTE_TX_EXPIRY_BLOCK_INTERVALS * MAX_BLOCK_INTERVAL);

pub(crate) fn remote_deadline() -> Result<Instant, Error> {
    Instant::now()
        .checked_add(REMOTE_TX_EXPIRY_DURATION)
        .ok_or(Error::Fault("remote deadline"))
}

pub(crate) fn remote_source_at(peer: PeerIndex, cycles: Cycle, deadline: Instant) -> Source {
    Source::Remote {
        origin: RemoteOrigin { peer, deadline },
        cycles: Some(cycles),
    }
}

pub(crate) fn remote_source(peer: PeerIndex, cycles: Cycle) -> Result<Source, Error> {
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
pub(crate) const INGRESS_BATCH_CHUNK: usize = 32;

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
pub(crate) fn commit_ingress_chunk(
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
pub(crate) enum RejectTarget<'a> {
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
pub(crate) fn commit_ingress(
    store: &Store,
    transaction: Arc<TransactionView>,
    source: Source,
) -> Result<Option<Arc<Batch>>, Error> {
    let (_, snapshot) = store.snapshot();
    let validity = validate_ingress_tx(snapshot.consensus(), &transaction, source);
    let hash = transaction.hash();
    let hash_bytes = hash_key(&hash);
    let effect_class = Class::from_source(source);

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
        tx.commit(edit, Vec::new(), CommitNotice::None)
    })?;
    Ok(batch)
}

/// Off-lock prepared state change for one background resolution outcome.
///
/// Holds only the resolution-specific artifacts; [`Job`] supplies the single
/// authoritative `(store, entry, view)` context at commit time. Waiting notices
/// stay inside `PreparedBatch` until outbox quota reservation succeeds so retries
/// neither rebuild nor drop `HashSet<Byte32>` inside `state.write()`.
pub(crate) enum ResolutionChange {
    Verify {
        after: Arc<Entry>,
        resolved: Arc<Resolved>,
    },
    Wait {
        after: Arc<Entry>,
        premises: Premises,
        notice: Option<PreparedBatch>,
    },
    Reject {
        reject: Reject,
        premises: Premises,
    },
}

impl ResolutionChange {
    pub(crate) fn prepare(before: &Arc<Entry>, result: Resolution) -> Result<Self, Error> {
        match result {
            Resolution::Rejected(reject, premises) => Ok(Self::Reject { reject, premises }),
            Resolution::Ready(resolved) => {
                let after = before.try_with_phase(Phase::Verify(Arc::clone(&resolved)))?;
                Ok(Self::Verify { after, resolved })
            }
            Resolution::Waiting(keys, premises) => {
                let after = before.try_with_phase(Phase::Waiting(keys))?;
                let effects = Effect::waiting(&after).into_iter().collect();
                let notice = PreparedBatch::new(effects, Class::from_source(before.source))?;
                Ok(Self::Wait {
                    after,
                    premises,
                    notice,
                })
            }
        }
    }

    pub(crate) fn commit(&mut self, job: &WorkClaim) -> Result<Option<Arc<Batch>>, Error> {
        self.commit_at(&job.store, &job.entry, job.view)
    }

    #[cfg(test)]
    pub(crate) fn commit_for_test(
        &mut self,
        store: &Store,
        entry: &Arc<Entry>,
        view: u64,
    ) -> Result<Option<Arc<Batch>>, Error> {
        self.commit_at(store, entry, view)
    }

    fn commit_at(
        &mut self,
        store: &Store,
        entry: &Arc<Entry>,
        view: u64,
    ) -> Result<Option<Arc<Batch>>, Error> {
        let (_, batch) = store.commit_with(|tx| {
            if !tx.state().is_owner(entry) {
                return Err(Error::Stale);
            }
            let premises = match self {
                Self::Verify { resolved, .. } => &resolved.premises,
                Self::Wait { premises, .. } | Self::Reject { premises, .. } => premises,
            };
            tx.state().validate_premises(view, premises)?;
            match self {
                Self::Verify { after, .. } => {
                    let edit = OwnerEdit::replace(Arc::clone(entry), Arc::clone(after))?;
                    tx.commit(edit, Vec::new(), CommitNotice::None)
                }
                Self::Wait { after, notice, .. } => {
                    let edit = OwnerEdit::replace(Arc::clone(entry), Arc::clone(after))?;
                    tx.commit(edit, Vec::new(), CommitNotice::Prepared(notice))
                }
                Self::Reject { reject, .. } => {
                    commit_rejection_locked(tx, RejectTarget::Current(entry), reject.clone())
                }
            }
        })?;
        Ok(batch)
    }

    #[cfg(test)]
    pub(crate) fn waiting_notice_weak(&self) -> Option<std::sync::Weak<Batch>> {
        match self {
            Self::Wait { notice, .. } => notice.as_ref().map(PreparedBatch::batch_weak),
            _ => None,
        }
    }
}

/// Record a capacity refusal without removing any existing owner.
pub(crate) fn commit_capacity_refusal(
    store: &Store,
    hash: &Byte32,
    source: Source,
    reason: FullReason,
) -> Result<Option<Arc<Batch>>, Error> {
    let hash_bytes = hash_key(hash);
    let (_, batch) = store.commit_with(|tx| {
        let relay_policy = candidate_relay_policy(tx.state(), &hash_bytes);
        let accounts = tx
            .state()
            .usage
            .rejection_snapshot(tx.limits(), source.residency_peer());
        let effect = Effect::capacity_refused(hash, reason, source, accounts, relay_policy);
        tx.commit_effects(vec![effect], Class::from_source(source))
    })?;
    Ok(batch)
}

/// Validate premises and commit a rejection (retiring `Current` if owned, or
/// revoking the entire preaccepted peer cohort on a remote malformed tx).
pub(crate) fn commit_rejection(
    store: &Store,
    view: u64,
    premises: &Premises,
    target: RejectTarget<'_>,
    reject: Reject,
) -> Result<Option<Arc<Batch>>, Error> {
    let cooldown = (matches!(reject, Reject::ExcessiveVerifyTime)
        && matches!(target.source(), Source::Remote { .. }))
    .then(|| {
        target.owner().map(|entry| {
            (
                entry.hash_bytes(),
                hash_key(&entry.transaction.witness_hash()),
            )
        })
    })
    .flatten();
    let pacing = matches!(target, RejectTarget::Current(_))
        .then(|| peer_pacing_for_timeout(target.source(), &reject))
        .flatten();
    let (_, batch) = store.commit_with(|tx| {
        tx.state().validate_premises(view, premises)?;
        if let RejectTarget::Current(expected) = target
            && !tx.state().is_owner(expected)
        {
            return Err(Error::Stale);
        }
        commit_rejection_locked(tx, target, reject)?;
        // Record remote CPU-budget cooldown and soft peer pacing only after
        // view/premises/owner validation and rejection commit all succeed in
        // the same write lock, so stale verification results or full
        // generation resets can never race or pollute the next generation.
        if let Some((tx_hash, witness_hash)) = cooldown {
            tx.record_budget_cooldown(tx_hash, witness_hash);
        }
        if let Some((peer, delay)) = pacing {
            tx.pace_peer(peer, delay);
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
    effect_class: Class,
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
    tx.commit(
        edits,
        Vec::new(),
        CommitNotice::Effects(effects, effect_class),
    )?;
    tx.apply_ban(peer, deadline);
    Ok(())
}

/// Shared locked rejection helper used by ingress, resolution, worker failure
/// and membership admission rejections.
pub(in crate::policy) fn commit_rejection_locked(
    tx: &mut Commit<'_>,
    target: RejectTarget<'_>,
    reject: Reject,
) -> Result<(), Error> {
    let source = target.source();
    let hash = target.hash();
    let effect_class = Class::from_source(source);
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
        || {
            tx.state()
                .usage
                .rejection_snapshot(tx.limits(), source.residency_peer())
        },
        relay_policy,
    )?;
    match target {
        RejectTarget::Current(before) => tx.commit(
            OwnerEdit::remove(Arc::clone(before)),
            Vec::new(),
            CommitNotice::Effects(vec![effect], effect_class),
        ),
        RejectTarget::Incoming { .. } => tx.commit_effects(vec![effect], effect_class),
    }
}

#[cfg(test)]
#[path = "../tests/authority/ingress.rs"]
mod tests;
