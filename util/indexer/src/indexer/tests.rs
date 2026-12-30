use super::*;
use crate::store::RocksdbStore;
use ckb_types::{
    H256,
    bytes::Bytes,
    core::{
        BlockBuilder, Capacity, EpochNumberWithFraction, HeaderBuilder, ScriptHashType,
        TransactionBuilder, capacity_bytes,
    },
    packed::{CellInput, CellOutputBuilder, OutPoint, ScriptBuilder},
};

const KEEP_NUM: u64 = 10;

impl<S: Store> Indexer<S> {
    /// Return block hash by specified block_number
    pub(crate) fn get_block_hash(
        &self,
        block_number: BlockNumber,
    ) -> Result<Option<Byte32>, Error> {
        let mut key_prefix_header = vec![KeyPrefix::Header as u8];
        key_prefix_header.extend_from_slice(&block_number.to_be_bytes());
        Ok(
            match self
                .store
                .iter(&key_prefix_header, IteratorDirection::Forward)?
                .next()
            {
                Some((key, _v)) if key.starts_with(&key_prefix_header) => {
                    Some(Byte32::from_slice(&key[9..41]).expect("stored block key"))
                }
                _ => None,
            },
        )
    }
}

fn new_indexer<S: Store>(prefix: &str) -> Indexer<S> {
    let tmp_dir = tempfile::Builder::new().prefix(prefix).tempdir().unwrap();
    let store = S::new(&S::default_options(), tmp_dir.path().to_str().unwrap());
    Indexer::new(store, KEEP_NUM, 1, None, CustomFilters::new(None, None))
}

#[test]
fn append_and_rollback_to_empty() {
    let indexer = new_indexer::<RocksdbStore>("append_and_rollback_to_empty");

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
                .lock(lock_script1)
                .type_(Some(type_script1))
                .build(),
        )
        .output_data(Bytes::default())
        .build();

    let tx01 = TransactionBuilder::default()
        .output(
            CellOutputBuilder::default()
                .capacity(capacity_bytes!(2000))
                .lock(lock_script2)
                .type_(Some(type_script2))
                .build(),
        )
        .output_data(Bytes::default())
        .build();

    let block0 = BlockBuilder::default()
        .transaction(cellbase0)
        .transaction(tx00)
        .transaction(tx01)
        .header(HeaderBuilder::default().number(0).build())
        .build();

    indexer.append(&block0).unwrap();

    let (tip_number, tip_hash) = indexer.tip().unwrap().unwrap();
    assert_eq!(0, tip_number);
    assert_eq!(block0.hash(), tip_hash);

    indexer.rollback().unwrap();

    // tip should be None and store should be empty;
    assert!(indexer.tip().unwrap().is_none());
    let mut iter = indexer.store.iter([], IteratorDirection::Forward).unwrap();
    assert!(iter.next().is_none());
}

#[test]
fn append_two_blocks_and_rollback_one() {
    let indexer = new_indexer::<RocksdbStore>("append_two_blocks_and_rollback_one");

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

    // tx00's output is spent by block1
    let out_point = OutPoint::new(tx00.hash(), 0);
    let live_key = Key::OutPoint(&out_point).into_vec();
    let consumed_key = Key::ConsumedOutPoint(1, &out_point).into_vec();
    let cell = indexer.store.get(&live_key).unwrap();
    assert!(cell.is_some());
    assert_eq!(None, indexer.store.get(&consumed_key).unwrap());

    let cellbase1 = TransactionBuilder::default()
        .input(CellInput::new_cellbase_input(1))
        .witness(Script::default().into_witness())
        .output(
            CellOutputBuilder::default()
                .capacity(capacity_bytes!(1000))
                .lock(lock_script1.clone())
                .build(),
        )
        .output_data(Bytes::default())
        .build();

    let tx10 = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::new(tx00.hash(), 0), 0))
        .output(
            CellOutputBuilder::default()
                .capacity(capacity_bytes!(1000))
                .lock(lock_script1.clone())
                .type_(Some(type_script1))
                .build(),
        )
        .output_data(Bytes::default())
        .build();

    let tx11 = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::new(tx01.hash(), 0), 0))
        .output(
            CellOutputBuilder::default()
                .capacity(capacity_bytes!(2000))
                .lock(lock_script2)
                .type_(Some(type_script2))
                .build(),
        )
        .output_data(Bytes::default())
        .build();

    let block1 = BlockBuilder::default()
        .transaction(cellbase1)
        .transaction(tx10)
        .transaction(tx11)
        .header(
            HeaderBuilder::default()
                .number(1)
                .parent_hash(block0.hash())
                .epoch(EpochNumberWithFraction::new(
                    block0.number() + 1,
                    block0.number(),
                    1000,
                ))
                .build(),
        )
        .build();

    indexer.append(&block1).unwrap();
    assert_eq!(None, indexer.store.get(&live_key).unwrap());
    assert_eq!(cell, indexer.store.get(&consumed_key).unwrap());
    let (tip_number, tip_hash) = indexer.tip().unwrap().unwrap();
    assert_eq!(1, tip_number);
    assert_eq!(block1.hash(), tip_hash);
    assert_eq!(
        3, // cellbase0, cellbase1, tx10
        indexer
            .get_live_cells_by_lock_script(&lock_script1)
            .unwrap()
            .len()
    );
    assert_eq!(
        5, //cellbase0, cellbase1, tx00 (output), tx10(input and output)
        indexer
            .get_transactions_by_lock_script(&lock_script1)
            .unwrap()
            .len()
    );

    indexer.rollback().unwrap();
    assert_eq!(cell, indexer.store.get(&live_key).unwrap());
    assert_eq!(None, indexer.store.get(&consumed_key).unwrap());
    let (tip_number, tip_hash) = indexer.tip().unwrap().unwrap();
    assert_eq!(0, tip_number);
    assert_eq!(block0.hash(), tip_hash);
    assert_eq!(
        2, //cellbase0, tx00
        indexer
            .get_live_cells_by_lock_script(&lock_script1)
            .unwrap()
            .len()
    );
    assert_eq!(
        2, //cellbase0, tx00 (output)
        indexer
            .get_transactions_by_lock_script(&lock_script1)
            .unwrap()
            .len()
    );
}

#[test]
fn consume_output_in_same_block() {
    let indexer = new_indexer::<RocksdbStore>("consume_output_in_same_block");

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
        .transaction(cellbase0.clone())
        .transaction(tx00.clone())
        .transaction(tx01.clone())
        .header(HeaderBuilder::default().number(0).build())
        .build();
    indexer.append(&block0).unwrap();

    let cellbase1 = TransactionBuilder::default()
        .input(CellInput::new_cellbase_input(1))
        .witness(Script::default().into_witness())
        .output(
            CellOutputBuilder::default()
                .capacity(capacity_bytes!(1000))
                .lock(lock_script1.clone())
                .build(),
        )
        .output_data(Bytes::default())
        .build();

    let tx10 = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::new(tx00.hash(), 0), 0))
        .output(
            CellOutputBuilder::default()
                .capacity(capacity_bytes!(1000))
                .lock(lock_script1.clone())
                .type_(Some(type_script1))
                .build(),
        )
        .output_data(Bytes::default())
        .build();

    let tx11 = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::new(tx01.hash(), 0), 0))
        .output(
            CellOutputBuilder::default()
                .capacity(capacity_bytes!(2000))
                .lock(lock_script2.clone())
                .type_(Some(type_script2.clone()))
                .build(),
        )
        .output_data(Bytes::default())
        .build();

    let tx12 = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::new(tx11.hash(), 0), 0))
        .output(
            CellOutputBuilder::default()
                .capacity(capacity_bytes!(2000))
                .lock(lock_script2.clone())
                .type_(Some(type_script2))
                .build(),
        )
        .output_data(Bytes::default())
        .build();

    let block1 = BlockBuilder::default()
        .transaction(cellbase1)
        .transaction(tx10)
        .transaction(tx11)
        .transaction(tx12)
        .header(
            HeaderBuilder::default()
                .number(1)
                .parent_hash(block0.hash())
                .epoch(EpochNumberWithFraction::new(
                    block0.number() + 1,
                    block0.number(),
                    1000,
                ))
                .build(),
        )
        .build();

    indexer.append(&block1).unwrap();
    assert_eq!(
        1, // tx12
        indexer
            .get_live_cells_by_lock_script(&lock_script2)
            .unwrap()
            .len()
    );
    assert_eq!(
        5, // tx01 (output), tx11 (input / output), tx12 (input / output)
        indexer
            .get_transactions_by_lock_script(&lock_script2)
            .unwrap()
            .len()
    );

    indexer.rollback().unwrap();
    let live_cells = indexer
        .get_live_cells_by_lock_script(&lock_script1)
        .unwrap();
    //cellbase0, tx00
    assert_eq!(
        vec![
            OutPoint::new(cellbase0.hash(), 0),
            OutPoint::new(tx00.hash(), 0)
        ],
        live_cells
    );

    let transactions = indexer
        .get_transactions_by_lock_script(&lock_script1)
        .unwrap();

    //cellbase0, tx00
    assert_eq!(vec![cellbase0.hash(), tx00.hash(),], transactions);
}

#[test]
fn prune() {
    let indexer = new_indexer::<RocksdbStore>("prune");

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

    for i in 0..20 {
        let cellbase = TransactionBuilder::default()
            .input(CellInput::new_cellbase_input(i + 1))
            .witness(Script::default().into_witness())
            .output(
                CellOutputBuilder::default()
                    .capacity(capacity_bytes!(1000))
                    .lock(lock_script1.clone())
                    .build(),
            )
            .output_data(Bytes::default())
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

    let key_prefix = [KeyPrefix::ConsumedOutPoint as u8];
    let stored_consumed_out_points = indexer
        .store
        .iter(key_prefix, IteratorDirection::Forward)
        .unwrap()
        .take_while(|(key, _value)| key.starts_with(&key_prefix))
        .count();
    // 12 blocks
    assert_eq!(24, stored_consumed_out_points);

    let key_prefix = [KeyPrefix::TxHash as u8];
    let stored_tx_hashes = indexer
        .store
        .iter(key_prefix, IteratorDirection::Forward)
        .unwrap()
        .take_while(|(key, _value)| key.starts_with(&key_prefix))
        .count();
    // 12 blocks, 3 txs per block
    assert_eq!(36, stored_tx_hashes);
}

// This case is to test whether the prune boundary affects the rollback history block
#[test]
fn prune_bound() {
    let indexer = new_indexer::<RocksdbStore>("prune");

    let lock_script1 = ScriptBuilder::default()
        .code_hash(H256(rand::random()))
        .hash_type(ScriptHashType::Data)
        .args(Bytes::from(b"lock_script1".to_vec()))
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

    let block0 = BlockBuilder::default()
        .transaction(cellbase0)
        .header(HeaderBuilder::default().number(0).build())
        .build();

    indexer.append(&block0).unwrap();

    let mut pre_block = block0;

    for i in 0..20 {
        let cellbase = TransactionBuilder::default()
            .input(CellInput::new_cellbase_input(i + 1))
            .witness(Script::default().into_witness())
            .output(
                CellOutputBuilder::default()
                    .capacity(capacity_bytes!(1000))
                    .lock(lock_script1.clone())
                    .build(),
            )
            .output_data(Bytes::default())
            .build();

        pre_block = BlockBuilder::default()
            .transaction(cellbase)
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

    let (tip_number, _) = indexer.tip().unwrap().unwrap();
    let longest_fork_number = tip_number.saturating_sub(KEEP_NUM);
    let rollback_start = indexer.get_block_hash(longest_fork_number);
    assert!(rollback_start.is_ok());
    assert!(rollback_start.unwrap().is_some());
}

#[test]
fn append_and_rollback_with_cellbase() {
    let indexer = new_indexer::<RocksdbStore>("append_and_rollback_with_cellbase");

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
                .lock(lock_script1)
                .type_(Some(type_script1))
                .build(),
        )
        .output_data(Bytes::default())
        .build();

    let tx01 = TransactionBuilder::default()
        .output(
            CellOutputBuilder::default()
                .capacity(capacity_bytes!(2000))
                .lock(lock_script2)
                .type_(Some(type_script2))
                .build(),
        )
        .output_data(Bytes::default())
        .build();

    let block0 = BlockBuilder::default()
        .transaction(cellbase0)
        .transaction(tx00)
        .transaction(tx01)
        .header(HeaderBuilder::default().number(0).build())
        .build();

    indexer.append(&block0).unwrap();

    let (tip_number, tip_hash) = indexer.tip().unwrap().unwrap();
    assert_eq!(0, tip_number);
    assert_eq!(block0.hash(), tip_hash);

    indexer.rollback().unwrap();

    // tip should be None and store should be empty;
    assert!(indexer.tip().unwrap().is_none());
    let mut iter = indexer.store.iter([], IteratorDirection::Forward).unwrap();
    assert!(iter.next().is_none());
}

// test bug fix of https://github.com/quake/ckb-indexer/issues/7
#[test]
fn prune_should_not_delete_live_cells() {
    let indexer = new_indexer::<RocksdbStore>("prune_should_not_delete_live_cells");

    let all_zero_lock_script = ScriptBuilder::default()
        .code_hash(H256([0; 32]))
        .hash_type(ScriptHashType::Data)
        .build();

    let lock_script1 = ScriptBuilder::default()
        .code_hash(H256(rand::random()))
        .hash_type(ScriptHashType::Data)
        .args(Bytes::from(b"lock_script1".to_vec()))
        .build();

    let cellbase0 = TransactionBuilder::default()
        .input(CellInput::new_cellbase_input(0))
        .witness(Script::default().into_witness())
        .output(
            CellOutputBuilder::default()
                .capacity(capacity_bytes!(1000))
                .lock(all_zero_lock_script.clone())
                .build(),
        )
        .output_data(Bytes::default())
        .build();

    let block0 = BlockBuilder::default()
        .transaction(cellbase0)
        .header(HeaderBuilder::default().number(0).build())
        .build();

    indexer.append(&block0).unwrap();

    assert_eq!(
        1, //cellbase0
        indexer
            .get_live_cells_by_lock_script(&all_zero_lock_script)
            .unwrap()
            .len()
    );

    let mut pre_block = block0;

    // keep_num is 10, use 11 to trigger prune
    for i in 0..11 {
        let cellbase = TransactionBuilder::default()
            .input(CellInput::new_cellbase_input(i + 1))
            .witness(Script::default().into_witness())
            .output(
                CellOutputBuilder::default()
                    .capacity(capacity_bytes!(1000))
                    .lock(lock_script1.clone())
                    .build(),
            )
            .output_data(Bytes::default())
            .build();

        pre_block = BlockBuilder::default()
            .transaction(cellbase)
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

    // should not delete live cells by mistake
    assert_eq!(
        1, //cellbase0
        indexer
            .get_live_cells_by_lock_script(&all_zero_lock_script)
            .unwrap()
            .len()
    );
}

#[test]
fn get_block_hash() {
    let indexer = new_indexer::<RocksdbStore>("get_block_hash");

    let block_hashes = (0..10).map(|i| {
        let cellbase = TransactionBuilder::default()
            .input(CellInput::new_cellbase_input(i))
            .build();
        let block = BlockBuilder::default()
            .transaction(cellbase)
            .header(
                HeaderBuilder::default()
                    .number(i)
                    .epoch(EpochNumberWithFraction::new(i + 1, i, 1000))
                    .build(),
            )
            .build();
        indexer.append(&block).unwrap();
        block.hash()
    });

    block_hashes.enumerate().for_each(|(i, hash)| {
        assert_eq!(
            hash,
            indexer.get_block_hash(i as BlockNumber).unwrap().unwrap()
        )
    });

    assert!(indexer.get_block_hash(10).unwrap().is_none());
}

#[test]
fn rollback_block_should_update_lock_script_and_type_script_index_correctly() {
    let indexer = new_indexer::<RocksdbStore>(
        "rollback_block_should_update_lock_script_and_type_script_index_correctly",
    );

    let lock_script1 = ScriptBuilder::default()
        .code_hash(H256(rand::random()))
        .hash_type(ScriptHashType::Data)
        .args(Bytes::from(b"lock_script1".to_vec()))
        .build();

    let type_script1 = ScriptBuilder::default()
        .code_hash(H256(rand::random()))
        .hash_type(ScriptHashType::Data)
        .args(Bytes::from(b"type_script1".to_vec()))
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

    let block0 = BlockBuilder::default()
        .transaction(cellbase0.clone())
        .transaction(tx00.clone())
        .header(HeaderBuilder::default().number(0).build())
        .build();
    indexer.append(&block0).unwrap();

    let cellbase1 = TransactionBuilder::default()
        .input(CellInput::new_cellbase_input(1))
        .witness(Script::default().into_witness())
        .output(
            CellOutputBuilder::default()
                .capacity(capacity_bytes!(1000))
                .lock(lock_script1.clone())
                .build(),
        )
        .output_data(Bytes::default())
        .build();

    let tx10 = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::new(tx00.hash(), 0), 0))
        .output(
            CellOutputBuilder::default()
                .capacity(capacity_bytes!(1000))
                .lock(lock_script1.clone())
                .type_(Some(type_script1.clone()))
                .build(),
        )
        .output_data(Bytes::default())
        .build();

    let block1 = BlockBuilder::default()
        .transaction(cellbase1)
        .transaction(tx10)
        .header(
            HeaderBuilder::default()
                .number(1)
                .parent_hash(block0.hash())
                .epoch(EpochNumberWithFraction::new(
                    block0.number() + 1,
                    block0.number(),
                    1000,
                ))
                .build(),
        )
        .build();

    indexer.append(&block1).unwrap();
    assert_eq!(
        3, // cellbase0, cellbase1, tx10
        indexer
            .get_live_cells_by_lock_script(&lock_script1)
            .unwrap()
            .len()
    );
    assert_eq!(
        5, //cellbase0, cellbase1, tx00 (output), tx10(input and output)
        indexer
            .get_transactions_by_lock_script(&lock_script1)
            .unwrap()
            .len()
    );

    indexer.rollback().unwrap();

    let live_cells = indexer
        .get_live_cells_by_lock_script(&lock_script1)
        .unwrap();
    //cellbase0, tx00
    assert_eq!(
        vec![
            OutPoint::new(cellbase0.hash(), 0),
            OutPoint::new(tx00.hash(), 0)
        ],
        live_cells
    );

    let live_cells = indexer
        .get_live_cells_by_type_script(&type_script1)
        .unwrap();
    //tx00 (output)
    assert_eq!(vec![OutPoint::new(tx00.hash(), 0)], live_cells);

    let transactions = indexer
        .get_transactions_by_lock_script(&lock_script1)
        .unwrap();
    //cellbase0, tx00
    assert_eq!(vec![cellbase0.hash(), tx00.hash()], transactions);

    let transactions = indexer
        .get_transactions_by_type_script(&type_script1)
        .unwrap();
    //tx00 (output)
    assert_eq!(vec![tx00.hash()], transactions);
}

fn new_indexer_with_custom_filters<S: Store>(
    prefix: &str,
    block_filter_str: Option<&str>,
    cell_filter_str: Option<&str>,
) -> Indexer<S> {
    let tmp_dir = tempfile::Builder::new().prefix(prefix).tempdir().unwrap();
    let store = S::new(&S::default_options(), tmp_dir.path().to_str().unwrap());
    Indexer::new(
        store,
        10,
        1,
        None,
        CustomFilters::new(block_filter_str, cell_filter_str),
    )
}

#[test]
fn with_custom_block_filter() {
    let indexer = new_indexer_with_custom_filters::<RocksdbStore>(
        "with_custom_block_filter",
        Some(r#"block.header.number.to_uint() >= "0x1".to_uint()"#),
        None,
    );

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
    let (tip_number, tip_hash) = indexer.tip().unwrap().unwrap();
    assert_eq!(0, tip_number);
    assert_eq!(block0.hash(), tip_hash);

    let cellbase1 = TransactionBuilder::default()
        .input(CellInput::new_cellbase_input(1))
        .witness(Script::default().into_witness())
        .output(
            CellOutputBuilder::default()
                .capacity(capacity_bytes!(1000))
                .lock(lock_script1.clone())
                .build(),
        )
        .output_data(Bytes::default())
        .build();

    let tx10 = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::new(tx00.hash(), 0), 0))
        .output(
            CellOutputBuilder::default()
                .capacity(capacity_bytes!(1000))
                .lock(lock_script1.clone())
                .type_(Some(type_script1))
                .build(),
        )
        .output_data(Bytes::default())
        .build();

    let tx11 = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::new(tx01.hash(), 0), 0))
        .output(
            CellOutputBuilder::default()
                .capacity(capacity_bytes!(2000))
                .lock(lock_script2)
                .type_(Some(type_script2))
                .build(),
        )
        .output_data(Bytes::default())
        .build();

    let block1 = BlockBuilder::default()
        .transaction(cellbase1)
        .transaction(tx10)
        .transaction(tx11)
        .header(
            HeaderBuilder::default()
                .number(1)
                .parent_hash(block0.hash())
                .epoch(EpochNumberWithFraction::new(
                    block0.number() + 1,
                    block0.number(),
                    1000,
                ))
                .build(),
        )
        .build();

    indexer.append(&block1).unwrap();
    let (tip_number, tip_hash) = indexer.tip().unwrap().unwrap();
    assert_eq!(1, tip_number);
    assert_eq!(block1.hash(), tip_hash);
    assert_eq!(
        2, // cellbase1, tx10
        indexer
            .get_live_cells_by_lock_script(&lock_script1)
            .unwrap()
            .len()
    );
    assert_eq!(
        2, //cellbase1, tx10(only output)
        indexer
            .get_transactions_by_lock_script(&lock_script1)
            .unwrap()
            .len()
    );

    indexer.rollback().unwrap();
    let (tip_number, tip_hash) = indexer.tip().unwrap().unwrap();
    assert_eq!(0, tip_number);
    assert_eq!(block0.hash(), tip_hash);
    assert_eq!(
        0,
        indexer
            .get_live_cells_by_lock_script(&lock_script1)
            .unwrap()
            .len()
    );
    assert_eq!(
        0,
        indexer
            .get_transactions_by_lock_script(&lock_script1)
            .unwrap()
            .len()
    );
}

#[test]
fn with_custom_cell_filter() {
    let indexer = new_indexer_with_custom_filters::<RocksdbStore>(
        "with_custom_cell_filter",
        None,
        Some(r#"output.type?.args == "0x747970655f73637269707431""#), // "type_script1" in hex string
    );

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
    let (tip_number, tip_hash) = indexer.tip().unwrap().unwrap();
    assert_eq!(0, tip_number);
    assert_eq!(block0.hash(), tip_hash);
    assert_eq!(
        1, // cellbase1, tx00
        indexer
            .get_live_cells_by_lock_script(&lock_script1)
            .unwrap()
            .len()
    );
    assert_eq!(
        1, //tx00
        indexer
            .get_transactions_by_lock_script(&lock_script1)
            .unwrap()
            .len()
    );

    let cellbase1 = TransactionBuilder::default()
        .input(CellInput::new_cellbase_input(1))
        .witness(Script::default().into_witness())
        .output(
            CellOutputBuilder::default()
                .capacity(capacity_bytes!(1000))
                .lock(lock_script1.clone())
                .build(),
        )
        .output_data(Bytes::default())
        .build();

    let tx10 = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::new(tx00.hash(), 0), 0))
        .output(
            CellOutputBuilder::default()
                .capacity(capacity_bytes!(1000))
                .lock(lock_script1.clone())
                .type_(Some(type_script1))
                .build(),
        )
        .output_data(Bytes::default())
        .build();

    let tx11 = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::new(tx01.hash(), 0), 0))
        .output(
            CellOutputBuilder::default()
                .capacity(capacity_bytes!(2000))
                .lock(lock_script2)
                .type_(Some(type_script2))
                .build(),
        )
        .output_data(Bytes::default())
        .build();

    let block1 = BlockBuilder::default()
        .transaction(cellbase1)
        .transaction(tx10)
        .transaction(tx11)
        .header(
            HeaderBuilder::default()
                .number(1)
                .parent_hash(block0.hash())
                .epoch(EpochNumberWithFraction::new(
                    block0.number() + 1,
                    block0.number(),
                    1000,
                ))
                .build(),
        )
        .build();

    indexer.append(&block1).unwrap();
    let (tip_number, tip_hash) = indexer.tip().unwrap().unwrap();
    assert_eq!(1, tip_number);
    assert_eq!(block1.hash(), tip_hash);
    assert_eq!(
        1, // tx10
        indexer
            .get_live_cells_by_lock_script(&lock_script1)
            .unwrap()
            .len()
    );
    assert_eq!(
        3, //tx00(input and output), tx10(only output)
        indexer
            .get_transactions_by_lock_script(&lock_script1)
            .unwrap()
            .len()
    );

    indexer.rollback().unwrap();
    let (tip_number, tip_hash) = indexer.tip().unwrap().unwrap();
    assert_eq!(0, tip_number);
    assert_eq!(block0.hash(), tip_hash);
    assert_eq!(
        1, // tx00
        indexer
            .get_live_cells_by_lock_script(&lock_script1)
            .unwrap()
            .len()
    );
    assert_eq!(
        1, // tx00
        indexer
            .get_transactions_by_lock_script(&lock_script1)
            .unwrap()
            .len()
    );
}
