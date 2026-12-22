//! Direct and queued submission, removal and internal fixture admission.

use super::super::model::{Premises, Resolved, hash_key};
use super::super::store::PublishMode;
use super::{membership::Admission, *};
use ckb_snapshot::Snapshot;

// Verification/admission capacity is an ordinary local refusal. Errors from
// publication keep their service-failure meaning and do not pass this boundary.
fn capacity_rejection(error: Error) -> Error {
    match error {
        Error::Full(reason) => Error::Rejected(Reject::Full(reason.to_string())),
        error => error,
    }
}

struct LocalCommitContext {
    candidate: Arc<Entry>,
    before: Option<Arc<Entry>>,
    view: u64,
}

enum LocalDecision {
    Admit(Verified),
    Reject(Reject, Premises),
}

enum LocalVerifyStage {
    Decided(Result<LocalDecision, Error>),
    NeedsAsyncVerify {
        snapshot: Arc<Snapshot>,
        resolved: Arc<Resolved>,
    },
}

enum HandoffStage {
    Fresh,
    NeedsAsyncVerify {
        ctx: LocalCommitContext,
        snapshot: Arc<Snapshot>,
        resolved: Arc<Resolved>,
    },
    ReadyToCommit {
        ctx: LocalCommitContext,
        decision: LocalDecision,
    },
}

/// Permit-free state handed from a compute worker to the async local path when
/// verification is paused, the proof cache is write-locked, or the notice
/// outbox is temporarily full.
pub(crate) struct LocalHandoff {
    transaction: Arc<TransactionView>,
    arrival: u64,
    stage: HandoffStage,
}

impl LocalHandoff {
    fn fresh(transaction: Arc<TransactionView>, arrival: u64) -> Self {
        Self {
            transaction,
            arrival,
            stage: HandoffStage::Fresh,
        }
    }
}

const LOCAL_FAST_STALE_RETRIES: usize = 4;

/// Result of running a direct local submission on a dedicated compute worker.
pub(crate) enum LocalFastOutcome {
    /// Finished commit/rejection and any required outbox publication.
    Done(Result<Result<(), Reject>, Error>),
    /// Committed and activated `batch` in `Outbox`; caller awaits publication.
    WaitPublish {
        result: Result<(), Reject>,
        batch: Arc<Batch>,
    },
    /// Compute or active-job capacity was momentarily contended; requeue in
    /// `ComputePool::local` and wait for capacity instead of cascading into
    /// async fallback.
    RetryCapacity(BoundedTransaction),
    /// Needs async retry/wait (verification paused, async VM fallback, outbox
    /// temporarily full, or repeated view churn); preserves already-completed
    /// preparation or verification without holding compute or active permits.
    FallbackAsync(Box<LocalHandoff>),
}

fn fast_error(error: Error) -> LocalFastOutcome {
    match capacity_rejection(error) {
        Error::Rejected(reject) => LocalFastOutcome::Done(Ok(Err(reject))),
        other => LocalFastOutcome::Done(Err(other)),
    }
}

async fn consume_batch_coop(count: usize) {
    for _ in 0..count {
        tokio::task::coop::consume_budget().await;
    }
}

struct LocalPrepared {
    ctx: LocalCommitContext,
    snapshot: Arc<Snapshot>,
    resolved: Result<Arc<Resolved>, (Reject, Premises)>,
}

fn prepare_local_with(
    store: &Store,
    config: &TxPoolConfig,
    transaction: &Arc<TransactionView>,
    arrival: u64,
) -> Result<LocalPrepared, Error> {
    let hash = transaction.hash_ref();
    let points = jobs::prefetch_points(transaction, store.budget.limits.per_job.edges);
    let mut premises = Premises::default();
    let obs = store.observe_resolution(Some(hash), &points, &mut premises)?;
    if obs.before.as_ref().is_some_and(|e| e.accepted().is_some()) {
        return Err(Error::Rejected(Reject::Duplicated(hash.clone())));
    }
    let candidate = Entry::try_new(
        Arc::clone(transaction),
        obs.before.as_ref().map_or(arrival, |entry| entry.arrival),
        Source::Local,
        Phase::Resolve,
    )?;
    let resolved = match non_contextual_verify(obs.snapshot.consensus(), transaction) {
        Err(reject) => {
            let mut reject_premises = Premises::default();
            reject_premises.observe_owner(hash, obs.before.as_ref())?;
            Err((reject, reject_premises))
        }
        Ok(()) => {
            match jobs::resolve_prefetched(store, &candidate, config, &obs, premises, &points)? {
                Resolution::Ready(resolved) => {
                    resolved.premises.check_owner(hash, obs.before.as_ref())?;
                    Ok(resolved)
                }
                Resolution::Waiting(keys, mut premises) => {
                    premises.observe_owner(hash, obs.before.as_ref())?;
                    let point = keys
                        .into_iter()
                        .next()
                        .ok_or(Error::Fault("missing cell condition"))?;
                    Err((Reject::Resolve(OutPointError::Unknown(point)), premises))
                }
                Resolution::Rejected(reject, mut premises) => {
                    premises.observe_owner(hash, obs.before.as_ref())?;
                    Err((reject, premises))
                }
            }
        }
    };
    Ok(LocalPrepared {
        ctx: LocalCommitContext {
            candidate,
            before: obs.before,
            view: obs.view,
        },
        snapshot: obs.snapshot,
        resolved,
    })
}

/// Normalize a script-verification outcome into an admission/rejection decision
/// bound to the candidate's observed premises. Shared by both synchronous fast
/// execution and asynchronous VM fallback.
fn normalize_local_verification(
    ctx: &LocalCommitContext,
    resolved: &Resolved,
    result: Result<Verified, Error>,
) -> Result<LocalDecision, Error> {
    match result {
        Ok(verified) => Ok(LocalDecision::Admit(verified)),
        Err(Error::Rejected(reject)) => {
            let mut premises = resolved.premises.clone();
            premises.observe_owner(ctx.candidate.transaction.hash_ref(), ctx.before.as_ref())?;
            Ok(LocalDecision::Reject(reject, premises))
        }
        Err(error) => Err(error),
    }
}

/// Run local resolution and synchronous VM/proof-cache verification in one
/// synchronous frame on a dedicated compute worker.
fn prepare_and_verify_local_with(
    store: &Store,
    config: &TxPoolConfig,
    cache: &RwLock<TxVerificationCache>,
    local_commands: &watch::Receiver<ChunkCommand>,
    transaction: &Arc<TransactionView>,
    arrival: u64,
) -> Result<(LocalCommitContext, LocalVerifyStage), Error> {
    let LocalPrepared {
        ctx,
        snapshot,
        resolved,
    } = prepare_local_with(store, config, transaction, arrival)?;
    let stage = match resolved {
        Err((reject, premises)) => {
            LocalVerifyStage::Decided(Ok(LocalDecision::Reject(reject, premises)))
        }
        Ok(resolved) => match jobs::try_verify_local_sync(
            #[cfg(any(test, feature = "internal"))]
            store,
            &snapshot,
            &ctx.candidate,
            Arc::clone(&resolved),
            cache,
            local_commands,
        ) {
            Some(result) => {
                LocalVerifyStage::Decided(normalize_local_verification(&ctx, &resolved, result))
            }
            None => LocalVerifyStage::NeedsAsyncVerify { snapshot, resolved },
        },
    };
    Ok((ctx, stage))
}

impl Pool {
    fn commit_local_rejection(
        &self,
        view: u64,
        hash: &Byte32,
        reject: &Reject,
        premises: &Premises,
    ) -> Result<Option<Arc<Batch>>, Error> {
        self.open()?;
        ingress::commit_rejection(
            &self.store,
            view,
            premises,
            None,
            hash,
            Source::Local,
            reject.clone(),
        )
    }

    fn commit_local_decision_inline(
        &self,
        ctx: &LocalCommitContext,
        decision: &LocalDecision,
    ) -> Result<(Option<Arc<Batch>>, Option<Reject>), Error> {
        match decision {
            LocalDecision::Admit(verified) => {
                self.open()?;
                membership::PreparedAdmissionInput::new(
                    &ctx.candidate,
                    verified,
                    &self.config,
                    Admission::Commit,
                )?
                .commit_with_publish(
                    &self.store,
                    ctx.before.clone(),
                    PublishMode::Inline,
                )
            }
            LocalDecision::Reject(reject, premises) => {
                let batch = self.commit_local_rejection(
                    ctx.view,
                    ctx.candidate.transaction.hash_ref(),
                    reject,
                    premises,
                )?;
                Ok((batch, Some(reject.clone())))
            }
        }
    }

    async fn verify_local_async(
        &self,
        ctx: &LocalCommitContext,
        snapshot: Arc<Snapshot>,
        resolved: Arc<Resolved>,
        cpu: ComputePermit,
    ) -> Result<LocalDecision, Error> {
        let mut local_commands = self.local_commands.clone();
        let verified = jobs::verify_with_snapshot(
            #[cfg(any(test, feature = "internal"))]
            &self.store,
            snapshot,
            &ctx.candidate,
            Arc::clone(&resolved),
            &self.config,
            crate::verification::VerifyRuntime::new(
                &self.cache,
                &mut local_commands,
                &self.compute,
            ),
        )
        .await;
        drop(cpu);
        self.open()?;
        normalize_local_verification(ctx, &resolved, verified).map_err(capacity_rejection)
    }

    async fn settle_local_decision(
        &self,
        ctx: LocalCommitContext,
        decision: LocalDecision,
        memory: Option<ActivePermit>,
        preview: bool,
    ) -> Result<EntryCompleted, Error> {
        match decision {
            LocalDecision::Reject(reject, premises) => {
                let view = ctx.view;
                let hash = ctx.candidate.transaction.hash();
                drop((ctx, memory));
                if preview {
                    self.store.validate_preview_premises(view, &premises)?;
                } else {
                    let batch = self
                        .commit_attempt(|| {
                            self.commit_local_rejection(view, &hash, &reject, &premises)
                        })
                        .await?;
                    self.published(batch).await?;
                }
                Err(Error::Rejected(reject))
            }
            LocalDecision::Admit(verified) => {
                self.open()?;
                let completed = EntryCompleted {
                    cycles: verified.cycles(),
                    fee: verified.resolved().fee,
                };
                let mode = if preview {
                    Admission::Preview
                } else {
                    Admission::Commit
                };
                let prepared = membership::PreparedAdmissionInput::new(
                    &ctx.candidate,
                    &verified,
                    &self.config,
                    mode,
                )
                .map_err(capacity_rejection)?;
                let (batch, rejection) = if preview {
                    prepared
                        .preview(&self.store, ctx.before)
                        .map(|reject| (None, reject))
                } else {
                    self.commit_attempt(|| {
                        self.open()?;
                        prepared.commit(&self.store, ctx.before.clone())
                    })
                    .await
                }
                .map_err(capacity_rejection)?;
                drop((verified, memory));
                self.published(batch).await?;
                match rejection {
                    Some(reject) => Err(Error::Rejected(reject)),
                    None => Ok(completed),
                }
            }
        }
    }

    /// Execute a direct local submission end-to-end on a dedicated compute OS
    /// thread without `GlobalRt` task spawns or `block_in_place`. Falls back
    /// losslessly to the async path if capacity is contended, verification is
    /// paused, the proof cache is write-locked, or the outbox is full.
    pub(crate) fn try_execute_local_fast(&self, tx: BoundedTransaction) -> LocalFastOutcome {
        if let Err(error) = self.open() {
            return LocalFastOutcome::Done(Err(error));
        }
        let arrival = match self.store.next_arrival() {
            Ok(arrival) => arrival,
            Err(error) => return LocalFastOutcome::Done(Err(error)),
        };
        for _ in 0..=LOCAL_FAST_STALE_RETRIES {
            let (cpu, memory) = match self.try_fast_direct_capacity() {
                Ok(capacity) => capacity,
                Err(FastCapacityError::Contended) => return LocalFastOutcome::RetryCapacity(tx),
                Err(FastCapacityError::Suspended) => {
                    return LocalFastOutcome::FallbackAsync(Box::new(LocalHandoff::fresh(
                        tx.into_transaction(),
                        arrival,
                    )));
                }
                Err(FastCapacityError::Other(error)) => return LocalFastOutcome::Done(Err(error)),
            };
            // Propagate preparation outcomes (e.g. Duplicated or Full) before
            // re-checking `self.open()` at the verify/commit boundary.
            let prepared = prepare_and_verify_local_with(
                &self.store,
                &self.config,
                &self.cache,
                &self.local_commands,
                tx.as_transaction(),
                arrival,
            );
            drop(cpu);
            let (ctx, stage) = match prepared {
                Ok(ready) => ready,
                Err(Error::Stale) => {
                    drop(memory);
                    continue;
                }
                Err(error) => {
                    drop(memory);
                    return fast_error(error);
                }
            };
            if let Err(error) = self.open() {
                drop(memory);
                return LocalFastOutcome::Done(Err(error));
            }
            let decision = match stage {
                LocalVerifyStage::NeedsAsyncVerify { snapshot, resolved } => {
                    drop(memory);
                    return LocalFastOutcome::FallbackAsync(Box::new(LocalHandoff {
                        transaction: tx.into_transaction(),
                        arrival,
                        stage: HandoffStage::NeedsAsyncVerify {
                            ctx,
                            snapshot,
                            resolved,
                        },
                    }));
                }
                LocalVerifyStage::Decided(result) => match result {
                    Ok(decision) => decision,
                    Err(Error::Stale) => {
                        drop(memory);
                        continue;
                    }
                    Err(error) => {
                        drop(memory);
                        return fast_error(error);
                    }
                },
            };
            let commit = self.commit_local_decision_inline(&ctx, &decision);
            drop(memory);
            return match commit {
                Ok((batch, rejection)) => {
                    let result = rejection.map_or(Ok(()), Err);
                    match batch {
                        Some(batch) if !batch.is_published() => {
                            LocalFastOutcome::WaitPublish { result, batch }
                        }
                        _ => LocalFastOutcome::Done(Ok(result)),
                    }
                }
                Err(Error::Full(FullReason::NoticeOutbox)) => {
                    LocalFastOutcome::FallbackAsync(Box::new(LocalHandoff {
                        transaction: tx.into_transaction(),
                        arrival,
                        stage: HandoffStage::ReadyToCommit { ctx, decision },
                    }))
                }
                Err(Error::Stale) => continue,
                Err(error) => fast_error(error),
            };
        }
        LocalFastOutcome::FallbackAsync(Box::new(LocalHandoff::fresh(
            tx.into_transaction(),
            arrival,
        )))
    }

    /// Reply after verification, admission and publication complete.
    pub(crate) async fn submit_local(
        &self,
        transaction: BoundedTransaction,
    ) -> Result<Result<EntryCompleted, Reject>, Error> {
        let arrival = self.store.next_arrival()?;
        self.process_local(
            LocalHandoff::fresh(transaction.into_transaction(), arrival),
            false,
        )
        .await
    }

    /// Continue a direct local submission handed off from the sync compute path.
    pub(crate) async fn submit_local_handoff(
        &self,
        handoff: LocalHandoff,
    ) -> Result<Result<(), Reject>, Error> {
        self.process_local(handoff, false)
            .await
            .map(|result| result.map(|_| ()))
    }

    /// Verify admission without changing membership or waiting for capacity.
    pub(crate) async fn test_accept(
        &self,
        transaction: BoundedTransaction,
    ) -> Result<Result<EntryCompleted, Reject>, Error> {
        let arrival = self.store.next_arrival()?;
        self.process_local(
            LocalHandoff::fresh(transaction.into_transaction(), arrival),
            true,
        )
        .await
    }

    async fn process_local(
        &self,
        mut handoff: LocalHandoff,
        preview: bool,
    ) -> Result<Result<EntryCompleted, Reject>, Error> {
        // `_direct` outlives `_memory` inside `attempt_local`, guaranteeing the
        // next FIFO waiter wakes strictly after this submission's `ActivePermit`
        // has been released.
        let _direct = if preview {
            None
        } else {
            match self.acquire_direct_slot().await.map_err(capacity_rejection) {
                Ok(slot) => Some(slot),
                Err(Error::Rejected(reject)) => return Ok(Err(reject)),
                Err(error) => return Err(error),
            }
        };
        loop {
            let stage = std::mem::replace(&mut handoff.stage, HandoffStage::Fresh);
            match self
                .attempt_local(&handoff.transaction, handoff.arrival, stage, preview)
                .await
            {
                Err(Error::Stale) => continue,
                Err(Error::Rejected(reject)) => return Ok(Err(reject)),
                result => return result.map(Ok),
            }
        }
    }

    async fn attempt_local(
        &self,
        transaction: &Arc<TransactionView>,
        arrival: u64,
        stage: HandoffStage,
        preview: bool,
    ) -> Result<EntryCompleted, Error> {
        let (ctx, decision, memory) = match stage {
            HandoffStage::ReadyToCommit { ctx, decision } => (ctx, decision, None),
            HandoffStage::NeedsAsyncVerify {
                ctx,
                snapshot,
                resolved,
            } => {
                self.open()?;
                let (cpu, memory) = self.direct_capacity().await.map_err(capacity_rejection)?;
                if self.store.view() != ctx.view {
                    return Err(Error::Stale);
                }
                let decision = self
                    .verify_local_async(&ctx, snapshot, resolved, cpu)
                    .await?;
                (ctx, decision, Some(memory))
            }
            HandoffStage::Fresh => {
                self.open()?;
                let capacity = if preview {
                    self.try_direct_capacity()
                } else {
                    self.direct_capacity().await
                };
                let (cpu, memory) = capacity.map_err(capacity_rejection)?;
                let store = Arc::clone(&self.store);
                let config = Arc::clone(&self.config);
                let cache = Arc::clone(&self.cache);
                let local_commands = self.local_commands.clone();
                let tx = Arc::clone(transaction);
                let (ctx, verify_stage) = self
                    .compute
                    .run_permitted(move || {
                        prepare_and_verify_local_with(
                            &store,
                            &config,
                            &cache,
                            &local_commands,
                            &tx,
                            arrival,
                        )
                    })
                    .await
                    .map_err(capacity_rejection)?
                    .map_err(capacity_rejection)?;
                self.open()?;
                let decision = match verify_stage {
                    LocalVerifyStage::Decided(result) => {
                        drop(cpu);
                        result.map_err(capacity_rejection)?
                    }
                    LocalVerifyStage::NeedsAsyncVerify { snapshot, resolved } => {
                        self.verify_local_async(&ctx, snapshot, resolved, cpu)
                            .await?
                    }
                };
                (ctx, decision, Some(memory))
            }
        };
        self.settle_local_decision(ctx, decision, memory, preview)
            .await
    }

    pub(super) async fn ingest(
        &self,
        transaction: Arc<TransactionView>,
        source: Source,
    ) -> Result<(), Error> {
        loop {
            self.open()?;
            match self
                .commit_attempt(|| {
                    self.open()?;
                    ingress::commit_ingress(&self.store, Arc::clone(&transaction), source)
                })
                .await
            {
                Ok(batch) => return self.published(batch).await,
                Err(Error::Stale) => tokio::task::yield_now().await,
                Err(Error::Full(reason)) => {
                    match self
                        .commit_attempt(|| {
                            self.open()?;
                            ingress::commit_capacity_refusal(
                                &self.store,
                                transaction.hash_ref(),
                                source,
                                reason,
                            )
                        })
                        .await
                    {
                        Ok(batch) => return self.published(batch).await,
                        Err(Error::Stale) => continue,
                        Err(error) => return Err(error),
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }

    pub(crate) async fn submit_remote(
        &self,
        transaction: BoundedTransaction,
        cycles: Cycle,
        peer: PeerIndex,
    ) -> Result<(), Error> {
        self.ingest(
            transaction.into_transaction(),
            ingress::remote_source(peer, cycles)?,
        )
        .await
    }

    async fn ingest_chunked_batch(
        &self,
        items: &[(Arc<TransactionView>, Source)],
    ) -> Result<(), (usize, Error)> {
        let mut completed = 0usize;
        while let Some(rest) = items.get(completed..).filter(|s| !s.is_empty()) {
            if let Err(error) = self.open() {
                return Err((completed, error));
            }
            let chunk = rest
                .get(..rest.len().min(ingress::INGRESS_BATCH_CHUNK))
                .unwrap_or_default();
            match ingress::commit_ingress_chunk(&self.store, chunk) {
                Ok(n) if n > 0 => {
                    completed = completed.saturating_add(n);
                    consume_batch_coop(n).await;
                }
                Ok(_) => {
                    if let Some((tx, source)) = rest.first() {
                        if let Err(error) = self.ingest(Arc::clone(tx), *source).await {
                            return Err((completed, error));
                        }
                        completed = completed.saturating_add(1);
                    }
                    tokio::task::coop::consume_budget().await;
                }
                Err(error) => return Err((completed, error)),
            }
        }
        Ok(())
    }

    pub(crate) async fn submit_remote_batch(
        &self,
        peer: PeerIndex,
        submissions: Vec<(BoundedTransaction, Cycle)>,
    ) -> Result<(), (usize, Error)> {
        let deadline = ingress::remote_deadline().map_err(|e| (0, e))?;
        let items: Vec<_> = submissions
            .into_iter()
            .map(|(transaction, cycles)| {
                (
                    transaction.into_transaction(),
                    ingress::remote_source_at(peer, cycles, deadline),
                )
            })
            .collect();
        self.ingest_chunked_batch(&items).await
    }

    pub(crate) async fn submit_proposal_batch(
        &self,
        transactions: Vec<BoundedTransaction>,
    ) -> Result<(), Error> {
        let items: Vec<_> = transactions
            .into_iter()
            .map(|tx| (tx.into_transaction(), Source::Proposal { remote: None }))
            .collect();
        self.ingest_chunked_batch(&items)
            .await
            .map_err(|(_, error)| error)
    }

    /// Acknowledge resolved queue ownership; script verification finishes later.
    pub(crate) async fn enqueue_local_test(
        &self,
        transaction: BoundedTransaction,
    ) -> Result<Result<(), Reject>, Error> {
        let transaction = transaction.into_transaction();
        let arrival = self.store.next_arrival()?;
        let _direct = match self.acquire_direct_slot().await.map_err(capacity_rejection) {
            Ok(slot) => slot,
            Err(Error::Rejected(reject)) => return Ok(Err(reject)),
            Err(error) => return Err(error),
        };
        loop {
            match self
                .attempt_local_enqueue_prepared(&transaction, arrival)
                .await
            {
                Err(Error::Stale) => continue,
                Err(Error::Rejected(reject)) => return Ok(Err(reject)),
                result => return result.map(Ok),
            }
        }
    }

    async fn attempt_local_enqueue_prepared(
        &self,
        transaction: &Arc<TransactionView>,
        arrival: u64,
    ) -> Result<(), Error> {
        self.open()?;
        let (cpu, _memory) = self.direct_capacity().await.map_err(capacity_rejection)?;
        let store = Arc::clone(&self.store);
        let config = Arc::clone(&self.config);
        let tx = Arc::clone(transaction);
        let LocalPrepared {
            ctx,
            snapshot: _,
            resolved,
        } = self
            .compute
            .run_permitted(move || {
                let prepared = prepare_local_with(&store, &config, &tx, arrival);
                drop(cpu);
                prepared
            })
            .await
            .map_err(capacity_rejection)?
            .map_err(capacity_rejection)?;
        if ctx.before.is_some() {
            return Err(Error::Rejected(Reject::Duplicated(transaction.hash())));
        }
        let resolved = match resolved {
            Ok(resolved) => resolved,
            Err((reject, premises)) => {
                let view = ctx.view;
                drop((ctx, _memory));
                let batch = self
                    .commit_attempt(|| {
                        self.commit_local_rejection(
                            view,
                            transaction.hash_ref(),
                            &reject,
                            &premises,
                        )
                    })
                    .await?;
                self.published(batch).await?;
                return Err(Error::Rejected(reject));
            }
        };
        let hash = ctx.candidate.hash_bytes();
        let batch = self
            .commit_attempt(|| {
                self.open()?;
                let (_, batch) = self.store.commit_with(|tx| {
                    tx.state
                        .validate_premises(resolved.view, &resolved.premises)?;
                    if tx.state.owner(&hash).is_some() {
                        return Err(Error::Stale);
                    }
                    let after = ctx
                        .candidate
                        .try_with_phase(Phase::Verify(Arc::clone(&resolved)))?;
                    tx.commit_single(hash, None, Some(after), Vec::new(), Class::Trusted)
                })?;
                Ok(batch)
            })
            .await
            .map_err(capacity_rejection)?;
        self.published(batch).await
    }

    pub(crate) async fn remove_local(
        &self,
        hash: &Byte32,
    ) -> Result<Result<bool, LocalRemovalCompetingProgress>, Error> {
        self.open()?;
        let Some(root) = self.store.state_read().owner(&hash_key(hash)).cloned() else {
            return Ok(Ok(false));
        };
        match self
            .commit_attempt(|| membership::commit_removal(&self.store, &root, &self.config, None))
            .await
        {
            Ok(batch) => {
                self.published(batch).await?;
                Ok(Ok(true))
            }
            Err(Error::Stale) => Ok(Err(LocalRemovalCompetingProgress)),
            Err(error) => Err(error),
        }
    }
}
