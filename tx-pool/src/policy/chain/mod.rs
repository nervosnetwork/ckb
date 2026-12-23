//! Chain reconciliation prepares block facts off-lock, plans against one read
//! snapshot, then validates the plan under the writer lock. A forward attachment
//! can tolerate independent leaf admissions. A stale plan retries with priority
//! over ordinary writers and full-pool captures.

mod proposals;
mod recovery;

pub(crate) use recovery::commit_clear;
#[cfg(test)]
pub(in crate::policy) use recovery::commit_recover_bounded;
#[cfg(test)]
pub(crate) use recovery::commit_recover_bounded_fork;

use crate::{
    constants::{MAX_POOL_MUTATION_CANDIDATES, ResidencyLimits},
    core::{
        entry::{
            Accepted, Entry, Error, FullReason, OutPointKey, Phase, Source, Status, hash_key,
            verify_env,
        },
        graph::entry_snapshot,
        outbox::{Batch, Class, Effect, PreparedBatch},
        state::{AuthorityState, LifecycleProposals, OwnerEdit},
        store::{CommitNotice, Store},
    },
    error::Reject,
    policy::ingress::BoundedTransaction,
    util::{FastHashMap, FastHashSet, fast_hash_set},
};
use ckb_app_config::TxPoolConfig;
use ckb_snapshot::Snapshot;
use ckb_types::{
    core::{BlockView, TransactionView, error::OutPointError},
    packed::OutPoint,
};
use ckb_verification::cache::ScriptVerificationRules;
use proposals::prepare_proposal_updates;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
};

#[cfg(test)]
#[path = "../../tests/authority/chain_support.rs"]
mod test_support;

#[cfg(test)]
#[path = "../../tests/authority/chain.rs"]
mod tests;

/// Maximum logical fork charge in one ordered reorg command.
///
/// Larger forks request snapshot-based generation replacement.
#[derive(Clone, Copy)]
pub(crate) struct ChainReorgPayloadLimit(usize);

impl ChainReorgPayloadLimit {
    pub(crate) fn from_config(config: &TxPoolConfig) -> Option<Self> {
        let residency = ResidencyLimits::from_pool_size(config.max_tx_pool_size)?;
        residency.accepted.checked_add(residency.pipeline).map(Self)
    }
}

/// Sealed ordered chain input. Oversize, overflow or allocation failure
/// carries only the snapshot needed for safe empty-generation replacement.
pub(crate) struct ChainReorgArgs {
    snapshot: Arc<Snapshot>,
    // Some(empty) is an exact empty delta; only None requests generation replacement.
    fork: Option<ChainFork>,
}

pub(crate) struct ChainFork {
    pub(crate) detached_blocks: VecDeque<BlockView>,
    pub(crate) attached_blocks: VecDeque<BlockView>,
}

impl ChainReorgArgs {
    pub(crate) fn snapshot(&self) -> &Arc<Snapshot> {
        &self.snapshot
    }

    pub(crate) fn fork(&self) -> Option<&ChainFork> {
        self.fork.as_ref()
    }

    pub(crate) fn bounded(
        detached_blocks: VecDeque<BlockView>,
        attached_blocks: VecDeque<BlockView>,
        snapshot: Arc<Snapshot>,
        limit: ChainReorgPayloadLimit,
    ) -> Self {
        let charge = detached_blocks
            .iter()
            .chain(attached_blocks.iter())
            .try_fold(std::mem::size_of::<Arc<Snapshot>>(), |total, block| {
                total
                    .checked_add(std::mem::size_of::<BlockView>())?
                    .checked_add(block.data().total_size())
            });
        if charge.is_none_or(|charge| charge > limit.0) {
            return Self {
                snapshot,
                fork: None,
            };
        }

        let mut normalized_detached = VecDeque::new();
        let mut normalized_attached = VecDeque::new();
        if normalized_detached
            .try_reserve_exact(detached_blocks.len())
            .is_err()
            || normalized_attached
                .try_reserve_exact(attached_blocks.len())
                .is_err()
        {
            return Self {
                snapshot,
                fork: None,
            };
        }
        normalized_detached.extend(detached_blocks);
        normalized_attached.extend(attached_blocks);
        Self {
            snapshot,
            fork: Some(ChainFork {
                detached_blocks: normalized_detached,
                attached_blocks: normalized_attached,
            }),
        }
    }
}

/// Ordinary administration acts on the tip installed when the command runs.
/// Only explicit snapshot replacement may change that tip.
#[derive(Clone)]
pub(crate) enum ClearScope {
    All,
    Unaccepted,
    ResetTo(Arc<Snapshot>),
}

/// Execution strategy injected by `runtime` for off-lock parallel reorg work
/// (detached transaction compaction and large owner recovery scans).
pub(crate) trait ReorgExecutor {
    fn filter_map<T: Send, R: Send>(
        &self,
        items: Vec<T>,
        threshold: usize,
        f: impl Fn(T) -> Option<R> + Sync,
    ) -> Result<Vec<R>, Error>;

    fn force_parallel(&self) -> bool {
        false
    }
}

/// Pure sequential executor for policy execution without OS threads.
#[cfg(test)]
#[derive(Clone, Copy, Default)]
pub(in crate::policy) struct SequentialReorgExecutor;

#[cfg(test)]
impl ReorgExecutor for SequentialReorgExecutor {
    fn filter_map<T: Send, R: Send>(
        &self,
        items: Vec<T>,
        _threshold: usize,
        f: impl Fn(T) -> Option<R> + Sync,
    ) -> Result<Vec<R>, Error> {
        Ok(items.into_iter().filter_map(f).collect())
    }
}

/// Minimum detached transaction count before spawning scoped threads to compact
/// detached payloads off-lock (avoids thread-spawn overhead on 1-block reorgs).
const PARALLEL_DETACHED_THRESHOLD: usize = 64;
/// Minimum accepted owner count before scanning recovery roots in parallel.
const PARALLEL_OWNER_SCAN_THRESHOLD: usize = 512;

fn attached_block_views(attached_blocks: &VecDeque<BlockView>) -> Vec<Arc<BlockView>> {
    attached_blocks
        .iter()
        .map(|block| Arc::new(block.clone()))
        .collect()
}

fn current_source(entry: &Entry, previous: &Snapshot, snapshot: &Snapshot) -> Option<Source> {
    match entry.source {
        Source::Local | Source::Recovery => Some(entry.source),
        Source::Remote { .. } | Source::Proposal { .. } => {
            let id = entry.transaction.proposal_short_id_reader();
            if snapshot.proposals().status_reader(id) != Status::Pending {
                Some(entry.source.promote_remote())
            } else if previous.proposals().status_reader(id) != Status::Pending {
                entry.source.after_proposal_window()
            } else {
                Some(entry.source)
            }
        }
    }
}

fn fault_on_err<T>(store: &Store, result: Result<T, Error>) -> Result<T, Error> {
    if matches!(result, Err(Error::Fault(_))) {
        store.fault();
    }
    result
}

fn compact_detached_transactions(
    raw: Vec<TransactionView>,
    executor: &impl ReorgExecutor,
) -> Result<Vec<Arc<TransactionView>>, Error> {
    executor.filter_map(raw, PARALLEL_DETACHED_THRESHOLD, |tx| {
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
    executor: &impl ReorgExecutor,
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
        transactions: compact_detached_transactions(raw_detached, executor)?,
    })
}

/// Canonical facts prepared once off-lock for a fork transition and shared
/// across notice-outbox retries and bounded fallback recovery.
pub(crate) struct PreparedFork<'a> {
    pub(super) snapshot: &'a Arc<Snapshot>,
    detached_blocks: &'a VecDeque<BlockView>,
    pub(super) attached_views: Vec<Arc<BlockView>>,
    pub(super) attached: FastHashSet<[u8; 32]>,
    spent: FastHashSet<OutPointKey>,
    detached_headers: FastHashSet<[u8; 32]>,
    detached_transactions: FastHashSet<[u8; 32]>,
    pub(super) detached_raw: Vec<Arc<TransactionView>>,
    detached_sorted: Option<Vec<Arc<TransactionView>>>,
    next_rules: ScriptVerificationRules,
}

impl<'a> PreparedFork<'a> {
    fn prepare(
        store: &Store,
        fork: &'a ChainFork,
        snapshot: &'a Arc<Snapshot>,
        executor: &impl ReorgExecutor,
    ) -> Result<Self, Error> {
        if fork
            .attached_blocks
            .back()
            .is_some_and(|block| block.hash() != snapshot.tip_hash())
        {
            store.fault();
            return Err(Error::Fault("chain snapshot tip"));
        }
        let tx_count: usize = fork
            .attached_blocks
            .iter()
            .map(|block| block.transactions_iter().len())
            .sum();
        let mut attached = fast_hash_set(tx_count);
        let mut spent = fast_hash_set(tx_count);
        for block in &fork.attached_blocks {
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
        let detached_headers = fork
            .detached_blocks
            .iter()
            .map(|block| hash_key(&block.hash()))
            .collect();
        let DetachedTxs {
            hashes: detached_transactions,
            transactions: detached_raw,
        } = fault_on_err(
            store,
            extract_detached_txs(&fork.detached_blocks, &attached, executor),
        )?;
        let attached_views = attached_block_views(&fork.attached_blocks);
        let next_rules = script_rules(snapshot);
        Ok(Self {
            snapshot,
            detached_blocks: &fork.detached_blocks,
            attached_views,
            attached,
            spent,
            detached_headers,
            detached_transactions,
            detached_raw,
            detached_sorted: None,
            next_rules,
        })
    }

    fn ensure_detached_sorted(&mut self) -> Result<&[Arc<TransactionView>], Error> {
        if self.detached_sorted.is_none() {
            let mut sorted = self.detached_raw.clone();
            if sorted.len() > 1 {
                crate::dependency_sort::sort_by_dependencies_with_cell_data(
                    &mut sorted,
                    |tx| tx.as_ref(),
                    |point| crate::dependency_sort::snapshot_live_cell_data(self.snapshot, point),
                )
                .map_err(|_| Error::Full("detached recovery ordering".into()))?;
            }
            self.detached_sorted = Some(sorted);
        }
        Ok(self.detached_sorted.as_deref().unwrap_or(&[]))
    }
}

/// Off-lock prepared fork transition reused across `NoticeOutbox` retries and
/// bounded recovery fallback without re-compacting detached blocks.
pub(crate) enum PreparedReorg<'a> {
    Reset(Arc<Snapshot>),
    Fork(Box<PreparedFork<'a>>),
}

impl<'a> PreparedReorg<'a> {
    pub(crate) fn prepare(
        store: &Store,
        command: &'a ChainReorgArgs,
        executor: &impl ReorgExecutor,
    ) -> Result<Self, Error> {
        let snapshot = command.snapshot();
        match command.fork() {
            None => Ok(Self::Reset(Arc::clone(snapshot))),
            Some(fork) => Ok(Self::Fork(Box::new(PreparedFork::prepare(
                store, fork, snapshot, executor,
            )?))),
        }
    }

    pub(crate) fn commit(
        &mut self,
        store: &Store,
        config: &TxPoolConfig,
        executor: &impl ReorgExecutor,
    ) -> Result<(Option<Arc<Batch>>, bool), Error> {
        match self {
            Self::Reset(snapshot) => commit_clear(store, ClearScope::ResetTo(Arc::clone(snapshot)))
                .map(|batch| (batch, false)),
            Self::Fork(fork) => match commit_reconcile_fork(store, fork, config, executor) {
                Err(Error::Full(FullReason::NoticeOutbox)) => {
                    Err(Error::Full(FullReason::NoticeOutbox))
                }
                Err(Error::Full(_)) => {
                    recovery::commit_recover_bounded_fork(store, fork).map(|batch| (batch, true))
                }
                result => result.map(|batch| (batch, false)),
            },
        }
    }
}

fn script_rules(snapshot: &Snapshot) -> ScriptVerificationRules {
    ScriptVerificationRules::from_env(snapshot.consensus(), &verify_env(Status::Pending, snapshot))
}

fn owner_needs_recovery(entry: &Entry, value: &Accepted, fork: &PreparedFork<'_>) -> bool {
    value.context_sensitive
        || value.resolution.inputs.iter().any(|cell| {
            // Reattaching a producer preserves its outpoint, but its
            // old block location no longer describes the live cell.
            cell.transaction_info
                .as_ref()
                .is_some_and(|info| fork.detached_headers.contains(&hash_key(&info.block_hash)))
                || fork
                    .detached_transactions
                    .contains(&hash_key(&cell.out_point.tx_hash()))
        })
        || value.resolution.deps.iter().any(|dep| {
            dep.block_hash
                .is_some_and(|hash| fork.detached_headers.contains(&hash))
                || fork.detached_transactions.contains(dep.out_point.tx_hash())
        })
        || entry
            .transaction
            .header_deps_iter()
            .any(|header| fork.detached_headers.contains(&hash_key(&header)))
}

fn collect_recovery_roots(
    state: &AuthorityState,
    fork: &PreparedFork<'_>,
    conflicts: &BTreeMap<[u8; 32], OutPoint>,
    rules_changed: bool,
    executor: &impl ReorgExecutor,
) -> Result<FastHashSet<[u8; 32]>, Error> {
    if !rules_changed && fork.detached_headers.is_empty() {
        return Ok(FastHashSet::default());
    }
    let eligible = state.owners.iter().filter_map(|(hash, entry)| {
        let value = entry.accepted()?;
        (!fork.attached.contains(hash) && !conflicts.contains_key(hash)).then_some((
            *hash,
            entry.as_ref(),
            value,
        ))
    });
    if rules_changed {
        return Ok(eligible.map(|(hash, _, _)| hash).collect());
    }
    if !executor.force_parallel() && state.usage.accepted.items < PARALLEL_OWNER_SCAN_THRESHOLD {
        return Ok(eligible
            .filter_map(|(hash, entry, value)| {
                owner_needs_recovery(entry, value, fork).then_some(hash)
            })
            .collect());
    }
    let candidates: Vec<_> = eligible.collect();
    Ok(executor
        .filter_map(
            candidates,
            PARALLEL_OWNER_SCAN_THRESHOLD,
            |(hash, entry, value)| owner_needs_recovery(entry, value, fork).then_some(hash),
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

fn preaccepted_needs_reconcile(
    entry: &Entry,
    previous: &Snapshot,
    next_snapshot: &Snapshot,
) -> bool {
    matches!(entry.phase, Phase::Verify(_))
        || current_source(entry, previous, next_snapshot) != Some(entry.source)
}

fn reconcile_existing_owner(
    hash: [u8; 32],
    entry: Arc<Entry>,
    attached: &FastHashSet<[u8; 32]>,
    recovery: &FastHashSet<[u8; 32]>,
    previous: &Snapshot,
    next_snapshot: &Snapshot,
) -> Result<Option<OwnerEdit>, Error> {
    if let Some(value) = entry.accepted() {
        if !recovery.contains(&hash) {
            if value.parents.iter().any(|parent| attached.contains(parent)) {
                let mut parents = value.parents.clone();
                parents.retain(|parent| !attached.contains(parent));
                return Ok(Some(OwnerEdit::update_accepted_parents(entry, parents)?));
            }
            return Ok(None);
        }
        let next = Entry::try_new(
            Arc::clone(&entry.transaction),
            entry.arrival,
            Source::Recovery,
            Phase::Resolve,
        )?;
        return Ok(Some(OwnerEdit::replace(entry, next)?));
    }
    let Some(next_source) = current_source(&entry, previous, next_snapshot) else {
        return Ok(Some(OwnerEdit::remove(entry)));
    };
    if next_source == entry.source && !matches!(entry.phase, Phase::Verify(_)) {
        return Ok(None);
    }
    let next = Entry::try_new(
        Arc::clone(&entry.transaction),
        entry.arrival,
        next_source,
        Phase::Resolve,
    )?;
    Ok(Some(OwnerEdit::replace(entry, next)?))
}

struct ReconcilePlan {
    base_view: u64,
    base_epoch: u64,
    can_tolerate_disjoint_leaves: bool,
    edits: Vec<OwnerEdit>,
    wake_keys: Vec<OutPointKey>,
    notice: Option<PreparedBatch>,
    proposals: LifecycleProposals,
    #[cfg(test)]
    _off_lock_drop: crate::core::store::OffLockDropGuard,
}

impl ReconcilePlan {
    /// Check exactly the admissions that raced with planning. The block must
    /// leave each new owner, its dependencies and its public status unchanged.
    fn validate(&self, state: &AuthorityState, fork: &PreparedFork<'_>) -> Result<(), Error> {
        state.next_view()?;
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
            if fork.attached.contains(hash)
                || accepted.status(&entry.transaction, &state.snapshot)
                    != accepted.status(&entry.transaction, fork.snapshot)
                || entry.first_spent(&fork.spent).is_some()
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
    fork: &PreparedFork<'_>,
    rules_changed: bool,
    executor: &impl ReorgExecutor,
) -> Result<ReorgImpacts, Error> {
    let mut conflicts: BTreeMap<[u8; 32], OutPoint> = BTreeMap::new();
    if !fork.spent.is_empty() {
        for hash in &state.preaccepted_owners {
            if !fork.attached.contains(hash)
                && let Some(entry) = state.owner(hash)
                && let Some(point) = entry.first_spent(&fork.spent)
            {
                conflicts.insert(*hash, point);
            }
        }
        for point in &fork.spent {
            for hash in state.accepted_readers(point) {
                if !fork.attached.contains(&hash)
                    && !conflicts.contains_key(&hash)
                    && let Some(entry) = state.owner(&hash)
                    && let Some(first_point) = entry.first_spent(&fork.spent)
                {
                    conflicts.insert(hash, first_point);
                }
            }
        }
    }
    let mut recovery = collect_recovery_roots(state, fork, &conflicts, rules_changed, executor)?;

    let conflict_seeds: Vec<_> = conflicts.iter().map(|(h, p)| (*h, p.clone())).collect();
    propagate_accepted_descendants(state, &fork.attached, conflict_seeds, |child, point| {
        if conflicts.contains_key(&child) {
            return None;
        }
        conflicts.insert(child, point.clone());
        Some(point.clone())
    });

    let recovery_seeds: Vec<_> = recovery.iter().map(|h| (*h, ())).collect();
    propagate_accepted_descendants(state, &fork.attached, recovery_seeds, |child, ()| {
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

fn collect_touched_owners(
    state: &AuthorityState,
    attached: &FastHashSet<[u8; 32]>,
    impacts: &ReorgImpacts,
    detached_entries: &BTreeMap<[u8; 32], Arc<Entry>>,
    next_snapshot: &Snapshot,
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
    for &hash in &state.preaccepted_owners {
        if let Some(entry) = state.owner(&hash)
            && preaccepted_needs_reconcile(entry, &state.snapshot, next_snapshot)
        {
            touched.insert(hash);
        }
    }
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
    fork: &PreparedFork<'_>,
    config: &TxPoolConfig,
    touched: BTreeSet<[u8; 32]>,
    impacts: &ReorgImpacts,
    mut detached_entries: BTreeMap<[u8; 32], Arc<Entry>>,
) -> Result<(Vec<OwnerEdit>, Vec<Effect>), Error> {
    let mut anc_seen = FastHashSet::default();
    let mut anc_stack = Vec::new();
    let mut edits = Vec::with_capacity(touched.len().saturating_add(detached_entries.len()));
    let mut effects = Vec::new();
    let mut demoted_accepted = Vec::new();
    for hash in touched {
        let Some(entry) = state.owner(&hash).cloned() else {
            continue;
        };
        let detached = detached_entries.remove(&hash);
        if fork.attached.contains(&hash) {
            if let Some(peer) = entry.preaccepted_peer() {
                effects.push(Effect::relay_ok(Some(peer), hash));
            }
            edits.push(OwnerEdit::remove(entry));
        } else if let Some(point) = impacts.conflicts.get(&hash) {
            let reject = Reject::Resolve(OutPointError::Dead(point.clone()));
            let effect = if entry.accepted().is_some() {
                let totals = state.live_total_with_scratch(
                    &hash,
                    &entry,
                    config.max_ancestors_count,
                    &mut anc_seen,
                    &mut anc_stack,
                )?;
                Effect::removed_accepted(&entry, reject, entry_snapshot(&entry, totals)?)?
            } else {
                Effect::removed_preaccepted(&entry, reject)?
            };
            effects.push(effect);
            edits.push(OwnerEdit::remove(entry));
        } else {
            let edit = if let Some(detached) = detached {
                Some(OwnerEdit::replace(entry, detached)?)
            } else {
                reconcile_existing_owner(
                    hash,
                    entry,
                    &fork.attached,
                    &impacts.recovery,
                    &state.snapshot,
                    fork.snapshot,
                )?
            };
            if let Some(edit) = edit {
                if edit.retires_accepted() {
                    demoted_accepted.push(hash);
                }
                edits.push(edit);
            }
        }
    }
    if demoted_accepted.len() > MAX_POOL_MUTATION_CANDIDATES {
        effects.push(Effect::reset());
    } else {
        effects.extend(demoted_accepted.into_iter().map(Effect::withdrawn));
    }
    for entry in detached_entries.into_values() {
        edits.push(OwnerEdit::insert(entry));
    }
    Ok((edits, effects))
}

/// Build the complete reconciliation edit set, localized callbacks and wake keys
/// under a shared read guard so concurrent readers remain unblocked.
fn plan_reconcile(
    state: &AuthorityState,
    store: &Store,
    fork: &PreparedFork<'_>,
    detached: &[Arc<TransactionView>],
    config: &TxPoolConfig,
    detached_arrivals: &mut FastHashMap<[u8; 32], u64>,
    executor: &impl ReorgExecutor,
) -> Result<(ReconcilePlan, Vec<Effect>), Error> {
    state.next_view()?;
    let rules_changed = script_rules(&state.snapshot) != fork.next_rules;
    let can_tolerate_disjoint_leaves =
        fork.detached_blocks.is_empty() && !rules_changed && state.preaccepted_owners.is_empty();

    let impacts = collect_conflicts_and_recovery(state, fork, rules_changed, executor)?;
    let detached_entries = build_detached_entries(state, store, detached, detached_arrivals)?;
    let touched = collect_touched_owners(
        state,
        &fork.attached,
        &impacts,
        &detached_entries,
        fork.snapshot,
    );
    let (edits, mut effects) =
        reconcile_touched_owners(state, fork, config, touched, &impacts, detached_entries)?;

    let proposals = prepare_proposal_updates(
        state,
        &edits,
        fork.snapshot,
        config.max_ancestors_count,
        &mut effects,
    )?;
    if !fork.attached_views.is_empty() {
        effects.push(Effect::blocks(fork.attached_views.to_vec()));
    }

    Ok((
        ReconcilePlan {
            base_view: state.view,
            base_epoch: state.mutation_epoch(),
            can_tolerate_disjoint_leaves,
            edits,
            wake_keys: collect_block_wake_keys(
                state,
                &fork.attached,
                &fork.attached_views,
                fork.detached_blocks,
            ),
            notice: None,
            proposals,
            #[cfg(test)]
            _off_lock_drop: crate::core::store::OffLockDropGuard::new(),
        },
        effects,
    ))
}

fn commit_reconcile_fork(
    store: &Store,
    fork: &mut PreparedFork<'_>,
    config: &TxPoolConfig,
    executor: &impl ReorgExecutor,
) -> Result<Option<Arc<Batch>>, Error> {
    fork.ensure_detached_sorted()?;
    let fork_ref: &PreparedFork<'_> = fork;
    let detached = fork_ref.detached_sorted.as_deref().unwrap_or(&[]);
    let mut detached_arrivals = FastHashMap::default();
    let (_, batch) = store.commit_reorg_retry(
        || {
            let (mut plan, effects) = {
                let state = store.open_state_read()?;
                plan_reconcile(
                    &state,
                    store,
                    fork_ref,
                    detached,
                    config,
                    &mut detached_arrivals,
                    executor,
                )?
            };
            plan.notice = PreparedBatch::new(effects, Class::Critical)?;
            Ok(plan)
        },
        |tx, plan| {
            plan.validate(tx.state(), fork_ref)?;
            tx.commit_lifecycle(
                &mut plan.edits,
                &mut plan.wake_keys,
                CommitNotice::Prepared(&mut plan.notice),
                Arc::clone(fork_ref.snapshot),
                &plan.proposals,
                &fork_ref.attached_views,
            )
        },
    )?;
    Ok(batch)
}

/// Reconcile live pool state with one authoritative fork transition.
#[cfg(test)]
pub(crate) fn commit_reconcile(
    store: &Store,
    command: &ChainReorgArgs,
    config: &TxPoolConfig,
) -> Result<Option<Arc<Batch>>, Error> {
    commit_reconcile_with(store, command, config, &SequentialReorgExecutor)
}

#[cfg(test)]
pub(crate) fn commit_reconcile_with(
    store: &Store,
    command: &ChainReorgArgs,
    config: &TxPoolConfig,
    executor: &impl ReorgExecutor,
) -> Result<Option<Arc<Batch>>, Error> {
    match PreparedReorg::prepare(store, command, executor)? {
        PreparedReorg::Reset(snapshot) => commit_clear(store, ClearScope::ResetTo(snapshot)),
        PreparedReorg::Fork(mut fork) => commit_reconcile_fork(store, &mut fork, config, executor),
    }
}
