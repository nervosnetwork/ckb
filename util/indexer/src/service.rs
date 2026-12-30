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
                } else if key.len() < prefix.len() + 16 {
                    // Prefix match mode, the matched bytes must not extend into BlockNumber (8) + TxIndex (4) + OutputIndex (4)
                    return None;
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
                } else if key.len() < prefix.len() + 17 {
                    // Prefix match mode, the matched bytes must not extend into BlockNumber (8) + TxIndex (4) + CellIndex (4) + CellType (1)
                    continue;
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
                    } else if key.len() < prefix.len() + 17 {
                        // Prefix match mode, the matched bytes must not extend into BlockNumber (8) + TxIndex (4) + CellIndex (4) + CellType (1)
                        return None;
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
                } else if key.len() < prefix.len() + 16 {
                    // Prefix match mode, the matched bytes must not extend into BlockNumber (8) + TxIndex (4) + OutputIndex (4)
                    return None;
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
                        vec![0xff; MAX_PREFIX_SEARCH_SIZE - args_len],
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
mod tests;
