//! Canonical resolution with bounded materialization and complete original reads.
//! Provider failures take precedence over the CellStatus::Unknown used to carry
//! them through the canonical CellProvider interface.

use super::super::{
    budget::compute_unresolved_amount,
    model::{Entry, Error, OutPointKey, Premises, Resolved},
    residency::materialize_pool_cell,
    store::{ResolutionObservation, Store},
    waiting::pending_producer,
};
use super::Resolution;
use crate::{
    error::Reject,
    util::{FastHashMap, compact_packed},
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
fn prefetch_points(tx: &TransactionView, max_edges: usize) -> Vec<OutPointKey> {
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

/// Opaque single-lock resolution observation pairing its sorted `points` with
/// the matching `ResolutionObservation` and `Premises` so callers cannot mix
/// mismatched point slices or observations.
pub(in crate::authority) struct PrefetchedResolution {
    points: Vec<OutPointKey>,
    obs: ResolutionObservation,
    premises: Premises,
}

/// Completed resolution paired with the single-lock observation header.
pub(in crate::authority) struct ResolvedObservation {
    pub(in crate::authority) view: u64,
    pub(in crate::authority) snapshot: Arc<Snapshot>,
    pub(in crate::authority) before: Option<Arc<Entry>>,
    pub(in crate::authority) resolution: Resolution,
}

impl PrefetchedResolution {
    pub(in crate::authority) fn observe(
        store: &Store,
        own_hash: Option<&ckb_types::packed::Byte32>,
        transaction: &TransactionView,
        expected_view: Option<u64>,
    ) -> Result<Self, Error> {
        let points = prefetch_points(transaction, store.budget.limits.per_job.edges);
        let mut premises = Premises::default();
        let obs = store.observe_resolution(own_hash, &points, &mut premises)?;
        if expected_view.is_some_and(|v| obs.view != v) {
            return Err(Error::Stale);
        }
        Ok(Self {
            points,
            obs,
            premises,
        })
    }

    pub(in crate::authority) fn snapshot(&self) -> &Arc<Snapshot> {
        &self.obs.snapshot
    }

    pub(in crate::authority) fn before(&self) -> Option<&Arc<Entry>> {
        self.obs.before.as_ref()
    }

    pub(in crate::authority) fn into_header(self) -> (u64, Arc<Snapshot>, Option<Arc<Entry>>) {
        (self.obs.view, self.obs.snapshot, self.obs.before)
    }

    pub(in crate::authority) fn resolve(
        self,
        store: &Store,
        entry: &Entry,
        config: &TxPoolConfig,
    ) -> Result<ResolvedObservation, Error> {
        let Self {
            points,
            obs,
            premises,
        } = self;
        let resolution = resolve_prefetched(store, entry, config, &obs, premises, &points)?;
        Ok(ResolvedObservation {
            view: obs.view,
            snapshot: obs.snapshot,
            before: obs.before,
            resolution,
        })
    }
}

/// Resolve an entry off-lock, optionally asserting that its chain view still
/// matches `expected_view`, returning the observed `Snapshot` and `Resolution`.
pub(in crate::authority) fn resolve(
    store: &Store,
    entry: &Entry,
    config: &TxPoolConfig,
    expected_view: Option<u64>,
) -> Result<(Arc<Snapshot>, Resolution), Error> {
    let prefetched = PrefetchedResolution::observe(store, None, &entry.transaction, expected_view)?;
    let observed = prefetched.resolve(store, entry, config)?;
    Ok((observed.snapshot, observed.resolution))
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
                for &key in &keys {
                    let tx_hash = ckb_types::packed::Byte32::new(*key.tx_hash());
                    if !pending_producer(
                        store.get(&tx_hash, &mut observed.premises)?.as_deref(),
                        key,
                    ) {
                        return Ok(Resolution::Rejected(
                            Reject::Resolve(OutPointError::Unknown(key.to_out_point())),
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

fn resolve_prefetched(
    store: &Store,
    entry: &Entry,
    config: &TxPoolConfig,
    obs: &ResolutionObservation,
    premises: Premises,
    prefetched_points: &[OutPointKey],
) -> Result<Resolution, Error> {
    #[cfg(test)]
    store.record_resolve_prefetched();
    store.budget.limits.fits_per_job(entry)?;
    let provider = Provider::with_prefetched(
        store,
        &obs.snapshot,
        premises,
        Some(Prefetched {
            points: prefetched_points,
            pool_owners: &obs.pool_owners,
        }),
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
            let resolved = Resolved::try_new(
                transaction,
                fee,
                obs.view,
                observed.premises,
                observed.pool,
                #[cfg(test)]
                Some(store.track_live_resolved()),
            )?;
            store.budget.limits.amount_fits_per_job(resolved.charge())?;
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
    cells: FastHashMap<OutPointKey, (Option<CellMeta>, usize)>,
    pool: BTreeSet<OutPointKey>,
    bytes: usize,
    error: Option<Error>,
}

impl Observed {
    fn charge_bytes(
        &mut self,
        old_bytes: usize,
        new_bytes: usize,
        max_bytes: usize,
    ) -> Result<usize, Error> {
        let charged = old_bytes.max(new_bytes);
        let next = self
            .bytes
            .checked_sub(old_bytes)
            .and_then(|sum| sum.checked_add(charged))
            .ok_or(Error::Full("active cell arithmetic".into()))?;
        if next > max_bytes {
            return Err(Error::Full("active resolved cell bytes".into()));
        }
        self.bytes = next;
        Ok(charged)
    }
}

#[derive(Clone, Copy)]
struct Prefetched<'a> {
    points: &'a [OutPointKey],
    pool_owners: &'a FastHashMap<[u8; 32], Arc<Entry>>,
}

struct Provider<'a> {
    store: &'a Store,
    snapshot: &'a Snapshot,
    prefetched: Option<Prefetched<'a>>,
    observed: RefCell<Observed>,
    max_bytes: usize,
    max_edges: usize,
}

impl<'a> Provider<'a> {
    fn with_prefetched(
        store: &'a Store,
        snapshot: &'a Snapshot,
        premises: Premises,
        prefetched: Option<Prefetched<'a>>,
    ) -> Self {
        Self {
            store,
            snapshot,
            prefetched,
            observed: RefCell::new(Observed {
                premises,
                ..Observed::default()
            }),
            max_bytes: store.budget.limits.per_job.bytes,
            max_edges: store.budget.limits.per_job.edges,
        }
    }

    /// Return `Some(owner)` when `key` was covered by the initial single-lock
    /// prefetch, or `None` when the caller must query `self.store` live.
    fn prefetched_owner(&self, key: OutPointKey) -> Option<Option<&'a Arc<Entry>>> {
        let prefetched = self.prefetched?;
        prefetched
            .points
            .binary_search(&key)
            .ok()
            .map(|_| prefetched.pool_owners.get(key.tx_hash()))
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
        let in_pool = match self.prefetched_owner(key) {
            Some(owner) => owner.is_some_and(|owner| owner_has_output(owner)),
            None => self
                .store
                .observe_point_premises(key, &mut state.premises)?
                .as_deref()
                .is_some_and(owner_has_output),
        };
        let bytes = cell_charge_bytes(cell.cell_output.total_size(), 0)?;
        state.charge_bytes(0, bytes, self.max_bytes)?;
        if in_pool {
            state.pool.insert(key);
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
    ) -> Result<(Result<BTreeSet<OutPointKey>, Reject>, Observed), Error> {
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
        let pool_cell = match self.prefetched_owner(key) {
            Some(Some(owner)) => materialize_pool_cell(owner, point, key.index(), payload_limit)?,
            Some(None) => None,
            None => self
                .store
                .resolve_pool_cell(point, payload_limit, premises)?,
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
        // Precharge the eager group load from canonical metadata before asking
        // the database for its bytes. Pool cells were already copied in-budget.
        let charged = state.charge_bytes(old_bytes, bytes, self.max_bytes)?;
        if pool {
            // Store supplied data, exact length metadata and detached backing.
            state.pool.insert(key);
        } else if eager {
            self.load_chain_cell_data(point, &mut cell, data_bytes)?;
        }
        state.cells.insert(key, (Some(cell.clone()), charged));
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

fn missing(tx: &TransactionView, provider: &Provider<'_>) -> Result<BTreeSet<OutPointKey>, Reject> {
    fn inspect(
        status: CellStatus,
        point: OutPoint,
        keys: &mut BTreeSet<OutPointKey>,
    ) -> Result<Option<CellMeta>, Reject> {
        match status {
            CellStatus::Unknown => {
                keys.insert(OutPointKey::from_out_point(&point));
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
    let add_edges = |edges: &mut usize, count: usize, reason: &'static str| -> Result<(), Reject> {
        *edges = edges
            .checked_add(count)
            .filter(|&total| total <= provider.max_edges)
            .ok_or_else(|| Reject::Full(reason.into()))?;
        Ok(())
    };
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
            add_edges(&mut edges, count, "dependency count")?;
            continue;
        }
        add_edges(&mut edges, 1, "dependency count")?;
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
        add_edges(&mut edges, members.len(), "expanded dependency count")?;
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
