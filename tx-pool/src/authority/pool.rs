//! Internal runtime coordinator for one tx-pool generation.
//!
//! `Pool` assembles the authoritative [`Store`], off-lock verification cache,
//! [`ComputePool`], [`VerificationControl`], optional template [`Driver`], and
//! background worker tasks (`Resolve`, `Verify`, `maintain`, `chain_loop`,
//! dedicated `Outbox` publisher). Request admission, worker execution, read
//! queries, and persistence are implemented in sibling submodules.

pub(crate) use super::relay::RelayDrain;
use super::template::Driver;
#[cfg(feature = "internal")]
pub use crate::core::store::VerifyObserverHook;
pub(crate) use crate::core::{
    entry::Error,
    outbox::{Batch, RelaySink},
};
pub(crate) use crate::policy::query::AcceptedTransactionsWithCycles;
pub(crate) use crate::runtime::publisher::Endpoints;
use crate::{
    block_assembler::{BlockAssembler, BoundedCandidateUncle},
    callback::Callbacks,
    component::recent_reject::RecentReject,
    compute::{ComputeError, ComputePermit, ComputePool, LocalTask, VerificationControl},
    core::{
        entry::{FullReason, Source},
        outbox::{Class, Effect, production_authority_relay_mailbox},
        queue::{ActivePermit, WorkStage},
        state::OwnerEdit,
        store::{CommitNotice, ExpiryCursors, Store},
    },
    error::Reject,
    network::TxPoolNetworkHandle,
    policy::{chain, membership, query, waiting},
    runtime::{ScopedReorgExecutor, publisher::Publisher},
    service::{ChainControl, ChainReorgArgs},
    util::block_offload,
};
use ckb_app_config::TxPoolConfig;
use ckb_async_runtime::Handle;
use ckb_fee_estimator::FeeEstimator;
use ckb_script::ChunkCommand;
use ckb_snapshot::Snapshot;
use ckb_verification::cache::TxVerificationCache;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
pub(crate) use submission::LocalFastOutcome;
use tokio::{
    sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, RwLock, Semaphore, mpsc, watch},
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

mod execution;
mod persistence;
mod reads;
mod submission;

#[cfg(any(test, feature = "internal"))]
#[path = "../tests/authority/internal.rs"]
pub(in crate::authority) mod internal;

#[cfg(test)]
#[path = "../tests/authority/execution.rs"]
mod tests;

/// Bounded relay notification mailbox capacity between the publisher and relayer.
pub(in crate::authority) const RELAY_MAILBOX_MAX_ITEMS: usize = 512;
/// Maximum concurrent heavy pool-scan reads (all-IDs, entry-info,
/// input-snapshot, fee estimation, and cold detail ranking rebuilds).
const MAX_CONCURRENT_HEAVY_READS: usize = 2;
/// Milliseconds per hour for transaction expiry calculations.
const MILLIS_PER_HOUR: u64 = 3_600_000;
/// Maximum expired entries retired per one-second maintenance tick.
const EXPIRY_PAGE_SIZE: usize = 32;

pub(super) enum FastCapacityError {
    Contended,
    Suspended,
    Other(Error),
}

/// Owned handles for the background worker set and sole outbox publisher.
/// The caller joins `workers` first and `publisher` last; `publisher_exit`
/// closes once the native publisher thread has released its endpoints.
pub(crate) struct BackgroundHandles {
    pub(crate) workers: JoinSet<Result<(), Error>>,
    pub(crate) publisher: JoinHandle<Result<(), Error>>,
    pub(crate) publisher_exit: tokio::sync::oneshot::Receiver<()>,
}

/// Core runtime assembly for one tx-pool service generation.
pub(crate) struct Pool {
    pub(crate) config: Arc<TxPoolConfig>,
    pub(crate) store: Arc<Store>,
    pub(super) publisher: Arc<Publisher>,
    cache: Arc<RwLock<TxVerificationCache>>,
    pub(crate) verification: VerificationControl,
    commands: watch::Receiver<ChunkCommand>,
    local_commands: watch::Receiver<ChunkCommand>,
    direct: Arc<Semaphore>,
    cpu: Arc<Semaphore>,
    local_headroom_cpu: Option<Arc<Semaphore>>,
    compute: ComputePool,
    reads: Semaphore,
    /// Serializes cold full-pool ranking rebuilds so concurrent `get_tx_detail`
    /// callers share one rebuild per generation instead of capturing duplicate
    /// full-pool owner snapshots or holding multiple heavy-read permits.
    rank_rebuild: AsyncMutex<()>,
    input_snapshots: query::InputSnapshotCache,
    template: Option<Arc<Driver>>,
    recent: Option<Arc<RecentReject>>,
    estimator: FeeEstimator,
    // Held from before snapshot capture through the blocking disk write.
    save_gate: Arc<AsyncMutex<()>>,
    stopped: CancellationToken,
    #[cfg(test)]
    wait_publish_entered: std::sync::atomic::AtomicUsize,
}

impl Pool {
    // ── Assembly & Lifecycle ─────────────────────────────────────────────────

    pub(crate) fn new(
        config: TxPoolConfig,
        snapshot: Arc<Snapshot>,
        handle: &Handle,
        cache: Arc<RwLock<TxVerificationCache>>,
        assembler: Option<BlockAssembler>,
        recent: Option<Arc<RecentReject>>,
        estimator: FeeEstimator,
    ) -> Result<(Arc<Self>, RelaySink, RelayDrain), Error> {
        let runtime_workers = Self::runtime_workers(handle)?;
        let store = Store::with_runtime_workers(snapshot, &config, Some(runtime_workers))?;
        Self::with_store(config, store, cache, assembler, recent, estimator)
    }

    pub(in crate::authority) fn with_store(
        config: TxPoolConfig,
        store: Arc<Store>,
        cache: Arc<RwLock<TxVerificationCache>>,
        assembler: Option<BlockAssembler>,
        recent: Option<Arc<RecentReject>>,
        estimator: FeeEstimator,
    ) -> Result<(Arc<Self>, RelaySink, RelayDrain), Error> {
        let plan = store.budget.limits.concurrency;
        // Keep one FIFO waiter behind compute when active memory permits it.
        let direct_slots = plan.total_compute.saturating_add(1).min(plan.active_jobs);
        let compute = ComputePool::new(plan.total_compute);
        let (verification, commands, local_commands) =
            VerificationControl::channel(ChunkCommand::Resume, compute.worker_pauses());
        let (relay, receiver) = production_authority_relay_mailbox(
            RELAY_MAILBOX_MAX_ITEMS,
            store.budget.limits.per_job.edges,
        )
        .map_err(|_| Error::Full("relay mailbox configuration".into()))?;
        let drain = RelayDrain::new(receiver, &store);
        let template = assembler.map(|assembler| {
            Driver::new(
                Arc::clone(&store),
                assembler,
                Arc::clone(&cache),
                config.max_ancestors_count,
            )
        });
        let signal = compute.signal();
        store
            .budget
            .attach_capacity_wake(Arc::new(move || signal.notify()))?;
        let publisher = Publisher::new(Arc::clone(&store.outbox));
        Ok((
            Arc::new(Self {
                config: Arc::new(config),
                store,
                publisher,
                cache,
                verification,
                commands,
                local_commands,
                direct: Arc::new(Semaphore::new(direct_slots)),
                cpu: Arc::new(Semaphore::new(plan.bg_compute)),
                local_headroom_cpu: (plan.local_headroom > 0)
                    .then(|| Arc::new(Semaphore::new(plan.local_headroom))),
                compute,
                reads: Semaphore::new(MAX_CONCURRENT_HEAVY_READS),
                rank_rebuild: AsyncMutex::new(()),
                input_snapshots: query::InputSnapshotCache::default(),
                template,
                recent,
                estimator,
                save_gate: Arc::new(AsyncMutex::new(())),
                stopped: CancellationToken::new(),
                #[cfg(test)]
                wait_publish_entered: std::sync::atomic::AtomicUsize::new(0),
            }),
            relay,
            drain,
        ))
    }

    pub(crate) fn recent_reject_db(&self) -> Option<Arc<RecentReject>> {
        self.recent.clone()
    }

    /// Assemble the publisher endpoints from the pool's shared `recent_reject`
    /// and `estimator` plus the startup-time network and callback handles.
    pub(crate) fn build_endpoints(
        &self,
        network: TxPoolNetworkHandle,
        relay: RelaySink,
        callbacks: Arc<Callbacks>,
    ) -> Endpoints {
        Endpoints::new(
            network,
            relay,
            callbacks,
            self.recent.clone(),
            self.estimator.clone(),
        )
    }

    pub(crate) fn start_background(
        self: &Arc<Self>,
        handle: &Handle,
        endpoints: Endpoints,
        chain: mpsc::Receiver<ChainControl>,
        signal: &CancellationToken,
    ) -> BackgroundHandles {
        let (publisher, publisher_exit) =
            Arc::clone(&self.publisher).spawn_dedicated(handle, endpoints, signal.clone());
        let mut workers = JoinSet::new();
        let worker_count = self.store.budget.limits.workers;
        if worker_count == 0 {
            ckb_logger::warn!(
                "max_tx_verify_workers = 0 disables background transaction resolution and verification; network transactions and test submissions remain queued; synchronous local RPC submissions still work"
            );
        }
        for (stage, count) in [
            (WorkStage::Resolve, worker_count.min(1)),
            (WorkStage::Verify, worker_count),
        ] {
            for index in 0..count {
                workers.spawn(Arc::clone(self).worker(stage, index));
            }
        }
        workers.spawn(Arc::clone(self).maintain());
        workers.spawn(Arc::clone(self).chain_loop(chain));
        if let Some(driver) = &self.template {
            driver.start(&mut workers);
        }
        BackgroundHandles {
            workers,
            publisher,
            publisher_exit,
        }
    }

    pub(crate) fn stop(&self) {
        self.store.stop();
        self.verification.stop();
        self.stopped.cancel();
        self.compute.notify_capacity();
    }

    pub(crate) fn fault(&self) {
        self.store.fault();
        self.stop();
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.store.is_stopped()
    }

    pub(crate) fn is_faulted(&self) -> bool {
        self.store.is_faulted()
    }

    pub(super) fn ensure_open(&self) -> Result<(), Error> {
        self.store.check_open(false)
    }

    pub(crate) fn close_outbox(&self) {
        self.store.outbox.close();
    }

    pub(crate) fn persistence_eligible(&self) -> bool {
        !self.store.is_faulted() && self.store.outbox.drained()
    }

    #[cfg(test)]
    pub(crate) fn record_wait_publish_for_test(&self) {
        self.wait_publish_entered
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn wait_publish_entered_for_test(&self) -> usize {
        self.wait_publish_entered
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn runtime_workers(handle: &Handle) -> Result<usize, Error> {
        let runtime = handle.clone().into_inner();
        if runtime.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
            return Err(Error::Full("multi-thread runtime required".into()));
        }
        Ok(runtime.metrics().num_workers().max(1))
    }

    // ── Capacity, Commit & Publication Helpers ───────────────────────────────

    pub(super) async fn race_stop<T>(
        &self,
        fut: impl std::future::Future<Output = T>,
    ) -> Result<T, Error> {
        tokio::select! {
            value = fut => Ok(value),
            _ = self.stopped.cancelled() => Err(Error::Closed),
        }
    }

    async fn acquire_compute(
        &self,
        channel: &watch::Receiver<ChunkCommand>,
        allow_headroom: bool,
    ) -> Result<ComputePermit, Error> {
        let headroom = allow_headroom
            .then_some(self.local_headroom_cpu.as_ref())
            .flatten();
        loop {
            match self.channel_ready(channel) {
                Ok(()) => {}
                Err(Error::Full(_)) => {
                    let mut commands = channel.clone();
                    self.race_stop(commands.wait_for(|command| *command != ChunkCommand::Suspend))
                        .await?
                        .map_err(|_| Error::Closed)?;
                    continue;
                }
                Err(error) => return Err(error),
            }
            let cpu = match headroom {
                Some(headroom) => tokio::select! {
                    permit = Arc::clone(&self.cpu).acquire_owned() => permit.map_err(|_| Error::Closed)?,
                    permit = Arc::clone(headroom).acquire_owned() => permit.map_err(|_| Error::Closed)?,
                    _ = self.stopped.cancelled() => return Err(Error::Closed),
                },
                None => self
                    .race_stop(Arc::clone(&self.cpu).acquire_owned())
                    .await?
                    .map_err(|_| Error::Closed)?,
            };
            let cpu = ComputePermit::new(cpu, self.compute.signal());
            match self.channel_ready(channel) {
                Ok(()) => return Ok(cpu),
                Err(Error::Full(_)) => {
                    drop(cpu);
                    continue;
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn channel_ready(&self, channel: &watch::Receiver<ChunkCommand>) -> Result<(), Error> {
        self.ensure_open()?;
        match *channel.borrow() {
            ChunkCommand::Resume => Ok(()),
            ChunkCommand::Suspend => Err(Error::Full("verification is suspended".into())),
            ChunkCommand::Stop => Err(Error::Closed),
        }
    }

    async fn compute_background(&self) -> Result<ComputePermit, Error> {
        self.acquire_compute(&self.commands, false).await
    }

    async fn compute_local(&self) -> Result<ComputePermit, Error> {
        self.acquire_compute(&self.local_commands, true).await
    }

    fn try_local_cpu(&self, allow_headroom: bool) -> Option<ComputePermit> {
        let permit = Arc::clone(&self.cpu).try_acquire_owned().ok().or_else(|| {
            allow_headroom
                .then_some(self.local_headroom_cpu.as_ref())
                .flatten()
                .and_then(|headroom| Arc::clone(headroom).try_acquire_owned().ok())
        })?;
        Some(ComputePermit::new(permit, self.compute.signal()))
    }

    /// Non-blocking compute/memory acquisition for read-only `test_accept`
    /// previews. Deliberately draws only from `self.cpu` (never from
    /// `local_headroom_cpu`, which is reserved for committed local RPCs).
    fn try_direct_capacity(&self) -> Result<(ComputePermit, ActivePermit), Error> {
        self.channel_ready(&self.local_commands)?;
        let capacity = self
            .store
            .budget
            .try_local_with(|| self.try_local_cpu(false))?;
        self.channel_ready(&self.local_commands)?;
        Ok(capacity)
    }

    /// Non-blocking compute/memory acquisition for committed local fast-path
    /// RPCs; may draw from `local_headroom_cpu` when `self.cpu` is saturated.
    fn try_fast_direct_capacity(&self) -> Result<(ComputePermit, ActivePermit), FastCapacityError> {
        match self.channel_ready(&self.local_commands) {
            Ok(()) => {}
            Err(Error::Full(_)) => return Err(FastCapacityError::Suspended),
            Err(error) => return Err(FastCapacityError::Other(error)),
        }
        self.store
            .budget
            .try_local_with(|| self.try_local_cpu(true))
            .map_err(|error| match error {
                Error::Full(_) => FastCapacityError::Contended,
                error => FastCapacityError::Other(error),
            })
    }

    async fn acquire_direct_slot(&self) -> Result<OwnedSemaphorePermit, Error> {
        self.ensure_open()?;
        let permit = self
            .race_stop(Arc::clone(&self.direct).acquire_owned())
            .await?
            .map_err(|_| Error::Closed)?;
        self.ensure_open()?;
        Ok(permit)
    }

    async fn direct_capacity(&self) -> Result<(ComputePermit, ActivePermit), Error> {
        loop {
            let changed = self.store.budget.active_changed.notified();
            tokio::pin!(changed);
            self.ensure_open()?;
            let cpu = self.compute_local().await?;
            match self.store.budget.active(Source::Local) {
                Ok(memory) => return Ok((cpu, memory)),
                Err(Error::Full(_)) => drop(cpu),
                Err(error) => return Err(error),
            }
            self.race_stop(changed).await?;
        }
    }

    /// Retry only when the bounded notice outbox is temporarily saturated.
    async fn commit_attempt<T>(
        &self,
        mut attempt: impl FnMut() -> Result<T, Error>,
    ) -> Result<T, Error> {
        match attempt() {
            Err(Error::Full(FullReason::NoticeOutbox)) => {}
            result => return result,
        }
        loop {
            let changed = self.store.changed.notified();
            let room = self.store.outbox.room.notified();
            tokio::pin!(changed, room);
            match attempt() {
                Err(Error::Full(FullReason::NoticeOutbox)) => {
                    tokio::select! {
                        _ = &mut changed => {},
                        _ = &mut room => {}
                    }
                }
                result => return result,
            }
        }
    }

    pub(crate) fn push_local_fast(&self, task: LocalTask) -> Result<(), (ComputeError, LocalTask)> {
        self.compute.push_local(task)
    }

    pub(crate) async fn wait_batch(&self, batch: Arc<Batch>) -> Result<(), Error> {
        batch.wait(&self.store.outbox).await
    }

    async fn await_publication(&self, batch: Option<Arc<Batch>>) -> Result<(), Error> {
        if let Some(batch) = batch {
            self.wait_batch(batch).await?;
        }
        Ok(())
    }

    // ── Ordered Chain Control & Maintenance Loops ────────────────────────────

    async fn reconcile(&self, command: &ChainReorgArgs) -> Result<(), Error> {
        let mut prepared = block_offload(|| {
            chain::PreparedReorg::prepare(&self.store, command, &ScopedReorgExecutor)
        })?;
        let (batch, recovered) = self
            .commit_attempt(|| {
                block_offload(|| prepared.commit(&self.store, &self.config, &ScopedReorgExecutor))
            })
            .await?;
        if recovered {
            ckb_logger::warn!(
                "tx-pool committed bounded chain recovery after resource refusal; some pool transactions may have been discarded"
            );
        }
        if let (Some(template), Some(fork)) = (&self.template, command.fork()) {
            let maximum = BoundedCandidateUncle::payload_limit(
                command.snapshot().consensus().max_block_bytes(),
            )
            .unwrap_or(usize::MAX);
            for block in &fork.detached_blocks {
                match BoundedCandidateUncle::try_new(block.as_uncle(), maximum) {
                    Ok(uncle) => template.uncle(uncle),
                    Err(error) => ckb_logger::warn!("detached uncle unavailable: {error:?}"),
                }
            }
        }
        self.await_publication(batch).await
    }

    async fn clear(&self, scope: chain::ClearScope) -> Result<(), Error> {
        let batch = self
            .commit_attempt(|| chain::commit_clear(&self.store, scope.clone()))
            .await?;
        self.await_publication(batch).await
    }

    async fn chain_loop(
        self: Arc<Self>,
        mut receiver: mpsc::Receiver<ChainControl>,
    ) -> Result<(), Error> {
        loop {
            let command = tokio::select! {
                command = receiver.recv() => command,
                _ = self.stopped.cancelled() => None
            };
            let Some(command) = command else {
                self.stop();
                receiver.close();
                while receiver.try_recv().is_ok() {}
                return Ok(());
            };
            let (result, reply) = match command {
                ChainControl::Reconcile { args, reply } => (self.reconcile(&args).await, reply),
                ChainControl::UpdateIBDState { in_ibd, reply } => {
                    block_offload(|| self.estimator.update_ibd_state(in_ibd));
                    (Ok(()), reply)
                }
                ChainControl::Clear {
                    admission,
                    scope,
                    reply,
                } => {
                    let result = self.clear(scope).await;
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
                        ckb_logger::error!("Responder sending chain_control failed {error:?}");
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

    fn expire_and_publish_metrics(&self, expiry_cursors: &mut ExpiryCursors) -> Result<(), Error> {
        self.store.publish_metrics();
        self.store.outbox.publish_metrics();
        let age = u64::from(self.config.expiry_hours)
            .checked_mul(MILLIS_PER_HOUR)
            .ok_or(Error::Fault("expiry configuration"))?;
        let before = ckb_systemtime::unix_time_as_millis().saturating_sub(age);
        for entry in self
            .store
            .expired(Instant::now(), before, EXPIRY_PAGE_SIZE, expiry_cursors)
        {
            if !self.store.should_continue("maintenance generation")? {
                return Ok(());
            }
            // Best-effort per tick: never block `maintain()` on a saturated
            // `Remote` outbox, which would starve `Trusted` waiting wakes and
            // stall graceful shutdown before `close_outbox()` runs.
            let result = if let Some(value) = entry.accepted() {
                membership::commit_removal(
                    &self.store,
                    &entry,
                    &self.config,
                    Some(Reject::Expiry(value.timestamp)),
                )
            } else {
                let hash = entry.hash_bytes();
                self.store
                    .commit_with(|tx| {
                        if !tx.state().is_owner(&entry) {
                            return Err(Error::Stale);
                        }
                        tx.commit(
                            OwnerEdit::remove(Arc::clone(&entry)),
                            Vec::new(),
                            CommitNotice::Effects(
                                vec![Effect::relay_reject(hash)],
                                Class::from_source(entry.source),
                            ),
                        )
                    })
                    .map(|(_, batch)| batch)
            };
            match result {
                Ok(_) | Err(Error::Stale) | Err(Error::Full(_)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    async fn maintain(self: Arc<Self>) -> Result<(), Error> {
        let mut expiry = tokio::time::interval(Duration::from_secs(1));
        expiry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut wake_cursor = None;
        let mut expiry_cursors = ExpiryCursors::default();
        loop {
            let changed = self.store.changed.notified();
            let room = self.store.outbox.room.notified();
            tokio::pin!(changed, room);
            if !self.store.should_continue("maintenance generation")? {
                return Ok(());
            }
            let wake_result =
                match waiting::commit_wake(&self.store, &mut wake_cursor, |snapshot, point| {
                    use ckb_types::core::cell::{CellProvider, CellStatus};
                    matches!(
                        block_offload(|| snapshot.cell(point, false)),
                        CellStatus::Live(_)
                    )
                }) {
                    Ok(progressed) => Ok(progressed),
                    Err(Error::Stale) => Ok(true),
                    Err(Error::Full(reason)) => Err(reason),
                    Err(error) => return Err(error),
                };
            tokio::select! {
                biased;
                _ = self.stopped.cancelled() => return Ok(()),
                _ = expiry.tick() => {
                    self.expire_and_publish_metrics(&mut expiry_cursors)?;
                    tokio::task::yield_now().await;
                },
                _ = tokio::task::yield_now(), if wake_result == Ok(true) => {},
                _ = &mut changed, if wake_result != Ok(true) => {},
                _ = &mut room, if wake_result == Err(FullReason::NoticeOutbox) => {},
            }
        }
    }
}
