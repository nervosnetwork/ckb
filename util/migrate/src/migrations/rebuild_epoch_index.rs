use ckb_db::{DBIterator, IteratorMode, Result, RocksDB};
use ckb_db_migration::{Migration, ProgressBar};
use ckb_db_schema::{COLUMN_EPOCH, COLUMN_META, META_TIP_HEADER_KEY};
use ckb_error::InternalErrorKind;
use ckb_store::{ChainDB, ChainStore};
use std::sync::Arc;

pub struct RebuildEpochIndex;

impl Migration for RebuildEpochIndex {
    fn migrate(
        &self,
        db: RocksDB,
        _pb: Arc<dyn Fn(u64) -> ProgressBar + Send + Sync>,
    ) -> Result<RocksDB> {
        let store = ChainDB::new(db, Default::default());
        if let Some(tip) = store.get_tip_header() {
            let txn = store.begin_transaction();
            let tip_epoch = tip.epoch().number();
            let mut block = tip.hash();
            // The per-block index is fork-specific. Each value is also the last
            // block of the previous epoch, so only one lookup per epoch is needed.
            for number in (0..=tip_epoch).rev() {
                block = store.get_block_epoch_index(&block).ok_or_else(|| {
                    InternalErrorKind::DataCorrupted
                        .other(format!("missing epoch index for block {block}"))
                })?;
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
        } else if store.get(COLUMN_META, META_TIP_HEADER_KEY).is_some() {
            return Err(InternalErrorKind::DataCorrupted
                .other("missing canonical tip header")
                .into());
        }
        Ok(store.into_inner())
    }

    fn version(&self) -> &str {
        "20261120000000"
    }

    fn expensive(&self) -> bool {
        false
    }
}
