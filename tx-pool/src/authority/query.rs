//! Public values derived from coherent immutable owners. Full projections are
//! called only while a service read slot owns their bounded scratch lifetime.
use super::{
    budget::Amount,
    membership::{self, Aggregate, NeighborhoodTotals},
    model::{Accepted, Entry, Error, OutPointKey, Phase, Status, hash_key},
    packing::Selection,
    ranks::{self, RankedPriorities},
    state::AuthorityState,
    store::{Captured, Store},
};
use crate::util::compact_packed;
use ckb_app_config::TxPoolConfig;
use ckb_fee_estimator::FeeSample;
use ckb_snapshot::Snapshot;
use ckb_store::ChainStore;
use ckb_types::{
    bytes::Bytes,
    core::{
        Capacity, Cycle, FeeRate, TransactionView,
        cell::{CellMeta, CellProvider, CellStatus},
        tx_pool::{
            PoolTxDetailInfo, TRANSACTION_SIZE_LIMIT, TransactionWithStatus, TxEntryInfo,
            TxPoolEntryInfo, TxPoolIds, TxPoolInfo, TxStatus, get_transaction_weight,
        },
    },
    packed::{Byte32, CellOutput, OutPoint, ProposalShortId},
    prelude::*,
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

/// Cache only the compact public projection. The accepted population revision and
/// the paired lifecycle view decide reuse; queued work cannot invalidate it.
#[derive(Default)]
pub(super) struct InputSnapshotCache(ckb_util::Mutex<Option<CachedInputs>>);

struct CachedInputs {
    view: u64,
    accepted_revision: u64,
    value: crate::TxPoolInputSnapshot,
}

impl InputSnapshotCache {
    pub(super) fn capture(&self, store: &Store) -> Result<crate::TxPoolInputSnapshot, Error> {
        let mut cached = self.0.lock();
        if let Some(previous) = cached.as_ref() {
            match store.check_accepted_revision(previous.view, previous.accepted_revision) {
                Ok(()) => return Ok(previous.value.clone()),
                Err(Error::Stale) => {}
                Err(error) => return Err(error),
            }
        }
        *cached = None;
        let Captured {
            view,
            snapshot,
            owners,
            accepted_revision,
            ..
        } = store.capture_accepted();
        let count = owners.iter().try_fold(0usize, |count, entry| {
            count
                .checked_add(entry.transaction.inputs().len())
                .ok_or(Error::Full("input snapshot count".into()))
        })?;
        let mut inputs = HashSet::new();
        inputs
            .try_reserve(count)
            .map_err(|_| Error::Full("input snapshot allocation".into()))?;
        for entry in owners {
            inputs.extend(
                entry
                    .transaction
                    .input_pts_iter()
                    .map(|point| compact_packed(&point)),
            );
        }
        let value = crate::TxPoolInputSnapshot {
            tip_hash: snapshot.tip_hash(),
            inputs: Arc::new(inputs),
        };
        *cached = Some(CachedInputs {
            view,
            accepted_revision,
            value: value.clone(),
        });
        Ok(value)
    }
}

pub(crate) type AcceptedTransactionsWithCycles = Vec<(TransactionView, Cycle)>;

fn public_status(value: Status) -> TxStatus {
    match value {
        Status::Pending | Status::Gap => TxStatus::Pending,
        Status::Proposed => TxStatus::Proposed,
    }
}

pub(super) fn transaction_status(
    store: &Store,
    hash: &Byte32,
) -> Option<(TxStatus, Option<Cycle>)> {
    let state = store.state_read();
    let entry = state.owners.get(&hash_key(hash))?;
    let value = entry.accepted()?;
    Some((
        public_status(value.status(&entry.transaction, &state.snapshot)),
        Some(value.scripts.cycles()),
    ))
}

pub(super) fn transaction(
    store: &Store,
    hash: &Byte32,
    config: &TxPoolConfig,
) -> Result<Option<TransactionWithStatus>, Error> {
    let need_replace_fee = config.min_rbf_rate > config.min_fee_rate;
    let Some(AcceptedPoint {
        transaction,
        status,
        size,
        cycles,
        fee,
        timestamp,
        descendants,
    }) = store.accepted_point(hash, need_replace_fee)
    else {
        return Ok(None);
    };
    let min_replace_fee = descendants.and_then(|descendants| {
        let weight = get_transaction_weight(size, cycles);
        let increment = config.min_rbf_rate.fee(weight);
        u64::try_from(descendants.fee)
            .ok()
            .and_then(|fee| Capacity::shannons(fee).safe_add(increment).ok())
    });
    Ok(Some(TransactionWithStatus {
        transaction: Some(transaction.as_ref().clone()),
        tx_status: public_status(status),
        cycles: Some(cycles),
        fee: Some(fee),
        min_replace_fee,
        time_added_to_pool: Some(timestamp),
    }))
}

pub(super) fn summary(store: &Store, config: &TxPoolConfig) -> Result<TxPoolInfo, Error> {
    let summary = store.capture_summary();
    Ok(TxPoolInfo {
        tip_hash: summary.snapshot.tip_hash(),
        tip_number: summary.snapshot.tip_number(),
        pending_size: summary
            .accepted
            .items
            .checked_sub(summary.proposed)
            .ok_or(Error::Fault("summary proposal count"))?,
        proposed_size: summary.proposed,
        orphan_size: summary.waiting,
        total_tx_size: summary.accepted.serialized,
        total_tx_cycles: summary.accepted.cycles,
        min_fee_rate: config.min_fee_rate,
        min_rbf_rate: config.min_rbf_rate,
        last_txs_updated_at: summary.last_updated,
        tx_size_limit: TRANSACTION_SIZE_LIMIT,
        max_tx_pool_size: config.max_tx_pool_size as u64,
        verify_queue_size: summary.queued,
    })
}

pub(super) fn ids(store: &Store) -> TxPoolIds {
    let Captured {
        snapshot,
        owners,
        accepted_count,
        proposed_count,
        ..
    } = store.capture_accepted();
    let status_lookup = snapshot.proposals().status_lookup(owners.len());
    let mut result = TxPoolIds {
        pending: Vec::with_capacity(accepted_count.saturating_sub(proposed_count)),
        proposed: Vec::with_capacity(proposed_count),
    };
    for entry in owners {
        let proposed = entry.accepted().is_some_and(|value| {
            value.status_with(|| status_lookup(entry.transaction.proposal_short_id_reader()))
                == Status::Proposed
        });
        if proposed {
            result.proposed.push(entry.hash());
        } else {
            result.pending.push(entry.hash());
        }
    }
    result.pending.sort_unstable();
    result.proposed.sort_unstable();
    result
}

pub(super) fn entry_info(store: &Store, config: &TxPoolConfig) -> Result<TxPoolEntryInfo, Error> {
    let Captured {
        snapshot,
        owners,
        accepted_count,
        proposed_count,
        dependencies,
        ..
    } = store.capture_all();
    if dependencies.no_pool_parents && config.max_ancestors_count == 0 && accepted_count > 0 {
        return Err(crate::error::Reject::ExceededMaximumAncestorsCount.into());
    }
    let totals = if dependencies.no_pool_parents {
        None
    } else if owners.len() == accepted_count {
        Some(membership::aggregates_slice(
            &owners,
            config.max_ancestors_count,
        )?)
    } else {
        let accepted: Vec<&Entry> = owners
            .iter()
            .filter(|owner| owner.accepted().is_some())
            .map(Arc::as_ref)
            .collect();
        Some(membership::aggregates_slice(
            &accepted,
            config.max_ancestors_count,
        )?)
    };
    let mut totals_iter = totals.map(IntoIterator::into_iter);
    let status_lookup = snapshot.proposals().status_lookup(accepted_count);
    let mut result = TxPoolEntryInfo {
        pending: HashMap::with_capacity(accepted_count.saturating_sub(proposed_count)),
        proposed: HashMap::with_capacity(proposed_count),
        conflicted: Vec::new(),
    };
    for entry in owners {
        let Some(value) = entry.accepted() else {
            if matches!(entry.phase, Phase::Replaced(_)) {
                result.conflicted.push(entry.hash());
            }
            continue;
        };
        let hash = entry.hash();
        let NeighborhoodTotals {
            ancestors,
            descendants,
        } = match &mut totals_iter {
            Some(iter) => iter.next().ok_or(Error::Stale)?,
            None => {
                let own = Aggregate::one(value);
                NeighborhoodTotals {
                    ancestors: own,
                    descendants: own,
                }
            }
        };
        let info = TxEntryInfo {
            cycles: value.scripts.cycles(),
            size: value.size as u64,
            fee: value.fee,
            ancestors_size: ancestors.bytes as u64,
            ancestors_cycles: ancestors.cycles,
            descendants_size: descendants.bytes as u64,
            descendants_cycles: descendants.cycles,
            ancestors_count: ancestors.count as u64,
            timestamp: value.timestamp,
        };
        let status =
            value.status_with(|| status_lookup(entry.transaction.proposal_short_id_reader()));
        if status == Status::Proposed {
            result.proposed.insert(hash, info);
        } else {
            result.pending.insert(hash, info);
        }
    }
    result.conflicted.sort_unstable();
    Ok(result)
}

#[cfg(test)]
pub(super) fn detail(
    store: &Store,
    hash: &Byte32,
    config: &TxPoolConfig,
) -> Result<PoolTxDetailInfo, Error> {
    store.ranked_detail(hash, config.max_ancestors_count)
}

enum PoolCellLookup {
    Spent,
    PoolOwner(Arc<Entry>),
    ChainSnapshot(Arc<Snapshot>),
}

pub(super) fn live_cell(store: &Store, point: &OutPoint, with_data: bool) -> CellStatus {
    let key = OutPointKey::from_out_point(point);
    let lookup = {
        let state = store.state_read();
        if state.spenders.contains_key(&key) {
            PoolCellLookup::Spent
        } else if let Some(owner) = state.owners.get(key.tx_hash()).filter(|entry| {
            entry.accepted().is_some() && (key.index() as usize) < entry.transaction.outputs().len()
        }) {
            PoolCellLookup::PoolOwner(Arc::clone(owner))
        } else {
            PoolCellLookup::ChainSnapshot(Arc::clone(&state.snapshot))
        }
    };
    let snapshot = match lookup {
        PoolCellLookup::Spent => return CellStatus::Unknown,
        PoolCellLookup::PoolOwner(owner) => {
            if let Some((output, data)) = owner.transaction.output_with_data(key.index() as usize) {
                let output = CellOutput::new_unchecked(Bytes::copy_from_slice(output.as_slice()));
                return CellStatus::Live(CellMeta {
                    cell_output: output,
                    out_point: compact_packed(point),
                    data_bytes: data.len() as u64,
                    mem_cell_data: with_data.then(|| Bytes::copy_from_slice(&data)),
                    mem_cell_data_hash: with_data.then(|| CellOutput::calc_data_hash(&data)),
                    transaction_info: None,
                });
            }
            return CellStatus::Unknown;
        }
        PoolCellLookup::ChainSnapshot(snapshot) => snapshot,
    };
    match snapshot.cell(point, false) {
        CellStatus::Live(mut cell) => {
            if with_data && let Some((data, hash)) = snapshot.get_cell_data(point) {
                cell.mem_cell_data = Some(data);
                cell.mem_cell_data_hash = Some(hash);
            }
            CellStatus::Live(cell)
        }
        CellStatus::Dead | CellStatus::Unknown => CellStatus::Unknown,
    }
}

pub(super) fn compact_transactions(
    store: &Store,
    ids: &[ProposalShortId],
) -> HashMap<ProposalShortId, TransactionView> {
    let CompactLookup {
        snapshot,
        live,
        committed,
    } = store.compact_lookup(ids);
    let mut result = HashMap::with_capacity(live.len().saturating_add(committed.len()));
    result.extend(
        live.into_iter()
            .map(|(id, entry)| (id, entry.transaction.as_ref().clone())),
    );
    for (id, hash) in committed {
        let hash = Byte32::from(&hash);
        if let Some((transaction, _)) = snapshot.get_transaction(&hash)
            && transaction.hash_ref() == &hash
        {
            result.insert(id, transaction);
        }
    }
    result
}

pub(super) fn accepted_with_cycles(
    store: &Store,
    ids: &[Byte32],
) -> AcceptedTransactionsWithCycles {
    store
        .points(ids)
        .into_iter()
        .filter_map(|entry| {
            entry
                .accepted()
                .map(|value| (entry.transaction.as_ref().clone(), value.scripts.cycles()))
        })
        .collect()
}

pub(super) fn fee_samples(store: &Store) -> Vec<FeeSample> {
    store
        .capture_accepted()
        .owners
        .into_iter()
        .filter_map(|entry| {
            entry
                .accepted()
                .map(|value| FeeSample::new(value.size, value.scripts.cycles(), value.fee))
        })
        .collect()
}

pub(super) fn estimate_fee(
    store: &Store,
    config: &TxPoolConfig,
    target: u64,
) -> Result<FeeRate, Error> {
    if !(crate::constants::MIN_ESTIMATE_TARGET..=crate::constants::MAX_ESTIMATE_TARGET)
        .contains(&target)
    {
        return Err(Error::Full("invalid fee estimate target".into()));
    }
    let Captured {
        snapshot,
        owners,
        dependencies,
        ..
    } = store.capture_accepted();
    let selection =
        Selection::new_with_facts(&owners, None, config.max_ancestors_count, dependencies)?;
    let mut remaining = target
        .saturating_sub(snapshot.consensus().tx_proposal_window().closest())
        .max(1);
    let mut bytes = 0usize;
    let mut cycles = 0u64;
    for candidate in selection.candidates_by_score() {
        let value = candidate.accepted;
        bytes = bytes
            .checked_add(value.size)
            .ok_or(Error::Full("fee estimate bytes".into()))?;
        cycles = cycles
            .checked_add(value.scripts.cycles())
            .ok_or(Error::Full("fee estimate cycles".into()))?;
        // Approximate each block boundary with the crossing candidate's rate;
        // unlike packing, this includes a candidate that would not fit.
        if bytes >= snapshot.consensus().max_block_bytes() as usize
            || cycles >= snapshot.consensus().max_block_cycles()
        {
            remaining = remaining.saturating_sub(1);
            if remaining == 0 {
                return Ok(FeeRate::calculate(
                    value.fee,
                    get_transaction_weight(value.size, value.scripts.cycles()),
                ));
            }
            bytes = value.size;
            cycles = value.scripts.cycles();
        }
    }
    Ok(config.min_fee_rate)
}

/// Coherent pool counters captured under one short read guard.
pub(super) struct Summary {
    pub(super) snapshot: Arc<Snapshot>,
    pub(super) accepted: Amount,
    pub(super) waiting: usize,
    #[cfg(test)]
    pub(super) gap: usize,
    pub(super) proposed: usize,
    pub(super) queued: usize,
    pub(super) last_updated: u64,
}

/// Copyable per-owner metadata captured in O(1) under `state.read()` so cold
/// detail rebuilds never clone `Arc<Entry>` or run `ancestor_sum` under the lock.
#[derive(Clone, Copy)]
struct DetailMeta {
    timestamp: u64,
    status: Status,
    pending_count: usize,
    proposed_count: usize,
    descendants_count: usize,
    hash: [u8; 32],
    arrival: u64,
    fee: Capacity,
    size: usize,
    cycles: Cycle,
}

impl DetailMeta {
    fn capture(state: &AuthorityState, owner: &Entry, value: &Accepted, status: Status) -> Self {
        let hash = owner.hash_bytes();
        let proposed_count = state.proposed_count;
        Self {
            timestamp: value.timestamp,
            status,
            pending_count: state.usage.accepted.items.saturating_sub(proposed_count),
            proposed_count,
            descendants_count: state.descendant_count_for(&hash),
            hash,
            arrival: owner.arrival,
            fee: value.fee,
            size: value.size,
            cycles: value.scripts.cycles(),
        }
    }

    #[expect(
        clippy::arithmetic_side_effects,
        reason = "Inclusive ancestor aggregates always include the queried transaction itself."
    )]
    fn into_info(
        self,
        ancestors: Aggregate,
        ranks: &RankedPriorities,
    ) -> Result<PoolTxDetailInfo, Error> {
        let score = ranks::score_parts(self.fee, self.size, self.cycles, ancestors)?;
        let rank_in_pending = if self.status == Status::Proposed {
            0
        } else {
            ranks.rank(self.hash, self.arrival, &score)
        };
        Ok(PoolTxDetailInfo {
            timestamp: self.timestamp,
            entry_status: match self.status {
                Status::Pending => "pending",
                Status::Gap => "gap",
                Status::Proposed => "proposed",
            }
            .to_owned(),
            rank_in_pending,
            pending_count: self.pending_count,
            proposed_count: self.proposed_count,
            descendants_count: self.descendants_count,
            ancestors_count: ancestors.count - 1,
            score_sortkey: score.into(),
        })
    }
}

pub(super) struct AcceptedPoint {
    pub(super) transaction: Arc<TransactionView>,
    pub(super) status: Status,
    pub(super) size: usize,
    pub(super) cycles: Cycle,
    pub(super) fee: Capacity,
    pub(super) timestamp: u64,
    pub(super) descendants: Option<Aggregate>,
}

enum DetailLookup {
    Ready(PoolTxDetailInfo),
    NeedsOffload,
    NeedsRebuild(Option<DetailMeta>),
}

pub(super) struct CompactLookup {
    pub(super) snapshot: Arc<Snapshot>,
    pub(super) live: Vec<(ProposalShortId, Arc<Entry>)>,
    pub(super) committed: Vec<(ProposalShortId, [u8; 32])>,
}

impl Store {
    pub(super) fn points(&self, hashes: &[Byte32]) -> Vec<Arc<Entry>> {
        let state = self.state_read();
        hashes
            .iter()
            .filter_map(|hash| state.owners.get(&hash_key(hash)).cloned())
            .collect()
    }

    /// Keep unknown, committed-only and capacity-evicted IDs in input
    /// order, including repeats. A blocked replacement still has to wait.
    pub(super) fn filter_fresh_proposals(
        &self,
        mut ids: Vec<ProposalShortId>,
    ) -> Vec<ProposalShortId> {
        let state = self.state_read();
        ids.retain(|id| {
            state
                .proposal_owner(&id.unpack())
                .is_none_or(|owner| owner.can_resubmit())
        });
        ids
    }

    pub(super) fn compact_lookup(&self, ids: &[ProposalShortId]) -> CompactLookup {
        let mut live = Vec::with_capacity(ids.len());
        let mut committed = Vec::new();
        let state = self.state_read();
        for id in ids {
            let key = id.unpack();
            if let Some(entry) = state.proposal_owner(&key) {
                live.push((id.clone(), Arc::clone(entry)));
            } else if let Some(hash) = state.committed.peek(&key) {
                committed.push((id.clone(), *hash));
            }
        }
        CompactLookup {
            snapshot: Arc::clone(&state.snapshot),
            live,
            committed,
        }
    }

    /// Capture one accepted owner, its proposal status, and—when RBF is active
    /// and the owner is non-proposed—its live O(1) descendant aggregate under
    /// a single read lock.
    pub(super) fn accepted_point(
        &self,
        hash: &Byte32,
        need_descendants: bool,
    ) -> Option<AcceptedPoint> {
        let key = hash_key(hash);
        let state = self.state_read();
        let entry = state.owners.get(&key)?;
        let value = entry.accepted()?;
        let status = value.status(&entry.transaction, &state.snapshot);
        let descendants = (need_descendants && status != Status::Proposed)
            .then(|| state.descendant_aggregate_for(&key, value));
        Some(AcceptedPoint {
            transaction: Arc::clone(&entry.transaction),
            status,
            size: value.size,
            cycles: value.scripts.cycles(),
            fee: value.fee,
            timestamp: value.timestamp,
            descendants,
        })
    }

    pub(super) fn capture_summary(&self) -> Summary {
        let state = self.state_read();
        Summary {
            snapshot: Arc::clone(&state.snapshot),
            accepted: state.usage.accepted,
            waiting: state.waiting_owners.len(),
            #[cfg(test)]
            gap: state.gap_count,
            proposed: state.proposed_count,
            queued: self.queued_len(),
            last_updated: state.last_updated(),
        }
    }

    /// Single authoritative rule for whether `state` can answer `get_tx_detail`
    /// without a full-pool `RankedPriorities::rebuild`.
    ///
    /// When `allow_walk` is `false` (inline non-blocking probe), returns
    /// `NeedsOffload` whenever ranking or ancestor aggregation is too large for
    /// an async worker. Cold queries always return `NeedsRebuild` immediately
    /// without running `ancestor_sum`.
    fn lookup_detail_under_read(
        state: &AuthorityState,
        key: &[u8; 32],
        limit: usize,
        allow_walk: bool,
    ) -> Result<DetailLookup, Error> {
        let Some(owner) = state.owners.get(key) else {
            return Ok(DetailLookup::Ready(PoolTxDetailInfo::with_unknown()));
        };
        let Some(value) = owner.accepted() else {
            return Ok(DetailLookup::Ready(PoolTxDetailInfo::with_unknown()));
        };
        let is_current = state
            .unproposed_ranks
            .is_current(state.rank_generation, limit);
        let status = value.status(&owner.transaction, &state.snapshot);
        // Proposed has no pending position, but still enforces the whole-pool
        // ancestor check when the caller supplies an uncertified stricter limit.
        if !(is_current || (status == Status::Proposed && state.certifies_ancestor_limit(limit))) {
            let meta = allow_walk.then(|| DetailMeta::capture(state, owner, value, status));
            return Ok(DetailLookup::NeedsRebuild(meta));
        }
        let ancestors = if allow_walk {
            state.ancestor_sum(owner, limit)?
        } else if status == Status::Proposed {
            if !value.parents.is_empty() || limit == 0 {
                return Ok(DetailLookup::NeedsOffload);
            }
            Aggregate::one(value)
        } else if state.unproposed_ranks.fits_inline()
            && let Some(sum) = state
                .unproposed_ranks
                .ancestors(state.rank_generation, limit, key)
        {
            sum
        } else {
            return Ok(DetailLookup::NeedsOffload);
        };
        Ok(DetailLookup::Ready(
            DetailMeta::capture(state, owner, value, status)
                .into_info(ancestors, &state.unproposed_ranks)?,
        ))
    }

    /// Answer `get_tx_detail` without capturing the full pool or acquiring a
    /// heavy-read permit.
    ///
    /// Returns `Ok(Some(info))` for unknown/unaccepted hashes, hot rank-cache
    /// hits, and `Proposed` entries when the ancestor limit is already certified.
    /// Returns `Ok(None)` with all `Store` locks released ONLY when a cold
    /// full-pool `RankedPriorities::rebuild` is required.
    pub(super) fn try_detail_without_rebuild(
        &self,
        hash: &Byte32,
        limit: usize,
    ) -> Result<Option<PoolTxDetailInfo>, Error> {
        let key = hash_key(hash);
        if let Some(state) = self.try_state_read() {
            match Self::lookup_detail_under_read(&state, &key, limit, false)? {
                DetailLookup::Ready(info) => return Ok(Some(info)),
                DetailLookup::NeedsRebuild(_) => return Ok(None),
                DetailLookup::NeedsOffload => {}
            }
        }
        crate::util::block_offload(|| {
            let state = self.state_read();
            match Self::lookup_detail_under_read(&state, &key, limit, true)? {
                DetailLookup::Ready(info) => Ok(Some(info)),
                DetailLookup::NeedsRebuild(_) | DetailLookup::NeedsOffload => Ok(None),
            }
        })
    }

    /// Cold-cache ranking rebuild executed only after the caller holds `Pool`'s
    /// single-flight rank-rebuild guard and heavy-read concurrency permit.
    ///
    /// Re-checks live state under `state.read()` before capturing owners so
    /// concurrent rebuilds or membership changes never duplicate work, and
    /// derives the target's ancestor aggregate inside the single off-lock
    /// `RankedPriorities::rebuild` pass with zero read-lock ancestor DFS.
    pub(super) fn rebuild_detail_permitted(
        &self,
        hash: &Byte32,
        limit: usize,
    ) -> Result<PoolTxDetailInfo, Error> {
        let key = hash_key(hash);
        let (view, accepted_revision, generation, snapshot, owners, meta) = {
            let state = self.state_read();
            let meta = match Self::lookup_detail_under_read(&state, &key, limit, true)? {
                DetailLookup::Ready(info) => return Ok(info),
                DetailLookup::NeedsRebuild(Some(meta)) => meta,
                DetailLookup::NeedsRebuild(None) | DetailLookup::NeedsOffload => {
                    return Err(Error::Fault("detail rebuild lookup"));
                }
            };
            let owners = state.collect_owners(true);
            (
                state.view,
                state.accepted_revision,
                state.rank_generation,
                Arc::clone(&state.snapshot),
                owners,
                meta,
            )
        };
        #[cfg(test)]
        if let Some(observer) = self.rank_rebuild_observer.lock().clone() {
            observer(owners.len());
        }
        let (ranks, ancestors) = RankedPriorities::rebuild(
            &owners,
            &snapshot,
            generation,
            limit,
            meta.pending_count,
            &key,
        )?;
        let info = meta.into_info(ancestors, &ranks)?;
        self.install_unproposed_ranks(view, accepted_revision, generation, ranks);
        Ok(info)
    }

    #[cfg(test)]
    pub(super) fn ranked_detail(
        &self,
        hash: &Byte32,
        limit: usize,
    ) -> Result<PoolTxDetailInfo, Error> {
        if let Some(info) = self.try_detail_without_rebuild(hash, limit)? {
            return Ok(info);
        }
        crate::util::block_offload(|| self.rebuild_detail_permitted(hash, limit))
    }
}

#[cfg(test)]
#[path = "../tests/authority/query.rs"]
mod tests;
