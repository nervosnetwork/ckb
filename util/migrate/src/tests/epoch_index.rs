use crate::migrate::Migrate;
use ckb_chain_spec::consensus::ConsensusBuilder;
use ckb_db::RocksDB;
use ckb_db_schema::{COLUMN_EPOCH, COLUMNS, MIGRATION_VERSION_KEY};
use ckb_store::{ChainDB, ChainStore};
use ckb_types::{
    core::{BlockBuilder, EpochNumberWithFraction, hardfork::HardForks},
    packed,
    prelude::*,
};

#[test]
fn reopening_legacy_db_repairs_only_canonical_epoch_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let db = RocksDB::open_in(&dir, COLUMNS);
    db.put_default(MIGRATION_VERSION_KEY, "20231101000000")
        .unwrap();
    let consensus = ConsensusBuilder::default().build();
    let store = ChainDB::new(db, Default::default());
    store.init(&consensus).unwrap();
    let genesis = consensus.genesis_block().hash();
    let tip = BlockBuilder::default()
        .number(1u64)
        .parent_hash(genesis.clone())
        .epoch(EpochNumberWithFraction::new(1, 0, 10))
        .build();
    let fork_key = packed::Header::new_builder()
        .nonce(1u128)
        .build()
        .calc_header_hash();
    let mut canonical = consensus.genesis_epoch_ext().clone();
    canonical.set_number(1);
    canonical.set_start_number(1);
    canonical.set_length(10);
    canonical.set_last_block_hash_in_previous_epoch(genesis.clone());
    let mut fork = canonical.clone();
    fork.set_last_block_hash_in_previous_epoch(fork_key.clone());
    fork.set_length(11);
    {
        let txn = store.begin_transaction();
        txn.insert_block(&tip).unwrap();
        txn.insert_tip_header(&tip.header()).unwrap();
        txn.insert_block_epoch_index(&tip.hash(), &genesis).unwrap();
        txn.insert_epoch_ext(&genesis, &canonical).unwrap();
        txn.insert_current_epoch_ext(&canonical).unwrap();
        txn.insert_epoch_ext(&fork_key, &fork).unwrap();
        txn.insert_epoch_index(1, &fork_key).unwrap();
        txn.insert_epoch_index(2, &fork_key).unwrap();
        txn.delete(COLUMN_EPOCH, packed::Uint64::from(0u64).as_slice())
            .unwrap();
        txn.commit().unwrap();
    }
    assert_eq!(store.get_epoch_index(1), Some(fork_key.clone()));
    drop(store);

    let migrate = Migrate::new(dir.path(), HardForks::new_mirana());
    let read = migrate.open_read_only_db().unwrap().unwrap();
    assert_eq!(migrate.check(&read, false), std::cmp::Ordering::Less);
    drop(read);
    let db = migrate.open_bulk_load_db().unwrap().unwrap();
    let store = ChainDB::new(migrate.migrate(db, false).unwrap(), Default::default());
    assert_eq!(store.get_epoch_index(0), Some(packed::Byte32::zero()));
    assert_eq!(store.get_epoch_index(1), Some(genesis.clone()));
    assert_eq!(store.get_epoch_index(2), None);
    assert_eq!(store.get_epoch_ext(&genesis), Some(canonical));
    assert_eq!(store.get_epoch_ext(&fork_key), Some(fork));
}
