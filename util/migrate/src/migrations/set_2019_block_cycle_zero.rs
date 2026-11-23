use ckb_app_config::StoreConfig;
use ckb_db_migration::{Migration, ProgressBar, ProgressStyle};
use ckb_error::InternalErrorKind;
use ckb_store::{ChainDB, ChainStore};
use ckb_types::core::hardfork::HardForks;

const VERSION: &str = "20231101000000";
pub struct BlockExt2019ToZero {
    hardforks: HardForks,
}

impl BlockExt2019ToZero {
    pub fn new(hardforks: HardForks) -> Self {
        BlockExt2019ToZero { hardforks }
    }
}

impl Migration for BlockExt2019ToZero {
    fn run_in_background(&self) -> bool {
        true
    }

    fn migrate(
        &self,
        db: ckb_db::RocksDB,
        pb: std::sync::Arc<dyn Fn(u64) -> ProgressBar + Send + Sync>,
    ) -> Result<ckb_db::RocksDB, ckb_error::Error> {
        let chain_db = ChainDB::new(db, StoreConfig::default());
        let limit_epoch = self.hardforks.ckb2021.rfc_0032();

        eprintln!(
            "begin to run block_ext 2019 to zero migrate...: {}",
            limit_epoch
        );

        if limit_epoch == 0 {
            return Ok(chain_db.into_inner());
        }

        let Some(mut header) = super::canonical_tip(&chain_db)? else {
            return Ok(chain_db.into_inner());
        };
        // Legacy epoch-number indexes can point to a losing fork.
        let tip_epoch = header.epoch().number();
        if tip_epoch >= limit_epoch {
            let mut hash = header.hash();
            for _ in limit_epoch..=tip_epoch {
                hash = super::previous_epoch_tail(&chain_db, &hash)?;
            }
            header = chain_db.get_block_header(&hash).ok_or_else(|| {
                InternalErrorKind::DataCorrupted.other(format!("missing epoch tail {hash}"))
            })?;
        }
        let progress = pb(header.number() + 1);
        let style = ProgressStyle::with_template(
            "{prefix:.bold.dim} {spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] {pos}/{len} ({eta}) {msg}",
        )
        .expect("valid progress bar template")
        .progress_chars("#>-");
        progress.set_style(style);
        progress.enable_steady_tick(std::time::Duration::from_secs(5));

        loop {
            let db_txn = chain_db.begin_transaction();
            if self.stop_background() {
                return Err(InternalErrorKind::Database.other("interrupted").into());
            }
            for _ in 0..10_000 {
                let hash = header.hash();
                let mut old_block_ext = db_txn.get_block_ext(&hash).unwrap();
                old_block_ext.cycles = None;
                db_txn.insert_block_ext(&hash, &old_block_ext)?;
                progress.inc(1);
                if header.is_genesis() {
                    db_txn.commit()?;
                    return Ok(chain_db.into_inner());
                }

                header = db_txn
                    .get_block_header(&header.parent_hash())
                    .expect("db must have header");
            }
            db_txn.commit()?;
        }
    }

    fn version(&self) -> &str {
        VERSION
    }
}
