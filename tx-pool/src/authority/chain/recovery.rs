//! Generation clearing and bounded fallback recovery when detailed chain
//! reconciliation exceeds pipeline or notice limits.

#[cfg(test)]
use super::PreparedReorg;
use super::{PreparedFork, current_source};
#[cfg(test)]
use crate::service::ChainReorgArgs;
use crate::{
    authority::{
        model::{Entry, Error, Phase, Source, hash_key},
        notice::{Batch, Class, Effect, PreparedBatch},
        state::{AuthorityState, LifecycleProposals, OwnerEdit},
        store::{CommitNotice, Store},
    },
    service::message::ClearScope,
    util::FastHashSet,
};
use ckb_snapshot::Snapshot;
use ckb_types::core::TransactionView;
use std::sync::Arc;

/// Commit a clear against the ordered chain view, invalidating older work.
pub(in crate::authority) fn commit_clear(
    store: &Store,
    scope: ClearScope,
) -> Result<Option<Arc<Batch>>, Error> {
    let _priority = store.enter_reorg_priority();
    let (_, batch) = store.commit_reorg(|tx| match scope {
        ClearScope::All => tx.replace_generation(
            Arc::clone(&tx.state().snapshot),
            CommitNotice::Effects(vec![Effect::reset()], Class::Critical),
        ),
        ClearScope::ResetTo(snapshot) => tx.replace_generation(
            snapshot,
            CommitNotice::Effects(vec![Effect::reset()], Class::Critical),
        ),
        ClearScope::Unaccepted => {
            let next_snapshot = Arc::clone(&tx.state().snapshot);
            let mut edits: Vec<OwnerEdit> = tx
                .state()
                .preaccepted_owners
                .iter()
                .chain(tx.state().history_by_arrival.iter().map(|(_, hash)| hash))
                .filter_map(|hash| tx.state().owner(hash))
                .map(|entry| OwnerEdit::remove(Arc::clone(entry)))
                .collect();
            tx.commit_lifecycle(
                &mut edits,
                &mut Vec::new(),
                CommitNotice::Effects(vec![Effect::reset()], Class::Critical),
                next_snapshot,
                &LifecycleProposals::EMPTY,
                &[],
            )
        }
    })?;
    Ok(batch)
}

/// Explicit retention priority for bounded fallback recovery so live accepted
/// winners and detached-block transactions always outrank optional replacement
/// history when pipeline shedding drops excess entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum RecoveryTier {
    Accepted = 0,
    Detached = 1,
    PreacceptedLocal = 2,
    PreacceptedProposal = 3,
    PreacceptedRemote = 4,
    ReplacedHistory = 5,
}

struct RecoveryCandidate {
    transaction: Arc<TransactionView>,
    source: Source,
    tier: RecoveryTier,
    arrival: u64,
}

struct RecoveryPlan {
    version: (u64, u64),
    entries: Vec<Arc<Entry>>,
    #[cfg(test)]
    _off_lock_drop: crate::authority::store::OffLockDropGuard,
}

fn collect_recovery_candidates(
    state: &AuthorityState,
    snapshot: &Snapshot,
    replaced: &FastHashSet<[u8; 32]>,
    compacted_detached: &[Arc<TransactionView>],
) -> Vec<RecoveryCandidate> {
    let mut candidates =
        Vec::with_capacity(state.owners.len().saturating_add(compacted_detached.len()));
    for (hash, entry) in &state.owners {
        if replaced.contains(hash) {
            continue;
        }
        let (source, tier) = if entry.accepted().is_some() {
            (Source::Recovery, RecoveryTier::Accepted)
        } else if let Some(source) = current_source(entry, &state.snapshot, snapshot) {
            let tier = if matches!(entry.phase, Phase::Replaced(_)) {
                RecoveryTier::ReplacedHistory
            } else {
                match source {
                    Source::Local | Source::Recovery => RecoveryTier::PreacceptedLocal,
                    Source::Proposal { .. } => RecoveryTier::PreacceptedProposal,
                    Source::Remote { .. } => RecoveryTier::PreacceptedRemote,
                }
            };
            (source, tier)
        } else {
            continue;
        };
        candidates.push(RecoveryCandidate {
            transaction: Arc::clone(&entry.transaction),
            source,
            tier,
            arrival: entry.arrival,
        });
    }
    candidates.extend(
        compacted_detached
            .iter()
            .enumerate()
            .map(|(index, tx)| RecoveryCandidate {
                transaction: Arc::clone(tx),
                source: Source::Recovery,
                tier: RecoveryTier::Detached,
                arrival: index as u64,
            }),
    );
    candidates
}

fn order_recovery_candidates(
    candidates: &mut [RecoveryCandidate],
    snapshot: &Snapshot,
) -> Result<(), Error> {
    candidates.sort_unstable_by_key(|item| {
        (
            item.tier,
            item.arrival,
            hash_key(item.transaction.hash_ref()),
        )
    });
    crate::dependency_sort::sort_by_dependencies_with_cell_data(
        candidates,
        |item| item.transaction.as_ref(),
        |point| crate::dependency_sort::snapshot_live_cell_data(snapshot, point),
    )
    .map_err(|_| Error::Full("recovery dependency ordering".into()))
}

fn build_recovery_entries(
    store: &Store,
    candidates: Vec<RecoveryCandidate>,
) -> Result<Vec<Arc<Entry>>, Error> {
    let mut entries = Vec::with_capacity(candidates.len());
    for item in candidates {
        let arrival = if matches!(item.source, Source::Recovery) {
            store.next_arrival()?
        } else {
            item.arrival
        };
        entries.push(Entry::try_new(
            item.transaction,
            arrival,
            item.source,
            Phase::Resolve,
        )?);
    }
    Ok(entries)
}

/// Bounded fallback when detailed reconciliation exceeds pipeline or notice limits.
pub(super) fn commit_recover_bounded_fork(
    store: &Store,
    fork: &PreparedFork<'_>,
) -> Result<Option<Arc<Batch>>, Error> {
    // A detached body supersedes an existing owner of the same hash. Only
    // detached transactions which survived compaction participate in recovery.
    let mut replaced = fork.attached.clone();
    replaced.extend(fork.detached_raw.iter().map(|tx| hash_key(tx.hash_ref())));
    let mut effects = vec![Effect::reset()];
    if !fork.attached_views.is_empty() {
        effects.push(Effect::blocks(fork.attached_views.to_vec()));
    }
    let mut notice = PreparedBatch::new(effects, Class::Critical)?;
    let (_, batch) = store.commit_reorg_retry(
        || {
            let (version, mut candidates) = {
                let state = store.open_state_read()?;
                state.next_view()?;
                let version = (state.view, state.mutation_epoch());
                let candidates = collect_recovery_candidates(
                    &state,
                    fork.snapshot,
                    &replaced,
                    &fork.detached_raw,
                );
                (version, candidates)
            };
            order_recovery_candidates(&mut candidates, fork.snapshot)?;
            let entries = build_recovery_entries(store, candidates)?;
            Ok(RecoveryPlan {
                version,
                entries,
                #[cfg(test)]
                _off_lock_drop: crate::authority::store::OffLockDropGuard::new(),
            })
        },
        |tx, plan| {
            // A writer already past the priority gate can invalidate the plan.
            if (tx.state().view, tx.state().mutation_epoch()) != plan.version {
                return Err(Error::Stale);
            }
            tx.replace_generation_for_recovery(
                Arc::clone(fork.snapshot),
                &fork.attached_views,
                &mut plan.entries,
                CommitNotice::Prepared(&mut notice),
            )
        },
    )?;
    Ok(batch)
}

#[cfg(test)]
pub(in crate::authority) fn commit_recover_bounded(
    store: &Store,
    command: &ChainReorgArgs,
) -> Result<Option<Arc<Batch>>, Error> {
    match PreparedReorg::prepare(store, command)? {
        PreparedReorg::Reset(snapshot) => commit_clear(store, ClearScope::ResetTo(snapshot)),
        PreparedReorg::Fork(fork) => commit_recover_bounded_fork(store, &fork),
    }
}
