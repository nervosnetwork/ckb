//! Layer 4 `service::TxPoolServiceBuilder`, `TxPoolController`, and ordered
//! `ChainControl` test harnesses.

use super::{
    runtime::{endpoints, wait_until, within},
    txs::{chain_store, funded_test_genesis},
};
use crate::{
    callback::Callbacks,
    core::{entry::Error, outbox::RelaySink},
    runtime::pool::{BackgroundHandles, Pool},
    service::{ChainControl, TxPoolController, TxPoolServiceBuilder, TxVerificationResultReceiver},
    test_support::DummyTxPoolNetwork,
};
use ckb_app_config::{BlockAssemblerConfig, TxPoolConfig};
use ckb_async_runtime::Handle;
use ckb_fee_estimator::FeeEstimator;
use ckb_snapshot::Snapshot;
use ckb_test_chain_utils::MockStore;
use ckb_types::packed::Byte32;
use ckb_verification::cache::init_cache;
use std::sync::Arc;
use tokio::{
    sync::{RwLock, mpsc},
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

pub(crate) type BgHandlesWithChain = (
    JoinSet<Result<(), Error>>,
    JoinHandle<Result<(), Error>>,
    mpsc::Sender<ChainControl>,
);

pub(crate) fn start_bg_with_chain(
    pool: &Arc<Pool>,
    handle: &Handle,
    sink: RelaySink,
    callbacks: Callbacks,
) -> BgHandlesWithChain {
    let (chain_tx, chain_rx) = mpsc::channel(2);
    let BackgroundHandles {
        mut workers,
        publisher,
        ..
    } = pool.start_background(
        handle,
        endpoints(sink, callbacks),
        &CancellationToken::new(),
    );
    workers.spawn(crate::service::builder::chain_loop(
        Arc::clone(pool),
        chain_rx,
    ));
    (workers, publisher, chain_tx)
}

/// Started `TxPoolServiceBuilder` fixture owning its temp dir, controller, pool,
/// relay receiver, and generation task.
pub(crate) struct ServiceHarness {
    pub(crate) _dir: tempfile::TempDir,
    pub(crate) controller: TxPoolController,
    pub(crate) pool: Arc<Pool>,
    pub(crate) _relay: TxVerificationResultReceiver,
    pub(crate) generation: JoinHandle<()>,
}

impl ServiceHarness {
    pub(crate) async fn start(
        configuration: TxPoolConfig,
        snapshot: Arc<Snapshot>,
        block_assembler: Option<BlockAssemblerConfig>,
    ) -> Self {
        Self::start_with(configuration, snapshot, block_assembler, |_| {}).await
    }

    pub(crate) async fn start_with(
        mut configuration: TxPoolConfig,
        snapshot: Arc<Snapshot>,
        block_assembler: Option<BlockAssemblerConfig>,
        configure: impl FnOnce(&mut TxPoolServiceBuilder),
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        if configuration.persisted_data.as_os_str().is_empty() {
            configuration.persisted_data = dir.path().join("pool");
        }
        let handle = Handle::new(tokio::runtime::Handle::current(), None);
        let (mut builder, controller, relay) = TxPoolServiceBuilder::new(
            configuration,
            snapshot,
            block_assembler,
            Arc::new(RwLock::new(init_cache())),
            &handle,
            FeeEstimator::new_dummy(),
        )
        .unwrap();
        configure(&mut builder);
        let pool = builder.pool_for_test();
        let generation = builder.start_with_handle(DummyTxPoolNetwork);
        wait_until(|| controller.service_started()).await;
        Self {
            _dir: dir,
            controller,
            pool,
            _relay: relay,
            generation,
        }
    }

    pub(crate) async fn funded(
        output_count: usize,
        output_capacity: u64,
        configuration: TxPoolConfig,
        block_assembler: Option<BlockAssemblerConfig>,
    ) -> (Self, MockStore, Arc<Snapshot>, Byte32) {
        let (consensus, funding_hash) = funded_test_genesis(output_count, output_capacity);
        let (chain, snapshot) = chain_store(consensus);
        let harness = Self::start(configuration, Arc::clone(&snapshot), block_assembler).await;
        (harness, chain, snapshot, funding_hash)
    }

    pub(crate) async fn stop(self) {
        self.controller.stop();
        within(self.generation).await.unwrap();
    }
}
