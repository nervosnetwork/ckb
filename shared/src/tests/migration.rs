use crate::shared_builder::open_or_create_db;
use ckb_app_config::DBConfig;
use ckb_chain_spec::consensus::ConsensusBuilder;
use ckb_db::RocksDB;
use ckb_db_schema::COLUMNS;
use ckb_store::ChainDB;
use ckb_types::core::hardfork::HardForks;

#[test]
fn startup_leaves_an_unversioned_legacy_database_for_explicit_migration() {
    let directory = tempfile::tempdir().unwrap();
    let config = DBConfig {
        path: directory.path().to_owned(),
        ..Default::default()
    };
    let store = ChainDB::new(RocksDB::open(&config, COLUMNS), Default::default());
    store.init(&ConsensusBuilder::default().build()).unwrap();
    assert!(store.get_migration_version().is_none());
    drop(store);

    assert!(open_or_create_db("ckb", directory.path(), &config, HardForks::new_dev()).is_err());
    let store = ChainDB::new(RocksDB::open(&config, COLUMNS), Default::default());
    assert!(store.get_migration_version().is_none());
}
