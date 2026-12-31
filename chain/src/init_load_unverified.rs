use crate::utils::orphan_block_pool::EXPIRED_EPOCH;
use crate::{ChainController, LonelyBlock};
use ckb_constant::sync::BLOCK_DOWNLOAD_WINDOW;
use ckb_db::{Direction, IteratorMode};
use ckb_db_schema::COLUMN_NUMBER_HASH;
use ckb_logger::{error, info};
use ckb_shared::Shared;
use ckb_stop_handler::has_received_stop_signal;
use ckb_store::{ChainDB, ChainStore};
use ckb_types::core::{BlockNumber, BlockView};
use ckb_types::packed;
use ckb_types::prelude::{FromSliceShouldBeOk, Reader};
use std::cmp;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub(crate) struct InitLoadUnverified {
    shared: Shared,
    chain_controller: ChainController,
    is_verifying_unverified_blocks_on_startup: Arc<AtomicBool>,
}

impl InitLoadUnverified {
    pub(crate) fn new(
        shared: Shared,
        chain_controller: ChainController,
        is_verifying_unverified_blocks_on_startup: Arc<AtomicBool>,
    ) -> Self {
        InitLoadUnverified {
            shared,
            chain_controller,
            is_verifying_unverified_blocks_on_startup,
        }
    }

    pub(crate) fn start(&self) {
        info!(
            "finding unverified blocks, current tip: {}-{}",
            self.shared.snapshot().tip_number(),
            self.shared.snapshot().tip_hash()
        );

        self.find_and_verify_unverified_blocks();

        self.is_verifying_unverified_blocks_on_startup
            .store(false, std::sync::atomic::Ordering::Release);
        info!("find unverified blocks finished");
    }

    fn find_and_verify_unverified_blocks(&self) {
        let tip_number: BlockNumber = self.shared.snapshot().tip_number();
        let start_check_number = cmp::max(
            1,
            tip_number.saturating_sub(EXPIRED_EPOCH * self.shared.consensus().max_epoch_length()),
        );
        let Some(end_check_number) = tip_number.checked_add(BLOCK_DOWNLOAD_WINDOW * 10) else {
            error!(
                "unverified block scan end overflows: tip_number {}, window {}",
                tip_number,
                BLOCK_DOWNLOAD_WINDOW * 10
            );
            return;
        };

        Self::scan_unverified_blocks(
            self.shared.store(),
            start_check_number..=end_check_number,
            |block| {
                if !has_received_stop_signal() {
                    self.chain_controller
                        .asynchronous_process_lonely_block(LonelyBlock {
                            block: Arc::new(block),
                            switch: None,
                            verify_callback: None,
                        });
                }
            },
        );
    }

    pub(crate) fn scan_unverified_blocks(
        store: &ChainDB,
        heights: std::ops::RangeInclusive<BlockNumber>,
        mut visit: impl FnMut(BlockView),
    ) {
        // Orphans can be persisted before their parents, so an empty height cannot
        // terminate the scan. Heights are little-endian, requiring a seek per height.
        let mut iter = store.get_iter(COLUMN_NUMBER_HASH, IteratorMode::Start);
        for number in heights {
            if has_received_stop_signal() {
                info!("init_unverified_blocks thread received exit signal, exit now");
                return;
            }

            let prefix = number.to_le_bytes();
            iter.set_mode(IteratorMode::From(&prefix, Direction::Forward));
            for (key, _) in iter
                .by_ref()
                .take_while(|(key, _)| key.starts_with(&prefix))
            {
                let hash = packed::NumberHashReader::from_slice_should_be_ok(&key)
                    .block_hash()
                    .to_entity();
                // Receipt writes the number/hash entry before verification writes BlockExt.
                if store.get_block_ext(&hash).is_some() {
                    continue;
                }
                // A candidate may have been deleted since the index iterator opened.
                // Read all its parts from one fresh snapshot, bypassing cached headers.
                let block = store.get_snapshot().get_unfrozen_block(&hash);
                if let Some(block) = block {
                    visit(block);
                }
            }
        }
    }
}
