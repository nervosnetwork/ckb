//! Generation clearing and bounded fallback recovery when detailed chain
//! reconciliation exceeds pipeline or notice limits.

use super::{
    attached_block_views, check_view_counter, current_source, extract_detached_txs, fault_on_err,
};
use crate::{
    authority::{
        model::{Entry, Error, Phase, Source, hash_key, proposal_key},
        notice::{Batch, Class, Effect},
        state::{AuthorityState, OwnerEdit},
        store::Store,
    },
    service::{ChainReorgArgs, message::ClearScope},
    util::{FastHashMap, FastHashSet, fast_hash_map},
};
use ckb_snapshot::Snapshot;
use ckb_types::core::{BlockView, TransactionView};
use std::sync::Arc;

/// Commit a clear against the ordered chain view, invalidating older work.
pub(in crate::authority) fn commit_clear(
    store: &Store,
    scope: ClearScope,
) -> Result<Option<Arc<Batch>>, Error> {
    let _priority = store.enter_reorg_priority();
    let (_, batch) = store.commit_reorg(|tx| {
        check_view_counter(tx.state.view)?;
        match scope {
            ClearScope::All => tx.replace_generation(Arc::clone(&tx.state.snapshot)),
            ClearScope::ResetTo(snapshot) => tx.replace_generation(snapshot),
            ClearScope::Unaccepted => {
                let next_snapshot = Arc::clone(&tx.state.snapshot);
                let edits: Vec<OwnerEdit> = tx
                    .state
                    .owners
                    .iter()
                    .filter(|(_, entry)| entry.accepted().is_none())
                    .map(|(hash, entry)| OwnerEdit::remove(*hash, Arc::clone(entry)))
                    .collect();
                tx.commit_edits(edits, Vec::new(), vec![Effect::reset()], Class::Critical)?;
                tx.apply_lifecycle(next_snapshot, Some(&[]), &[]);
                Ok(())
            }
        }
    })?;
    Ok(batch)
}

/// Explicit retention priority for bounded fallback recovery so live accepted
/// winners and detached-block transactions always outrank optional replacement
/// history when pipeline shedding (`retain_fitting`) drops excess entries.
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

fn commit_recovery_candidates(
    store: &Store,
    tx: &mut crate::authority::store::Commit<'_>,
    version: (u64, u64),
    candidates: Vec<RecoveryCandidate>,
    snapshot: &Arc<Snapshot>,
    attached_views: &[Arc<BlockView>],
) -> Result<(), Error> {
    // A writer already past the priority gate can invalidate the plan.
    // Allocate arrivals and evaluate expiring peer bans at commit time.
    if (tx.state.view, tx.state.mutation_epoch()) != version {
        return Err(Error::Stale);
    }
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
    let mut seen_proposals = FastHashSet::default();
    entries.retain(|entry| {
        !entry
            .preaccepted_peer()
            .is_some_and(|peer| tx.state.is_peer_banned(peer, tx.now))
            && seen_proposals.insert(proposal_key(&entry.hash_bytes()))
    });
    tx.limits.retain_fitting(&mut entries)?;

    let mut retained: FastHashMap<[u8; 32], Arc<Entry>> = fast_hash_map(entries.len());
    for entry in entries {
        retained.insert(entry.hash_bytes(), entry);
    }
    let mut edits = Vec::with_capacity(tx.state.owners.len().saturating_add(retained.len()));
    for (hash, entry) in &tx.state.owners {
        edits.push(OwnerEdit::new(
            *hash,
            Some(Arc::clone(entry)),
            retained.remove(hash),
        ));
    }
    edits.extend(retained.into_iter().map(|(h, e)| OwnerEdit::insert(h, e)));
    let mut effects = vec![Effect::reset()];
    if !attached_views.is_empty() {
        effects.push(Effect::blocks(attached_views.to_vec()));
    }
    tx.commit_edits(edits, Vec::new(), effects, Class::Critical)?;
    // Recovery moves every retained owner back to Resolve.
    tx.apply_lifecycle(Arc::clone(snapshot), Some(&[]), attached_views);
    Ok(())
}

/// Bounded fallback when detailed reconciliation exceeds pipeline or notice limits.
pub(in crate::authority) fn commit_recover_bounded(
    store: &Store,
    command: &ChainReorgArgs,
) -> Result<Option<Arc<Batch>>, Error> {
    let snapshot = command.snapshot();
    let Some(fork) = command.fork() else {
        return commit_clear(store, ClearScope::ResetTo(Arc::clone(snapshot)));
    };
    let attached_views = attached_block_views(&fork.attached_blocks);
    let attached: FastHashSet<[u8; 32]> = fork
        .attached_blocks
        .iter()
        .flat_map(BlockView::tx_hashes)
        .map(hash_key)
        .collect();
    let compacted_detached = fault_on_err(
        store,
        extract_detached_txs(&fork.detached_blocks, &attached),
    )?
    .transactions;

    // A detached body supersedes an existing owner of the same hash. Only
    // detached transactions which survived compaction participate in recovery.
    let mut replaced = attached;
    replaced.extend(compacted_detached.iter().map(|tx| hash_key(tx.hash_ref())));
    let mut priority = None;
    loop {
        let (version, mut candidates) = {
            let state = store.open_state_read()?;
            if let Err(err) = check_view_counter(state.view) {
                drop(state);
                return fault_on_err(store, Err(err));
            }
            let version = (state.view, state.mutation_epoch());
            let candidates =
                collect_recovery_candidates(&state, snapshot, &replaced, &compacted_detached);
            (version, candidates)
        };
        order_recovery_candidates(&mut candidates, snapshot)?;

        let result = store.commit_reorg_releasing(&mut priority, |tx| {
            commit_recovery_candidates(store, tx, version, candidates, snapshot, &attached_views)
        });
        match result {
            Err(Error::Stale) => {
                if priority.is_none() {
                    priority = Some(store.enter_reorg_priority());
                }
            }
            result => return result.map(|(_, batch)| batch),
        }
    }
}
