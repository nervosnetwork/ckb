//! Cell-related data structures.
//!
//! This module defines core types for cells in CKB, including cell metadata,
//! cell status, and cell provider traits for accessing cell data.
use crate::{
    bytes::Bytes,
    core::error::OutPointError,
    core::{BlockView, Capacity, DepType, TransactionInfo, TransactionView},
    packed::{
        Byte32, CellDep, CellOutput, CellOutputVec, OutPoint, OutPointVec, OutPointVecReader,
    },
    prelude::*,
};
use ckb_error::Error;
use ckb_occupied_capacity::Result as CapacityResult;
use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::fmt;
use std::hash::{BuildHasher, Hash, Hasher};
use std::sync::{Arc, OnceLock};

/// Resolved cell dependency.
#[derive(Debug)]
pub enum ResolvedDep {
    /// A single cell dependency.
    Cell(CellMeta),
    /// A group of cell dependencies encoded in the cell data.
    Group(CellMeta, Vec<CellMeta>),
}

/// type alias system cells map
pub type SystemCellMap = HashMap<CellDep, ResolvedDep>;
/// system cell memory map cache
pub static SYSTEM_CELL: OnceLock<SystemCellMap> = OnceLock::new();

const MAX_DEP_EXPANSION_LIMIT: usize = 2048;

/// Cell metadata with additional information beyond the basic cell output.
#[derive(Clone, Eq, PartialEq, Default)]
pub struct CellMeta {
    /// The cell output data structure.
    pub cell_output: CellOutput,
    /// The outpoint referencing this cell.
    pub out_point: OutPoint,
    /// Transaction information where this cell was created.
    pub transaction_info: Option<TransactionInfo>,
    /// Size of the cell data in bytes.
    pub data_bytes: u64,
    /// In memory cell data
    /// A live cell either exists in memory or DB
    /// must check DB if this field is None
    pub mem_cell_data: Option<Bytes>,
    /// memory cell data hash
    /// A live cell either exists in memory or DB
    /// must check DB if this field is None
    pub mem_cell_data_hash: Option<Byte32>,
}

/// Builder for `CellMeta`.
#[derive(Default)]
pub struct CellMetaBuilder {
    cell_output: CellOutput,
    out_point: OutPoint,
    transaction_info: Option<TransactionInfo>,
    data_bytes: u64,
    mem_cell_data: Option<Bytes>,
    mem_cell_data_hash: Option<Byte32>,
}

impl CellMetaBuilder {
    /// Creates a builder from an existing `CellMeta`.
    pub fn from_cell_meta(cell_meta: CellMeta) -> Self {
        let CellMeta {
            cell_output,
            out_point,
            transaction_info,
            data_bytes,
            mem_cell_data,
            mem_cell_data_hash,
        } = cell_meta;
        Self {
            cell_output,
            out_point,
            transaction_info,
            data_bytes,
            mem_cell_data,
            mem_cell_data_hash,
        }
    }

    /// Creates a builder from a cell output and its data.
    pub fn from_cell_output(cell_output: CellOutput, data: Bytes) -> Self {
        CellMetaBuilder {
            cell_output,
            data_bytes: data.len().try_into().expect("u32"),
            mem_cell_data_hash: Some(CellOutput::calc_data_hash(&data)),
            mem_cell_data: Some(data),
            ..Default::default()
        }
    }

    /// Sets the outpoint.
    pub fn out_point(mut self, out_point: OutPoint) -> Self {
        self.out_point = out_point;
        self
    }

    /// Sets the transaction information.
    pub fn transaction_info(mut self, transaction_info: TransactionInfo) -> Self {
        self.transaction_info = Some(transaction_info);
        self
    }

    /// Builds the `CellMeta`.
    pub fn build(self) -> CellMeta {
        let Self {
            cell_output,
            out_point,
            transaction_info,
            data_bytes,
            mem_cell_data,
            mem_cell_data_hash,
        } = self;
        CellMeta {
            cell_output,
            out_point,
            transaction_info,
            data_bytes,
            mem_cell_data,
            mem_cell_data_hash,
        }
    }
}

impl fmt::Debug for CellMeta {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("CellMeta")
            .field("cell_output", &self.cell_output)
            .field("out_point", &self.out_point)
            .field("transaction_info", &self.transaction_info)
            .field("data_bytes", &self.data_bytes)
            .finish()
    }
}

impl CellMeta {
    /// Returns true if this cell was created in a cellbase transaction.
    pub fn is_cellbase(&self) -> bool {
        self.transaction_info
            .as_ref()
            .map(TransactionInfo::is_cellbase)
            .unwrap_or(false)
    }

    /// Returns the capacity of this cell.
    pub fn capacity(&self) -> Capacity {
        self.cell_output.capacity().into()
    }

    /// Returns the occupied capacity required to store this cell.
    pub fn occupied_capacity(&self) -> CapacityResult<Capacity> {
        self.cell_output
            .occupied_capacity(Capacity::bytes(self.data_bytes as usize)?)
    }

    /// Returns true if the cell's capacity is less than its occupied capacity.
    pub fn is_lack_of_capacity(&self) -> CapacityResult<bool> {
        self.cell_output
            .is_lack_of_capacity(Capacity::bytes(self.data_bytes as usize)?)
    }
}

/// Cell status in the chain.
#[derive(PartialEq, Debug, Eq, Clone)]
pub enum CellStatus {
    /// Cell exists and has not been spent.
    Live(CellMeta),
    /// Cell exists and has been spent.
    Dead,
    /// Cell is out of index.
    Unknown,
}

impl CellStatus {
    /// Creates a live cell status.
    pub fn live_cell(cell_meta: CellMeta) -> CellStatus {
        CellStatus::Live(cell_meta)
    }

    /// Returns true if the cell is live.
    pub fn is_live(&self) -> bool {
        matches!(*self, CellStatus::Live(_))
    }

    /// Returns true if the cell is dead (spent).
    pub fn is_dead(&self) -> bool {
        self == &CellStatus::Dead
    }

    /// Returns true if the status is a Unknown value.
    pub fn is_unknown(&self) -> bool {
        self == &CellStatus::Unknown
    }
}

/// Transaction with resolved input cells.
#[derive(Debug, Clone, Eq)]
pub struct ResolvedTransaction {
    /// The transaction view.
    pub transaction: TransactionView,
    /// Resolved cell dependencies.
    pub resolved_cell_deps: Vec<CellMeta>,
    /// Resolved input cells.
    pub resolved_inputs: Vec<CellMeta>,
    /// Resolved dependency group cells.
    pub resolved_dep_groups: Vec<CellMeta>,
}

impl Hash for ResolvedTransaction {
    fn hash<H: Hasher>(&self, state: &mut H) {
        Hash::hash(&self.transaction, state);
    }
}

impl PartialEq for ResolvedTransaction {
    fn eq(&self, other: &ResolvedTransaction) -> bool {
        self.transaction == other.transaction
    }
}

impl ResolvedTransaction {
    /// Construct `ResolvedTransaction` from `TransactionView` without actually performing resolve
    pub fn dummy_resolve(tx: TransactionView) -> Self {
        // skip resolve input of cellbase
        // keep consistent with resolve_transaction
        let resolved_inputs = if !tx.is_cellbase() {
            tx.inputs()
                .into_iter()
                .map(|i| {
                    CellMetaBuilder::default()
                        .out_point(i.previous_output())
                        .build()
                })
                .collect()
        } else {
            vec![]
        };
        ResolvedTransaction {
            resolved_inputs,
            resolved_cell_deps: tx
                .cell_deps()
                .into_iter()
                .filter_map(|dep| {
                    if dep.dep_type() == DepType::Code.into() {
                        Some(
                            CellMetaBuilder::default()
                                .out_point(dep.out_point())
                                .build(),
                        )
                    } else {
                        None
                    }
                })
                .collect(),
            resolved_dep_groups: tx
                .cell_deps()
                .into_iter()
                .filter_map(|dep| {
                    if dep.dep_type() == DepType::DepGroup.into() {
                        Some(
                            CellMetaBuilder::default()
                                .out_point(dep.out_point())
                                .build(),
                        )
                    } else {
                        None
                    }
                })
                .collect(),
            transaction: tx,
        }
    }

    /// Returns true if this is a cellbase transaction (has no inputs).
    // cellbase will be resolved with empty input cells, we can use low cost check here:
    pub fn is_cellbase(&self) -> bool {
        self.resolved_inputs.is_empty()
    }

    /// Returns the total capacity of all inputs.
    pub fn inputs_capacity(&self) -> CapacityResult<Capacity> {
        self.resolved_inputs
            .iter()
            .map(CellMeta::capacity)
            .try_fold(Capacity::zero(), Capacity::safe_add)
    }

    /// Returns the total capacity of all outputs.
    pub fn outputs_capacity(&self) -> CapacityResult<Capacity> {
        self.transaction.outputs_capacity()
    }

    /// Returns an iterator over all dependency outpoints after expanding all cell groups.
    pub fn related_dep_out_points(&self) -> impl Iterator<Item = &OutPoint> {
        self.resolved_cell_deps
            .iter()
            .map(|d| &d.out_point)
            .chain(self.resolved_dep_groups.iter().map(|d| &d.out_point))
    }

    /// Check if all inputs and deps are still valid
    pub fn check<CC: CellChecker, HC: HeaderChecker, S: BuildHasher>(
        &self,
        seen_inputs: &mut HashSet<OutPoint, S>,
        cell_checker: &CC,
        header_checker: &HC,
    ) -> Result<(), OutPointError> {
        let mut checked_cells: HashSet<OutPoint> = HashSet::new();
        let mut check_cell = |out_point: &OutPoint| -> Result<(), OutPointError> {
            if seen_inputs.contains(out_point) {
                return Err(OutPointError::Dead(out_point.clone()));
            }

            if checked_cells.contains(out_point) {
                return Ok(());
            }

            match cell_checker.is_live(out_point) {
                Some(true) => {
                    checked_cells.insert(out_point.clone());
                    Ok(())
                }
                Some(false) => Err(OutPointError::Dead(out_point.clone())),
                None => Err(OutPointError::Unknown(out_point.clone())),
            }
        };

        // // check input
        for cell_meta in &self.resolved_inputs {
            check_cell(&cell_meta.out_point)?;
        }

        let mut resolved_system_deps: HashSet<&OutPoint> = HashSet::new();
        if let Some(system_cell) = SYSTEM_CELL.get() {
            for cell_meta in &self.resolved_dep_groups {
                let cell_dep = CellDep::new_builder()
                    .out_point(cell_meta.out_point.clone())
                    .dep_type(DepType::DepGroup)
                    .build();

                let dep_group = system_cell.get(&cell_dep);
                if let Some(ResolvedDep::Group(_, cell_deps)) = dep_group {
                    resolved_system_deps.extend(cell_deps.iter().map(|dep| &dep.out_point));
                } else {
                    check_cell(&cell_meta.out_point)?;
                }
            }

            for cell_meta in &self.resolved_cell_deps {
                let cell_dep = CellDep::new_builder()
                    .out_point(cell_meta.out_point.clone())
                    .dep_type(DepType::Code)
                    .build();

                if system_cell.get(&cell_dep).is_none()
                    && !resolved_system_deps.contains(&cell_meta.out_point)
                {
                    check_cell(&cell_meta.out_point)?;
                }
            }
        } else {
            for cell_meta in self
                .resolved_cell_deps
                .iter()
                .chain(self.resolved_dep_groups.iter())
            {
                check_cell(&cell_meta.out_point)?;
            }
        }

        for block_hash in self.transaction.header_deps_iter() {
            header_checker.check_valid(&block_hash)?
        }

        seen_inputs.extend(self.resolved_inputs.iter().map(|i| &i.out_point).cloned());

        Ok(())
    }
}

/// Trait for check cell status
pub trait CellChecker {
    /// Returns true if the cell is live corresponding to specified out_point.
    fn is_live(&self, out_point: &OutPoint) -> Option<bool>;
}

/// Overlay cell checker wrapper
pub struct OverlayCellChecker<'a, A, B> {
    overlay: &'a A,
    cell_checker: &'a B,
}

impl<'a, A, B> OverlayCellChecker<'a, A, B>
where
    A: CellChecker,
    B: CellChecker,
{
    /// Construct new OverlayCellChecker
    pub fn new(overlay: &'a A, cell_checker: &'a B) -> Self {
        Self {
            overlay,
            cell_checker,
        }
    }
}

impl<'a, A, B> CellChecker for OverlayCellChecker<'a, A, B>
where
    A: CellChecker,
    B: CellChecker,
{
    fn is_live(&self, out_point: &OutPoint) -> Option<bool> {
        self.overlay
            .is_live(out_point)
            .or_else(|| self.cell_checker.is_live(out_point))
    }
}

/// Trait for providing access to cells.
pub trait CellProvider {
    /// Returns the cell status for the given outpoint.
    ///
    /// If `eager_load` is true, cell data should be loaded immediately.
    fn cell(&self, out_point: &OutPoint, eager_load: bool) -> CellStatus;
}

/// Cell provider that overlays one provider on top of another.
///
/// Checks the overlay provider first, and falls back to the base provider.
pub struct OverlayCellProvider<'a, A, B> {
    overlay: &'a A,
    cell_provider: &'a B,
}

impl<'a, A, B> OverlayCellProvider<'a, A, B>
where
    A: CellProvider,
    B: CellProvider,
{
    /// Creates a new overlay cell provider.
    pub fn new(overlay: &'a A, cell_provider: &'a B) -> Self {
        Self {
            overlay,
            cell_provider,
        }
    }
}

impl<'a, A, B> CellProvider for OverlayCellProvider<'a, A, B>
where
    A: CellProvider,
    B: CellProvider,
{
    fn cell(&self, out_point: &OutPoint, eager_load: bool) -> CellStatus {
        match self.overlay.cell(out_point, eager_load) {
            CellStatus::Live(cell_meta) => CellStatus::Live(cell_meta),
            CellStatus::Dead => CellStatus::Dead,
            CellStatus::Unknown => self.cell_provider.cell(out_point, eager_load),
        }
    }
}

/// Cell provider for cells within a block.
///
/// Provides cells from transactions within a single block.
pub struct BlockCellProvider<'a> {
    output_indices: HashMap<&'a [u8], usize>,
    block: &'a BlockView,
}

// Transactions are expected to be sorted within a block,
// Transactions have to appear after any transactions upon which they depend
impl<'a> BlockCellProvider<'a> {
    /// Creates a new block cell provider from the given block.
    pub fn new(block: &'a BlockView) -> Result<Self, Error> {
        let count = block.transactions_iter().len();
        let output_indices: HashMap<_, _> = block
            .tx_hashes()
            .iter()
            .take(count)
            .enumerate()
            .map(|(index, hash)| (hash.as_slice(), index))
            .collect();

        for (index, tx) in block
            .data()
            .as_reader()
            .transactions()
            .iter()
            .take(count)
            .enumerate()
        {
            let raw = tx.raw();
            let deps = raw.cell_deps();
            let inputs = raw.inputs();
            for point in deps
                .iter()
                .map(|dep| dep.out_point())
                .chain(inputs.iter().map(|input| input.previous_output()))
            {
                if let Some(producer) = output_indices.get(point.tx_hash().as_slice())
                    && *producer >= index
                {
                    return Err(OutPointError::OutOfOrder(point.to_entity()).into());
                }
            }
        }

        Ok(Self {
            output_indices,
            block,
        })
    }
}

impl<'a> CellProvider for BlockCellProvider<'a> {
    fn cell(&self, out_point: &OutPoint, _eager_load: bool) -> CellStatus {
        self.output_indices
            .get(out_point.as_reader().tx_hash().as_slice())
            .and_then(|i| {
                let transaction = self.block.transaction(*i).should_be_ok();
                let j: usize = out_point.index().into();
                transaction.output_with_data(j).map(|(output, data)| {
                    let data_hash = CellOutput::calc_data_hash(&data);
                    let header = self.block.header();
                    CellStatus::live_cell(CellMeta {
                        cell_output: output,
                        out_point: out_point.clone(),
                        transaction_info: Some(TransactionInfo {
                            block_number: header.number(),
                            block_epoch: header.epoch(),
                            block_hash: self.block.hash(),
                            index: *i,
                        }),
                        data_bytes: data.len() as u64,
                        mem_cell_data: Some(data),
                        mem_cell_data_hash: Some(data_hash), // make sure load_cell_data_hash works within block
                    })
                })
            })
            .unwrap_or(CellStatus::Unknown)
    }
}

/// Cell checker for txs chain
#[derive(Default)]
pub struct TransactionsChecker {
    inner: HashMap<Byte32, CellOutputVec>,
}

impl TransactionsChecker {
    /// Construct new TransactionsChecker
    pub fn new<'a>(txs: impl Iterator<Item = &'a TransactionView>) -> Self {
        let inner = txs.map(|tx| (tx.hash(), tx.outputs())).collect();
        Self { inner }
    }

    /// append new transaction
    pub fn insert(&mut self, tx: &TransactionView) {
        self.inner.insert(tx.hash(), tx.outputs());
    }
}

impl CellChecker for TransactionsChecker {
    fn is_live(&self, out_point: &OutPoint) -> Option<bool> {
        self.inner
            .get(&out_point.tx_hash())
            .and_then(|outputs| outputs.get(out_point.index().into()).map(|_| true))
    }
}

/// Cell provider for a collection of transactions.
#[derive(Default)]
pub struct TransactionsProvider<'a> {
    transactions: HashMap<Byte32, &'a TransactionView>,
}

impl<'a> TransactionsProvider<'a> {
    /// Creates a new transactions provider from an iterator of transactions.
    pub fn new(transactions: impl Iterator<Item = &'a TransactionView>) -> Self {
        let transactions = transactions.map(|tx| (tx.hash(), tx)).collect();
        Self { transactions }
    }

    /// Inserts a transaction into the provider.
    pub fn insert(&mut self, transaction: &'a TransactionView) {
        self.transactions.insert(transaction.hash(), transaction);
    }
}

impl<'a> CellProvider for TransactionsProvider<'a> {
    fn cell(&self, out_point: &OutPoint, _eager_load: bool) -> CellStatus {
        match self.transactions.get(&out_point.tx_hash()) {
            Some(tx) => tx
                .outputs()
                .get(out_point.index().into())
                .map(|cell| {
                    let data = tx
                        .outputs_data()
                        .get(out_point.index().into())
                        .expect("output data")
                        .raw_data();
                    let cell_meta = CellMetaBuilder::from_cell_output(cell, data)
                        .out_point(out_point.to_owned())
                        .build();
                    CellStatus::live_cell(cell_meta)
                })
                .unwrap_or(CellStatus::Unknown),
            None => CellStatus::Unknown,
        }
    }
}

/// Trait for checking if headers are in the main chain.
pub trait HeaderChecker {
    /// Check if header in main chain
    fn check_valid(&self, block_hash: &Byte32) -> Result<(), OutPointError>;
}

/// Gather all cell dep out points and resolved dep group out points
pub fn get_related_dep_out_points<F: Fn(&OutPoint) -> Option<Bytes>>(
    tx: &TransactionView,
    get_cell_data: F,
) -> Result<Vec<OutPoint>, String> {
    tx.cell_deps_iter().try_fold(
        Vec::with_capacity(tx.cell_deps().len()),
        |mut out_points, dep| {
            let out_point = dep.out_point();
            if dep.dep_type() == DepType::DepGroup.into() {
                let data = get_cell_data(&out_point)
                    .ok_or_else(|| String::from("Can not get cell data"))?;
                let sub_out_points =
                    parse_dep_group_data(&data).map_err(|err| format!("Invalid data: {err}"))?;
                out_points.extend(sub_out_points);
            }
            out_points.push(out_point);
            Ok(out_points)
        },
    )
}

/// Parse the canonical dep-group payload: a valid, nonempty `OutPointVec`.
/// Resolution and pool missing-dependency discovery share this validity rule.
pub fn parse_dep_group_data(slice: &[u8]) -> Result<OutPointVec, String> {
    if slice.is_empty() {
        return Err("data is empty".to_owned());
    }
    let points = OutPointVec::from_slice(slice).map_err(|error| error.to_string())?;
    if points.is_empty() {
        return Err("dep group is empty".to_owned());
    }
    Ok(points)
}

fn parse_dep_group_bytes(data: &Bytes) -> Result<OutPointVec, String> {
    if data.is_empty() {
        return Err("data is empty".to_owned());
    }
    let reader = OutPointVecReader::from_slice(data).map_err(|error| error.to_string())?;
    if reader.is_empty() {
        return Err("dep group is empty".to_owned());
    }
    Ok(OutPointVec::new_unchecked(data.clone()))
}

fn resolve_dep_group<F: FnMut(&OutPoint, bool) -> Result<CellMeta, OutPointError>>(
    out_point: &OutPoint,
    mut cell_resolver: F,
    eager_load: bool,
) -> Result<(CellMeta, Vec<CellMeta>), OutPointError> {
    let dep_group_cell = cell_resolver(out_point, true)?;
    let data = dep_group_cell
        .mem_cell_data
        .as_ref()
        .expect("Load cell meta must with data");

    let sub_out_points = parse_dep_group_data(data)
        .map_err(|_| OutPointError::InvalidDepGroup(out_point.clone()))?;
    let mut resolved_deps = Vec::with_capacity(sub_out_points.len());
    for sub_out_point in sub_out_points.into_iter() {
        resolved_deps.push(cell_resolver(&sub_out_point, eager_load)?);
    }
    Ok((dep_group_cell, resolved_deps))
}

fn load_cell<CP: CellProvider>(
    cell_provider: &CP,
    out_point: &OutPoint,
    eager_load: bool,
) -> Result<CellMeta, OutPointError> {
    match cell_provider.cell(out_point, eager_load) {
        CellStatus::Dead => Err(OutPointError::Dead(out_point.clone())),
        CellStatus::Unknown => Err(OutPointError::Unknown(out_point.clone())),
        CellStatus::Live(cell_meta) => Ok(cell_meta),
    }
}

const SMALL_INPUT_INLINE_LIMIT: usize = 8;

struct CachedDepGroup {
    cell: CellMeta,
    members: OutPointVec,
}

/// Code cells and group members need only metadata. A group caches its eager
/// cell metadata alongside its validated `OutPointVec` (reusing the cell's
/// `Bytes` backing without copying) so repeated transactions in a block do not
/// re-validate the same `DepGroup` payload.
#[derive(Default)]
struct DependencyCache {
    cells: HashMap<OutPoint, CellMeta>,
    groups: HashMap<OutPoint, CachedDepGroup>,
}

/// Resolve a block in order against one stable view of the parent state.
///
/// The block overlay checks dependency order before any cell is read. Only
/// dependencies are cached across transactions. Prior spends take precedence
/// over every lookup. No lookup survives the block or crosses a fork.
pub fn resolve_block_transactions<CP: CellProvider, HC: HeaderChecker>(
    block: &BlockView,
    parent: &CP,
    header_checker: &HC,
) -> Result<Vec<Arc<ResolvedTransaction>>, Error> {
    let outputs = BlockCellProvider::new(block)?;
    let provider = OverlayCellProvider::new(&outputs, parent);
    let transactions = block.transactions_iter();
    let mut seen_inputs = HashSet::with_capacity(transactions.len());
    let mut input_indices = HashMap::new();
    let mut deps = DependencyCache::default();
    let mut resolved = Vec::with_capacity(transactions.len());
    for tx in transactions {
        // Bound reuse between transactions by the per-transaction dependency limit.
        // Drop container entries first so a legal MAX_DEP_EXPANSION_LIMIT-member
        // DepGroup keeps its hot member cache intact; replace maps to release
        // backing capacity under high-cardinality churn. Never clear mid-tx.
        if deps.cells.len() + deps.groups.len() > MAX_DEP_EXPANSION_LIMIT {
            deps.groups = HashMap::new();
            if deps.cells.len() > MAX_DEP_EXPANSION_LIMIT {
                deps.cells = HashMap::new();
            }
        }
        let tx = resolve_with_cache(
            tx,
            &mut seen_inputs,
            &provider,
            header_checker,
            &mut input_indices,
            &mut deps,
        )?;
        resolved.push(Arc::new(tx));
    }
    Ok(resolved)
}

/// Resolve a single transaction, recording its inputs only on success.
pub fn resolve_transaction<CP: CellProvider, HC: HeaderChecker, S: BuildHasher>(
    transaction: TransactionView,
    seen_inputs: &mut HashSet<OutPoint, S>,
    cell_provider: &CP,
    header_checker: &HC,
) -> Result<ResolvedTransaction, OutPointError> {
    let mut input_indices = HashMap::new();
    resolve_with_cache(
        transaction,
        seen_inputs,
        cell_provider,
        header_checker,
        &mut input_indices,
        &mut DependencyCache::default(),
    )
}

fn resolve_with_cache<CP: CellProvider, HC: HeaderChecker, S: BuildHasher>(
    transaction: TransactionView,
    seen_inputs: &mut HashSet<OutPoint, S>,
    cell_provider: &CP,
    header_checker: &HC,
    input_indices: &mut HashMap<OutPoint, usize>,
    deps: &mut DependencyCache,
) -> Result<ResolvedTransaction, OutPointError> {
    let input_count = transaction.inputs().len();
    let (mut resolved_inputs, mut resolved_cell_deps, mut resolved_dep_groups) = (
        Vec::with_capacity(input_count),
        Vec::with_capacity(transaction.cell_deps().len()),
        Vec::new(),
    );
    // Inputs are spent on success. Reuse a previous dependency if available,
    // but keep new input reads local to this transaction. Small transactions
    // track current inputs on the stack to avoid per-transaction HashMap
    // allocation; large fan-in transactions fall back to the reusable map.
    input_indices.clear();
    let is_cellbase = transaction.is_cellbase();
    let use_input_map = !is_cellbase && input_count > SMALL_INPUT_INLINE_LIMIT;
    let mut inline_inputs: [Option<OutPoint>; SMALL_INPUT_INLINE_LIMIT] = Default::default();
    let mut inline_len = 0usize;

    if !is_cellbase {
        for point in transaction.input_pts_iter() {
            if seen_inputs.contains(&point) {
                return Err(OutPointError::Dead(point));
            }
            if use_input_map {
                match input_indices.entry(point) {
                    Entry::Occupied(entry) => {
                        return Err(OutPointError::Dead(entry.key().clone()));
                    }
                    Entry::Vacant(entry) => {
                        let input = match deps.cells.remove(entry.key()) {
                            Some(cell) => cell,
                            None => load_cell(cell_provider, entry.key(), false)?,
                        };
                        entry.insert(resolved_inputs.len());
                        resolved_inputs.push(input);
                    }
                }
            } else {
                if inline_inputs[..inline_len]
                    .iter()
                    .any(|seen| seen.as_ref() == Some(&point))
                {
                    return Err(OutPointError::Dead(point));
                }
                let input = match deps.cells.remove(&point) {
                    Some(cell) => cell,
                    None => load_cell(cell_provider, &point, false)?,
                };
                inline_inputs[inline_len] = Some(point);
                inline_len += 1;
                resolved_inputs.push(input);
            }
        }
    }

    let lookup_current_input = |point: &OutPoint| -> Option<&CellMeta> {
        if use_input_map {
            input_indices.get(point).map(|&idx| &resolved_inputs[idx])
        } else {
            inline_inputs[..inline_len]
                .iter()
                .position(|seen| seen.as_ref() == Some(point))
                .map(|idx| &resolved_inputs[idx])
        }
    };

    let resolve_cell = |point: &OutPoint,
                        deps_cells: &mut HashMap<OutPoint, CellMeta>|
     -> Result<CellMeta, OutPointError> {
        if seen_inputs.contains(point) {
            return Err(OutPointError::Dead(point.clone()));
        }
        if let Some(cell) = deps_cells.get(point) {
            return Ok(cell.clone());
        }
        // A dependency can also be an input of this transaction. An input's
        // metadata cannot satisfy a dependency group read.
        if let Some(input) = lookup_current_input(point) {
            return Ok(input.clone());
        }
        let cell = load_cell(cell_provider, point, false)?;
        deps_cells.insert(point.clone(), cell.clone());
        Ok(cell)
    };

    let mut resolve_dep = |cell_dep: &CellDep,
                           remaining_dep_slots: &mut usize,
                           resolved_cell_deps: &mut Vec<CellMeta>,
                           resolved_dep_groups: &mut Vec<CellMeta>|
     -> Result<(), OutPointError> {
        if cell_dep.dep_type() == DepType::DepGroup.into() {
            let outpoint = cell_dep.out_point();
            if seen_inputs.contains(&outpoint) {
                return Err(OutPointError::Dead(outpoint));
            }
            if let Some(group) = deps.groups.get(&outpoint) {
                *remaining_dep_slots = remaining_dep_slots
                    .checked_sub(group.members.len())
                    .ok_or(OutPointError::OverMaxDepExpansionLimit)?;
                for sub_out_point in group.members.clone().into_iter() {
                    resolved_cell_deps.push(resolve_cell(&sub_out_point, &mut deps.cells)?);
                }
                resolved_dep_groups.push(group.cell.clone());
            } else {
                let dep_group = load_cell(cell_provider, &outpoint, true)?;
                let data = dep_group
                    .mem_cell_data
                    .as_ref()
                    .expect("Load cell meta must with data");
                let members = parse_dep_group_bytes(data)
                    .map_err(|_| OutPointError::InvalidDepGroup(outpoint.clone()))?;
                *remaining_dep_slots = remaining_dep_slots
                    .checked_sub(members.len())
                    .ok_or(OutPointError::OverMaxDepExpansionLimit)?;
                for sub_out_point in members.clone().into_iter() {
                    resolved_cell_deps.push(resolve_cell(&sub_out_point, &mut deps.cells)?);
                }
                deps.groups.insert(
                    outpoint,
                    CachedDepGroup {
                        cell: dep_group.clone(),
                        members,
                    },
                );
                resolved_dep_groups.push(dep_group);
            }
        } else {
            *remaining_dep_slots = remaining_dep_slots
                .checked_sub(1)
                .ok_or(OutPointError::OverMaxDepExpansionLimit)?;
            resolved_cell_deps.push(resolve_cell(&cell_dep.out_point(), &mut deps.cells)?);
        }
        Ok(())
    };

    resolve_transaction_deps_with_system_cell_cache(
        &transaction,
        &mut resolve_dep,
        &mut resolved_cell_deps,
        &mut resolved_dep_groups,
    )?;

    for block_hash in transaction.header_deps_iter() {
        header_checker.check_valid(&block_hash)?;
    }

    // A spent group may still be needed for expansion in this transaction.
    if use_input_map {
        for (point, _) in input_indices.drain() {
            if !deps.groups.is_empty() {
                deps.groups.remove(&point);
            }
            seen_inputs.insert(point);
        }
    } else {
        for slot in &mut inline_inputs[..inline_len] {
            if let Some(point) = slot.take() {
                if !deps.groups.is_empty() {
                    deps.groups.remove(&point);
                }
                seen_inputs.insert(point);
            }
        }
    }
    Ok(ResolvedTransaction {
        transaction,
        resolved_inputs,
        resolved_cell_deps,
        resolved_dep_groups,
    })
}

fn resolve_transaction_deps_with_system_cell_cache<
    F: FnMut(
        &CellDep,
        &mut usize,
        &mut Vec<CellMeta>,
        &mut Vec<CellMeta>,
    ) -> Result<(), OutPointError>,
>(
    transaction: &TransactionView,
    dep_resolver: &mut F,
    resolved_cell_deps: &mut Vec<CellMeta>,
    resolved_dep_groups: &mut Vec<CellMeta>,
) -> Result<(), OutPointError> {
    // - If the dep expansion count of the transaction is not over the `MAX_DEP_EXPANSION_LIMIT`,
    //   it will always be accepted.
    // - If the dep expansion count of the transaction is over the `MAX_DEP_EXPANSION_LIMIT`, the
    //   behavior is as follow:
    //   | ckb v2021 | yes |             reject the transaction              |
    let mut remaining_dep_slots = MAX_DEP_EXPANSION_LIMIT;
    if let Some(system_cell) = SYSTEM_CELL.get() {
        for cell_dep in transaction.cell_deps_iter() {
            if let Some(resolved_dep) = system_cell.get(&cell_dep) {
                match resolved_dep {
                    ResolvedDep::Cell(cell_meta) => {
                        resolved_cell_deps.push(cell_meta.clone());
                        remaining_dep_slots = remaining_dep_slots
                            .checked_sub(1)
                            .ok_or(OutPointError::OverMaxDepExpansionLimit)?;
                    }
                    ResolvedDep::Group(dep_group, cell_deps) => {
                        resolved_dep_groups.push(dep_group.clone());
                        resolved_cell_deps.extend(cell_deps.clone());
                        remaining_dep_slots = remaining_dep_slots
                            .checked_sub(cell_deps.len())
                            .ok_or(OutPointError::OverMaxDepExpansionLimit)?;
                    }
                }
            } else {
                dep_resolver(
                    &cell_dep,
                    &mut remaining_dep_slots,
                    resolved_cell_deps,
                    resolved_dep_groups,
                )?;
            }
        }
    } else {
        for cell_dep in transaction.cell_deps_iter() {
            dep_resolver(
                &cell_dep,
                &mut remaining_dep_slots,
                resolved_cell_deps,
                resolved_dep_groups,
            )?;
        }
    }
    Ok(())
}

/// Sets up the system cell cache from the genesis block.
pub fn setup_system_cell_cache<CP: CellProvider>(
    genesis: &BlockView,
    cell_provider: &CP,
) -> Result<(), SystemCellMap> {
    let system_cell_transaction = &genesis.transactions()[0];
    let secp_cell_transaction = &genesis.transactions()[1];
    let secp_code_dep = CellDep::new_builder()
        .out_point(OutPoint::new(system_cell_transaction.hash(), 1))
        .dep_type(DepType::Code)
        .build();

    let dao_dep = CellDep::new_builder()
        .out_point(OutPoint::new(system_cell_transaction.hash(), 2))
        .dep_type(DepType::Code)
        .build();

    let secp_data_dep = CellDep::new_builder()
        .out_point(OutPoint::new(system_cell_transaction.hash(), 3))
        .dep_type(DepType::Code)
        .build();

    let secp_group_dep = CellDep::new_builder()
        .out_point(OutPoint::new(secp_cell_transaction.hash(), 0))
        .dep_type(DepType::DepGroup)
        .build();

    let multi_sign_secp_group = CellDep::new_builder()
        .out_point(OutPoint::new(secp_cell_transaction.hash(), 1))
        .dep_type(DepType::DepGroup)
        .build();

    let mut cell_deps = HashMap::new();
    let secp_code_dep_cell = load_cell(cell_provider, &secp_code_dep.out_point(), true)
        .expect("resolve secp_code_dep_cell");
    cell_deps.insert(secp_code_dep, ResolvedDep::Cell(secp_code_dep_cell));

    let dao_dep_cell =
        load_cell(cell_provider, &dao_dep.out_point(), true).expect("resolve dao_dep_cell");
    cell_deps.insert(dao_dep, ResolvedDep::Cell(dao_dep_cell));

    let secp_data_dep_cell = load_cell(cell_provider, &secp_data_dep.out_point(), true)
        .expect("resolve secp_data_dep_cell");
    cell_deps.insert(secp_data_dep, ResolvedDep::Cell(secp_data_dep_cell));

    let resolve_cell = |out_point: &OutPoint, _| load_cell(cell_provider, out_point, true);

    let (secp_dep_group, secp_group_cells) =
        resolve_dep_group(&secp_group_dep.out_point(), resolve_cell, true)
            .expect("resolve secp_group_dep_cell");
    cell_deps.insert(
        secp_group_dep,
        ResolvedDep::Group(secp_dep_group, secp_group_cells),
    );

    let (multi_sign_dep_group, multi_sign_group_cells) =
        resolve_dep_group(&multi_sign_secp_group.out_point(), resolve_cell, true)
            .expect("resolve multi_sign_secp_group");
    cell_deps.insert(
        multi_sign_secp_group,
        ResolvedDep::Group(multi_sign_dep_group, multi_sign_group_cells),
    );

    SYSTEM_CELL.set(cell_deps)
}
