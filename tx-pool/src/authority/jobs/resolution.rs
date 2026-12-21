//! Canonical resolution with bounded materialization and complete original reads.
//! Provider failures take precedence over the CellStatus::Unknown used to carry
//! them through the canonical CellProvider interface.

use super::super::{
    budget::{compute_resolved_amount, compute_unresolved_amount},
    model::{Entry, Error, OutPointKey, Premises, Resolved},
    residency::materialize_pool_cell,
    store::{ResolutionObservation, Store},
    waiting::pending_producer,
};
use super::Resolution;
use crate::{
    error::Reject,
    util::{FastHashMap, OutPointMap, compact_packed},
    verification::check_tx_fee_with_min_fee_rate,
};
use ckb_app_config::TxPoolConfig;
use ckb_snapshot::Snapshot;
use ckb_store::ChainStore;
use ckb_types::{
    bytes::Bytes,
    core::{
        DepType, TransactionView,
        cell::{
            CellMeta, CellProvider, CellStatus, HeaderChecker, ResolvedDep, ResolvedTransaction,
            SYSTEM_CELL, parse_dep_group_data, resolve_transaction,
        },
        error::OutPointError,
    },
    packed::OutPoint,
};
use std::{
    cell::RefCell,
    collections::{BTreeSet, HashSet},
    mem::size_of,
    sync::Arc,
};

/// Conservative four-copy envelope covering cell materialization and lazy-to-eager replacement.
const MATERIALIZATION_COPY_FACTOR: usize = 4;
const CELL_METADATA_BYTES: usize = size_of::<CellMeta>() * MATERIALIZATION_COPY_FACTOR + 256;

/// Collect the sorted, deduplicated initial outpoints to batch-observe under a
/// single `state.read()`, including static `SYSTEM_CELL` dep-group members,
/// bounded by `max_edges`.
pub(in crate::authority) fn prefetch_points(
    tx: &TransactionView,
    max_edges: usize,
) -> Vec<OutPointKey> {
    let cap = max_edges.saturating_add(1);
    let mut points = Vec::with_capacity(
        tx.inputs()
            .len()
            .saturating_add(tx.cell_deps().len().saturating_mul(3))
            .min(cap),
    );
    let system = SYSTEM_CELL.get();
    for point in tx.input_pts_iter() {
        if points.len() >= cap {
            break;
        }
        points.push(OutPointKey::from_out_point(&point));
    }
    'deps: for dep in tx.cell_deps_iter() {
        if points.len() >= cap {
            break;
        }
        if let Some(cached) = system.and_then(|map| map.get(&dep)) {
            match cached {
                ResolvedDep::Cell(cell) => {
                    points.push(OutPointKey::from_out_point(&cell.out_point));
                }
                ResolvedDep::Group(group, members) => {
                    points.push(OutPointKey::from_out_point(&group.out_point));
                    for member in members {
                        if points.len() >= cap {
                            break 'deps;
                        }
                        points.push(OutPointKey::from_out_point(&member.out_point));
                    }
                }
            }
        } else {
            points.push(OutPointKey::from_out_point(&dep.out_point()));
        }
    }
    points.sort_unstable();
    points.dedup();
    points
}

fn cell_charge_bytes(output_size: usize, data_bytes: usize) -> Result<usize, Error> {
    output_size
        .checked_add(data_bytes)
        .and_then(|b| b.checked_mul(MATERIALIZATION_COPY_FACTOR))
        .and_then(|b| b.checked_add(CELL_METADATA_BYTES))
        .ok_or(Error::Full("cell byte arithmetic".into()))
}

fn resolve_inner(
    store: &Store,
    entry: &Entry,
    config: &TxPoolConfig,
    expected_view: Option<u64>,
) -> Result<(Arc<Snapshot>, Resolution), Error> {
    let points = prefetch_points(&entry.transaction, store.budget.limits.per_job.edges);
    let mut premises = Premises::default();
    let obs = store.observe_resolution(None, &points, &mut premises)?;
    if expected_view.is_some_and(|v| obs.view != v) {
        return Err(Error::Stale);
    }
    let resolution = resolve_prefetched(store, entry, config, &obs, premises, &points)?;
    Ok((obs.snapshot, resolution))
}

pub(in crate::authority) fn resolve(
    store: &Store,
    entry: &Entry,
    config: &TxPoolConfig,
) -> Result<Resolution, Error> {
    resolve_inner(store, entry, config, None).map(|(_, resolution)| resolution)
}

/// Resolve a worker job while checking that its chain view still matches
/// `expected_view`, returning the observed `Snapshot` for fused verification.
pub(in crate::authority) fn resolve_for_view(
    store: &Store,
    entry: &Entry,
    config: &TxPoolConfig,
    expected_view: u64,
) -> Result<(Arc<Snapshot>, Resolution), Error> {
    resolve_inner(store, entry, config, Some(expected_view))
}

fn handle_missing_cells(
    store: &Store,
    entry: &Entry,
    provider: Provider<'_>,
) -> Result<Resolution, Error> {
    let (missing, mut observed) = provider.finish_missing(&entry.transaction)?;
    match missing {
        Ok(keys) if !keys.is_empty() => {
            if entry.source.requires_known_producer() {
                for point in &keys {
                    if !pending_producer(
                        store
                            .get(&point.tx_hash(), &mut observed.premises)?
                            .as_deref(),
                        point,
                    ) {
                        return Ok(Resolution::Rejected(
                            Reject::Resolve(OutPointError::Unknown(point.clone())),
                            observed.premises,
                        ));
                    }
                }
            }
            let amount = compute_unresolved_amount(&entry.transaction, keys.len())?;
            store.budget.limits.amount_fits_per_job(amount)?;
            Ok(Resolution::Waiting(keys, observed.premises))
        }
        Ok(_) => Err(Error::Stale),
        Err(reject) => Ok(Resolution::Rejected(reject, observed.premises)),
    }
}

pub(in crate::authority) fn resolve_prefetched(
    store: &Store,
    entry: &Entry,
    config: &TxPoolConfig,
    obs: &ResolutionObservation,
    premises: Premises,
    prefetched_points: &[OutPointKey],
) -> Result<Resolution, Error> {
    store.budget.limits.fits_per_job(entry)?;
    let provider = Provider::with_prefetched(
        store,
        &obs.snapshot,
        premises,
        prefetched_points,
        Some(&obs.pool_owners),
    );
    let result = provider.resolve_transaction(&entry.transaction)?;
    match result {
        Ok(resolved) => {
            let observed = provider.observed.into_inner();
            // Provider has detached dynamic cell payloads before returning
            // them. The only bypass is SYSTEM_CELL, whose immutable OnceLock
            // retains its backing for the process lifetime. Keep canonical
            // sharing here; copying every occurrence would duplicate payloads
            // before the complete resolved-owner budget check below.
            let transaction = Arc::new(resolved);
            let fee = match check_tx_fee_with_min_fee_rate(
                &obs.snapshot,
                &transaction,
                entry.transaction.data().serialized_size_in_block(),
                config.min_fee_rate,
            ) {
                Ok(fee) => fee,
                Err(reject) => return Ok(Resolution::Rejected(reject, observed.premises)),
            };
            let amount = compute_resolved_amount(&entry.transaction, &transaction)?;
            store.budget.limits.amount_fits_per_job(amount)?;
            let resolved = Arc::new(Resolved {
                transaction,
                fee,
                view: obs.view,
                premises: observed.premises,
                pool_cells: observed.pool,
            });
            Ok(Resolution::Ready(resolved))
        }
        Err(OutPointError::Unknown(_)) => handle_missing_cells(store, entry, provider),
        Err(error) => Ok(Resolution::Rejected(
            Reject::Resolve(error),
            provider.observed.into_inner().premises,
        )),
    }
}

#[derive(Default)]
struct Observed {
    premises: Premises,
    /// `Some(cell)` for cells materialized via `CellProvider::cell`, or `None`
    /// for post-resolution `SYSTEM_CELL` accounting (avoiding dead `CellMeta` clones).
    cells: OutPointMap<OutPointKey, (Option<CellMeta>, usize)>,
    pool: BTreeSet<OutPoint>,
    bytes: usize,
    error: Option<Error>,
}

struct Provider<'a> {
    store: &'a Store,
    snapshot: &'a Snapshot,
    prefetched_points: &'a [OutPointKey],
    pool_owners: Option<&'a FastHashMap<[u8; 32], Arc<Entry>>>,
    observed: RefCell<Observed>,
    max_bytes: usize,
    max_edges: usize,
}

impl<'a> Provider<'a> {
    #[cfg(test)]
    fn new(store: &'a Store, snapshot: &'a Snapshot) -> Self {
        Self::with_prefetched(store, snapshot, Premises::default(), &[], None)
    }

    fn with_prefetched(
        store: &'a Store,
        snapshot: &'a Snapshot,
        premises: Premises,
        prefetched_points: &'a [OutPointKey],
        pool_owners: Option<&'a FastHashMap<[u8; 32], Arc<Entry>>>,
    ) -> Self {
        Self {
            store,
            snapshot,
            prefetched_points,
            pool_owners,
            observed: RefCell::new(Observed {
                premises,
                ..Observed::default()
            }),
            max_bytes: store.budget.limits.per_job.bytes,
            max_edges: store.budget.limits.per_job.edges,
        }
    }

    fn is_prefetched(&self, key: OutPointKey) -> bool {
        self.prefetched_points.binary_search(&key).is_ok()
    }

    /// Observe and charge a cell supplied directly by the `SYSTEM_CELL` cache
    /// without re-reading RocksDB (`snapshot.get_cell`) or cloning `CellMeta`.
    fn observe_cached_cell(&self, cell: &CellMeta) -> Result<(), Error> {
        let state = &mut *self.observed.borrow_mut();
        if let Some(error) = &state.error {
            return Err(error.clone());
        }
        let key = OutPointKey::from_out_point(&cell.out_point);
        if state.cells.contains_key(&key) {
            return Ok(());
        }
        if state.cells.len() >= self.max_edges {
            return Err(Error::Full("resolved dependency count".into()));
        }
        let owner_has_output =
            |owner: &Entry| (key.index() as usize) < owner.transaction.outputs().len();
        let in_pool = if self.is_prefetched(key) {
            self.pool_owners
                .and_then(|owners| owners.get(key.tx_hash()))
                .is_some_and(|owner| owner_has_output(owner))
        } else {
            self.store
                .observe_point_premises(key, &mut state.premises)?
                .as_deref()
                .is_some_and(owner_has_output)
        };
        let bytes = cell_charge_bytes(cell.cell_output.total_size(), 0)?;
        let next = state
            .bytes
            .checked_add(bytes)
            .ok_or(Error::Full("active cell arithmetic".into()))?;
        if next > self.max_bytes {
            return Err(Error::Full("active resolved cell bytes".into()));
        }
        state.bytes = next;
        if in_pool {
            state.pool.insert(compact_packed(&cell.out_point));
        }
        state.cells.insert(key, (None, bytes));
        Ok(())
    }

    /// Restore the provider error channel before interpreting canonical results.
    /// Successful resolution also observes cells supplied by the system cache.
    fn resolve_transaction(
        &self,
        transaction: &TransactionView,
    ) -> Result<Result<ResolvedTransaction, OutPointError>, Error> {
        let result = resolve_transaction(
            transaction.clone(),
            &mut HashSet::<OutPoint>::new(),
            self,
            self.snapshot,
        );
        if let Some(error) = self.error() {
            return Err(error);
        }
        if let Ok(resolved) = &result {
            for cell in resolved
                .resolved_inputs
                .iter()
                .chain(&resolved.resolved_cell_deps)
                .chain(&resolved.resolved_dep_groups)
            {
                self.observe_cached_cell(cell)?;
            }
        }
        Ok(result)
    }

    /// Missing-frontier traversal can also lose a provider error behind Unknown.
    /// Deliver its domain result only after restoring that error channel.
    fn finish_missing(
        self,
        transaction: &TransactionView,
    ) -> Result<(Result<BTreeSet<OutPoint>, Reject>, Observed), Error> {
        let missing = missing(transaction, &self);
        let mut observed = self.observed.into_inner();
        if let Some(error) = observed.error.take() {
            return Err(error);
        }
        Ok((missing, observed))
    }

    fn fetch_cell_meta(
        &self,
        key: OutPointKey,
        point: &OutPoint,
        cached: Option<&CellMeta>,
        payload_limit: usize,
        premises: &mut Premises,
    ) -> Result<Option<(CellMeta, bool)>, Error> {
        // Reuse the single-lock prefetched observation when available; fall back
        // to a per-point lookup only for dynamically expanded dep groups.
        let pool_cell = if self.is_prefetched(key) {
            match self
                .pool_owners
                .and_then(|owners| owners.get(key.tx_hash()))
            {
                Some(owner) => materialize_pool_cell(owner, point, key.index(), payload_limit)?,
                None => None,
            }
        } else {
            self.store
                .resolve_pool_cell(point, payload_limit, premises)?
        };
        if let Some(cell) = pool_cell {
            return Ok(Some((cell, true)));
        }
        if let Some(cell) = cached {
            // A lazy chain cell already has metadata from this immutable
            // snapshot; the original pool lookup above already validated its premise.
            return Ok(Some((cell.clone(), false)));
        }
        // ChainStore allocates the output and block hash independently;
        // only the caller's outpoint may retain a larger backing buffer.
        let Some(mut cell) = self.snapshot.get_cell(point) else {
            return Ok(None);
        };
        cell.out_point = compact_packed(&cell.out_point);
        Ok(Some((cell, false)))
    }

    fn load_chain_cell_data(
        &self,
        point: &OutPoint,
        cell: &mut CellMeta,
        data_bytes: usize,
    ) -> Result<(), Error> {
        // Metadata already came from this immutable snapshot; only its
        // data and stored hash remain to load after the precharge.
        if let Some((data, data_hash)) = self.snapshot.get_cell_data(point) {
            if data.len() > data_bytes {
                return Err(Error::Full(
                    "cell data exceeds materialization metadata".into(),
                ));
            }
            // The shared store cache can retain slices of larger buffers.
            cell.mem_cell_data = Some(Bytes::copy_from_slice(&data));
            cell.mem_cell_data_hash = Some(compact_packed(&data_hash));
        }
        Ok(())
    }

    fn materialize(&self, point: &OutPoint, eager: bool) -> Result<CellStatus, Error> {
        let state = &mut *self.observed.borrow_mut();
        if let Some(error) = &state.error {
            return Err(error.clone());
        }
        let key = OutPointKey::from_out_point(point);
        let cached = state.cells.get(&key);
        if state.cells.len() >= self.max_edges && cached.is_none() {
            return Err(Error::Full("resolved dependency count".into()));
        }
        if let Some((Some(cell), _)) = cached
            && (!eager || cell.mem_cell_data.is_some())
        {
            return Ok(CellStatus::live_cell(cell.clone()));
        }
        // Canonical resolution shares compact allocations across input, dep
        // and dep-group occurrences; retaining its result must not copy each
        // occurrence again.
        let old_bytes = cached.map_or(0, |(_, bytes)| *bytes);
        let cached_meta = cached.and_then(|(cell, _)| cell.clone());
        let remaining = self
            .max_bytes
            .checked_sub(state.bytes)
            .and_then(|bytes| bytes.checked_add(old_bytes))
            .ok_or(Error::Full("active cell bytes".into()))?;
        let payload_limit =
            remaining.saturating_sub(CELL_METADATA_BYTES) / MATERIALIZATION_COPY_FACTOR;
        let Some((mut cell, pool)) = self.fetch_cell_meta(
            key,
            point,
            cached_meta.as_ref(),
            payload_limit,
            &mut state.premises,
        )?
        else {
            return Ok(CellStatus::Unknown);
        };
        let data_bytes = if eager || cell.mem_cell_data.is_some() {
            usize::try_from(cell.data_bytes).map_err(|_| Error::Full("cell data size".into()))?
        } else {
            0
        };
        let bytes = cell_charge_bytes(cell.cell_output.total_size(), data_bytes)?;
        let next = state
            .bytes
            .checked_sub(old_bytes)
            .and_then(|sum| sum.checked_add(old_bytes.max(bytes)))
            .ok_or(Error::Full("active cell arithmetic".into()))?;
        if next > self.max_bytes {
            return Err(Error::Full("active resolved cell bytes".into()));
        }
        // Precharge the eager group load from canonical metadata before asking
        // the database for its bytes. Pool cells were already copied in-budget.
        state.bytes = next;
        if pool {
            // Store supplied data, exact length metadata and detached backing.
            state.pool.insert(cell.out_point.clone());
        } else if eager {
            self.load_chain_cell_data(point, &mut cell, data_bytes)?;
        }
        state
            .cells
            .insert(key, (Some(cell.clone()), bytes.max(old_bytes)));
        Ok(CellStatus::live_cell(cell))
    }

    fn error(&self) -> Option<Error> {
        self.observed.borrow().error.clone()
    }
}

impl CellProvider for Provider<'_> {
    fn cell(&self, point: &OutPoint, eager_load: bool) -> CellStatus {
        match self.materialize(point, eager_load) {
            Ok(status) => status,
            Err(error) => {
                self.observed.borrow_mut().error.get_or_insert(error);
                CellStatus::Unknown
            }
        }
    }
}

fn missing(tx: &TransactionView, provider: &Provider<'_>) -> Result<BTreeSet<OutPoint>, Reject> {
    fn inspect(
        status: CellStatus,
        point: OutPoint,
        keys: &mut BTreeSet<OutPoint>,
    ) -> Result<Option<CellMeta>, Reject> {
        match status {
            CellStatus::Unknown => {
                keys.insert(compact_packed(&point));
                Ok(None)
            }
            CellStatus::Dead => Err(Reject::Resolve(OutPointError::Dead(point))),
            CellStatus::Live(cell) => Ok(Some(cell)),
        }
    }
    let mut keys = BTreeSet::new();
    for point in tx.input_pts_iter() {
        inspect(provider.cell(&point, false), point, &mut keys)?;
    }
    let mut edges = tx
        .inputs()
        .len()
        .checked_add(tx.header_deps().len())
        .ok_or_else(|| Reject::Full("dependency arithmetic".into()))?;
    for dep in tx.cell_deps_iter() {
        if let Some(cached) = SYSTEM_CELL.get().and_then(|system| system.get(&dep)) {
            let count = match cached {
                ResolvedDep::Cell(_) => 1,
                ResolvedDep::Group(_, cells) => cells
                    .len()
                    .checked_add(1)
                    .ok_or_else(|| Reject::Full("system dependency arithmetic".into()))?,
            };
            edges = edges
                .checked_add(count)
                .filter(|count| *count <= provider.max_edges)
                .ok_or_else(|| Reject::Full("dependency count".into()))?;
            continue;
        }
        edges = edges
            .checked_add(1)
            .filter(|count| *count <= provider.max_edges)
            .ok_or_else(|| Reject::Full("dependency count".into()))?;
        let point = dep.out_point();
        let group = dep.dep_type() == DepType::DepGroup.into();
        let Some(cell) = inspect(provider.cell(&point, group), point.clone(), &mut keys)? else {
            continue;
        };
        if !group {
            continue;
        }
        let data = cell
            .mem_cell_data
            .as_ref()
            .ok_or_else(|| Reject::Resolve(OutPointError::InvalidDepGroup(point.clone())))?;
        let members = parse_dep_group_data(data)
            .map_err(|_| Reject::Resolve(OutPointError::InvalidDepGroup(point)))?;
        edges = edges
            .checked_add(members.len())
            .filter(|count| *count <= provider.max_edges)
            .ok_or_else(|| Reject::Full("expanded dependency count".into()))?;
        for member in members {
            inspect(provider.cell(&member, false), member, &mut keys)?;
        }
    }
    for hash in tx.header_deps_iter() {
        provider
            .snapshot
            .check_valid(&hash)
            .map_err(Reject::Resolve)?;
    }
    Ok(keys)
}

#[cfg(test)]
#[path = "../../tests/authority/resolution.rs"]
mod tests;
