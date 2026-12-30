use super::*;
use crate::store::RocksdbStore;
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
fn prefix_search_does_not_match_into_positional_suffix() {
    let store: RocksdbStore = new_store("prefix_search_suffix");
    let indexer = Indexer::new(store.clone(), 10, 100, None, CustomFilters::new(None, None));
    let rpc = IndexerHandle {
        store,
        pool: None,
        request_limit: usize::MAX,
        timeout_limit: Duration::from_secs(u64::MAX),
    };

    let code_hash = H256(rand::random());
    let lock_script = |args: &[u8]| {
        ScriptBuilder::default()
            .code_hash(code_hash.clone())
            .hash_type(ScriptHashType::Type)
            .args(Bytes::from(args.to_vec()))
            .build()
    };
    // the key of a cell locked by `short_lock` at block 0 is
    // `short_lock || 0u64 (BlockNumber) || 0u32 (TxIndex) || 0u32 (OutputIndex)`
    let short_lock = lock_script(b"lock");
    let query_lock = lock_script(b"lock\x00\x00\x00\x00");
    let long_lock = lock_script(b"lock\x00\x00\x00\x00\x01");

    let cellbase = TransactionBuilder::default()
        .input(CellInput::new_cellbase_input(0))
        .witness(Script::default().into_witness())
        .output(
            CellOutputBuilder::default()
                .capacity(capacity_bytes!(1000))
                .lock(short_lock)
                .build(),
        )
        .output_data(Bytes::default())
        .output(
            CellOutputBuilder::default()
                .capacity(capacity_bytes!(2000))
                .lock(long_lock.clone())
                .build(),
        )
        .output_data(Bytes::default())
        .build();
    let block = BlockBuilder::default()
        .transaction(cellbase)
        .header(HeaderBuilder::default().number(0).build())
        .build();
    indexer.append(&block).unwrap();

    let search_key = |group_by_transaction| IndexerSearchKey {
        script: query_lock.clone().into(),
        group_by_transaction,
        ..Default::default()
    };

    // only the cell whose lock args really start with the query args is returned
    let cells = rpc
        .get_cells(search_key(None), IndexerOrder::Asc, 100.into(), None)
        .unwrap();
    assert_eq!(1, cells.objects.len());
    assert_eq!(
        long_lock,
        packed::Script::from(cells.objects[0].output.lock.clone())
    );

    let capacity = rpc.get_cells_capacity(search_key(None)).unwrap().unwrap();
    assert_eq!(capacity_bytes!(2000).as_u64(), capacity.capacity.value());

    let txs = rpc
        .get_transactions(search_key(None), IndexerOrder::Asc, 100.into(), None)
        .unwrap();
    assert_eq!(1, txs.objects.len());
    if let IndexerTx::Ungrouped(tx) = &txs.objects[0] {
        assert_eq!(1, tx.io_index.value());
    } else {
        panic!("expected ungrouped tx");
    }

    let txs = rpc
        .get_transactions(search_key(Some(true)), IndexerOrder::Asc, 100.into(), None)
        .unwrap();
    assert_eq!(1, txs.objects.len());
    if let IndexerTx::Grouped(tx) = &txs.objects[0] {
        assert_eq!(1, tx.cells.len());
        assert_eq!(1, tx.cells[0].1.value());
    } else {
        panic!("expected grouped tx");
    }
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

    let output_data: packed::Bytes = cells_page_1.objects[10].output_data.clone().unwrap().into();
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
