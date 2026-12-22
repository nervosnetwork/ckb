//! Runtime resources, shared commit helpers and generation coordination.
//! Worker execution, submission, read queries, and persistence share this single `Pool`.

pub(crate) use super::model::Error;
pub(crate) use super::notice::{Batch, Endpoints};
pub(crate) use super::relay::{RelayDrain, RelaySink};
#[cfg(feature = "internal")]
pub use super::store::VerifyObserverHook;
use super::{
    budget::ActivePermit,
    chain, ingress,
    jobs::{self, Job, Resolution, Verified},
    membership,
    model::{Entry, FullReason, Phase, Premises, Source},
    notice::{Class, Effect},
    query,
    queue::{WorkSelection, WorkStage},
    relay::production_authority_relay_mailbox,
    store::Store,
    template::Driver,
    waiting,
};
use crate::{
    block_assembler::{BlockAssembler, BoundedCandidateUncle},
    component::recent_reject::RecentReject,
    error::Reject,
    service::{BoundedTransaction, ChainControl, ChainReorgArgs, LocalRemovalCompetingProgress},
    util::block_offload,
    verification::non_contextual_verify,
};
use ckb_app_config::TxPoolConfig;
use ckb_async_runtime::Handle;
use ckb_fee_estimator::FeeEstimator;
use ckb_network::PeerIndex;
use ckb_script::ChunkCommand;
use ckb_snapshot::Snapshot;
use ckb_types::{
    core::{Cycle, TransactionView, error::OutPointError, tx_pool::EntryCompleted},
    packed::Byte32,
};
use ckb_util::parking_lot::Mutex;
use ckb_verification::cache::TxVerificationCache;
pub(crate) use compute::CapacitySignal;
pub(crate) use compute::{ComputePool, LocalStep, LocalTask, PushErrorKind, current_worker_pause};
use std::{
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
pub(crate) use submission::LocalFastOutcome;
use tokio::{
    sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, RwLock, Semaphore, mpsc, watch},
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

mod compute;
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PauseScope {
    External,
    Background,
    BlockScripts,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PauseFlags {
    external: bool,
    block_background: bool,
    block_script: bool,
    stopped: bool,
}

impl PauseFlags {
    fn command(self, paused: bool) -> ChunkCommand {
        if self.stopped {
            ChunkCommand::Stop
        } else if paused {
            ChunkCommand::Suspend
        } else {
            ChunkCommand::Resume
        }
    }

    fn background(self) -> ChunkCommand {
        self.command(self.external || self.block_background || self.block_script)
    }

    fn local(self) -> ChunkCommand {
        self.command(self.external || self.block_script)
    }
}

struct VerificationControlInner {
    flags: Mutex<PauseFlags>,
    background: watch::Sender<ChunkCommand>,
    local: watch::Sender<ChunkCommand>,
    local_pauses: OnceLock<Arc<[ckb_vm::machine::Pause]>>,
}

/// Scoped pause control separating background queue workers from local RPC
/// submission (`External` and `BlockScripts` pause both; `Background` pauses
/// only queue workers; `stop()` is terminal).
#[derive(Clone)]
pub(crate) struct VerificationControl(Arc<VerificationControlInner>);

impl VerificationControl {
    pub(crate) fn channel(
        command: ChunkCommand,
    ) -> (
        Self,
        watch::Receiver<ChunkCommand>,
        watch::Receiver<ChunkCommand>,
    ) {
        let initial = PauseFlags {
            external: matches!(command, ChunkCommand::Suspend),
            stopped: matches!(command, ChunkCommand::Stop),
            ..PauseFlags::default()
        };
        let (background, bg_rx) = watch::channel(initial.background());
        let (local, local_rx) = watch::channel(initial.local());
        (
            Self(Arc::new(VerificationControlInner {
                flags: Mutex::new(initial),
                background,
                local,
                local_pauses: OnceLock::new(),
            })),
            bg_rx,
            local_rx,
        )
    }

    fn attach_local_pauses(&self, pauses: Arc<[ckb_vm::machine::Pause]>) {
        let _ = self.0.local_pauses.set(pauses);
        if *self.0.local.borrow() != ChunkCommand::Resume {
            self.interrupt_local_pauses();
        }
    }

    fn interrupt_local_pauses(&self) {
        if let Some(pauses) = self.0.local_pauses.get() {
            for pause in pauses.iter() {
                pause.interrupt();
            }
        }
    }

    pub(crate) fn set_paused(
        &self,
        scope: PauseScope,
        paused: bool,
    ) -> Result<(), watch::error::SendError<ChunkCommand>> {
        let mut flags = self.0.flags.lock();
        if flags.stopped || self.0.background.is_closed() {
            return Err(watch::error::SendError(if paused {
                ChunkCommand::Suspend
            } else {
                ChunkCommand::Resume
            }));
        }
        match scope {
            PauseScope::External => flags.external = paused,
            PauseScope::Background => flags.block_background = paused,
            PauseScope::BlockScripts => flags.block_script = paused,
        }
        let local_next = flags.local();
        for (sender, next) in [
            (&self.0.background, flags.background()),
            (&self.0.local, local_next.clone()),
        ] {
            sender.send_if_modified(|current| {
                let changed = *current != next;
                *current = next;
                changed
            });
        }
        // Interrupt synchronous local compute workers AFTER publishing `local`
        // so every worker's Dekker check (`pause.free()` then `local.borrow()`)
        // is guaranteed to observe either the interrupt or the non-Resume state.
        if local_next != ChunkCommand::Resume {
            self.interrupt_local_pauses();
        }
        Ok(())
    }

    fn stop(&self) {
        let mut flags = self.0.flags.lock();
        flags.stopped = true;
        self.0.background.send_replace(ChunkCommand::Stop);
        self.0.local.send_replace(ChunkCommand::Stop);
        self.interrupt_local_pauses();
    }

    #[cfg(feature = "internal")]
    pub(crate) fn subscribe(&self) -> watch::Receiver<ChunkCommand> {
        self.0.background.subscribe()
    }

    #[cfg(feature = "internal")]
    pub(crate) fn subscribe_local(&self) -> watch::Receiver<ChunkCommand> {
        self.0.local.subscribe()
    }
}

/// Computation admitted through the pool's capacity and pause gate. The owned
/// permit stays with the caller while synchronous or asynchronous work runs.
pub(crate) struct ComputePermit {
    permit: Option<OwnedSemaphorePermit>,
    signal: compute::CapacitySignal,
}

impl ComputePermit {
    pub(crate) fn new(permit: OwnedSemaphorePermit, signal: compute::CapacitySignal) -> Self {
        Self {
            permit: Some(permit),
            signal,
        }
    }
}

impl Drop for ComputePermit {
    fn drop(&mut self) {
        // Release the semaphore permit before notifying capacity waiters so an
        // awakened worker immediately observes the freed slot.
        self.permit = None;
        self.signal.notify();
    }
}

/// Borrows a background worker's optional [`ComputePermit`] across `VmRunner`
/// slices so `ChunkCommand::Suspend` releases `self.cpu` back to local RPCs
/// and re-acquires it before resuming VM execution.
pub(crate) struct PermitLease<'a> {
    permit: &'a mut Option<ComputePermit>,
    semaphore: &'a Arc<Semaphore>,
    signal: compute::CapacitySignal,
}

impl<'a> PermitLease<'a> {
    pub(crate) fn new(
        permit: &'a mut Option<ComputePermit>,
        semaphore: &'a Arc<Semaphore>,
        signal: compute::CapacitySignal,
    ) -> Self {
        Self {
            permit,
            semaphore,
            signal,
        }
    }

    pub(crate) fn is_held(&self) -> bool {
        self.permit.is_some()
    }

    pub(crate) fn release(&mut self) {
        drop(self.permit.take());
    }

    pub(crate) async fn acquire(&mut self) -> Result<(), ()> {
        if self.permit.is_some() {
            return Ok(());
        }
        let permit = Arc::clone(self.semaphore)
            .acquire_owned()
            .await
            .map_err(|_| ())?;
        *self.permit = Some(ComputePermit::new(permit, self.signal.clone()));
        Ok(())
    }
}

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

pub(crate) struct Pool {
    pub(crate) config: Arc<TxPoolConfig>,
    pub(super) store: Arc<Store>,
    cache: Arc<RwLock<TxVerificationCache>>,
    pub(crate) verification: VerificationControl,
    commands: watch::Receiver<ChunkCommand>,
    local_commands: watch::Receiver<ChunkCommand>,
    direct: Arc<Semaphore>,
    cpu: Arc<Semaphore>,
    local_headroom_cpu: Option<Arc<Semaphore>>,
    compute: compute::ComputePool,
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
}

impl Pool {
    fn runtime_workers(handle: &Handle) -> Result<usize, Error> {
        let runtime = handle.clone().into_inner();
        if runtime.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
            return Err(Error::Full("multi-thread runtime required".into()));
        }
        Ok(runtime.metrics().num_workers().max(1))
    }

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
        let (verification, commands, local_commands) =
            VerificationControl::channel(ChunkCommand::Resume);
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
        let compute = compute::ComputePool::new(plan.total_compute);
        verification.attach_local_pauses(compute.worker_pauses());
        store.budget.attach_capacity_signal(compute.signal());
        Ok((
            Arc::new(Self {
                config: Arc::new(config),
                store,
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
            }),
            relay,
            drain,
        ))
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

    pub(crate) fn open(&self) -> Result<(), Error> {
        self.store.check_open(false)
    }

    pub(crate) fn close_outbox(&self) {
        self.store.outbox.close();
    }

    pub(crate) fn persistence_eligible(&self) -> bool {
        !self.store.is_faulted() && self.store.outbox.drained()
    }

    pub(crate) fn start_background(
        self: &Arc<Self>,
        handle: &Handle,
        endpoints: Endpoints,
        chain: mpsc::Receiver<ChainControl>,
        signal: &CancellationToken,
    ) -> BackgroundHandles {
        let (publisher, publisher_exit) =
            Arc::clone(&self.store.outbox).spawn_dedicated(handle, endpoints, signal.clone());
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
                Err(Error::Full(_)) => drop(cpu),
                Err(error) => return Err(error),
            }
            let mut commands = channel.clone();
            self.race_stop(commands.wait_for(|command| *command != ChunkCommand::Suspend))
                .await?
                .map_err(|_| Error::Closed)?;
        }
    }

    fn channel_ready(&self, channel: &watch::Receiver<ChunkCommand>) -> Result<(), Error> {
        self.open()?;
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
        self.open()?;
        let permit = self
            .race_stop(Arc::clone(&self.direct).acquire_owned())
            .await?
            .map_err(|_| Error::Closed)?;
        self.open()?;
        Ok(permit)
    }

    async fn direct_capacity(&self) -> Result<(ComputePermit, ActivePermit), Error> {
        loop {
            let changed = self.store.budget.active_changed.notified();
            tokio::pin!(changed);
            self.open()?;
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

    pub(crate) fn push_local_fast(
        &self,
        task: LocalTask,
    ) -> Result<(), (PushErrorKind, LocalTask)> {
        self.compute.push_local(task)
    }

    pub(crate) async fn wait_batch(&self, batch: Arc<Batch>) -> Result<(), Error> {
        batch.wait(&self.store.outbox).await
    }

    async fn published(&self, batch: Option<Arc<Batch>>) -> Result<(), Error> {
        if let Some(batch) = batch {
            self.wait_batch(batch).await?;
        }
        Ok(())
    }

    async fn reconcile(&self, command: &ChainReorgArgs) -> Result<(), Error> {
        let (batch, recovered) = self
            .commit_attempt(|| {
                block_offload(|| {
                    match chain::commit_reconcile(&self.store, command, &self.config) {
                        Err(Error::Full(FullReason::NoticeOutbox)) => {
                            Err(Error::Full(FullReason::NoticeOutbox))
                        }
                        Err(Error::Full(_)) => {
                            chain::commit_recover_bounded(&self.store, command).map(|b| (b, true))
                        }
                        result => result.map(|b| (b, false)),
                    }
                })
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
        self.published(batch).await
    }

    async fn clear(&self, scope: chain::ClearScope) -> Result<(), Error> {
        let batch = self
            .commit_attempt(|| chain::commit_clear(&self.store, scope.clone()))
            .await?;
        self.published(batch).await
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

    async fn expire_and_publish_metrics(&self) -> Result<(), Error> {
        self.store.publish_metrics();
        self.store.outbox.publish_metrics();
        let age = u64::from(self.config.expiry_hours)
            .checked_mul(MILLIS_PER_HOUR)
            .ok_or(Error::Fault("expiry configuration"))?;
        let before = ckb_systemtime::unix_time_as_millis().saturating_sub(age);
        for entry in self.store.expired(Instant::now(), before, EXPIRY_PAGE_SIZE) {
            let result = self
                .commit_attempt(|| {
                    if let Some(value) = entry.accepted() {
                        membership::commit_removal(
                            &self.store,
                            &entry,
                            &self.config,
                            Some(Reject::Expiry(value.timestamp)),
                        )
                    } else {
                        let hash = entry.hash_bytes();
                        let (_, batch) = self.store.commit_with(|tx| {
                            if !tx.state().is_owner(&entry) {
                                return Err(Error::Stale);
                            }
                            tx.commit_single(
                                Some(Arc::clone(&entry)),
                                None,
                                vec![Effect::relay_reject(hash)],
                                entry.source.notice_class(),
                            )
                        })?;
                        Ok(batch)
                    }
                })
                .await;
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
        loop {
            let changed = self.store.changed.notified();
            let room = self.store.outbox.room.notified();
            tokio::pin!(changed, room);
            if !self.store.should_continue("maintenance generation")? {
                return Ok(());
            }
            let wake_result = match waiting::commit_wake(&self.store, &mut wake_cursor) {
                Ok(progressed) => Ok(progressed),
                Err(Error::Stale) => Ok(true),
                Err(Error::Full(reason)) => Err(reason),
                Err(error) => return Err(error),
            };
            tokio::select! {
                biased;
                _ = self.stopped.cancelled() => return Ok(()),
                _ = expiry.tick() => {
                    self.expire_and_publish_metrics().await?;
                    tokio::task::yield_now().await;
                },
                _ = tokio::task::yield_now(), if wake_result == Ok(true) => {},
                _ = &mut changed, if wake_result != Ok(true) => {},
                _ = &mut room, if wake_result == Err(FullReason::NoticeOutbox) => {},
            }
        }
    }
}
