use ckb_async_runtime::tokio::{self, sync::watch, task::spawn_blocking};
use ckb_logger::{debug, info, warn};
use ckb_shared::Shared;
use ckb_stop_handler::{CancellationToken, new_tokio_exit_rx};
use ckb_store::{ChainDB, ChainStore};
use ckb_types::{
    core::HeaderView,
    packed::{Byte32, CellOutput, OutPoint},
    utilities::{FilterDataProvider, build_filter_data},
};

const NAME: &str = "BlockFilter";

/// A block filter creation service
#[derive(Clone)]
pub struct BlockFilter {
    shared: Shared,
}

struct WrappedChainDB<'a> {
    inner: &'a ChainDB,
}

impl<'a> FilterDataProvider for WrappedChainDB<'a> {
    fn cell(&self, out_point: &OutPoint) -> Option<CellOutput> {
        self.inner
            .get_transaction(&out_point.tx_hash())
            .and_then(|(tx, _)| tx.outputs().get(out_point.index().into()))
    }
}

impl<'a> WrappedChainDB<'a> {
    fn new(inner: &'a ChainDB) -> Self {
        Self { inner }
    }
}

impl BlockFilter {
    /// Create a new block filter service
    pub fn new(shared: Shared) -> Self {
        Self { shared }
    }

    /// start background single-threaded service to create block filter data
    pub fn start(self) {
        let notify_controller = self.shared.notify_controller().clone();
        let async_handle = self.shared.async_handle().clone();
        let stop_rx: CancellationToken = new_tokio_exit_rx();

        async_handle.spawn(async move {
            run_filter_builder(notify_controller.watch_new_block(NAME), stop_rx, || {
                let builder = self.clone();
                async move {
                    if let Err(err) = spawn_blocking(move || builder.build_filter_data()).await {
                        warn!("BlockFilter build task failed: {}", err);
                    }
                }
            })
            .await;
        });
    }

    /// build block filter data to the latest block
    fn build_filter_data(&self) {
        let snapshot = self.shared.snapshot();
        let tip_header = snapshot.get_tip_header().expect("tip stored");
        let start_number = match snapshot.get_latest_built_filter_data_block_hash() {
            Some(block_hash) => {
                debug!("Hash of the latest created block {:#x}", block_hash);
                if snapshot.is_main_chain(&block_hash) {
                    let header = snapshot
                        .get_block_header(&block_hash)
                        .expect("header stored");
                    debug!(
                        "Latest created block on the main chain, starting from {}",
                        header.number() + 1
                    );
                    header.number() + 1
                } else {
                    // find fork chain number
                    let mut header = snapshot
                        .get_block_header(&block_hash)
                        .expect("header stored");
                    while !snapshot.is_main_chain(&header.parent_hash()) {
                        header = snapshot
                            .get_block_header(&header.parent_hash())
                            .expect("parent header stored");
                    }
                    debug!(
                        "Block with the latest built filter data on the forked chain, starting from {}",
                        header.number()
                    );
                    header.number()
                }
            }
            None => 0,
        };

        for block_number in start_number..=tip_header.number() {
            if ckb_stop_handler::has_received_stop_signal() {
                info!("ckb has received stop signal, BlockFilter exit now");
                return;
            }

            let block_hash = snapshot.get_block_hash(block_number).expect("index stored");
            let header = snapshot
                .get_block_header(&block_hash)
                .expect("header stored");
            self.build_filter_data_for_block(&header);
        }
    }

    fn build_filter_data_for_block(&self, header: &HeaderView) {
        debug!(
            "Start building filter data for block: {}, hash: {:#x}",
            header.number(),
            header.hash()
        );
        let db = self.shared.store();
        if db.get_block_filter_hash(&header.hash()).is_some() {
            debug!(
                "Filter data for block {:#x} already exists. Skip building.",
                header.hash()
            );
            return;
        }
        let parent_block_filter_hash = if header.is_genesis() {
            Byte32::zero()
        } else {
            db.get_block_filter_hash(&header.parent_hash())
                .expect("parent block filter data stored")
        };

        let transactions = db.get_block_body(&header.hash());
        let transactions_size: usize = transactions.iter().map(|tx| tx.data().total_size()).sum();
        let provider = WrappedChainDB::new(db);
        let (filter_data, missing_out_points) = build_filter_data(provider, &transactions);
        for out_point in missing_out_points {
            warn!(
                "Unable to find the input cell for the out_point: {:#x}, \
                Skip adding it to the filter. This should only happen during testing.",
                out_point
            );
        }
        let db_transaction = db.begin_transaction();
        db_transaction
            .insert_block_filter(
                &header.hash(),
                &(filter_data.clone().into()),
                &parent_block_filter_hash,
            )
            .expect("insert_block_filter should be ok");
        db_transaction.commit().expect("commit should be ok");
        debug!(
            "Inserted filter data for block: {}, hash: {:#x}, filter data size: {}, transactions size: {}",
            header.number(),
            header.hash(),
            filter_data.len(),
            transactions_size
        );
    }
}

async fn run_filter_builder<F: Future<Output = ()>>(
    subscribe: impl Future<Output = watch::Receiver<Byte32>>,
    stop_rx: CancellationToken,
    mut build: impl FnMut() -> F,
) {
    // Register before taking the first snapshot, including on startup.
    let mut watcher = subscribe.await;
    loop {
        build().await;

        // Only changed() should mark a version seen. A notification arriving
        // after the build took its snapshot must trigger another pass.
        tokio::select! {
            _ = stop_rx.cancelled() => {
                info!("BlockFilter received exit signal, exit now");
                break;
            }
            result = watcher.changed() => {
                if result.is_err() {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::{Context, Waker};

    #[test]
    fn builds_blocks_arriving_during_initial_and_subsequent_builds() {
        let (sender, _) = watch::channel(Byte32::zero());
        let subscribe = async { sender.subscribe() };
        let stop = CancellationToken::new();
        let mut built = Vec::new();
        let mut tip = 0u8;

        {
            let builder = run_filter_builder(subscribe, stop.clone(), || {
                built.push(tip);
                if tip < 2 {
                    // A block arrives after the snapshot but before the build returns.
                    tip += 1;
                    sender.send_replace(Byte32::from([tip; 32]));
                } else {
                    stop.cancel();
                }
                std::future::ready(())
            });

            // The mock builds never yield. Each one leaves either a notification
            // or cancellation ready, so Pending means a notification was lost.
            let mut cx = Context::from_waker(Waker::noop());
            assert!(
                std::pin::pin!(builder).poll(&mut cx).is_ready(),
                "filter builder missed a block notification"
            );
        }
        assert_eq!(built, [0, 1, 2]);
    }
}
