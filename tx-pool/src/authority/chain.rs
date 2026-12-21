//! Chain reconciliation prepares block facts off-lock, plans against one read
//! snapshot, then validates the plan under the writer lock. A forward attachment
//! can tolerate independent leaf admissions. A stale plan retries with priority
//! over ordinary writers and full-pool captures.

mod proposals;
mod recovery;

pub(super) use crate::service::message::ClearScope;
pub(super) use recovery::{commit_clear, commit_recover_bounded};

use super::{
    jobs::environment,
    membership,
    model::{Entry, Error, OutPointKey, Phase, Source, Status, hash_key},
    notice::{Batch, Class, Effect},
    state::{AuthorityState, OwnerEdit},
    store::Store,
};
use crate::{
    constants::MAX_POOL_MUTATION_CANDIDATES,
    error::Reject,
    service::{BoundedTransaction, ChainReorgArgs},
    util::{FastHashMap, FastHashSet, OutPointSet, compact_packed},
};
use ckb_app_config::TxPoolConfig;
use ckb_snapshot::Snapshot;
use ckb_types::{
    core::{BlockView, TransactionView, error::OutPointError},
    packed::OutPoint,
};
use ckb_verification::cache::ScriptVerificationRules;
use proposals::{RawProposalChange, append_proposal_callbacks, proposal_status_changes};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
};

#[cfg(test)]
#[path = "../tests/authority/chain.rs"]
mod tests;

/// Minimum detached transaction count before spawning scoped threads to compact
/// detached payloads off-lock (avoids thread-spawn overhead on 1-block reorgs).
const PARALLEL_DETACHED_THRESHOLD: usize = 64;
/// Minimum accepted owner count before scanning recovery roots in parallel.
const PARALLEL_OWNER_SCAN_THRESHOLD: usize = 512;
/// Upper bound on scoped helper threads per reorg pass to avoid starving I/O.
const MAX_PARALLEL_REORG_THREADS: usize = 4;

fn check_view_counter(view: u64) -> Result<(), Error> {
    if view == u64::MAX {
        return Err(Error::Fault("view counter"));
    }
    Ok(())
}

fn attached_block_views(attached_blocks: &VecDeque<BlockView>) -> Vec<Arc<BlockView>> {
    attached_blocks
        .iter()
        .map(|block| Arc::new(block.clone()))
        .collect()
}

fn current_source(entry: &Entry, previous: &Snapshot, snapshot: &Snapshot) -> Option<Source> {
    let id = entry.transaction.proposal_short_id_reader();
    let proposed = snapshot.proposals().status_reader(id) != Status::Pending;
    let expired = !proposed && previous.proposals().status_reader(id) != Status::Pending;
    if proposed {
        Some(entry.source.promote_remote())
    } else if expired {
        entry.source.after_proposal_window()
    } else {
        Some(entry.source)
    }
}

#[cfg(test)]
thread_local! {
    static INJECT_PARALLEL_WORKER_PANIC_CHUNK: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
struct ParallelPanicInjectionGuard(Option<usize>);

#[cfg(test)]
impl Drop for ParallelPanicInjectionGuard {
    fn drop(&mut self) {
        INJECT_PARALLEL_WORKER_PANIC_CHUNK.with(|slot| slot.set(self.0));
    }
}

#[cfg(test)]
fn inject_parallel_worker_panic(chunk: usize) -> ParallelPanicInjectionGuard {
    let previous = INJECT_PARALLEL_WORKER_PANIC_CHUNK.with(|slot| slot.replace(Some(chunk)));
    ParallelPanicInjectionGuard(previous)
}

fn parallel_filter_map<T: Send, R: Send>(
    items: Vec<T>,
    threshold: usize,
    f: impl Fn(T) -> Option<R> + Sync,
) -> Result<Vec<R>, Error> {
    #[cfg(test)]
    let panic_chunk = INJECT_PARALLEL_WORKER_PANIC_CHUNK.with(std::cell::Cell::get);
    let workers = if items.len() < threshold {
        1
    } else {
        let base = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1)
            .clamp(1, MAX_PARALLEL_REORG_THREADS);
        #[cfg(test)]
        let base = if panic_chunk.is_some() {
            base.max(2)
        } else {
            base
        };
        base
    };
    parallel_filter_map_with_workers(
        items,
        workers,
        #[cfg(test)]
        panic_chunk,
        f,
    )
}

fn parallel_filter_map_with_workers<T: Send, R: Send>(
    mut items: Vec<T>,
    workers: usize,
    #[cfg(test)] panic_chunk: Option<usize>,
    f: impl Fn(T) -> Option<R> + Sync,
) -> Result<Vec<R>, Error> {
    if workers <= 1 {
        return Ok(items.into_iter().filter_map(f).collect());
    }
    let chunk_size = items.len().div_ceil(workers);
    let mut chunks = Vec::with_capacity(workers);
    while !items.is_empty() {
        let split = items.len().saturating_sub(chunk_size);
        chunks.push(items.split_off(split));
    }
    chunks.reverse();
    let f_ref = &f;
    std::thread::scope(|scope| {
        let handles: Vec<_> = chunks
            .into_iter()
            .enumerate()
            .map(|(chunk_idx, chunk)| {
                scope.spawn(move || {
                    #[cfg(test)]
                    if panic_chunk == Some(chunk_idx) {
                        panic!("injected reorg parallel worker panic in chunk {chunk_idx}");
                    }
                    let _ = chunk_idx;
                    chunk.into_iter().filter_map(f_ref).collect::<Vec<_>>()
                })
            })
            .collect();
        let mut out = Vec::new();
        let mut failed = false;
        for handle in handles {
            match handle.join() {
                Ok(part) if !failed => out.extend(part),
                Ok(_) => {}
                Err(_) => failed = true,
            }
        }
        if failed {
            Err(Error::Fault("reorg parallel worker panicked"))
        } else {
            Ok(out)
        }
    })
}

fn fault_on_err<T>(store: &Store, result: Result<T, Error>) -> Result<T, Error> {
    if matches!(result, Err(Error::Fault(_))) {
        store.fault();
    }
    result
}

fn compact_detached_transactions(
    raw: Vec<TransactionView>,
) -> Result<Vec<Arc<TransactionView>>, Error> {
    parallel_filter_map(raw, PARALLEL_DETACHED_THRESHOLD, |tx| {
        BoundedTransaction::try_new(tx)
            .ok()
            .map(BoundedTransaction::into_transaction)
    })
}

struct DetachedTxs {
    hashes: FastHashSet<[u8; 32]>,
    transactions: Vec<Arc<TransactionView>>,
}

fn extract_detached_txs(
    detached_blocks: &VecDeque<BlockView>,
    attached: &FastHashSet<[u8; 32]>,
) -> Result<DetachedTxs, Error> {
    let mut raw_detached = Vec::new();
    let mut hashes = FastHashSet::default();
    for block in detached_blocks {
        for (index, tx) in block.transactions_iter().enumerate() {
            let key = hash_key(tx.hash_ref());
            if attached.contains(&key) || !hashes.insert(key) {
                continue;
            }
            if index != 0 {
                raw_detached.push(tx);
            }
        }
    }
    Ok(DetachedTxs {
        hashes,
        transactions: compact_detached_transactions(raw_detached)?,
    })
}

/// Canonical facts extracted off-lock from a fork transition.
struct ChainFacts {
    attached: FastHashSet<[u8; 32]>,
    spent: OutPointSet<OutPointKey>,
    detached_headers: FastHashSet<[u8; 32]>,
    detached_transactions: FastHashSet<[u8; 32]>,
    detached: Vec<Arc<TransactionView>>,
}

impl ChainFacts {
    fn from_blocks(
        detached_blocks: &VecDeque<BlockView>,
        attached_blocks: &VecDeque<BlockView>,
    ) -> Result<Self, Error> {
        let mut attached = FastHashSet::default();
        let mut spent = OutPointSet::default();
        for block in attached_blocks {
            for (index, tx) in block.transactions_iter().enumerate() {
                attached.insert(hash_key(tx.hash_ref()));
                if index != 0 {
                    spent.extend(
                        tx.input_pts_iter()
                            .map(|point| OutPointKey::from_out_point(&point)),
                    );
                }
            }
        }
        let detached_headers = detached_blocks
            .iter()
            .map(|block| hash_key(&block.hash()))
            .collect();
        let DetachedTxs {
            hashes: detached_transactions,
            transactions: mut detached,
        } = extract_detached_txs(detached_blocks, &attached)?;
        crate::dependency_sort::sort_by_dependencies(&mut detached, |tx| tx.as_ref())
            .map_err(|_| Error::Full("detached recovery ordering".into()))?;
        Ok(Self {
            attached,
            spent,
            detached_headers,
            detached_transactions,
            detached,
        })
    }
}

fn script_rules(snapshot: &Snapshot) -> ScriptVerificationRules {
    ScriptVerificationRules::from_env(
        snapshot.consensus(),
        &environment(Status::Pending, snapshot),
    )
}

fn first_spent_accepted(entry: &Entry, spent: &OutPointSet<OutPointKey>) -> Option<OutPoint> {
    let value = entry.accepted()?;
    value
        .resolution
        .inputs
        .iter()
        .map(|cell| OutPointKey::from_out_point(&cell.out_point))
        .chain(value.dep_keys())
        .find(|key| spent.contains(key))
        .map(OutPointKey::to_out_point)
}

fn owner_needs_recovery(entry: &Entry, facts: &ChainFacts, rules_changed: bool) -> bool {
    let Some(value) = entry.accepted() else {
        return false;
    };
    if rules_changed {
        return true;
    }
    !facts.detached_headers.is_empty()
        && (value.context_sensitive
            || value.resolution.inputs.iter().any(|cell| {
                // Reattaching a producer preserves its outpoint, but its
                // old block location no longer describes the live cell.
                cell.transaction_info.as_ref().is_some_and(|info| {
                    facts.detached_headers.contains(&hash_key(&info.block_hash))
                }) || facts
                    .detached_transactions
                    .contains(&hash_key(&cell.out_point.tx_hash()))
            })
            || value.resolution.deps.iter().any(|dep| {
                dep.block_hash
                    .is_some_and(|hash| facts.detached_headers.contains(&hash))
                    || facts
                        .detached_transactions
                        .contains(dep.out_point.tx_hash())
            })
            || entry
                .transaction
                .header_deps_iter()
                .any(|header| facts.detached_headers.contains(&hash_key(&header))))
}

fn collect_recovery_roots(
    state: &AuthorityState,
    facts: &ChainFacts,
    conflicts: &BTreeMap<[u8; 32], OutPoint>,
    rules_changed: bool,
) -> Result<FastHashSet<[u8; 32]>, Error> {
    if !rules_changed && facts.detached_headers.is_empty() {
        return Ok(FastHashSet::default());
    }
    if rules_changed {
        return Ok(state
            .owners
            .iter()
            .filter(|(hash, entry)| {
                entry.accepted().is_some()
                    && !facts.attached.contains(*hash)
                    && !conflicts.contains_key(*hash)
            })
            .map(|(hash, _)| *hash)
            .collect());
    }
    let candidates: Vec<([u8; 32], &Entry)> = state
        .owners
        .iter()
        .filter(|(hash, entry)| {
            entry.accepted().is_some()
                && !facts.attached.contains(*hash)
                && !conflicts.contains_key(*hash)
        })
        .map(|(hash, entry)| (*hash, entry.as_ref()))
        .collect();
    Ok(parallel_filter_map(
        candidates,
        PARALLEL_OWNER_SCAN_THRESHOLD,
        |(hash, entry)| owner_needs_recovery(entry, facts, false).then_some(hash),
    )?
    .into_iter()
    .collect())
}

fn propagate_accepted_descendants<T>(
    state: &AuthorityState,
    attached: &FastHashSet<[u8; 32]>,
    mut stack: Vec<([u8; 32], T)>,
    mut visit_child: impl FnMut([u8; 32], &T) -> Option<T>,
) {
    while let Some((hash, payload)) = stack.pop() {
        if let Some(children) = state.children.get(&hash) {
            for &child in children.iter() {
                if !attached.contains(&child)
                    && let Some(next_payload) = visit_child(child, &payload)
                {
                    stack.push((child, next_payload));
                }
            }
        }
    }
}

fn reconcile_existing_owner(
    hash: &[u8; 32],
    entry: &Arc<Entry>,
    attached: &FastHashSet<[u8; 32]>,
    recovery: &FastHashSet<[u8; 32]>,
    previous: &Snapshot,
    next_snapshot: &Snapshot,
) -> Result<Option<Arc<Entry>>, Error> {
    if attached.contains(hash) {
        return Ok(None);
    }
    if let Some(value) = entry.accepted() {
        if !recovery.contains(hash) {
            if value
                .parents
                .iter()
                .any(|parent| attached.contains(&hash_key(parent)))
            {
                let mut updated = value.clone();
                updated
                    .parents
                    .retain(|parent| !attached.contains(&hash_key(parent)));
                return Ok(Some(entry.try_with_phase(Phase::Accepted(updated))?));
            }
            return Ok(Some(Arc::clone(entry)));
        }
        return Ok(Some(Entry::try_new(
            Arc::clone(&entry.transaction),
            entry.arrival,
            Source::Recovery,
            Phase::Resolve,
        )?));
    }
    let Some(next_source) = current_source(entry, previous, next_snapshot) else {
        return Ok(None);
    };
    if next_source == entry.source && !matches!(entry.phase, Phase::Verify(_)) {
        return Ok(Some(Arc::clone(entry)));
    }
    Ok(Some(Entry::try_new(
        Arc::clone(&entry.transaction),
        entry.arrival,
        next_source,
        Phase::Resolve,
    )?))
}

struct ReconcilePlan {
    base_view: u64,
    base_epoch: u64,
    can_tolerate_disjoint_leaves: bool,
    edits: Vec<OwnerEdit>,
    wake_keys: Vec<OutPointKey>,
    effects: Vec<Effect>,
    proposals: Option<Vec<RawProposalChange>>,
}

impl ReconcilePlan {
    /// Check exactly the admissions that raced with planning. The block must
    /// leave each new owner, its dependencies and its public status unchanged.
    fn validate(
        &self,
        state: &AuthorityState,
        facts: &ChainFacts,
        snapshot: &Snapshot,
    ) -> Result<(), Error> {
        check_view_counter(state.view)?;
        if state.view != self.base_view {
            return Err(Error::Stale);
        }
        if state.mutation_epoch() == self.base_epoch {
            return Ok(());
        }
        if !self.can_tolerate_disjoint_leaves {
            return Err(Error::Stale);
        }
        for hash in state.leaf_inserts_since(self.base_epoch)? {
            let entry = state.owner(hash).ok_or(Error::Stale)?;
            let accepted = entry.accepted().ok_or(Error::Stale)?;
            if facts.attached.contains(hash)
                || accepted.status(&entry.transaction, &state.snapshot)
                    != accepted.status(&entry.transaction, snapshot)
                || first_spent_accepted(entry, &facts.spent).is_some()
            {
                return Err(Error::Stale);
            }
        }
        Ok(())
    }
}

struct ReorgImpacts {
    conflicts: BTreeMap<[u8; 32], OutPoint>,
    recovery: FastHashSet<[u8; 32]>,
}

/// Collect conflicting preaccepted/accepted owners and recovery roots, closing
/// both sets over surviving accepted descendants.
fn collect_conflicts_and_recovery(
    state: &AuthorityState,
    facts: &ChainFacts,
    rules_changed: bool,
) -> Result<ReorgImpacts, Error> {
    let mut conflicts: BTreeMap<[u8; 32], OutPoint> = BTreeMap::new();
    if !facts.spent.is_empty() {
        for hash in &state.preaccepted_owners {
            if !facts.attached.contains(hash)
                && let Some(entry) = state.owner(hash)
                && let Some(point) = entry.find_spent_preaccepted(&facts.spent)
            {
                conflicts.insert(*hash, compact_packed(&point));
            }
        }
        let mut readers = Vec::new();
        for point in &facts.spent {
            readers.clear();
            state.accepted_readers(point, &mut readers);
            for hash in &readers {
                if !facts.attached.contains(hash)
                    && !conflicts.contains_key(hash)
                    && let Some(entry) = state.owner(hash)
                    && let Some(first_point) = first_spent_accepted(entry, &facts.spent)
                {
                    conflicts.insert(*hash, first_point);
                }
            }
        }
    }
    let mut recovery = collect_recovery_roots(state, facts, &conflicts, rules_changed)?;

    let conflict_seeds: Vec<_> = conflicts.iter().map(|(h, p)| (*h, p.clone())).collect();
    propagate_accepted_descendants(state, &facts.attached, conflict_seeds, |child, point| {
        if conflicts.contains_key(&child) {
            return None;
        }
        conflicts.insert(child, point.clone());
        Some(point.clone())
    });

    let recovery_seeds: Vec<_> = recovery.iter().map(|h| (*h, ())).collect();
    propagate_accepted_descendants(state, &facts.attached, recovery_seeds, |child, ()| {
        (!conflicts.contains_key(&child) && recovery.insert(child)).then_some(())
    });

    Ok(ReorgImpacts {
        conflicts,
        recovery,
    })
}

fn build_detached_entries(
    state: &AuthorityState,
    store: &Store,
    detached: &[Arc<TransactionView>],
    detached_arrivals: &mut FastHashMap<[u8; 32], u64>,
) -> Result<BTreeMap<[u8; 32], Arc<Entry>>, Error> {
    let mut entries = BTreeMap::new();
    for transaction in detached {
        let hash = hash_key(transaction.hash_ref());
        let arrival = match state.owner(&hash) {
            Some(owner) => owner.arrival,
            None => match detached_arrivals.get(&hash) {
                Some(&arrival) => arrival,
                None => {
                    let next = store.next_arrival()?;
                    detached_arrivals.insert(hash, next);
                    next
                }
            },
        };
        entries.insert(
            hash,
            Entry::try_new(
                Arc::clone(transaction),
                arrival,
                Source::Recovery,
                Phase::Resolve,
            )?,
        );
    }
    Ok(entries)
}

fn collect_block_wake_keys(
    state: &AuthorityState,
    attached: &FastHashSet<[u8; 32]>,
    attached_views: &[Arc<BlockView>],
    detached_blocks: &VecDeque<BlockView>,
) -> Vec<OutPointKey> {
    let mut wake_keys = Vec::new();
    if state.waiters.is_empty() {
        return wake_keys;
    }
    let blocks = attached_views
        .iter()
        .map(Arc::as_ref)
        .chain(detached_blocks.iter());
    for block in blocks {
        for transaction in block.transactions_iter() {
            let hash = hash_key(transaction.hash_ref());
            if attached.contains(&hash)
                && state
                    .owner(&hash)
                    .is_some_and(|entry| entry.accepted().is_some())
            {
                continue;
            }
            for idx in 0..transaction.outputs().len() {
                let key = OutPointKey::from_parts(hash, idx as u32);
                if state.waiters.contains_key(&key) {
                    wake_keys.push(key);
                }
            }
            for point in transaction.input_pts_iter() {
                let key = OutPointKey::from_out_point(&point);
                if state.waiters.contains_key(&key) {
                    wake_keys.push(key);
                }
            }
        }
    }
    wake_keys
}

/// Immutable inputs shared across reconciliation planning attempts for one fork cut.
struct ReconcileContext<'a> {
    facts: &'a ChainFacts,
    detached_blocks: &'a VecDeque<BlockView>,
    attached_views: &'a [Arc<BlockView>],
    snapshot: &'a Arc<Snapshot>,
    next_rules: &'a ScriptVerificationRules,
    config: &'a TxPoolConfig,
}

fn collect_touched_owners(
    state: &AuthorityState,
    attached: &FastHashSet<[u8; 32]>,
    impacts: &ReorgImpacts,
    detached_entries: &BTreeMap<[u8; 32], Arc<Entry>>,
) -> BTreeSet<[u8; 32]> {
    let mut touched = BTreeSet::new();
    for hash in attached {
        if state.owners.contains_key(hash) {
            touched.insert(*hash);
        }
        if let Some(children) = state.children.get(hash) {
            touched.extend(children.iter().copied());
        }
    }
    touched.extend(impacts.conflicts.keys().copied());
    touched.extend(impacts.recovery.iter().copied());
    touched.extend(state.preaccepted_owners.iter().copied());
    touched.extend(
        detached_entries
            .keys()
            .filter(|h| state.owners.contains_key(*h))
            .copied(),
    );
    touched
}

fn reconcile_touched_owners(
    state: &AuthorityState,
    ctx: &ReconcileContext<'_>,
    touched: BTreeSet<[u8; 32]>,
    impacts: &ReorgImpacts,
    mut detached_entries: BTreeMap<[u8; 32], Arc<Entry>>,
) -> Result<(Vec<OwnerEdit>, Vec<Effect>), Error> {
    let conflict_accepted: Vec<[u8; 32]> = impacts
        .conflicts
        .keys()
        .copied()
        .filter(|h| state.owner(h).is_some_and(|e| e.accepted().is_some()))
        .collect();
    let conflict_totals = (!conflict_accepted.is_empty())
        .then(|| state.live_totals(&conflict_accepted, ctx.config.max_ancestors_count))
        .transpose()?;

    let mut edits = Vec::with_capacity(touched.len().saturating_add(detached_entries.len()));
    let mut effects = Vec::new();
    let mut demoted_accepted = Vec::new();
    for hash in touched {
        let Some(entry) = state.owner(&hash).cloned() else {
            continue;
        };
        let detached = detached_entries.remove(&hash);
        let next = if impacts.conflicts.contains_key(&hash) {
            None
        } else {
            match detached {
                Some(detached) => Some(detached),
                None => reconcile_existing_owner(
                    &hash,
                    &entry,
                    &ctx.facts.attached,
                    &impacts.recovery,
                    &state.snapshot,
                    ctx.snapshot,
                )?,
            }
        };
        if ctx.facts.attached.contains(&hash) {
            if let Some(peer) = entry.preaccepted_peer() {
                effects.push(Effect::relay_ok(Some(peer), hash));
            }
        } else if let Some(point) = impacts.conflicts.get(&hash) {
            let callback = entry
                .accepted()
                .is_some()
                .then(|| {
                    let totals = conflict_totals
                        .as_ref()
                        .and_then(|map| map.get(&hash))
                        .ok_or(Error::Stale)?;
                    membership::entry_snapshot(&entry, *totals)
                })
                .transpose()?;
            effects.push(Effect::removed(
                &entry,
                Reject::Resolve(OutPointError::Dead(point.clone())),
                callback,
            )?);
        } else if entry.accepted().is_some()
            && next
                .as_deref()
                .is_none_or(|after| after.accepted().is_none())
        {
            demoted_accepted.push(hash);
        }
        if !next
            .as_ref()
            .is_some_and(|after| Arc::ptr_eq(after, &entry))
        {
            edits.push(OwnerEdit::new(hash, Some(entry), next));
        }
    }
    if demoted_accepted.len() > MAX_POOL_MUTATION_CANDIDATES {
        effects.push(Effect::reset());
    } else {
        effects.extend(demoted_accepted.into_iter().map(Effect::withdrawn));
    }
    for (hash, entry) in detached_entries {
        edits.push(OwnerEdit::insert(hash, entry));
    }
    Ok((edits, effects))
}

/// Build the complete reconciliation edit set, localized callbacks and wake keys
/// under a shared read guard so concurrent readers remain unblocked.
fn plan_reconcile(
    state: &AuthorityState,
    store: &Store,
    ctx: &ReconcileContext<'_>,
    detached_arrivals: &mut FastHashMap<[u8; 32], u64>,
) -> Result<ReconcilePlan, Error> {
    check_view_counter(state.view)?;
    let proposals = proposal_status_changes(state, ctx.snapshot);
    let rules_changed = script_rules(&state.snapshot) != *ctx.next_rules;
    let can_tolerate_disjoint_leaves =
        ctx.detached_blocks.is_empty() && !rules_changed && state.preaccepted_owners.is_empty();

    let impacts = collect_conflicts_and_recovery(state, ctx.facts, rules_changed)?;
    let detached_entries =
        build_detached_entries(state, store, &ctx.facts.detached, detached_arrivals)?;
    let touched = collect_touched_owners(state, &ctx.facts.attached, &impacts, &detached_entries);
    let (edits, mut effects) =
        reconcile_touched_owners(state, ctx, touched, &impacts, detached_entries)?;

    append_proposal_callbacks(
        state,
        &edits,
        proposals.as_deref(),
        ctx.snapshot,
        ctx.config.max_ancestors_count,
        &mut effects,
    )?;
    if !ctx.attached_views.is_empty() {
        effects.push(Effect::blocks(ctx.attached_views.to_vec()));
    }

    Ok(ReconcilePlan {
        base_view: state.view,
        base_epoch: state.mutation_epoch(),
        can_tolerate_disjoint_leaves,
        edits,
        wake_keys: collect_block_wake_keys(
            state,
            &ctx.facts.attached,
            ctx.attached_views,
            ctx.detached_blocks,
        ),
        effects,
        proposals,
    })
}

/// Reconcile live pool state with one authoritative fork transition.
pub(super) fn commit_reconcile(
    store: &Store,
    command: &ChainReorgArgs,
    config: &TxPoolConfig,
) -> Result<Option<Arc<Batch>>, Error> {
    let snapshot = command.snapshot();
    let Some(fork) = command.fork() else {
        return commit_clear(store, ClearScope::ResetTo(Arc::clone(snapshot)));
    };
    if fork
        .attached_blocks
        .back()
        .is_some_and(|block| block.hash() != snapshot.tip_hash())
    {
        store.fault();
        return Err(Error::Fault("chain snapshot tip"));
    }

    let facts = fault_on_err(
        store,
        ChainFacts::from_blocks(&fork.detached_blocks, &fork.attached_blocks),
    )?;
    let attached_views = attached_block_views(&fork.attached_blocks);
    let next_rules = script_rules(snapshot);
    let ctx = ReconcileContext {
        facts: &facts,
        detached_blocks: &fork.detached_blocks,
        attached_views: &attached_views,
        snapshot,
        next_rules: &next_rules,
        config,
    };
    let mut detached_arrivals = FastHashMap::default();
    let mut priority_guard = None;

    loop {
        let plan_result = {
            let state = store.open_state_read()?;
            plan_reconcile(&state, store, &ctx, &mut detached_arrivals)
        };
        let plan = fault_on_err(store, plan_result)?;
        let result = store.commit_reorg_releasing(&mut priority_guard, |tx| {
            plan.validate(tx.state, &facts, snapshot)?;
            tx.commit_edits(plan.edits, plan.wake_keys, plan.effects, Class::Critical)?;
            tx.apply_lifecycle(
                Arc::clone(snapshot),
                plan.proposals.as_deref(),
                &attached_views,
            );
            Ok(())
        });
        match result {
            Ok((_, batch)) => return Ok(batch),
            Err(Error::Stale) => {
                if priority_guard.is_none() {
                    priority_guard = Some(store.enter_reorg_priority());
                }
            }
            Err(error) => return Err(error),
        }
    }
}
