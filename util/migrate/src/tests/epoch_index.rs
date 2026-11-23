use crate::migrate::Migrate;
use ckb_chain_spec::consensus::ConsensusBuilder;
use ckb_db::RocksDB;
use ckb_db_migration::{DefaultMigration, Migration, Migrations};
use ckb_db_schema::{COLUMN_EPOCH, COLUMNS, MIGRATION_VERSION_KEY};
use ckb_store::{ChainDB, ChainStore};
use ckb_types::{
    core::{BlockBuilder, BlockExt, EpochNumberWithFraction, hardfork::HardForks},
    packed,
    prelude::*,
};

const BEFORE_CYCLE_CLEANUP: &str = "20230206163640";
const AFTER_CYCLE_CLEANUP: &str = "20231101000000";
const PREVIEW_VERSION: &str = "20261120000000";

#[test]
fn new_database_uses_the_repair_version_and_detects_a_downgrade() {
    let dir = tempfile::tempdir().unwrap();
    let db = RocksDB::open_in(&dir, COLUMNS);
    let migrate = || Migrate::new(dir.path(), HardForks::new_dev());
    migrate().init_db_version(&db).unwrap();
    let version = crate::migrations::RebuildEpochIndex.version();
    assert!(version > PREVIEW_VERSION);
    assert_eq!(
        db.get_pinned_default(MIGRATION_VERSION_KEY)
            .unwrap()
            .unwrap()
            .as_ref(),
        version.as_bytes()
    );
    drop(db);
    let read = migrate().open_read_only_db().unwrap().unwrap();
    assert_eq!(migrate().check(&read, true), std::cmp::Ordering::Equal);
    let mut preview = Migrations::new();
    preview.add_migration(std::sync::Arc::new(DefaultMigration::new(PREVIEW_VERSION)));
    assert_eq!(preview.check(&read, true), std::cmp::Ordering::Greater);
}

#[test]
fn reopening_legacy_db_repairs_only_canonical_epoch_numbers() {
    check_upgrade(AFTER_CYCLE_CLEANUP, 1);
}

#[test]
fn a_database_upgraded_by_the_preview_preserves_its_repaired_index() {
    check_upgrade(PREVIEW_VERSION, 1);
}

#[test]
fn pending_cycles_migration_uses_the_canonical_epoch_boundary() {
    check_upgrade(BEFORE_CYCLE_CLEANUP, 1);
}

#[test]
fn pending_cycles_migration_starts_at_tip_before_activation() {
    check_upgrade(BEFORE_CYCLE_CLEANUP, 2);
}

#[test]
fn pending_cycles_migration_includes_genesis_after_a_full_batch() {
    let dir = tempfile::tempdir().unwrap();
    let db = RocksDB::open_in(&dir, COLUMNS);
    db.put_default(MIGRATION_VERSION_KEY, BEFORE_CYCLE_CLEANUP)
        .unwrap();
    let mut consensus = ConsensusBuilder::default().build();
    consensus.genesis_epoch_ext.set_length(10_001);
    let store = ChainDB::new(db, Default::default());
    store.init(&consensus).unwrap();
    let genesis = consensus.genesis_block().header();
    let mut tip = genesis.clone();
    let txn = store.begin_transaction();
    let ext = BlockExt {
        cycles: Some(vec![]),
        ..Default::default()
    };
    for height in 1..=10_000 {
        let block = BlockBuilder::default()
            .parent_hash(tip.hash())
            .number(height)
            .epoch(EpochNumberWithFraction::new(0, height, 10_001))
            .build();
        txn.insert_block(&block).unwrap();
        txn.insert_block_ext(&block.hash(), &ext).unwrap();
        tip = block.header();
    }
    txn.insert_tip_header(&tip).unwrap();
    txn.insert_block_epoch_index(&tip.hash(), &packed::Byte32::zero())
        .unwrap();
    txn.commit().unwrap();
    drop(txn);
    let mut hardforks = HardForks::new_dev();
    hardforks.ckb2021 = hardforks.ckb2021.as_builder().rfc_0032(1).build().unwrap();
    let db = Migrate::new(dir.path(), hardforks)
        .migrate(store.into_inner(), false)
        .unwrap();
    let store = ChainDB::new(db, Default::default());
    assert!(
        store
            .get_block_ext(&genesis.hash())
            .unwrap()
            .cycles
            .is_none()
    );
}

fn check_upgrade(version: &str, activation_epoch: u64) {
    let pending_cycle_cleanup = version == BEFORE_CYCLE_CLEANUP;
    let dir = tempfile::tempdir().unwrap();
    let db = RocksDB::open_in(&dir, COLUMNS);
    db.put_default(MIGRATION_VERSION_KEY, version).unwrap();
    let mut consensus = ConsensusBuilder::default().build();
    consensus.genesis_epoch_ext.set_length(2);
    let store = ChainDB::new(db, Default::default());
    store.init(&consensus).unwrap();
    let tail = BlockBuilder::default()
        .number(1u64)
        .parent_hash(consensus.genesis_block().hash())
        .epoch(EpochNumberWithFraction::new(0, 1, 2))
        .build();
    let fork_tail = tail.as_advanced_builder().nonce(1u128).build();
    let tip = BlockBuilder::default()
        .number(2u64)
        .parent_hash(tail.hash())
        .epoch(EpochNumberWithFraction::new(1, 0, 2))
        .build();
    let mut canonical = consensus.genesis_epoch_ext().clone();
    canonical.set_number(1);
    canonical.set_start_number(2);
    canonical.set_last_block_hash_in_previous_epoch(tail.hash());
    let mut fork = canonical.clone();
    fork.set_last_block_hash_in_previous_epoch(fork_tail.hash());
    let ext = BlockExt {
        cycles: Some(vec![]),
        ..Default::default()
    };
    {
        let txn = store.begin_transaction();
        for block in [&tail, &fork_tail, &tip] {
            txn.insert_block(block).unwrap();
            txn.insert_block_ext(&block.hash(), &ext).unwrap();
        }
        txn.attach_block(&tail).unwrap();
        txn.attach_block(&tip).unwrap();
        txn.insert_tip_header(&tip.header()).unwrap();
        txn.insert_current_epoch_ext(&canonical).unwrap();
        txn.insert_block_epoch_index(&tail.hash(), &packed::Byte32::zero())
            .unwrap();
        txn.insert_block_epoch_index(&tip.hash(), &tail.hash())
            .unwrap();
        txn.insert_epoch_ext(&tail.hash(), &canonical).unwrap();
        txn.insert_epoch_ext(&fork_tail.hash(), &fork).unwrap();
        if version == PREVIEW_VERSION {
            txn.insert_epoch_index(1, &tail.hash()).unwrap();
        } else {
            // Older writers published an epoch number even when the fork lost.
            txn.insert_epoch_index(1, &fork_tail.hash()).unwrap();
            txn.insert_epoch_index(2, &fork_tail.hash()).unwrap();
            txn.delete(COLUMN_EPOCH, packed::Uint64::from(0u64).as_slice())
                .unwrap();
        }
        txn.commit().unwrap();
    }
    drop(store);

    let mut hardforks = HardForks::new_dev();
    hardforks.ckb2021 = hardforks
        .ckb2021
        .as_builder()
        .rfc_0032(activation_epoch)
        .build()
        .unwrap();
    let migrate = Migrate::new(dir.path(), hardforks);
    let read = migrate.open_read_only_db().unwrap().unwrap();
    assert_eq!(migrate.check(&read, false), std::cmp::Ordering::Less);
    assert_eq!(
        migrate.require_expensive(&read, false),
        pending_cycle_cleanup
    );
    drop(read);
    let db = migrate.open_bulk_load_db().unwrap().unwrap();
    let store = ChainDB::new(migrate.migrate(db, false).unwrap(), Default::default());
    assert_eq!(store.get_epoch_index(0), Some(packed::Byte32::zero()));
    assert_eq!(store.get_epoch_index(1), Some(tail.hash()));
    assert_eq!(store.get_epoch_index(2), None);
    assert_eq!(store.get_epoch_ext(&tail.hash()), Some(canonical));
    assert_eq!(store.get_epoch_ext(&fork_tail.hash()), Some(fork));
    let cycles_cleared = |hash| store.get_block_ext(&hash).unwrap().cycles.is_none();
    assert_eq!(
        cycles_cleared(consensus.genesis_block().hash()),
        pending_cycle_cleanup
    );
    assert_eq!(cycles_cleared(tail.hash()), pending_cycle_cleanup);
    assert_eq!(
        cycles_cleared(tip.hash()),
        pending_cycle_cleanup && activation_epoch > 1
    );
    assert!(!cycles_cleared(fork_tail.hash()));
    drop(store);
    let migrate = Migrate::new(dir.path(), HardForks::new_dev());
    let read = migrate.open_read_only_db().unwrap().unwrap();
    assert_eq!(migrate.check(&read, true), std::cmp::Ordering::Equal);
}
