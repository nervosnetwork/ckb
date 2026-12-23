//! Construction and joined ownership of one tx-pool service generation.
//!
//! [`TxPoolServiceBuilder::new`] wires the pool, controller, and relay
//! receiver. [`RunningGeneration`] owns all background tasks, the publisher,
//! the request gate, and both normal shutdown and cancellation cleanup.

use crate::{
    callback::{Callbacks, PendingCallback, ProposedCallback, RejectCallback},
    component::recent_reject::RecentReject,
    constants::{PIPELINE_SHUTDOWN_TIMEOUT_SECONDS, SECONDS_PER_DAY},
    network::{TxPoolNetwork, TxPoolNetworkHandle},
    persisted::PreparedReplay,
    runtime::{
        block_assembler::{BlockAssembler, BoundedCandidateUncle},
        pool::{BackgroundHandles, Error, Pool, RelaySink},
    },
    service::{
        AdministrationGate, CHAIN_CONTROL_CHANNEL_SIZE, ChainControl, ChainReorgPayloadLimit,
        ORDINARY_REQUEST_CAPACITY, READ_REQUEST_CAPACITY, RequestGate, TxPoolController,
        TxVerificationResultReceiver, controller::DirectContext,
    },
};
use ckb_app_config::{BlockAssemblerConfig, TxPoolConfig};
use ckb_async_runtime::Handle;
use ckb_error::{AnyError, OtherError};
use ckb_fee_estimator::FeeEstimator;
use ckb_logger::{error, info, warn};
use ckb_snapshot::Snapshot;
use ckb_stop_handler::new_tokio_exit_rx;
use ckb_verification::cache::TxVerificationCache;
use futures_util::FutureExt;
use std::{ops::Deref, sync::Arc, time::Duration};
use tokio::{
    sync::{RwLock, mpsc, oneshot},
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

/// Configures and starts the bounded transaction-pool service.
pub struct TxPoolServiceBuilder {
    pool: Arc<Pool>,
    relay: RelaySink,
    callbacks: Callbacks,
    gate: ClosingGate,
    chain_receiver: mpsc::Receiver<ChainControl>,
    pub(crate) signal_receiver: CancellationToken,
    pub(crate) handle: Handle,
}

impl TxPoolServiceBuilder {
    /// Construct the bounded controller and sole committed relay receiver.
    pub fn new(
        config: TxPoolConfig,
        snapshot: Arc<Snapshot>,
        assembler: Option<BlockAssemblerConfig>,
        cache: Arc<RwLock<TxVerificationCache>>,
        handle: &Handle,
        estimator: FeeEstimator,
    ) -> Result<(Self, TxPoolController, TxVerificationResultReceiver), AnyError> {
        let (chain_control_sender, chain_receiver) = mpsc::channel(CHAIN_CONTROL_CHANNEL_SIZE);
        let signal_receiver = new_tokio_exit_rx().child_token();
        let gate = RequestGate::new(ORDINARY_REQUEST_CAPACITY, READ_REQUEST_CAPACITY);
        let candidate_uncle_payload_limit =
            BoundedCandidateUncle::payload_limit(snapshot.consensus().max_block_bytes())
                .ok_or_else(|| {
                    OtherError::new("uncle residency bound is not representable".to_owned())
                })?;
        let chain_reorg_payload_limit =
            ChainReorgPayloadLimit::from_config(&config).ok_or_else(|| {
                OtherError::new("reorg residency bound is not representable".to_owned())
            })?;
        let assembler = assembler.and_then(|config| {
            BlockAssembler::new(config, Arc::clone(&snapshot))
                .inspect_err(|error| error!("failed to initialize block assembler: {error}"))
                .ok()
        });
        let recent_reject = Self::build_recent_reject(&config).map(Arc::new);
        let (pool, relay, drain) = Pool::new(
            config,
            snapshot,
            handle,
            cache,
            assembler,
            recent_reject,
            estimator,
        )?;
        let controller = TxPoolController {
            direct: DirectContext {
                pool: Arc::downgrade(&pool),
                gate: Arc::clone(&gate),
                signal: signal_receiver.clone(),
            },
            chain_control_sender,
            verification_command: pool.verification.clone(),
            handle: handle.clone(),
            administration_gate: AdministrationGate::new(),
            chain_reorg_payload_limit,
            candidate_uncle_payload_limit,
        };
        Ok((
            Self {
                pool,
                relay,
                callbacks: Callbacks::new(),
                gate: ClosingGate(gate),
                chain_receiver,
                signal_receiver,
                handle: handle.clone(),
            },
            controller,
            TxVerificationResultReceiver::from_authority(drain),
        ))
    }

    /// Register notification of committed pending transactions.
    ///
    /// The callback must follow the `Callbacks` contract and return promptly.
    pub fn register_pending(&mut self, callback: PendingCallback) {
        self.callbacks.register_pending(callback);
    }

    /// Register notification of committed proposed transactions.
    ///
    /// The callback must follow the `Callbacks` contract and return promptly.
    pub fn register_proposed(&mut self, callback: ProposedCallback) {
        self.callbacks.register_proposed(callback);
    }

    /// Register notification of committed transaction rejection.
    ///
    /// The callback must follow the `Callbacks` contract and return promptly.
    pub fn register_reject(&mut self, callback: RejectCallback) {
        self.callbacks.register_reject(callback);
    }

    /// Register strictly non-blocking notification callbacks (such as
    /// best-effort `try_send` fan-out).
    ///
    /// Unlike [`Self::register_pending`], [`Self::register_proposed`], and
    /// [`Self::register_reject`], these callbacks must never block, perform I/O,
    /// or reenter the controller, allowing ordered outbox batches that contain
    /// only non-blocking effects to publish inline without waking the dedicated
    /// publisher thread.
    pub fn register_nonblocking_callbacks(
        &mut self,
        pending: Option<PendingCallback>,
        proposed: Option<ProposedCallback>,
        reject: Option<RejectCallback>,
    ) {
        self.callbacks
            .register_nonblocking(pending, proposed, reject);
    }

    /// Return the optional recent rejection database.
    pub fn recent_reject(&self) -> Option<Arc<RecentReject>> {
        self.pool.recent_reject_db()
    }

    pub(crate) fn build_recent_reject(config: &TxPoolConfig) -> Option<RecentReject> {
        if config.recent_reject.as_os_str().is_empty() {
            warn!("Recent reject database is disabled!");
            return None;
        }
        let ttl =
            i32::from(config.keep_rejected_tx_hashes_days.max(1)).saturating_mul(SECONDS_PER_DAY);
        RecentReject::new(
            &config.recent_reject,
            config.keep_rejected_tx_hashes_count,
            ttl,
        )
        .inspect_err(|error| {
            error!(
                "Failed to open recent reject database {:?}: {error}",
                config.recent_reject
            )
        })
        .ok()
    }

    /// Start the service; its generation task joins all owned workers on stop.
    pub fn start<N: TxPoolNetwork>(self, network: N) {
        drop(self.start_inner(network));
    }

    pub(in crate::service) fn start_inner<N: TxPoolNetwork>(
        self,
        network: N,
    ) -> tokio::task::JoinHandle<()> {
        crate::runtime::verification::calibration::initialize();
        let handle = self.handle.clone();
        let network: TxPoolNetworkHandle = Arc::new(network);
        handle.spawn(self.run(network))
    }

    async fn run(self, network: TxPoolNetworkHandle) {
        let Some(persisted) =
            load_persisted_replay(Arc::clone(&self.pool.config), self.pool.current_snapshot())
                .await
        else {
            self.signal_receiver.cancel();
            self.pool.fault();
            self.pool.close_outbox();
            return;
        };
        let mut generation = RunningGeneration::start(self, network);
        generation.serve(persisted).await;
        generation.shutdown().await;
    }
}

/// Owns the generation's `RequestGate` and closes intake automatically when
/// dropped (covering both an unstarted builder and an aborted generation).
struct ClosingGate(Arc<RequestGate>);

impl Deref for ClosingGate {
    type Target = RequestGate;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for ClosingGate {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// A live runtime can wait asynchronously, even with one blocking slot. Only
/// runtime teardown can discard this detached wait. It must then finish
/// releasing the callback endpoints before the runtime owner returns.
struct PublisherExit(Option<oneshot::Receiver<()>>);

impl PublisherExit {
    async fn wait(mut self) {
        if let Some(exit) = &mut self.0 {
            let _ = exit.await;
            self.0 = None;
        }
    }
}

impl Drop for PublisherExit {
    fn drop(&mut self) {
        if let Some(exit) = self.0.take() {
            let _ = crate::util::block_offload(|| exit.blocking_recv());
        }
    }
}

/// Sole runtime owner of one live tx-pool generation: holds the `Pool`,
/// `ClosingGate`, background worker `JoinSet`, and dedicated publisher handle,
/// unifying normal startup/shutdown with cancellation/abort cleanup.
struct RunningGeneration {
    pool: Arc<Pool>,
    gate: ClosingGate,
    signal: CancellationToken,
    handle: Handle,
    background: JoinSet<Result<(), Error>>,
    publisher: Option<JoinHandle<Result<(), Error>>>,
    publisher_exit: Option<oneshot::Receiver<()>>,
    startup_complete: bool,
    completed: bool,
}

impl RunningGeneration {
    fn start(builder: TxPoolServiceBuilder, network: TxPoolNetworkHandle) -> Self {
        let TxPoolServiceBuilder {
            pool,
            relay,
            callbacks,
            gate,
            chain_receiver,
            signal_receiver: signal,
            handle,
        } = builder;
        let endpoints = pool.build_endpoints(network, relay, Arc::new(callbacks));
        let BackgroundHandles {
            workers: mut background,
            publisher,
            publisher_exit,
        } = pool.start_background(&handle, endpoints, &signal);
        background.spawn(chain_loop(Arc::clone(&pool), chain_receiver));
        Self {
            pool,
            gate,
            signal,
            handle,
            background,
            publisher: Some(publisher),
            publisher_exit: Some(publisher_exit),
            startup_complete: false,
            completed: false,
        }
    }

    async fn serve(&mut self, persisted: PreparedReplay) {
        // Completion releases replay immediately; leaving this scope on
        // cancellation also drops its remaining payloads before draining.
        let replay = self.pool.replay(persisted).fuse();
        tokio::pin!(replay);
        // Nested replay callbacks execute directly against `Pool` via the
        // reserved read lane. External requests wait until `gate.open()`.
        loop {
            tokio::select! {
                result = &mut replay, if !self.startup_complete => {
                    match result {
                        Ok((loaded, rejected)) => {
                            info!("Persistent tx-pool data loaded: {loaded} accepted, {rejected} rejected");
                            self.startup_complete = true;
                            if self.signal.is_cancelled() || self.pool.is_faulted() {
                                break;
                            }
                            self.gate.open();
                        }
                        Err(error) => {
                            error!("tx-pool persistence replay failed: {error}");
                            self.pool.fault();
                            break;
                        }
                    }
                },
                _ = self.signal.cancelled() => break,
                result = publisher_wait(&mut self.publisher) => {
                    error!("tx-pool publisher exited before drain: {result:?}");
                    self.pool.fault();
                    break;
                },
                result = self.background.join_next() => {
                    if !self.startup_complete || !self.pool.is_stopped() {
                        crate::metrics::record_failure(crate::metrics::FailureBoundary::WorkerExit);
                        error!("tx-pool background task exited: {result:?}");
                        self.pool.fault();
                    } else if !matches!(result, Some(Ok(Ok(())))) {
                        self.pool.fault();
                    }
                    break;
                },
            }
        }
    }

    async fn shutdown(mut self) {
        self.gate.close();
        self.signal.cancel();
        self.pool.stop();
        let timeout = Duration::from_secs(PIPELINE_SHUTDOWN_TIMEOUT_SECONDS);
        self.drain_workers(timeout).await;
        self.drain_publisher_and_save(timeout).await;
        info!("TxPool service exited");
        self.completed = true;
    }

    async fn drain_workers(&mut self, timeout: Duration) {
        let drain = async {
            let drained = self.gate.wait_drained().fuse();
            tokio::pin!(drained);
            let mut requests_drained = false;
            while !requests_drained || !self.background.is_empty() {
                tokio::select! {
                    _ = &mut drained, if !requests_drained => {
                        requests_drained = true;
                    }
                    result = self.background.join_next(), if !self.background.is_empty() => {
                        if !matches!(result, Some(Ok(Ok(())))) {
                            error!("tx-pool task failed while joining: {result:?}");
                            self.pool.fault();
                        }
                    }
                }
            }
        };
        if tokio::time::timeout(timeout, drain).await.is_err() {
            self.pool.fault();
            self.background.abort_all();
            while self.background.join_next().await.is_some() {}
        }
    }

    async fn drain_publisher_and_save(&mut self, timeout: Duration) {
        self.pool.close_outbox();
        if self.publisher.is_some() {
            match tokio::time::timeout(timeout, publisher_wait(&mut self.publisher)).await {
                Ok(Ok(Ok(()))) => {}
                Ok(result) => {
                    error!("tx-pool publisher failed while draining: {result:?}");
                    self.pool.fault();
                }
                Err(_) => {
                    self.pool.fault();
                    if let Some(handle) = self.publisher.as_ref() {
                        handle.abort();
                    }
                    let _ = publisher_wait(&mut self.publisher).await;
                }
            }
        }
        if self.startup_complete && self.pool.persistence_eligible() {
            if let Err(error) = self.pool.save().await {
                error!("failed to save tx-pool: {error}");
            }
        } else {
            warn!(
                "TxPool did not reach a complete state and publication boundary; skipping persistence"
            );
        }
    }
}

impl Drop for RunningGeneration {
    fn drop(&mut self) {
        if !self.completed {
            self.gate.close();
            self.signal.cancel();
            self.pool.fault();
            self.pool.close_outbox();
        }
        if let Some(mut exit) = self.publisher_exit.take()
            && matches!(exit.try_recv(), Err(oneshot::error::TryRecvError::Empty))
        {
            // A cancelled generation can leave a native callback in flight.
            // Give the runtime the final wait after closing request intake.
            let pending = PublisherExit(Some(exit));
            drop(self.handle.spawn(pending.wait()));
        }
    }
}

/// Ordered chain and administration command dispatcher owned by the service
/// generation, forwarding each command into `runtime::pool`.
pub(crate) async fn chain_loop(
    pool: Arc<Pool>,
    mut receiver: mpsc::Receiver<ChainControl>,
) -> Result<(), Error> {
    loop {
        let command = tokio::select! {
            command = receiver.recv() => command,
            _ = pool.wait_stopped() => None
        };
        let Some(command) = command else {
            pool.stop();
            receiver.close();
            while receiver.try_recv().is_ok() {}
            return Ok(());
        };
        let (result, reply) = match command {
            ChainControl::Reconcile { args, reply } => (pool.reconcile(&args).await, reply),
            ChainControl::UpdateIBDState { in_ibd, reply } => {
                pool.update_ibd_state(in_ibd);
                (Ok(()), reply)
            }
            ChainControl::Clear {
                admission,
                scope,
                reply,
            } => {
                let result = pool.clear(scope).await;
                // Release the exclusive administration slot before completing
                // or dropping `reply` so any sequential caller woken by
                // this response always observes the gate already free.
                drop(admission);
                (result, reply)
            }
        };
        match result {
            Ok(()) => {
                if let Err(error) = reply.send(()) {
                    error!("Responder sending chain_control failed {error:?}");
                }
            }
            Err(Error::Closed) => drop(reply),
            Err(error) => {
                drop(reply);
                return Err(error);
            }
        }
    }
}

async fn load_persisted_replay(
    config: Arc<TxPoolConfig>,
    snapshot: Arc<Snapshot>,
) -> Option<PreparedReplay> {
    match tokio::task::spawn_blocking(move || {
        crate::persisted::load_persistence_snapshot(&config)
            .and_then(|persisted| persisted.prepare_replay_with_snapshot(&snapshot))
    })
    .await
    {
        Ok(Ok(snapshot)) => Some(snapshot),
        Ok(Err(error)) => {
            error!("failed to prepare tx-pool persistence: {error}");
            Some(PreparedReplay::default())
        }
        Err(error) => {
            error!("persistence loader failed to join: {error}");
            None
        }
    }
}

/// Never take the handle before awaiting: select/timeout cancellation must
/// retain the join capability. Completion and clearing its slot cannot suspend.
async fn publisher_wait(
    publisher: &mut Option<JoinHandle<Result<(), Error>>>,
) -> Result<Result<(), Error>, tokio::task::JoinError> {
    let result = match publisher.as_mut() {
        Some(handle) => handle.await,
        None => std::future::pending().await,
    };
    *publisher = None;
    result
}

#[cfg(test)]
#[path = "../tests/service/builder.rs"]
mod tests;
