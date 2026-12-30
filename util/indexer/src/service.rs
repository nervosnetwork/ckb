//！The indexer service.

use crate::indexer::{self, Indexer, Key, KeyPrefix, Value, extract_raw_data};
use crate::store::{IteratorDirection, RocksdbStore, Store};

use ckb_app_config::IndexerConfig;
use ckb_async_runtime::Handle;
use ckb_indexer_sync::{CustomFilters, Error, IndexerSyncService, Pool, PoolService, SecondaryDB};
use ckb_jsonrpc_types::{
    IndexerCell, IndexerCellType, IndexerCellsCapacity, IndexerOrder, IndexerPagination,
    IndexerScriptType, IndexerSearchKey, IndexerSearchMode, IndexerTip, IndexerTx,
    IndexerTxWithCell, IndexerTxWithCells, JsonBytes, Uint32,
};
use ckb_notify::NotifyController;
use ckb_types::{H256, core, packed, prelude::*};
use memchr::memmem;
use rocksdb::{Direction, IteratorMode, prelude::*};

use std::{
    convert::TryInto,
    num::NonZeroUsize,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

pub(crate) const SUBSCRIBER_NAME: &str = "Indexer";
const DEFAULT_LOG_KEEP_NUM: usize = 1;
const DEFAULT_MAX_BACKGROUND_JOBS: usize = 6;

struct TimeoutIterator<I> {
    inner: I,
    start_time: Instant,
    timeout: Duration,
    timed_out: bool,
}

impl<I> TimeoutIterator<I> {
    fn new(inner: I, timeout: Duration) -> Self {
        Self {
            inner,
            start_time: Instant::now(),
            timeout,
            timed_out: false,
        }
    }

    fn is_timed_out(&self) -> bool {
        self.timed_out
    }
}

impl<I: Iterator> Iterator for TimeoutIterator<I> {
    type Item = I::Item;

    fn next(&mut self) -> Option<Self::Item> {
        if self.start_time.elapsed() > self.timeout {
            self.timed_out = true;
            return None;
        }
        self.inner.next()
    }
}

/// Indexer service
#[derive(Clone)]
pub struct IndexerService {
    store: RocksdbStore,
    sync: IndexerSyncService,
    block_filter: Option<String>,
    cell_filter: Option<String>,
    request_limit: usize,
    timeout_limit: Duration,
}

impl IndexerService {
    /// Construct new Indexer service instance from DBConfig and IndexerConfig
    pub fn new(
        ckb_db: SecondaryDB,
        pool_service: PoolService,
        config: &IndexerConfig,
        async_handle: Handle,
    ) -> Self {
        let store_opts = Self::indexer_store_options(config);
        let store = RocksdbStore::new(&store_opts, &config.store);
        let sync = IndexerSyncService::new(
            ckb_db,
            pool_service,
            &config.into(),
            async_handle,
            config.init_tip_hash.clone(),
        );

        Self {
            store,
            sync,
            block_filter: config.block_filter.clone(),
            cell_filter: config.cell_filter.clone(),
            request_limit: config.request_limit.unwrap_or(usize::MAX),
            timeout_limit: Duration::from_secs(config.timeout_limit.unwrap_or(10)),
        }
    }

    /// Returns a handle to the indexer.
    ///
    /// The returned handle can be used to get data from indexer,
    /// and can be cloned to allow moving the Handle to other threads.
    pub fn handle(&self) -> IndexerHandle {
        IndexerHandle {
            store: self.store.clone(),
            pool: self.sync.pool(),
            request_limit: self.request_limit,
            timeout_limit: self.timeout_limit,
        }
    }

    fn indexer_store_options(config: &IndexerConfig) -> Options {
        let mut opts = Options::default();
        opts.create_if_missing(true);
        opts.set_keep_log_file_num(
            config
                .db_keep_log_file_num
                .map(NonZeroUsize::get)
                .unwrap_or(DEFAULT_LOG_KEEP_NUM),
        );
        opts.set_max_background_jobs(
            config
                .db_background_jobs
                .map(NonZeroUsize::get)
                .unwrap_or(DEFAULT_MAX_BACKGROUND_JOBS) as i32,
        );
        opts
    }

    fn get_indexer(&self) -> Indexer<RocksdbStore> {
        // assume that long fork will not happen >= 100 blocks.
        let keep_num = 100;
        Indexer::new(
            self.store.clone(),
            keep_num,
            1000,
            self.sync.pool(),
            CustomFilters::new(self.block_filter.as_deref(), self.cell_filter.as_deref()),
        )
    }

    /// Processes that handle block cell and expect to be spawned to run in tokio runtime
    pub fn spawn_poll(&self, notify_controller: NotifyController) {
        self.sync.spawn_poll(
            notify_controller,
            SUBSCRIBER_NAME.to_string(),
            self.get_indexer(),
        )
    }

    /// Index tx pool
    pub fn index_tx_pool(&mut self, notify_controller: NotifyController) {
        self.sync
            .index_tx_pool(self.get_indexer(), notify_controller)
    }
}

/// Handle to the indexer.
///
/// The handle is internally reference-counted and can be freely cloned.
/// A handle can be obtained using the IndexerService::handle method.
#[derive(Clone)]
pub struct IndexerHandle {
    pub(crate) store: RocksdbStore,
    pub(crate) pool: Option<Arc<RwLock<Pool>>>,
    request_limit: usize,
    timeout_limit: Duration,
}

impl IndexerHandle {
    /// Get indexer current tip
    pub fn get_indexer_tip(&self) -> Result<Option<IndexerTip>, Error> {
        let mut iter = self
            .store
            .iter([KeyPrefix::Header as u8 + 1], IteratorDirection::Reverse)
            .expect("iter Header should be OK");
        Ok(iter.next().map(|(key, _)| IndexerTip {
            block_hash: packed::Byte32::from_slice(&key[9..41])
                .expect("stored block key")
                .into(),
            block_number: core::BlockNumber::from_be_bytes(
                key[1..9].try_into().expect("stored block key"),
            )
            .into(),
        }))
    }

    /// Get cells by specified params
    pub fn get_cells(
        &self,
        search_key: IndexerSearchKey,
        order: IndexerOrder,
        limit: Uint32,
        after_cursor: Option<JsonBytes>,
    ) -> Result<IndexerPagination<IndexerCell>, Error> {
        if search_key
            .script_search_mode
            .as_ref()
            .map(|mode| *mode == IndexerSearchMode::Partial)
            .unwrap_or(false)
        {
            return Err(Error::invalid_params(
                "the CKB indexer doesn't support search_key.script_search_mode partial search mode, \
                please use the CKB rich-indexer for such search",
            ));
        }

        let limit = limit.value() as usize;
        if limit == 0 {
            return Err(Error::invalid_params("limit should be greater than 0"));
        }
        if limit > self.request_limit {
            return Err(Error::invalid_params(format!(
                "limit must be less than {}",
                self.request_limit,
            )));
        }

        let (prefix, from_key, direction, skip) = build_query_options(
            &search_key,
            KeyPrefix::CellLockScript,
            KeyPrefix::CellTypeScript,
            order,
            after_cursor,
        )?;

        let filter_script_type = match search_key.script_type {
            IndexerScriptType::Lock => IndexerScriptType::Type,
            IndexerScriptType::Type => IndexerScriptType::Lock,
        };
        let script_search_exact = matches!(
            search_key.script_search_mode,
            Some(IndexerSearchMode::Exact)
        );
        let filter_options: FilterOptions = search_key.try_into()?;
        let mode = IteratorMode::From(from_key.as_ref(), direction);
        let snapshot = self.store.inner().snapshot();
        let mut iter = TimeoutIterator::new(snapshot.iterator(mode).skip(skip), self.timeout_limit);

        let mut last_key = Vec::new();
        let pool = self
            .pool
            .as_ref()
            .map(|pool| pool.read().expect("acquire lock"));
        let cells = iter
            .by_ref()
            .take_while(|(key, _value)| key.starts_with(&prefix))
            .filter_map(|(key, value)| {
                if script_search_exact {
                    // Exact match mode, check key length is equal to full script len + BlockNumber (8) + TxIndex (4) + OutputIndex (4)
                    if key.len() != prefix.len() + 16 {
                        return None;
                    }
                }
                let tx_hash = packed::Byte32::from_slice(&value).expect("stored tx hash");
                let index =
                    u32::from_be_bytes(key[key.len() - 4..].try_into().expect("stored index"));
                let out_point = packed::OutPoint::new(tx_hash, index);
                if pool
                    .as_ref()
                    .map(|pool| pool.is_consumed_by_pool_tx(&out_point))
                    .unwrap_or_default()
                {
                    return None;
                }
                let (block_number, tx_index, output, output_data) = Value::parse_cell_value(
                    &snapshot
                        .get(Key::OutPoint(&out_point).into_vec())
                        .expect("get OutPoint should be OK")
                        .expect("stored OutPoint"),
                );

                if let Some(prefix) = filter_options.script_prefix.as_ref() {
                    match filter_script_type {
                        IndexerScriptType::Lock => {
                            if !extract_raw_data(&output.lock())
                                .as_slice()
                                .starts_with(prefix)
                            {
                                return None;
                            }
                        }
                        IndexerScriptType::Type => {
                            if output.type_().is_none()
                                || !extract_raw_data(&output.type_().to_opt().unwrap())
                                    .as_slice()
                                    .starts_with(prefix)
                            {
                                return None;
                            }
                        }
                    }
                }

                if let Some([r0, r1]) = filter_options.script_len_range {
                    match filter_script_type {
                        IndexerScriptType::Lock => {
                            let script_len = extract_raw_data(&output.lock()).len() as u64;
                            if script_len < r0 || script_len >= r1 {
                                return None;
                            }
                        }
                        IndexerScriptType::Type => {
                            let script_len = output
                                .type_()
                                .to_opt()
                                .map(|script| extract_raw_data(&script).len() as u64)
                                .unwrap_or_default();
                            if script_len < r0 || script_len >= r1 {
                                return None;
                            }
                        }
                    }
                }

                if let Some((data, mode)) = &filter_options.output_data {
                    match mode {
                        IndexerSearchMode::Prefix => {
                            if !output_data.raw_data().starts_with(data) {
                                return None;
                            }
                        }
                        IndexerSearchMode::Exact => {
                            if output_data.raw_data() != data {
                                return None;
                            }
                        }
                        IndexerSearchMode::Partial => {
                            memmem::find(&output_data.raw_data(), data)?;
                        }
                    }
                }

                if let Some([r0, r1]) = filter_options.output_data_len_range
                    && (output_data.len() < r0 || output_data.len() >= r1)
                {
                    return None;
                }

                if let Some([r0, r1]) = filter_options.output_capacity_range {
                    let capacity: core::Capacity = output.capacity().into();
                    if capacity < r0 || capacity >= r1 {
                        return None;
                    }
                }

                if let Some([r0, r1]) = filter_options.block_range
                    && (block_number < r0 || block_number >= r1)
                {
                    return None;
                }

                last_key = key.to_vec();

                Some(IndexerCell {
                    output: output.into(),
                    output_data: if filter_options.with_data {
                        Some(output_data.into())
                    } else {
                        None
                    },
                    out_point: out_point.into(),
                    block_number: block_number.into(),
                    tx_index: tx_index.into(),
                })
            })
            .take(limit)
            .collect::<Vec<_>>();
        if iter.is_timed_out() {
            Err(Error::invalid_params("Indexer request timeout"))
        } else {
            Ok(IndexerPagination::new(cells, JsonBytes::from_vec(last_key)))
        }
    }

    /// Get transaction by specified params
    pub fn get_transactions(
        &self,
        search_key: IndexerSearchKey,
        order: IndexerOrder,
        limit: Uint32,
        after_cursor: Option<JsonBytes>,
    ) -> Result<IndexerPagination<IndexerTx>, Error> {
        let limit = limit.value() as usize;
        if limit == 0 {
            return Err(Error::invalid_params("limit should be greater than 0"));
        }
        if limit > self.request_limit {
            return Err(Error::invalid_params(format!(
                "limit must be less than {}",
                self.request_limit,
            )));
        }

        if search_key
            .script_search_mode
            .as_ref()
            .map(|mode| *mode == IndexerSearchMode::Partial)
            .unwrap_or(false)
        {
            return Err(Error::invalid_params(
                "the CKB indexer doesn't support search_key.script_search_mode partial search mode, \
                please use the CKB rich-indexer for such search",
            ));
        }

        let (prefix, from_key, direction, skip) = build_query_options(
            &search_key,
            KeyPrefix::TxLockScript,
            KeyPrefix::TxTypeScript,
            order,
            after_cursor,
        )?;

        let (filter_script, filter_block_range) = if let Some(filter) = search_key.filter.as_ref() {
            if filter.script_len_range.is_some() {
                return Err(Error::invalid_params(
                    "doesn't support search_key.filter.script_len_range parameter",
                ));
            }
            if filter.output_data.is_some() {
                return Err(Error::invalid_params(
                    "doesn't support search_key.filter.output_data parameter",
                ));
            }
            if filter.output_data_len_range.is_some() {
                return Err(Error::invalid_params(
                    "doesn't support search_key.filter.output_data_len_range parameter",
                ));
            }
            if filter.output_capacity_range.is_some() {
                return Err(Error::invalid_params(
                    "doesn't support search_key.filter.output_capacity_range parameter",
                ));
            }
            let filter_script: Option<packed::Script> =
                filter.script.as_ref().map(|script| script.clone().into());
            let filter_block_range: Option<[core::BlockNumber; 2]> = filter
                .block_range
                .as_ref()
                .map(|r| [r.start().into(), r.end().into()]);
            (filter_script, filter_block_range)
        } else {
            (None, None)
        };

        let filter_script_type = match search_key.script_type {
            IndexerScriptType::Lock => IndexerScriptType::Type,
            IndexerScriptType::Type => IndexerScriptType::Lock,
        };
        let script_search_exact = matches!(
            search_key.script_search_mode,
            Some(IndexerSearchMode::Exact)
        );

        let mode = IteratorMode::From(from_key.as_ref(), direction);
        let snapshot = self.store.inner().snapshot();
        let mut iter = TimeoutIterator::new(snapshot.iterator(mode).skip(skip), self.timeout_limit);

        if search_key.group_by_transaction.unwrap_or_default() {
            let mut tx_with_cells: Vec<IndexerTxWithCells> = Vec::new();
            let mut last_key = Vec::new();
            for (key, value) in iter
                .by_ref()
                .take_while(|(key, _value)| key.starts_with(&prefix))
            {
                if script_search_exact {
                    // Exact match mode, check key length is equal to full script len + BlockNumber (8) + TxIndex (4) + CellIndex (4) + CellType (1)
                    if key.len() != prefix.len() + 17 {
                        continue;
                    }
                }
                let tx_hash: H256 = packed::Byte32::from_slice(&value)
                    .expect("stored tx hash")
                    .into();
                if tx_with_cells.len() == limit
                    && tx_with_cells.last_mut().unwrap().tx_hash != tx_hash
                {
                    break;
                }
                last_key = key.to_vec();
                let block_number = u64::from_be_bytes(
                    key[key.len() - 17..key.len() - 9]
                        .try_into()
                        .expect("stored block_number"),
                );
                let tx_index = u32::from_be_bytes(
                    key[key.len() - 9..key.len() - 5]
                        .try_into()
                        .expect("stored tx_index"),
                );
                let io_index = u32::from_be_bytes(
                    key[key.len() - 5..key.len() - 1]
                        .try_into()
                        .expect("stored io_index"),
                );
                let io_type = if *key.last().expect("stored io_type") == 0 {
                    IndexerCellType::Input
                } else {
                    IndexerCellType::Output
                };

                if let Some(filter_script) = filter_script.as_ref() {
                    let filter_script_matched = match filter_script_type {
                        IndexerScriptType::Lock => snapshot
                            .get(
                                Key::TxLockScript(
                                    filter_script,
                                    block_number,
                                    tx_index,
                                    io_index,
                                    match io_type {
                                        IndexerCellType::Input => indexer::CellType::Input,
                                        IndexerCellType::Output => indexer::CellType::Output,
                                    },
                                )
                                .into_vec(),
                            )
                            .expect("get TxLockScript should be OK")
                            .is_some(),
                        IndexerScriptType::Type => snapshot
                            .get(
                                Key::TxTypeScript(
                                    filter_script,
                                    block_number,
                                    tx_index,
                                    io_index,
                                    match io_type {
                                        IndexerCellType::Input => indexer::CellType::Input,
                                        IndexerCellType::Output => indexer::CellType::Output,
                                    },
                                )
                                .into_vec(),
                            )
                            .expect("get TxTypeScript should be OK")
                            .is_some(),
                    };
                    if !filter_script_matched {
                        continue;
                    }
                }

                if let Some([r0, r1]) = filter_block_range
                    && (block_number < r0 || block_number >= r1)
                {
                    continue;
                }

                let last_tx_hash_is_same = tx_with_cells
                    .last_mut()
                    .map(|last| {
                        if last.tx_hash == tx_hash {
                            last.cells.push((io_type.clone(), io_index.into()));
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or_default();

                if !last_tx_hash_is_same {
                    tx_with_cells.push(IndexerTxWithCells {
                        tx_hash,
                        block_number: block_number.into(),
                        tx_index: tx_index.into(),
                        cells: vec![(io_type, io_index.into())],
                    });
                }
            }
            if iter.is_timed_out() {
                Err(Error::invalid_params("Indexer request timeout"))
            } else {
                Ok(IndexerPagination::new(
                    tx_with_cells.into_iter().map(IndexerTx::Grouped).collect(),
                    JsonBytes::from_vec(last_key),
                ))
            }
        } else {
            let mut last_key = Vec::new();
            let txs = iter
                .by_ref()
                .take_while(|(key, _value)| key.starts_with(&prefix))
                .filter_map(|(key, value)| {
                    if script_search_exact {
                        // Exact match mode, check key length is equal to full script len + BlockNumber (8) + TxIndex (4) + CellIndex (4) + CellType (1)
                        if key.len() != prefix.len() + 17 {
                            return None;
                        }
                    }
                    let tx_hash = packed::Byte32::from_slice(&value).expect("stored tx hash");
                    let block_number = u64::from_be_bytes(
                        key[key.len() - 17..key.len() - 9]
                            .try_into()
                            .expect("stored block_number"),
                    );
                    let tx_index = u32::from_be_bytes(
                        key[key.len() - 9..key.len() - 5]
                            .try_into()
                            .expect("stored tx_index"),
                    );
                    let io_index = u32::from_be_bytes(
                        key[key.len() - 5..key.len() - 1]
                            .try_into()
                            .expect("stored io_index"),
                    );
                    let io_type = if *key.last().expect("stored io_type") == 0 {
                        IndexerCellType::Input
                    } else {
                        IndexerCellType::Output
                    };

                    if let Some(filter_script) = filter_script.as_ref() {
                        match filter_script_type {
                            IndexerScriptType::Lock => {
                                snapshot
                                    .get(
                                        Key::TxLockScript(
                                            filter_script,
                                            block_number,
                                            tx_index,
                                            io_index,
                                            match io_type {
                                                IndexerCellType::Input => indexer::CellType::Input,
                                                IndexerCellType::Output => {
                                                    indexer::CellType::Output
                                                }
                                            },
                                        )
                                        .into_vec(),
                                    )
                                    .expect("get TxLockScript should be OK")?;
                            }
                            IndexerScriptType::Type => {
                                snapshot
                                    .get(
                                        Key::TxTypeScript(
                                            filter_script,
                                            block_number,
                                            tx_index,
                                            io_index,
                                            match io_type {
                                                IndexerCellType::Input => indexer::CellType::Input,
                                                IndexerCellType::Output => {
                                                    indexer::CellType::Output
                                                }
                                            },
                                        )
                                        .into_vec(),
                                    )
                                    .expect("get TxTypeScript should be OK")?;
                            }
                        }
                    }

                    if let Some([r0, r1]) = filter_block_range
                        && (block_number < r0 || block_number >= r1)
                    {
                        return None;
                    }

                    last_key = key.to_vec();
                    Some(IndexerTx::Ungrouped(IndexerTxWithCell {
                        tx_hash: tx_hash.into(),
                        block_number: block_number.into(),
                        tx_index: tx_index.into(),
                        io_index: io_index.into(),
                        io_type,
                    }))
                })
                .take(limit)
                .collect::<Vec<_>>();

            if iter.is_timed_out() {
                Err(Error::invalid_params("Indexer request timeout"))
            } else {
                Ok(IndexerPagination::new(txs, JsonBytes::from_vec(last_key)))
            }
        }
    }

    /// Get cells_capacity by specified search_key
    pub fn get_cells_capacity(
        &self,
        search_key: IndexerSearchKey,
    ) -> Result<Option<IndexerCellsCapacity>, Error> {
        if search_key
            .script_search_mode
            .as_ref()
            .map(|mode| *mode == IndexerSearchMode::Partial)
            .unwrap_or(false)
        {
            return Err(Error::invalid_params(
                "the CKB indexer doesn't support search_key.script_search_mode partial search mode, \
                please use the CKB rich-indexer for such search",
            ));
        }

        let (prefix, from_key, direction, skip) = build_query_options(
            &search_key,
            KeyPrefix::CellLockScript,
            KeyPrefix::CellTypeScript,
            IndexerOrder::Asc,
            None,
        )?;
        let filter_script_type = match search_key.script_type {
            IndexerScriptType::Lock => IndexerScriptType::Type,
            IndexerScriptType::Type => IndexerScriptType::Lock,
        };
        let script_search_exact = matches!(
            search_key.script_search_mode,
            Some(IndexerSearchMode::Exact)
        );
        let filter_options: FilterOptions = search_key.try_into()?;
        let snapshot = self.store.inner().snapshot();
        let capacity_with_tip = |capacity: u64| {
            let tip_mode = IteratorMode::From(&[KeyPrefix::Header as u8 + 1], Direction::Reverse);
            let mut tip_iter = snapshot.iterator(tip_mode);
            tip_iter.next().map(|(key, _value)| IndexerCellsCapacity {
                capacity: capacity.into(),
                block_hash: packed::Byte32::from_slice(&key[9..41])
                    .expect("stored block key")
                    .into(),
                block_number: core::BlockNumber::from_be_bytes(
                    key[1..9].try_into().expect("stored block key"),
                )
                .into(),
            })
        };
        if matches!(filter_options.script_len_range, Some([start, end]) if start == end) {
            return Ok(capacity_with_tip(0));
        }

        let mode = IteratorMode::From(from_key.as_ref(), direction);
        let mut iter = TimeoutIterator::new(snapshot.iterator(mode).skip(skip), self.timeout_limit);
        let pool = self
            .pool
            .as_ref()
            .map(|pool| pool.read().expect("acquire lock"));

        let capacity: u64 = iter
            .by_ref()
            .take_while(|(key, _value)| key.starts_with(&prefix))
            .filter_map(|(key, value)| {
                if script_search_exact {
                    // Exact match mode, check key length is equal to full script len + BlockNumber (8) + TxIndex (4) + OutputIndex (4)
                    if key.len() != prefix.len() + 16 {
                        return None;
                    }
                }
                let tx_hash = packed::Byte32::from_slice(value.as_ref()).expect("stored tx hash");
                let index =
                    u32::from_be_bytes(key[key.len() - 4..].try_into().expect("stored index"));
                let out_point = packed::OutPoint::new(tx_hash, index);
                if pool
                    .as_ref()
                    .map(|pool| pool.is_consumed_by_pool_tx(&out_point))
                    .unwrap_or_default()
                {
                    return None;
                }
                let (block_number, _tx_index, output, output_data) = Value::parse_cell_value(
                    &snapshot
                        .get(Key::OutPoint(&out_point).into_vec())
                        .expect("get OutPoint should be OK")
                        .expect("stored OutPoint"),
                );

                if let Some(prefix) = filter_options.script_prefix.as_ref() {
                    match filter_script_type {
                        IndexerScriptType::Lock => {
                            if !extract_raw_data(&output.lock())
                                .as_slice()
                                .starts_with(prefix)
                            {
                                return None;
                            }
                        }
                        IndexerScriptType::Type => {
                            if output.type_().is_none()
                                || !extract_raw_data(&output.type_().to_opt().unwrap())
                                    .as_slice()
                                    .starts_with(prefix)
                            {
                                return None;
                            }
                        }
                    }
                }

                if let Some([r0, r1]) = filter_options.script_len_range {
                    match filter_script_type {
                        IndexerScriptType::Lock => {
                            let script_len = extract_raw_data(&output.lock()).len() as u64;
                            if script_len < r0 || script_len >= r1 {
                                return None;
                            }
                        }
                        IndexerScriptType::Type => {
                            let script_len = output
                                .type_()
                                .to_opt()
                                .map(|script| extract_raw_data(&script).len() as u64)
                                .unwrap_or_default();
                            if script_len < r0 || script_len >= r1 {
                                return None;
                            }
                        }
                    }
                }

                if let Some((data, mode)) = &filter_options.output_data {
                    match mode {
                        IndexerSearchMode::Prefix => {
                            if !output_data.raw_data().starts_with(data) {
                                return None;
                            }
                        }
                        IndexerSearchMode::Exact => {
                            if output_data.raw_data() != data {
                                return None;
                            }
                        }
                        IndexerSearchMode::Partial => {
                            memmem::find(&output_data.raw_data(), data)?;
                        }
                    }
                }

                if let Some([r0, r1]) = filter_options.output_data_len_range
                    && (output_data.len() < r0 || output_data.len() >= r1)
                {
                    return None;
                }

                if let Some([r0, r1]) = filter_options.output_capacity_range {
                    let capacity: core::Capacity = output.capacity().into();
                    if capacity < r0 || capacity >= r1 {
                        return None;
                    }
                }

                if let Some([r0, r1]) = filter_options.block_range
                    && (block_number < r0 || block_number >= r1)
                {
                    return None;
                }

                Some(Into::<core::Capacity>::into(output.capacity()).as_u64())
            })
            .sum();

        if iter.is_timed_out() {
            Err(Error::invalid_params("Indexer request timeout"))
        } else {
            Ok(capacity_with_tip(capacity))
        }
    }
}

const MAX_PREFIX_SEARCH_SIZE: usize = u16::MAX as usize;
// key bytes after the script: BlockNumber (8) + TxIndex (4) + OutputIndex or CellIndex (4) + CellType (1)
const MAX_KEY_SUFFIX_SIZE: usize = 17;

// a helper fn to build query options from search parameters, returns prefix, from_key, direction and skip offset
fn build_query_options(
    search_key: &IndexerSearchKey,
    lock_prefix: KeyPrefix,
    type_prefix: KeyPrefix,
    order: IndexerOrder,
    after_cursor: Option<JsonBytes>,
) -> Result<(Vec<u8>, Vec<u8>, Direction, usize), Error> {
    let mut prefix = match search_key.script_type {
        IndexerScriptType::Lock => vec![lock_prefix as u8],
        IndexerScriptType::Type => vec![type_prefix as u8],
    };
    let script: packed::Script = search_key.script.clone().into();
    let args_len = script.args().len();
    if args_len > MAX_PREFIX_SEARCH_SIZE {
        return Err(Error::invalid_params(format!(
            "search_key.script.args len should be less than {MAX_PREFIX_SEARCH_SIZE}"
        )));
    }
    prefix.extend_from_slice(extract_raw_data(&script).as_slice());

    let (from_key, direction, skip) = match order {
        IndexerOrder::Asc => after_cursor.map_or_else(
            || (prefix.clone(), Direction::Forward, 0),
            |json_bytes| (json_bytes.as_bytes().into(), Direction::Forward, 1),
        ),
        IndexerOrder::Desc => after_cursor.map_or_else(
            || {
                (
                    [
                        prefix.clone(),
                        vec![0xff; MAX_PREFIX_SEARCH_SIZE - args_len + MAX_KEY_SUFFIX_SIZE],
                    ]
                    .concat(),
                    Direction::Reverse,
                    0,
                )
            },
            |json_bytes| (json_bytes.as_bytes().into(), Direction::Reverse, 1),
        ),
    };

    Ok((prefix, from_key, direction, skip))
}

struct FilterOptions {
    script_prefix: Option<Vec<u8>>,
    script_len_range: Option<[u64; 2]>,
    output_data: Option<(Vec<u8>, IndexerSearchMode)>,
    output_data_len_range: Option<[usize; 2]>,
    output_capacity_range: Option<[core::Capacity; 2]>,
    block_range: Option<[core::BlockNumber; 2]>,
    with_data: bool,
}

impl TryInto<FilterOptions> for IndexerSearchKey {
    type Error = Error;

    fn try_into(self) -> Result<FilterOptions, Error> {
        let IndexerSearchKey {
            filter, with_data, ..
        } = self;
        let filter = filter.unwrap_or_default();
        let script_prefix = if let Some(script) = filter.script {
            let script: packed::Script = script.into();
            if script.args().len() > MAX_PREFIX_SEARCH_SIZE {
                return Err(Error::invalid_params(format!(
                    "search_key.filter.script.args len should be less than {MAX_PREFIX_SEARCH_SIZE}"
                )));
            }
            let mut prefix = Vec::new();
            prefix.extend_from_slice(extract_raw_data(&script).as_slice());
            Some(prefix)
        } else {
            None
        };

        let script_len_range = filter.script_len_range.map(|range| {
            [
                Into::<u64>::into(range.start()),
                Into::<u64>::into(range.end()),
            ]
        });

        let output_data = filter.output_data.map(|data| {
            let mode = filter
                .output_data_filter_mode
                .unwrap_or(IndexerSearchMode::Prefix);
            (data.as_bytes().to_vec(), mode)
        });

        let output_data_len_range = filter.output_data_len_range.map(|range| {
            [
                Into::<u64>::into(range.start()) as usize,
                Into::<u64>::into(range.end()) as usize,
            ]
        });
        let output_capacity_range = filter.output_capacity_range.map(|range| {
            [
                core::Capacity::shannons(range.start().into()),
                core::Capacity::shannons(range.end().into()),
            ]
        });
        let block_range = filter
            .block_range
            .map(|r| [r.start().into(), r.end().into()]);

        Ok(FilterOptions {
            script_prefix,
            script_len_range,
            output_data,
            output_data_len_range,
            output_capacity_range,
            block_range,
            with_data: with_data.unwrap_or(true),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Batch, RocksdbStore};
    use ckb_indexer_sync::IndexerSync;
    use ckb_jsonrpc_types::{IndexerRange, IndexerSearchKeyFilter};
    use ckb_types::{
        H256,
        bytes::Bytes,
        core::{
            BlockBuilder, Capacity, EpochNumberWithFraction, HeaderBuilder, ScriptHashType,
            TransactionBuilder, capacity_bytes,
        },
        packed::{CellInput, CellOutputBuilder, OutPoint, Script, ScriptBuilder},
    };
    use faster_hex::hex_decode_array;

    fn new_store(prefix: &str) -> RocksdbStore {
        let tmp_dir = tempfile::Builder::new().prefix(prefix).tempdir().unwrap();
        RocksdbStore::new(
            &RocksdbStore::default_options(),
            tmp_dir.path().to_str().unwrap(),
        )
        // Indexer::new(store, 10, 1)
    }

    #[test]
    fn cells_capacity_script_len_range_excludes_upper_bound() {
        let tmp_dir = tempfile::Builder::new()
            .prefix("script-len-range")
            .tempdir()
            .unwrap();
        let store = RocksdbStore::new(
            &RocksdbStore::default_options(),
            tmp_dir.path().to_str().unwrap(),
        );
        let indexer = Indexer::new(store.clone(), 10, 100, None, CustomFilters::new(None, None));
        let rpc = IndexerHandle {
            store,
            pool: None,
            request_limit: usize::MAX,
            timeout_limit: Duration::from_secs(10),
        };

        let untyped_search_key = |upper_bound| IndexerSearchKey {
            script: Script::default().into(),
            script_type: IndexerScriptType::Lock,
            filter: Some(IndexerSearchKeyFilter {
                script_len_range: Some(IndexerRange::new(0, upper_bound)),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(
            rpc.get_cells_capacity(untyped_search_key(0))
                .unwrap()
                .is_none()
        );

        let lock_script = ScriptBuilder::default()
            .code_hash(H256([1; 32]))
            .args(Bytes::from_static(b"lock"))
            .build();
        let type_script = ScriptBuilder::default()
            .code_hash(H256([2; 32]))
            .args(Bytes::from_static(b"type-script"))
            .build();
        let cellbase = TransactionBuilder::default()
            .input(CellInput::new_cellbase_input(0))
            .output(
                CellOutputBuilder::default()
                    .capacity(capacity_bytes!(1000))
                    .lock(Script::default())
                    .build(),
            )
            .output_data(Bytes::default())
            .build();
        let tx = TransactionBuilder::default()
            .output(
                CellOutputBuilder::default()
                    .capacity(capacity_bytes!(1000))
                    .lock(lock_script.clone())
                    .type_(Some(type_script.clone()))
                    .build(),
            )
            .output_data(Bytes::default())
            .build();
        let block = BlockBuilder::default()
            .transaction(cellbase)
            .transaction(tx)
            .header(HeaderBuilder::default().number(0).build())
            .build();
        indexer.append(&block).unwrap();

        for (script, is_lock, filtered_len) in [
            (
                lock_script.clone(),
                true,
                extract_raw_data(&type_script).len() as u64,
            ),
            (
                type_script,
                false,
                extract_raw_data(&lock_script).len() as u64,
            ),
        ] {
            let search_key = |upper_bound| IndexerSearchKey {
                script: script.clone().into(),
                script_type: if is_lock {
                    IndexerScriptType::Lock
                } else {
                    IndexerScriptType::Type
                },
                filter: Some(IndexerSearchKeyFilter {
                    script_len_range: Some(IndexerRange::new(0, upper_bound)),
                    ..Default::default()
                }),
                ..Default::default()
            };

            let cells = rpc
                .get_cells(search_key(filtered_len), IndexerOrder::Asc, 10.into(), None)
                .unwrap();
            assert!(cells.objects.is_empty());
            assert_eq!(
                rpc.get_cells_capacity(search_key(filtered_len))
                    .unwrap()
                    .unwrap()
                    .capacity
                    .value(),
                0,
                "upper bound must be excluded for lock={is_lock} searches"
            );

            let cells = rpc
                .get_cells(
                    search_key(filtered_len + 1),
                    IndexerOrder::Asc,
                    10.into(),
                    None,
                )
                .unwrap();
            assert_eq!(cells.objects.len(), 1);
            assert_eq!(
                rpc.get_cells_capacity(search_key(filtered_len + 1))
                    .unwrap()
                    .unwrap()
                    .capacity
                    .value(),
                1000 * 100000000,
            );
        }

        for (upper_bound, expected_count) in [(0, 0), (1, 1), (1_u64 << 32, 1)] {
            assert_eq!(
                rpc.get_cells(
                    untyped_search_key(upper_bound),
                    IndexerOrder::Asc,
                    10.into(),
                    None,
                )
                .unwrap()
                .objects
                .len(),
                expected_count,
            );
            assert_eq!(
                rpc.get_cells_capacity(untyped_search_key(upper_bound))
                    .unwrap()
                    .unwrap()
                    .capacity
                    .value(),
                if expected_count == 0 {
                    0
                } else {
                    capacity_bytes!(1000).as_u64()
                },
            );
        }

        let no_scan_rpc = IndexerHandle {
            store: rpc.store,
            pool: None,
            request_limit: usize::MAX,
            timeout_limit: Duration::ZERO,
        };
        assert_eq!(
            no_scan_rpc
                .get_cells_capacity(untyped_search_key(0))
                .unwrap()
                .unwrap()
                .capacity
                .value(),
            0,
        );
    }

    #[test]
    fn timeout_iter() {
        let vec = vec![1, 2, 3, 4, 5];
        let mut iter = TimeoutIterator::new(vec.into_iter(), Duration::from_millis(1));
        std::thread::sleep(Duration::from_millis(2));
        assert_eq!(iter.next(), None);
        assert!(iter.is_timed_out());
    }

    #[test]
    fn rpc() {
        let store: RocksdbStore = new_store("rpc");
        let pool = Arc::new(RwLock::new(Pool::default()));
        let indexer = Indexer::new(store.clone(), 10, 100, None, CustomFilters::new(None, None));
        let rpc = IndexerHandle {
            store,
            pool: Some(Arc::clone(&pool)),
            request_limit: usize::MAX,
            timeout_limit: Duration::from_secs(u64::MAX),
        };

        // setup test data
        let lock_script1 = ScriptBuilder::default()
            .code_hash(H256(rand::random()))
            .hash_type(ScriptHashType::Data)
            .args(Bytes::from(b"lock_script1".to_vec()))
            .build();

        let lock_script2 = ScriptBuilder::default()
            .code_hash(H256(rand::random()))
            .hash_type(ScriptHashType::Type)
            .args(Bytes::from(b"lock_script2".to_vec()))
            .build();

        let type_script1 = ScriptBuilder::default()
            .code_hash(H256(rand::random()))
            .hash_type(ScriptHashType::Data)
            .args(Bytes::from(b"type_script1".to_vec()))
            .build();

        let type_script2 = ScriptBuilder::default()
            .code_hash(H256(rand::random()))
            .hash_type(ScriptHashType::Type)
            .args(Bytes::from(b"type_script2".to_vec()))
            .build();

        let cellbase0 = TransactionBuilder::default()
            .input(CellInput::new_cellbase_input(0))
            .witness(Script::default().into_witness())
            .output(
                CellOutputBuilder::default()
                    .capacity(capacity_bytes!(1000))
                    .lock(lock_script1.clone())
                    .build(),
            )
            .output_data(Bytes::default())
            .build();

        let tx00 = TransactionBuilder::default()
            .output(
                CellOutputBuilder::default()
                    .capacity(capacity_bytes!(1000))
                    .lock(lock_script1.clone())
                    .type_(Some(type_script1.clone()))
                    .build(),
            )
            .output_data(Bytes::default())
            .build();

        let tx01 = TransactionBuilder::default()
            .output(
                CellOutputBuilder::default()
                    .capacity(capacity_bytes!(2000))
                    .lock(lock_script2.clone())
                    .type_(Some(type_script2.clone()))
                    .build(),
            )
            .output_data(Bytes::default())
            .build();

        let block0 = BlockBuilder::default()
            .transaction(cellbase0)
            .transaction(tx00.clone())
            .transaction(tx01.clone())
            .header(HeaderBuilder::default().number(0).build())
            .build();

        indexer.append(&block0).unwrap();

        let (mut pre_tx0, mut pre_tx1, mut pre_block) = (tx00, tx01, block0);
        let total_blocks = 255;
        for i in 1..total_blocks {
            let cellbase = TransactionBuilder::default()
                .input(CellInput::new_cellbase_input(i + 1))
                .witness(Script::default().into_witness())
                .output(
                    CellOutputBuilder::default()
                        .capacity(capacity_bytes!(1000))
                        .lock(lock_script1.clone())
                        .build(),
                )
                .output_data(Bytes::from(i.to_string()))
                .build();

            pre_tx0 = TransactionBuilder::default()
                .input(CellInput::new(OutPoint::new(pre_tx0.hash(), 0), 0))
                .output(
                    CellOutputBuilder::default()
                        .capacity(capacity_bytes!(1000))
                        .lock(lock_script1.clone())
                        .type_(Some(type_script1.clone()))
                        .build(),
                )
                .output_data(Bytes::default())
                .build();

            pre_tx1 = TransactionBuilder::default()
                .input(CellInput::new(OutPoint::new(pre_tx1.hash(), 0), 0))
                .output(
                    CellOutputBuilder::default()
                        .capacity(capacity_bytes!(2000))
                        .lock(lock_script2.clone())
                        .type_(Some(type_script2.clone()))
                        .build(),
                )
                .output_data(Bytes::default())
                .build();

            pre_block = BlockBuilder::default()
                .transaction(cellbase)
                .transaction(pre_tx0.clone())
                .transaction(pre_tx1.clone())
                .header(
                    HeaderBuilder::default()
                        .number(pre_block.number() + 1)
                        .parent_hash(pre_block.hash())
                        .epoch(EpochNumberWithFraction::new(
                            pre_block.number() + 1,
                            pre_block.number(),
                            1000,
                        ))
                        .build(),
                )
                .build();

            indexer.append(&pre_block).unwrap();
        }

        // test get_tip rpc
        let tip = rpc.get_indexer_tip().unwrap().unwrap();
        assert_eq!(Into::<H256>::into(pre_block.hash()), tip.block_hash);
        assert_eq!(pre_block.number(), tip.block_number.value());

        // test get_cells rpc
        let cells_page_1 = rpc
            .get_cells(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                150.into(),
                None,
            )
            .unwrap();
        let cells_page_2 = rpc
            .get_cells(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    with_data: Some(false),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                150.into(),
                Some(cells_page_1.last_cursor),
            )
            .unwrap();

        assert_eq!(
            total_blocks as usize + 1,
            cells_page_1.objects.len() + cells_page_2.objects.len(),
            "total size should be cellbase cells count + 1 (last block live cell)"
        );

        let output_data: packed::Bytes =
            cells_page_1.objects[10].output_data.clone().unwrap().into();
        assert_eq!(
            output_data.raw_data().to_vec(),
            b"10",
            "block #10 cellbase output_data should be 10"
        );

        assert!(
            cells_page_2.objects[10].output_data.is_none(),
            "cellbase output_data should be none when the params with_data is false"
        );

        let desc_cells_page_1 = rpc
            .get_cells(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    ..Default::default()
                },
                IndexerOrder::Desc,
                150.into(),
                None,
            )
            .unwrap();

        let desc_cells_page_2 = rpc
            .get_cells(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    ..Default::default()
                },
                IndexerOrder::Desc,
                150.into(),
                Some(desc_cells_page_1.last_cursor),
            )
            .unwrap();

        assert_eq!(
            total_blocks as usize + 1,
            desc_cells_page_1.objects.len() + desc_cells_page_2.objects.len(),
            "total size should be cellbase cells count + 1 (last block live cell)"
        );
        assert_eq!(
            desc_cells_page_1.objects.first().unwrap().out_point,
            cells_page_2.objects.last().unwrap().out_point
        );

        let filter_cells_page_1 = rpc
            .get_cells(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    filter: Some(IndexerSearchKeyFilter {
                        block_range: Some(IndexerRange::new(100, 200)),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                60.into(),
                None,
            )
            .unwrap();

        let filter_cells_page_2 = rpc
            .get_cells(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    filter: Some(IndexerSearchKeyFilter {
                        block_range: Some(IndexerRange::new(100, 200)),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                60.into(),
                Some(filter_cells_page_1.last_cursor),
            )
            .unwrap();

        assert_eq!(
            100,
            filter_cells_page_1.objects.len() + filter_cells_page_2.objects.len(),
            "total size should be filtered cellbase cells (100~199)"
        );

        let filter_empty_type_script_cells_page_1 = rpc
            .get_cells(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    filter: Some(IndexerSearchKeyFilter {
                        script_len_range: Some(IndexerRange::new(0, 1)),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                150.into(),
                None,
            )
            .unwrap();

        let filter_empty_type_script_cells_page_2 = rpc
            .get_cells(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    filter: Some(IndexerSearchKeyFilter {
                        script_len_range: Some(IndexerRange::new(0, 1)),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                150.into(),
                Some(filter_empty_type_script_cells_page_1.last_cursor),
            )
            .unwrap();

        assert_eq!(
            total_blocks as usize,
            filter_empty_type_script_cells_page_1.objects.len()
                + filter_empty_type_script_cells_page_2.objects.len(),
            "total size should be cellbase cells count (empty type script)"
        );

        // test get_transactions rpc
        let txs_page_1 = rpc
            .get_transactions(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                500.into(),
                None,
            )
            .unwrap();
        let txs_page_2 = rpc
            .get_transactions(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                500.into(),
                Some(txs_page_1.last_cursor),
            )
            .unwrap();

        assert_eq!(
            total_blocks as usize * 3 - 1,
            txs_page_1.objects.len() + txs_page_2.objects.len(),
            "total size should be cellbase tx count + total_block * 2 - 1 (genesis block only has one tx)"
        );

        let desc_txs_page_1 = rpc
            .get_transactions(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    ..Default::default()
                },
                IndexerOrder::Desc,
                500.into(),
                None,
            )
            .unwrap();
        let desc_txs_page_2 = rpc
            .get_transactions(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    ..Default::default()
                },
                IndexerOrder::Desc,
                500.into(),
                Some(desc_txs_page_1.last_cursor),
            )
            .unwrap();

        assert_eq!(
            total_blocks as usize * 3 - 1,
            desc_txs_page_1.objects.len() + desc_txs_page_2.objects.len(),
            "total size should be cellbase tx count + total_block * 2 - 1 (genesis block only has one tx)"
        );
        assert_eq!(
            desc_txs_page_1.objects.first().unwrap().tx_hash(),
            txs_page_2.objects.last().unwrap().tx_hash()
        );

        let filter_txs_page_1 = rpc
            .get_transactions(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    filter: Some(IndexerSearchKeyFilter {
                        block_range: Some(IndexerRange::new(100, 200)),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                200.into(),
                None,
            )
            .unwrap();

        let filter_txs_page_2 = rpc
            .get_transactions(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    filter: Some(IndexerSearchKeyFilter {
                        block_range: Some(IndexerRange::new(100, 200)),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                200.into(),
                Some(filter_txs_page_1.last_cursor),
            )
            .unwrap();

        assert_eq!(
            300,
            filter_txs_page_1.objects.len() + filter_txs_page_2.objects.len(),
            "total size should be filtered blocks count * 3 (100~199 * 3)"
        );

        // test get_transactions rpc group by tx hash
        let txs_page_1 = rpc
            .get_transactions(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    group_by_transaction: Some(true),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                500.into(),
                None,
            )
            .unwrap();
        let txs_page_2 = rpc
            .get_transactions(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    group_by_transaction: Some(true),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                500.into(),
                Some(txs_page_1.last_cursor),
            )
            .unwrap();

        assert_eq!(
            total_blocks as usize * 2,
            txs_page_1.objects.len() + txs_page_2.objects.len(),
            "total size should be cellbase tx count + total_block"
        );

        let desc_txs_page_1 = rpc
            .get_transactions(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    group_by_transaction: Some(true),
                    ..Default::default()
                },
                IndexerOrder::Desc,
                500.into(),
                None,
            )
            .unwrap();
        let desc_txs_page_2 = rpc
            .get_transactions(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    group_by_transaction: Some(true),
                    ..Default::default()
                },
                IndexerOrder::Desc,
                500.into(),
                Some(desc_txs_page_1.last_cursor),
            )
            .unwrap();

        assert_eq!(
            total_blocks as usize * 2,
            desc_txs_page_1.objects.len() + desc_txs_page_2.objects.len(),
            "total size should be cellbase tx count + total_block"
        );
        assert_eq!(
            desc_txs_page_1.objects.first().unwrap().tx_hash(),
            txs_page_2.objects.last().unwrap().tx_hash()
        );

        let filter_txs_page_1 = rpc
            .get_transactions(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    group_by_transaction: Some(true),
                    filter: Some(IndexerSearchKeyFilter {
                        block_range: Some(IndexerRange::new(100, 200)),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                150.into(),
                None,
            )
            .unwrap();

        let filter_txs_page_2 = rpc
            .get_transactions(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    group_by_transaction: Some(true),
                    filter: Some(IndexerSearchKeyFilter {
                        block_range: Some(IndexerRange::new(100, 200)),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                150.into(),
                Some(filter_txs_page_1.last_cursor),
            )
            .unwrap();

        assert_eq!(
            200,
            filter_txs_page_1.objects.len() + filter_txs_page_2.objects.len(),
            "total size should be filtered blocks count * 2 (100~199 * 2)"
        );

        // test get_cells_capacity rpc
        let capacity = rpc
            .get_cells_capacity(IndexerSearchKey {
                script: lock_script1.clone().into(),
                ..Default::default()
            })
            .unwrap()
            .unwrap();

        assert_eq!(
            1000 * 100000000 * (total_blocks + 1),
            capacity.capacity.value(),
            "cellbases + last block live cell"
        );

        let capacity = rpc
            .get_cells_capacity(IndexerSearchKey {
                script: lock_script2.into(),
                ..Default::default()
            })
            .unwrap()
            .unwrap();

        assert_eq!(
            2000 * 100000000,
            capacity.capacity.value(),
            "last block live cell"
        );

        // test get_cells rpc with tx-pool overlay
        let pool_tx = TransactionBuilder::default()
            .input(CellInput::new(OutPoint::new(pre_tx0.hash(), 0), 0))
            .output(
                CellOutputBuilder::default()
                    .capacity(capacity_bytes!(1000))
                    .lock(lock_script1.clone())
                    .type_(Some(type_script1))
                    .build(),
            )
            .output_data(Bytes::default())
            .build();
        pool.write().unwrap().new_transaction(&pool_tx);

        let cells_page_1 = rpc
            .get_cells(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                150.into(),
                None,
            )
            .unwrap();
        let cells_page_2 = rpc
            .get_cells(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                150.into(),
                Some(cells_page_1.last_cursor),
            )
            .unwrap();

        assert_eq!(
            total_blocks as usize,
            cells_page_1.objects.len() + cells_page_2.objects.len(),
            "total size should be cellbase cells count (last block live cell was consumed by a pending tx in the pool)"
        );

        // test get_cells_capacity rpc with tx-pool overlay
        let capacity = rpc
            .get_cells_capacity(IndexerSearchKey {
                script: lock_script1.into(),
                ..Default::default()
            })
            .unwrap()
            .unwrap();

        assert_eq!(
            1000 * 100000000 * total_blocks,
            capacity.capacity.value(),
            "cellbases (last block live cell was consumed by a pending tx in the pool)"
        );
    }

    #[test]
    fn script_search_mode_rpc() {
        let store = new_store("script_search_mode_rpc");
        let indexer = Indexer::new(store.clone(), 10, 100, None, CustomFilters::new(None, None));
        let rpc = IndexerHandle {
            store,
            pool: None,
            request_limit: usize::MAX,
            timeout_limit: Duration::from_secs(u64::MAX),
        };

        // setup test data
        let lock_script1 = ScriptBuilder::default()
            .code_hash(H256(rand::random()))
            .hash_type(ScriptHashType::Type)
            .args(Bytes::from(b"lock_script1".to_vec()))
            .build();

        let lock_script11 = ScriptBuilder::default()
            .code_hash(lock_script1.code_hash())
            .hash_type(ScriptHashType::Type)
            .args(Bytes::from(b"lock_script11".to_vec()))
            .build();

        let type_script1 = ScriptBuilder::default()
            .code_hash(H256(rand::random()))
            .hash_type(ScriptHashType::Data)
            .args(Bytes::from(b"type_script1".to_vec()))
            .build();

        let type_script11 = ScriptBuilder::default()
            .code_hash(type_script1.code_hash())
            .hash_type(ScriptHashType::Data)
            .args(Bytes::from(b"type_script11".to_vec()))
            .build();

        let cellbase0 = TransactionBuilder::default()
            .input(CellInput::new_cellbase_input(0))
            .witness(Script::default().into_witness())
            .output(
                CellOutputBuilder::default()
                    .capacity(capacity_bytes!(1000))
                    .lock(lock_script1.clone())
                    .build(),
            )
            .output_data(Bytes::default())
            .build();

        let tx00 = TransactionBuilder::default()
            .output(
                CellOutputBuilder::default()
                    .capacity(capacity_bytes!(1000))
                    .lock(lock_script1.clone())
                    .type_(Some(type_script1.clone()))
                    .build(),
            )
            .output_data(Bytes::default())
            .build();

        let tx01 = TransactionBuilder::default()
            .output(
                CellOutputBuilder::default()
                    .capacity(capacity_bytes!(2000))
                    .lock(lock_script11.clone())
                    .type_(Some(type_script11.clone()))
                    .build(),
            )
            .output_data(Bytes::default())
            .build();

        let block0 = BlockBuilder::default()
            .transaction(cellbase0)
            .transaction(tx00.clone())
            .transaction(tx01.clone())
            .header(HeaderBuilder::default().number(0).build())
            .build();

        indexer.append(&block0).unwrap();

        let (mut pre_tx0, mut pre_tx1, mut pre_block) = (tx00, tx01, block0);
        let total_blocks = 255;
        for i in 1..total_blocks {
            let cellbase = TransactionBuilder::default()
                .input(CellInput::new_cellbase_input(i + 1))
                .witness(Script::default().into_witness())
                .output(
                    CellOutputBuilder::default()
                        .capacity(capacity_bytes!(1000))
                        .lock(lock_script1.clone())
                        .build(),
                )
                .output_data(Bytes::from(i.to_string()))
                .build();

            pre_tx0 = TransactionBuilder::default()
                .input(CellInput::new(OutPoint::new(pre_tx0.hash(), 0), 0))
                .output(
                    CellOutputBuilder::default()
                        .capacity(capacity_bytes!(1000))
                        .lock(lock_script1.clone())
                        .type_(Some(type_script1.clone()))
                        .build(),
                )
                .output_data(Bytes::default())
                .build();

            pre_tx1 = TransactionBuilder::default()
                .input(CellInput::new(OutPoint::new(pre_tx1.hash(), 0), 0))
                .output(
                    CellOutputBuilder::default()
                        .capacity(capacity_bytes!(2000))
                        .lock(lock_script11.clone())
                        .type_(Some(type_script11.clone()))
                        .build(),
                )
                .output_data(Bytes::default())
                .build();

            pre_block = BlockBuilder::default()
                .transaction(cellbase)
                .transaction(pre_tx0.clone())
                .transaction(pre_tx1.clone())
                .header(
                    HeaderBuilder::default()
                        .number(pre_block.number() + 1)
                        .parent_hash(pre_block.hash())
                        .epoch(EpochNumberWithFraction::new(
                            pre_block.number() + 1,
                            pre_block.number(),
                            1000,
                        ))
                        .build(),
                )
                .build();

            indexer.append(&pre_block).unwrap();
        }

        // test get_cells rpc with prefix search mode
        let cells = rpc
            .get_cells(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                1000.into(),
                None,
            )
            .unwrap();

        assert_eq!(
            total_blocks as usize + 2,
            cells.objects.len(),
            "total size should be cellbase cells count + 2 (last block live cell: lock_script1 and lock_script11)"
        );

        // test get_cells rpc with exact search mode
        let cells = rpc
            .get_cells(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    script_search_mode: Some(IndexerSearchMode::Exact),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                1000.into(),
                None,
            )
            .unwrap();

        assert_eq!(
            total_blocks as usize + 1,
            cells.objects.len(),
            "total size should be cellbase cells count + 1 (last block live cell: lock_script1)"
        );

        // test get_transactions rpc with exact search mode
        let txs = rpc
            .get_transactions(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    script_search_mode: Some(IndexerSearchMode::Exact),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                1000.into(),
                None,
            )
            .unwrap();

        assert_eq!(
            total_blocks as usize * 3 - 1,
            txs.objects.len(),
            "total size should be cellbase tx count + total_block * 2 - 1 (genesis block only has one tx)"
        );

        // test get_transactions rpc group by tx hash with exact search mode
        let txs = rpc
            .get_transactions(
                IndexerSearchKey {
                    script: lock_script1.clone().into(),
                    script_search_mode: Some(IndexerSearchMode::Exact),
                    group_by_transaction: Some(true),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                1000.into(),
                None,
            )
            .unwrap();

        assert_eq!(
            total_blocks as usize * 2,
            txs.objects.len(),
            "total size should be cellbase tx count + total_block"
        );

        // test get_cells_capacity rpc with exact search mode
        let capacity = rpc
            .get_cells_capacity(IndexerSearchKey {
                script: lock_script1.clone().into(),
                script_search_mode: Some(IndexerSearchMode::Exact),
                ..Default::default()
            })
            .unwrap()
            .unwrap();

        assert_eq!(
            1000 * 100000000 * (total_blocks + 1),
            capacity.capacity.value(),
            "cellbases + last block live cell"
        );

        // test get_cells_capacity rpc with prefix search mode (by default)
        let capacity = rpc
            .get_cells_capacity(IndexerSearchKey {
                script: lock_script1.into(),
                ..Default::default()
            })
            .unwrap()
            .unwrap();

        assert_eq!(
            1000 * 100000000 * (total_blocks + 1) + 2000 * 100000000,
            capacity.capacity.value()
        );
    }

    #[test]
    fn test_request_limit() {
        let store = new_store("script_search_mode_rpc");
        let rpc = IndexerHandle {
            store,
            pool: None,
            request_limit: 2,
            timeout_limit: Duration::from_secs(u64::MAX),
        };

        let lock_script1 = ScriptBuilder::default()
            .code_hash(H256(rand::random()))
            .hash_type(ScriptHashType::Type)
            .args(Bytes::from(b"lock_script1".to_vec()))
            .build();
        let data = [0u8; 7];
        let res = rpc.get_cells(
            IndexerSearchKey {
                script: lock_script1.into(),
                filter: Some(IndexerSearchKeyFilter {
                    output_data: Some(JsonBytes::from_vec(data.to_vec())),
                    output_data_filter_mode: Some(IndexerSearchMode::Prefix),
                    ..Default::default()
                }),
                ..Default::default()
            },
            IndexerOrder::Asc,
            1000.into(),
            None,
        );
        assert!(res.is_err())
    }

    #[test]
    fn output_data_filter_mode_rpc() {
        let store = new_store("script_search_mode_rpc");
        let indexer = Indexer::new(store.clone(), 10, 100, None, CustomFilters::new(None, None));
        let rpc = IndexerHandle {
            store,
            pool: None,
            request_limit: usize::MAX,
            timeout_limit: Duration::from_secs(u64::MAX),
        };

        // setup test data
        let lock_script1 = ScriptBuilder::default()
            .code_hash(H256(rand::random()))
            .hash_type(ScriptHashType::Type)
            .args(Bytes::from(b"lock_script1".to_vec()))
            .build();

        let lock_script11 = ScriptBuilder::default()
            .code_hash(lock_script1.code_hash())
            .hash_type(ScriptHashType::Type)
            .args(Bytes::from(b"lock_script11".to_vec()))
            .build();

        let type_script1 = ScriptBuilder::default()
            .code_hash(H256(rand::random()))
            .hash_type(ScriptHashType::Data)
            .args(Bytes::from(b"type_script1".to_vec()))
            .build();

        let type_script11 = ScriptBuilder::default()
            .code_hash(type_script1.code_hash())
            .hash_type(ScriptHashType::Data)
            .args(Bytes::from(b"type_script11".to_vec()))
            .build();

        let cellbase0 = TransactionBuilder::default()
            .input(CellInput::new_cellbase_input(0))
            .witness(Script::default().into_witness())
            .output(
                CellOutputBuilder::default()
                    .capacity(capacity_bytes!(1000))
                    .lock(lock_script1.clone())
                    .build(),
            )
            .output_data(Bytes::default())
            .build();

        let tx00 = TransactionBuilder::default()
            .output(
                CellOutputBuilder::default()
                    .capacity(capacity_bytes!(1000))
                    .lock(lock_script1)
                    .type_(Some(type_script1))
                    .build(),
            )
            .output_data(Bytes::default())
            .build();

        let data = hex_decode_array::<7>(b"62e907b15cbfaa").unwrap();
        let tx01 = TransactionBuilder::default()
            .output(
                CellOutputBuilder::default()
                    .capacity(capacity_bytes!(2000))
                    .lock(lock_script11.clone())
                    .type_(Some(type_script11))
                    .build(),
            )
            .output_data(data.to_vec())
            .build();

        let block0 = BlockBuilder::default()
            .transaction(cellbase0)
            .transaction(tx00)
            .transaction(tx01)
            .header(HeaderBuilder::default().number(0).build())
            .build();

        indexer.append(&block0).unwrap();

        // test get_cells rpc with output_data Prefix search mode
        let data = hex_decode_array::<1>(b"62").unwrap();
        let cells = rpc
            .get_cells(
                IndexerSearchKey {
                    script: lock_script11.clone().into(),
                    filter: Some(IndexerSearchKeyFilter {
                        output_data: Some(JsonBytes::from_vec(data.to_vec())),
                        output_data_filter_mode: Some(IndexerSearchMode::Prefix),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                1000.into(),
                None,
            )
            .unwrap();
        assert_eq!(1, cells.objects.len(),);

        // test get_cells rpc with output_data Prefix search mode
        let cells = rpc
            .get_cells(
                IndexerSearchKey {
                    script: lock_script11.clone().into(),
                    filter: Some(IndexerSearchKeyFilter {
                        output_data: Some(JsonBytes::from_vec(vec![])),
                        output_data_filter_mode: Some(IndexerSearchMode::Prefix),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                1000.into(),
                None,
            )
            .unwrap();
        assert_eq!(1, cells.objects.len(),);

        // test get_cells rpc with output_data Partial search mode
        let data = hex_decode_array::<3>(b"e907b1").unwrap();
        let cells = rpc
            .get_cells(
                IndexerSearchKey {
                    script: lock_script11.clone().into(),
                    filter: Some(IndexerSearchKeyFilter {
                        output_data: Some(JsonBytes::from_vec(data.to_vec())),
                        output_data_filter_mode: Some(IndexerSearchMode::Partial),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                1000.into(),
                None,
            )
            .unwrap();
        assert_eq!(1, cells.objects.len(),);

        // test get_cells rpc with output_data Exact search mode
        let data = hex_decode_array::<7>(b"62e907b15cbfaa").unwrap();
        let cells = rpc
            .get_cells(
                IndexerSearchKey {
                    script: lock_script11.clone().into(),
                    filter: Some(IndexerSearchKeyFilter {
                        output_data: Some(JsonBytes::from_vec(data.to_vec())),
                        output_data_filter_mode: Some(IndexerSearchMode::Exact),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                1000.into(),
                None,
            )
            .unwrap();
        assert_eq!(1, cells.objects.len(),);

        // test get_cells rpc with output_data Partial search mode
        let cells = rpc
            .get_cells(
                IndexerSearchKey {
                    script: lock_script11.clone().into(),
                    filter: Some(IndexerSearchKeyFilter {
                        output_data: Some(JsonBytes::from_vec(vec![])),
                        output_data_filter_mode: Some(IndexerSearchMode::Partial),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                IndexerOrder::Asc,
                1000.into(),
                None,
            )
            .unwrap();
        assert_eq!(1, cells.objects.len(),);

        // test get_cells_capacity rpc with output_data Exact search mode
        let data = hex_decode_array::<7>(b"62e907b15cbfaa").unwrap();
        let cells_capacity = rpc
            .get_cells_capacity(IndexerSearchKey {
                script: lock_script11.clone().into(),
                filter: Some(IndexerSearchKeyFilter {
                    output_data: Some(JsonBytes::from_vec(data.to_vec())),
                    output_data_filter_mode: Some(IndexerSearchMode::Exact),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        let capacity: u64 = cells_capacity.unwrap().capacity.into();
        assert_eq!(200000000000, capacity);

        // test get_cells_capacity rpc with output_data Prefix search mode
        let data = hex_decode_array::<6>(b"62e907b15cbf").unwrap();
        let cells_capacity = rpc
            .get_cells_capacity(IndexerSearchKey {
                script: lock_script11.clone().into(),
                filter: Some(IndexerSearchKeyFilter {
                    output_data: Some(JsonBytes::from_vec(data.to_vec())),
                    output_data_filter_mode: Some(IndexerSearchMode::Prefix),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        let capacity: u64 = cells_capacity.unwrap().capacity.into();
        assert_eq!(200000000000, capacity);

        // test get_cells_capacity rpc with output_data Prefix search mode
        let cells_capacity = rpc
            .get_cells_capacity(IndexerSearchKey {
                script: lock_script11.clone().into(),
                filter: Some(IndexerSearchKeyFilter {
                    output_data: Some(JsonBytes::from_vec(vec![])),
                    output_data_filter_mode: Some(IndexerSearchMode::Prefix),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        let capacity: u64 = cells_capacity.unwrap().capacity.into();
        assert_eq!(200000000000, capacity);

        // test get_cells_capacity rpc with output_data Partial search mode
        let data = hex_decode_array::<2>(b"5cbf").unwrap();
        let cells_capacity = rpc
            .get_cells_capacity(IndexerSearchKey {
                script: lock_script11.clone().into(),
                filter: Some(IndexerSearchKeyFilter {
                    output_data: Some(JsonBytes::from_vec(data.to_vec())),
                    output_data_filter_mode: Some(IndexerSearchMode::Partial),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        let capacity: u64 = cells_capacity.unwrap().capacity.into();
        assert_eq!(200000000000, capacity);

        // test get_cells_capacity rpc with output_data Partial search mode
        let cells_capacity = rpc
            .get_cells_capacity(IndexerSearchKey {
                script: lock_script11.into(),
                filter: Some(IndexerSearchKeyFilter {
                    output_data: Some(JsonBytes::from_vec(vec![])),
                    output_data_filter_mode: Some(IndexerSearchMode::Partial),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        let capacity: u64 = cells_capacity.unwrap().capacity.into();
        assert_eq!(200000000000, capacity);
    }

    #[test]
    fn max_args_len_order_rpc() {
        for args_len in [MAX_PREFIX_SEARCH_SIZE, MAX_PREFIX_SEARCH_SIZE - 1] {
            let store = new_store("max_args_len_order_rpc");
            let indexer =
                Indexer::new(store.clone(), 10, 100, None, CustomFilters::new(None, None));
            let rpc = IndexerHandle {
                store,
                pool: None,
                request_limit: usize::MAX,
                timeout_limit: Duration::from_secs(u64::MAX),
            };

            let lock_script = ScriptBuilder::default()
                .code_hash(H256(rand::random()))
                .hash_type(ScriptHashType::Type)
                .args(Bytes::from(vec![0x11; args_len]))
                .build();
            let output = CellOutputBuilder::default()
                .capacity(capacity_bytes!(1000))
                .lock(lock_script.clone())
                .build();

            let cellbase0 = TransactionBuilder::default()
                .input(CellInput::new_cellbase_input(0))
                .witness(Script::default().into_witness())
                .output(output.clone())
                .output_data(Bytes::default())
                .build();

            let tx00 = TransactionBuilder::default()
                .output(output.clone())
                .output_data(Bytes::default())
                .output(output)
                .output_data(Bytes::default())
                .build();

            let block0 = BlockBuilder::default()
                .transaction(cellbase0)
                .transaction(tx00)
                .header(HeaderBuilder::default().number(0).build())
                .build();

            indexer.append(&block0).unwrap();

            for mode in [IndexerSearchMode::Prefix, IndexerSearchMode::Exact] {
                let search_key = || IndexerSearchKey {
                    script: lock_script.clone().into(),
                    script_search_mode: Some(mode),
                    ..Default::default()
                };

                let get_cells = |order: IndexerOrder| {
                    rpc.get_cells(search_key(), order, 100.into(), None)
                        .unwrap()
                        .objects
                        .into_iter()
                        .map(|cell| cell.out_point)
                        .collect::<Vec<_>>()
                };
                let asc = get_cells(IndexerOrder::Asc);
                let mut desc = get_cells(IndexerOrder::Desc);
                desc.reverse();
                assert_eq!(3, asc.len(), "get_cells asc, args len {args_len}");
                assert_eq!(asc, desc, "get_cells desc, args len {args_len}");

                let get_transactions = |order: IndexerOrder| {
                    rpc.get_transactions(search_key(), order, 100.into(), None)
                        .unwrap()
                        .objects
                        .into_iter()
                        .map(|tx| tx.tx_hash())
                        .collect::<Vec<_>>()
                };
                let asc = get_transactions(IndexerOrder::Asc);
                let mut desc = get_transactions(IndexerOrder::Desc);
                desc.reverse();
                assert_eq!(3, asc.len(), "get_transactions asc, args len {args_len}");
                assert_eq!(asc, desc, "get_transactions desc, args len {args_len}");
            }
        }
    }

    #[test]
    fn desc_from_key_len() {
        let from_key = |args_len: usize, after_cursor: Option<JsonBytes>| {
            let script = ScriptBuilder::default()
                .args(Bytes::from(vec![0x11; args_len]))
                .build();
            let search_key = IndexerSearchKey {
                script: script.into(),
                ..Default::default()
            };
            build_query_options(
                &search_key,
                KeyPrefix::CellLockScript,
                KeyPrefix::CellTypeScript,
                IndexerOrder::Desc,
                after_cursor,
            )
        };

        for args_len in [0, MAX_PREFIX_SEARCH_SIZE - 1, MAX_PREFIX_SEARCH_SIZE] {
            let (prefix, from_key, _, skip) = from_key(args_len, None).unwrap();
            let padding = from_key.strip_prefix(prefix.as_slice()).unwrap();
            assert_eq!(
                MAX_PREFIX_SEARCH_SIZE - args_len + MAX_KEY_SUFFIX_SIZE,
                padding.len()
            );
            assert!(padding.iter().all(|byte| *byte == 0xff));
            assert_eq!(0, skip);
        }

        let cursor = JsonBytes::from_vec(vec![0x22; 8]);
        let (_, from_key_with_cursor, _, skip) =
            from_key(MAX_PREFIX_SEARCH_SIZE, Some(cursor.clone())).unwrap();
        assert_eq!(cursor.as_bytes(), from_key_with_cursor.as_slice());
        assert_eq!(1, skip);

        assert!(from_key(MAX_PREFIX_SEARCH_SIZE + 1, None).is_err());
    }

    // the highest key a script can have: 16 0xff bytes, then the cell type
    #[test]
    fn max_key_suffix_order_rpc() {
        let store = new_store("max_key_suffix_order_rpc");
        let script = ScriptBuilder::default()
            .code_hash(H256(rand::random()))
            .hash_type(ScriptHashType::Type)
            .args(Bytes::from(vec![0xff; MAX_PREFIX_SEARCH_SIZE]))
            .build();
        let tx_hash = H256(rand::random()).into();

        let mut batch = store.batch().unwrap();
        for key in [Key::TxLockScript, Key::TxTypeScript] {
            batch
                .put_kv(
                    key(
                        &script,
                        u64::MAX,
                        u32::MAX,
                        u32::MAX,
                        indexer::CellType::Output,
                    ),
                    Value::TxHash(&tx_hash),
                )
                .unwrap();
        }
        batch.commit().unwrap();

        let rpc = IndexerHandle {
            store,
            pool: None,
            request_limit: usize::MAX,
            timeout_limit: Duration::from_secs(u64::MAX),
        };
        let count = |script_type, mode, order| {
            let search_key = IndexerSearchKey {
                script: script.clone().into(),
                script_type,
                script_search_mode: Some(mode),
                ..Default::default()
            };
            rpc.get_transactions(search_key, order, 100.into(), None)
                .unwrap()
                .objects
                .len()
        };
        for mode in [IndexerSearchMode::Prefix, IndexerSearchMode::Exact] {
            assert_eq!(1, count(IndexerScriptType::Lock, mode, IndexerOrder::Asc));
            assert_eq!(1, count(IndexerScriptType::Lock, mode, IndexerOrder::Desc));
            assert_eq!(1, count(IndexerScriptType::Type, mode, IndexerOrder::Asc));
            assert_eq!(1, count(IndexerScriptType::Type, mode, IndexerOrder::Desc));
        }
    }
}
