use ckb_db::{DBIterator, IteratorMode, Result, RocksDB};
use ckb_db_migration::{Migration, ProgressBar};
use ckb_db_schema::COLUMN_EPOCH;
use ckb_store::{ChainDB, ChainStore};
use std::sync::Arc;

const VERSION: &str = "20261120104346";

pub struct RebuildEpochIndex;

impl Migration for RebuildEpochIndex {
    fn migrate(
        &self,
        db: RocksDB,
        _pb: Arc<dyn Fn(u64) -> ProgressBar + Send + Sync>,
    ) -> Result<RocksDB> {
        let store = ChainDB::new(db, Default::default());
        if let Some(tip) = super::canonical_tip(&store)? {
            let txn = store.begin_transaction();
            let tip_epoch = tip.epoch().number();
            let mut block = tip.hash();
            for number in (0..=tip_epoch).rev() {
                block = super::previous_epoch_tail(&store, &block)?;
                if store.get_epoch_index(number).as_ref() != Some(&block) {
                    txn.insert_epoch_index(number, &block)?;
                }
            }
            // A losing branch could already have entered a later epoch.
            for (key, _) in store.db().iter(COLUMN_EPOCH, IteratorMode::Start)? {
                if let Ok(bytes) = key.as_ref().try_into()
                    && u64::from_le_bytes(bytes) > tip_epoch
                {
                    txn.delete(COLUMN_EPOCH, &key)?;
                }
            }
            txn.commit()?;
        }
        Ok(store.into_inner())
    }

    fn version(&self) -> &str {
        VERSION
    }

    fn expensive(&self) -> bool {
        false
    }
}
