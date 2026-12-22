//! Worker execution and complete job settlement for the single `Pool`.

use super::{
    super::{
        ingress,
        jobs::{self, Job, Resolution, Verified},
        membership,
        model::{Error, FullReason, Phase, Premises, Resolved, Source},
        notice::Class,
        queue::{WorkSelection, WorkStage},
        state::OwnerEdit,
    },
    Pool,
};
use crate::{
    compute::{ComputePermit, PermitLease},
    error::Reject,
    verification::calibration::{PRESSURE_REFRESH_COOLDOWN, PROACTIVE_REFRESH_INTERVAL},
};
use ckb_script::ChunkCommand;
use ckb_snapshot::Snapshot;
use std::{sync::Arc, time::Duration};
use tokio::sync::watch;

/// Remote transactions burning at least this much VM CPU trigger work-conserving
/// soft pacing on their originating peer so honest peers are never starved.
const PEER_PACING_CPU_THRESHOLD: Duration = Duration::from_secs(1);
const PEER_PACING_MIN_DELAY: Duration = Duration::from_millis(200);
const PEER_PACING_MAX_DELAY: Duration = Duration::from_secs(2);

/// Outcome of attempting to commit a worker job's verification or rejection.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum JobSettlement {
    /// The authority commit succeeded (either accepting or rejecting the job).
    Committed,
    /// The job became stale, superseded, or fell back to error settlement/requeue.
    Deferred,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FullPolicy {
    RejectCapacity,
    Propagate,
}

impl Pool {
    pub(super) async fn requeue(&self, job: &Job) -> Result<(), Error> {
        let after = job.entry.try_with_phase(Phase::Resolve)?;
        while job.current() {
            let result = self.store.commit_with(|tx| {
                if !tx.state().is_owner(&job.entry) {
                    return Err(Error::Stale);
                }
                let edit = OwnerEdit::replace(Arc::clone(&job.entry), Arc::clone(&after))?;
                tx.commit_single(edit, Vec::new(), Class::Trusted)
            });
            match result {
                Ok(_) => return Ok(()),
                Err(Error::Stale) => tokio::task::yield_now().await,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub(super) async fn reject_job(
        &self,
        job: &Job,
        reject: Reject,
        premises: &Premises,
    ) -> Result<JobSettlement, Error> {
        let result = self
            .commit_attempt(|| {
                ingress::commit_rejection(
                    &self.store,
                    job.view,
                    premises,
                    ingress::RejectTarget::Current(&job.entry),
                    reject.clone(),
                )
            })
            .await;
        match result {
            Ok(_) => Ok(JobSettlement::Committed),
            Err(Error::Stale) => {
                self.requeue(job).await?;
                Ok(JobSettlement::Deferred)
            }
            Err(error) => Err(error),
        }
    }

    async fn reject_capacity(&self, job: &Job, reason: FullReason) -> Result<(), Error> {
        let _ = self
            .reject_job(job, Reject::Full(reason.to_string()), &Premises::default())
            .await?;
        Ok(())
    }

    /// Settle a non-rejection job error (`Stale`, stop-induced `Closed`, or
    /// `Full`) back to the queue or capacity rejection; fatal errors propagate.
    async fn settle_job_error(
        &self,
        job: &Job,
        error: Error,
        full_policy: FullPolicy,
    ) -> Result<(), Error> {
        match error {
            Error::Stale => self.requeue(job).await,
            Error::Closed if self.store.is_stopped() => self.requeue(job).await,
            Error::Full(reason) if full_policy == FullPolicy::RejectCapacity => {
                if self.store.is_stopped() {
                    self.requeue(job).await
                } else {
                    self.reject_capacity(job, reason).await
                }
            }
            error => Err(error),
        }
    }

    async fn settle_resolution(&self, job: &Job, resolution: Resolution) -> Result<(), Error> {
        let full_policy = if matches!(resolution, Resolution::Rejected(..)) {
            FullPolicy::Propagate
        } else {
            FullPolicy::RejectCapacity
        };
        let result = match ingress::ResolutionChange::prepare(&job.entry, resolution) {
            Ok(mut change) => self.commit_attempt(|| change.commit(job)).await,
            Err(error) => Err(error),
        };
        match result {
            Ok(_) => Ok(()),
            Err(error) => self.settle_job_error(job, error, full_policy).await,
        }
    }

    async fn settle_verification(
        &self,
        job: &Job,
        resolved: &Resolved,
        verified: Result<Verified, Error>,
    ) -> Result<(), Error> {
        if self.store.is_stopped() {
            return self.requeue(job).await;
        }
        match verified {
            Ok(verified) => {
                let spent = verified.spent_cpu();
                if self.accept_job(job, &verified).await? == JobSettlement::Committed
                    && spent >= PEER_PACING_CPU_THRESHOLD
                    && let Source::Remote { origin, .. } = job.entry.source
                {
                    let delay = spent
                        .checked_div(2)
                        .unwrap_or(PEER_PACING_MAX_DELAY)
                        .clamp(PEER_PACING_MIN_DELAY, PEER_PACING_MAX_DELAY);
                    self.store.pace_peer(origin.peer, delay);
                }
                Ok(())
            }
            Err(Error::Rejected(reject)) => {
                let is_budget_timeout = matches!(reject, Reject::ExcessiveVerifyTime);
                if self.reject_job(job, reject, &resolved.premises).await?
                    == JobSettlement::Committed
                    && is_budget_timeout
                    && let Source::Remote { origin, .. } = job.entry.source
                {
                    self.store.pace_peer(origin.peer, PEER_PACING_MAX_DELAY);
                }
                Ok(())
            }
            Err(error) => {
                self.settle_job_error(job, error, FullPolicy::RejectCapacity)
                    .await
            }
        }
    }

    /// Dispatch synchronous job work onto `ComputePool` while the worker still
    /// owns `job` and `cpu`.
    ///
    /// Both ordinary resolution and fused resolve-and-verify share this path so
    /// compute dispatch failures (such as cold-start OS thread creation
    /// failure) settle the single job cleanly (capacity rejection or stop
    /// requeue) and release `cpu` before returning `Ok(None)`, preventing an
    /// unhandled `Job` drop from faulting the entire tx-pool.
    async fn dispatch_job_compute<T: Send + 'static>(
        &self,
        job: &Job,
        cpu: ComputePermit,
        operation: impl FnOnce() -> Result<T, Error> + Send + 'static,
    ) -> Result<Option<(T, ComputePermit)>, Error> {
        let outcome = self
            .compute
            .run_permitted(operation)
            .await
            .map_err(Error::from)
            .and_then(|outcome| outcome);
        match outcome {
            Ok(value) => Ok(Some((value, cpu))),
            Err(error) => {
                drop(cpu);
                self.settle_job_error(job, error, FullPolicy::RejectCapacity)
                    .await?;
                Ok(None)
            }
        }
    }

    pub(super) async fn resolve_job(&self, job: &Job, cpu: ComputePermit) -> Result<(), Error> {
        let store = Arc::clone(&self.store);
        let entry = Arc::clone(&job.entry);
        let config = Arc::clone(&self.config);
        let Some(((_, resolution), cpu)) = self
            .dispatch_job_compute(job, cpu, move || {
                jobs::resolve(&store, &entry, &config, None)
            })
            .await?
        else {
            return Ok(());
        };
        drop(cpu);
        self.settle_resolution(job, resolution).await
    }

    pub(super) async fn accept_job(
        &self,
        job: &Job,
        verified: &Verified,
    ) -> Result<JobSettlement, Error> {
        if !job.current() {
            return Ok(JobSettlement::Deferred);
        }
        let result =
            match membership::PreparedAdmissionInput::new(&job.entry, verified, &self.config) {
                Ok(mut prepared) => {
                    self.commit_attempt(|| {
                        self.ensure_open()?;
                        prepared.commit(&self.store, Some(Arc::clone(&job.entry)))
                    })
                    .await
                }
                Err(error) => Err(error),
            };
        match result {
            Ok(_receipt) => Ok(JobSettlement::Committed),
            Err(error) => {
                self.settle_job_error(job, error, FullPolicy::RejectCapacity)
                    .await?;
                Ok(JobSettlement::Deferred)
            }
        }
    }

    async fn maybe_refresh_calibration(&self, min_age: Duration) {
        if let Some(guard) = crate::verification::calibration::try_begin_refresh(min_age) {
            let _ = self.compute.run_permitted(move || guard.run()).await;
        }
    }

    /// Run proactive calibration check, script verification, pressure-triggered
    /// recalibration, permit release, and settlement for both queued and fused
    /// verification jobs.
    async fn verify_and_settle_job(
        &self,
        job: &Job,
        resolved: Arc<Resolved>,
        snapshot: Option<Arc<Snapshot>>,
        cpu: ComputePermit,
        commands: &mut watch::Receiver<ChunkCommand>,
    ) -> Result<(), Error> {
        let mut cpu = Some(cpu);
        self.maybe_refresh_calibration(PROACTIVE_REFRESH_INTERVAL)
            .await;
        let runtime = crate::verification::VerifyRuntime::new(&self.cache, commands, &self.compute)
            .with_permit(PermitLease::new(&mut cpu, &self.cpu, self.compute.signal()));
        let verified = jobs::verify(
            &self.store,
            snapshot,
            &job.entry,
            Arc::clone(&resolved),
            &self.config,
            runtime,
        )
        .await;
        if !self.store.is_stopped()
            && matches!(verified, Err(Error::Rejected(Reject::ExcessiveVerifyTime)))
        {
            self.maybe_refresh_calibration(PRESSURE_REFRESH_COOLDOWN)
                .await;
        }
        drop(cpu);
        self.settle_verification(job, &resolved, verified).await
    }

    /// Fused `Resolve -> Verify -> Accept` fast path for `Verify` workers
    /// whenever `queues.verify` is empty, skipping the intermediate `Phase::Verify`
    /// write lock and queue round-trip.
    async fn resolve_and_verify_fused(
        &self,
        job: &Job,
        cpu: ComputePermit,
        commands: &mut watch::Receiver<ChunkCommand>,
    ) -> Result<(), Error> {
        let store = Arc::clone(&self.store);
        let entry = Arc::clone(&job.entry);
        let config = Arc::clone(&self.config);
        let view = job.view;
        let Some(((snapshot, resolution), cpu)) = self
            .dispatch_job_compute(job, cpu, move || {
                jobs::resolve(&store, &entry, &config, Some(view))
            })
            .await?
        else {
            return Ok(());
        };
        let Resolution::Ready(resolved) = resolution else {
            drop(cpu);
            return self.settle_resolution(job, resolution).await;
        };
        if self.store.is_stopped() {
            drop(cpu);
            return self.requeue(job).await;
        }
        self.verify_and_settle_job(job, resolved, Some(snapshot), cpu, commands)
            .await
    }

    fn pop_worker_job(&self, primary_stage: WorkStage, index: usize) -> Result<Option<Job>, Error> {
        let selection = if primary_stage == WorkStage::Verify
            && index == 0
            && self.store.budget.limits.workers > 1
        {
            WorkSelection::SmallOnly
        } else {
            WorkSelection::Any
        };
        match primary_stage {
            WorkStage::Resolve => self.store.pop(WorkStage::Resolve, WorkSelection::Any),
            WorkStage::Verify => match self.store.pop(WorkStage::Verify, selection) {
                Ok(None) => self.store.pop(WorkStage::Resolve, selection),
                selected => selected,
            },
        }
    }

    pub(super) async fn worker(
        self: Arc<Self>,
        primary_stage: WorkStage,
        index: usize,
    ) -> Result<(), Error> {
        let mut commands = self.commands.clone();
        loop {
            let (cpu, mut job) = {
                let work = self.store.work.notified();
                let memory = self.store.budget.active_changed.notified();
                tokio::pin!(work, memory);
                if !self.store.should_continue("worker generation")? {
                    return Ok(());
                }
                let selected = if self.store.has_queued_work() {
                    let cpu = match self.compute_background().await {
                        Ok(cpu) => cpu,
                        Err(Error::Closed) => return Ok(()),
                        Err(error) => return Err(error),
                    };
                    match self.pop_worker_job(primary_stage, index) {
                        Ok(Some(job)) => Some((cpu, job)),
                        Ok(None) | Err(Error::Full(_)) => {
                            drop(cpu);
                            None
                        }
                        Err(error) => return Err(error),
                    }
                } else {
                    None
                };
                let Some(selected) = selected else {
                    tokio::select! {
                        _ = &mut work => {},
                        _ = &mut memory => {},
                        _ = self.stopped.cancelled() => return Ok(())
                    }
                    continue;
                };
                selected
            };
            if let Phase::Verify(resolved) = &job.entry.phase {
                let resolved = Arc::clone(resolved);
                self.verify_and_settle_job(&job, resolved, None, cpu, &mut commands)
                    .await?;
            } else if primary_stage == WorkStage::Verify && !self.store.has_verify_work() {
                self.resolve_and_verify_fused(&job, cpu, &mut commands)
                    .await?;
            } else {
                self.resolve_job(&job, cpu).await?;
            }
            job.mark_handled();
        }
    }
}
