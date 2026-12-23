//! Direct and queued submission, removal and internal fixture admission.

use super::{
    super::{
        budget::ActivePermit,
        ingress,
        jobs::{self, Resolution, Verified},
        membership,
        model::{Entry, Error, FullReason, Phase, Premises, Resolved, Source, hash_key},
        notice::Batch,
        store::{PublishMode, Store},
    },
    FastCapacityError, Pool,
};
use crate::{
    compute::ComputePermit,
    error::Reject,
    service::{BoundedTransaction, LocalRemovalCompetingProgress},
    verification::non_contextual_verify,
};
use ckb_app_config::TxPoolConfig;
use ckb_network::PeerIndex;
use ckb_script::ChunkCommand;
use ckb_snapshot::Snapshot;
use ckb_types::{
    core::{Cycle, TransactionView, error::OutPointError, tx_pool::EntryCompleted},
    packed::Byte32,
};
use ckb_verification::cache::TxVerificationCache;
use std::sync::Arc;
use tokio::sync::{RwLock, watch};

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
    RetryCapacity,
    /// Needs budgeted async execution (verification paused, proof cache
    /// write-locked, outbox temporarily full, or repeated view churn). All
    /// off-lock heavy state and permits are released before returning so
    /// unbudgeted payloads never queue behind `direct`.
    FallbackAsync,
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
                    let key = keys
                        .into_iter()
                        .next()
                        .ok_or(Error::Fault("missing cell condition"))?;
                    Err((
                        Reject::Resolve(OutPointError::Unknown(key.to_out_point())),
                        premises,
                    ))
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum LocalMode {
    Commit,
    Preview,
}

impl Pool {
    fn commit_local_rejection(
        &self,
        view: u64,
        hash: &Byte32,
        reject: &Reject,
        premises: &Premises,
    ) -> Result<Option<Arc<Batch>>, Error> {
        self.ensure_open()?;
        ingress::commit_rejection(
            &self.store,
            view,
            premises,
            ingress::RejectTarget::Incoming {
                hash,
                source: Source::Local,
            },
            reject.clone(),
        )
    }

    fn commit_local_decision_inline(
        &self,
        ctx: &LocalCommitContext,
        decision: &LocalDecision,
    ) -> Result<membership::AdmissionReceipt, Error> {
        match decision {
            LocalDecision::Admit(verified) => {
                self.ensure_open()?;
                membership::PreparedAdmissionInput::new(&ctx.candidate, verified, &self.config)?
                    .commit_with_publish(&self.store, ctx.before.clone(), PublishMode::Inline)
            }
            LocalDecision::Reject(reject, premises) => {
                let notice = self.commit_local_rejection(
                    ctx.view,
                    ctx.candidate.transaction.hash_ref(),
                    reject,
                    premises,
                )?;
                Ok(membership::AdmissionReceipt {
                    verdict: Err(reject.clone()),
                    notice,
                })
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
        let verified = jobs::verify(
            &self.store,
            Some(snapshot),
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
        self.ensure_open()?;
        normalize_local_verification(ctx, &resolved, verified).map_err(capacity_rejection)
    }

    async fn settle_local_rejection<T>(
        &self,
        view: u64,
        hash: &Byte32,
        reject: Reject,
        premises: Premises,
        mode: LocalMode,
    ) -> Result<T, Error> {
        match mode {
            LocalMode::Preview => self.store.validate_preview_premises(view, &premises)?,
            LocalMode::Commit => {
                let batch = self
                    .commit_attempt(|| self.commit_local_rejection(view, hash, &reject, &premises))
                    .await?;
                self.await_publication(batch).await?;
            }
        }
        Err(Error::Rejected(reject))
    }

    async fn finish_receipt(
        &self,
        receipt: membership::AdmissionReceipt,
        completed: EntryCompleted,
    ) -> Result<EntryCompleted, Error> {
        self.await_publication(receipt.notice).await?;
        receipt.verdict.map(|()| completed).map_err(Error::Rejected)
    }

    async fn settle_local_decision(
        &self,
        ctx: LocalCommitContext,
        decision: LocalDecision,
        memory: ActivePermit,
        mode: LocalMode,
    ) -> Result<EntryCompleted, Error> {
        match decision {
            LocalDecision::Reject(reject, premises) => {
                let view = ctx.view;
                let hash = ctx.candidate.transaction.hash();
                drop((ctx, memory));
                self.settle_local_rejection(view, &hash, reject, premises, mode)
                    .await
            }
            LocalDecision::Admit(verified) => {
                self.ensure_open()?;
                let LocalCommitContext {
                    candidate, before, ..
                } = ctx;
                let completed = EntryCompleted {
                    cycles: verified.cycles(),
                    fee: verified.resolved().fee,
                };
                let mut prepared =
                    membership::PreparedAdmissionInput::new(&candidate, &verified, &self.config)
                        .map_err(capacity_rejection)?;
                match mode {
                    LocalMode::Preview => {
                        let verdict = prepared
                            .preview(&self.store, before)
                            .map_err(capacity_rejection)?;
                        drop(prepared);
                        drop((verified, candidate));
                        drop(memory);
                        verdict.map(|()| completed).map_err(Error::Rejected)
                    }
                    LocalMode::Commit => {
                        let receipt = self
                            .commit_attempt(|| {
                                self.ensure_open()?;
                                prepared.commit(&self.store, before.clone())
                            })
                            .await
                            .map_err(capacity_rejection)?;
                        // Drop heavy off-lock payloads (including any displaced
                        // `Phase::Verify` `before`) strictly before releasing
                        // `ActivePermit` and before awaiting outbox publication.
                        drop(prepared);
                        drop((verified, candidate, before));
                        drop(memory);
                        self.finish_receipt(receipt, completed).await
                    }
                }
            }
        }
    }

    fn try_execute_local_fast_once(
        &self,
        transaction: &Arc<TransactionView>,
        arrival: u64,
    ) -> Option<LocalFastOutcome> {
        let (cpu, memory) = match self.try_fast_direct_capacity() {
            Ok(capacity) => capacity,
            Err(FastCapacityError::Contended) => return Some(LocalFastOutcome::RetryCapacity),
            Err(FastCapacityError::Suspended) => return Some(LocalFastOutcome::FallbackAsync),
            Err(FastCapacityError::Other(error)) => {
                return Some(LocalFastOutcome::Done(Err(error)));
            }
        };
        // Propagate preparation outcomes (e.g. Duplicated or Full) before
        // re-checking `self.ensure_open()` at the verify/commit boundary.
        let prepared = prepare_and_verify_local_with(
            &self.store,
            &self.config,
            &self.cache,
            &self.local_commands,
            transaction,
            arrival,
        );
        drop(cpu);
        let (ctx, stage) = match prepared {
            Ok(ready) => ready,
            Err(Error::Stale) => return None,
            Err(error) => return Some(fast_error(error)),
        };
        if let Err(error) = self.ensure_open() {
            return Some(LocalFastOutcome::Done(Err(error)));
        }
        let decision = match stage {
            LocalVerifyStage::NeedsAsyncVerify { .. } => {
                // Drop heavy `Resolved`/`Snapshot` and `ActivePermit` on scope
                // exit so unbudgeted off-lock state never queues behind `direct`.
                return Some(LocalFastOutcome::FallbackAsync);
            }
            LocalVerifyStage::Decided(result) => match result {
                Ok(decision) => decision,
                Err(Error::Stale) => return None,
                Err(error) => return Some(fast_error(error)),
            },
        };
        let commit = self.commit_local_decision_inline(&ctx, &decision);
        drop((decision, ctx));
        drop(memory);
        match commit {
            Ok(membership::AdmissionReceipt { verdict, notice }) => Some(match notice {
                Some(batch) if !batch.is_published() => LocalFastOutcome::WaitPublish {
                    result: verdict,
                    batch,
                },
                _ => LocalFastOutcome::Done(Ok(verdict)),
            }),
            Err(Error::Full(FullReason::NoticeOutbox)) => Some(LocalFastOutcome::FallbackAsync),
            Err(Error::Stale) => None,
            Err(error) => Some(fast_error(error)),
        }
    }

    /// Execute a direct local submission end-to-end on a dedicated compute OS
    /// thread without `GlobalRt` task spawns or `block_in_place`. Falls back
    /// cleanly to budgeted async execution if verification is paused, the proof
    /// cache is write-locked, the outbox is full, or views churn repeatedly.
    ///
    /// Preserves the request's first allocated `arrival` across `RetryCapacity`
    /// and `FallbackAsync` so fallback never perturbs equal-fee-rate ordering.
    pub(crate) fn try_execute_local_fast(
        &self,
        tx: &BoundedTransaction,
        arrival: &mut Option<u64>,
    ) -> LocalFastOutcome {
        if let Err(error) = self.ensure_open() {
            return LocalFastOutcome::Done(Err(error));
        }
        let arrival = match *arrival {
            Some(existing) => existing,
            None => match self.store.next_arrival() {
                Ok(assigned) => {
                    *arrival = Some(assigned);
                    assigned
                }
                Err(error) => return LocalFastOutcome::Done(Err(error)),
            },
        };
        for _ in 0..=LOCAL_FAST_STALE_RETRIES {
            if let Some(outcome) = self.try_execute_local_fast_once(tx.as_transaction(), arrival) {
                return outcome;
            }
        }
        LocalFastOutcome::FallbackAsync
    }

    async fn run_local_direct<T, Fut>(
        &self,
        mode: LocalMode,
        mut attempt: impl FnMut(LocalMode) -> Fut,
    ) -> Result<Result<T, Reject>, Error>
    where
        Fut: std::future::Future<Output = Result<T, Error>>,
    {
        // `_direct` outlives `memory` inside `attempt`, guaranteeing the next
        // FIFO waiter wakes strictly after this submission's `ActivePermit`
        // has been released.
        let _direct = match mode {
            LocalMode::Preview => None,
            LocalMode::Commit => {
                match self.acquire_direct_slot().await.map_err(capacity_rejection) {
                    Ok(slot) => Some(slot),
                    Err(Error::Rejected(reject)) => return Ok(Err(reject)),
                    Err(error) => return Err(error),
                }
            }
        };
        loop {
            match attempt(mode).await {
                Err(Error::Stale) => continue,
                Err(Error::Rejected(reject)) => return Ok(Err(reject)),
                result => return result.map(Ok),
            }
        }
    }

    /// Reply after verification, admission and publication complete.
    pub(crate) async fn submit_local(
        &self,
        transaction: BoundedTransaction,
    ) -> Result<Result<EntryCompleted, Reject>, Error> {
        self.submit_local_with_arrival(transaction, None).await
    }

    /// Reply after verification, admission and publication complete, preserving
    /// a pre-assigned `arrival` when falling back from the synchronous fast path.
    pub(crate) async fn submit_local_with_arrival(
        &self,
        transaction: BoundedTransaction,
        arrival: Option<u64>,
    ) -> Result<Result<EntryCompleted, Reject>, Error> {
        let transaction = transaction.into_transaction();
        let arrival = match arrival {
            Some(existing) => existing,
            None => self.store.next_arrival()?,
        };
        self.run_local_direct(LocalMode::Commit, |mode| {
            self.attempt_local(&transaction, arrival, mode)
        })
        .await
    }

    /// Verify admission without changing membership or waiting for capacity.
    pub(crate) async fn test_accept(
        &self,
        transaction: BoundedTransaction,
    ) -> Result<Result<EntryCompleted, Reject>, Error> {
        let transaction = transaction.into_transaction();
        let arrival = self.store.next_arrival()?;
        self.run_local_direct(LocalMode::Preview, |mode| {
            self.attempt_local(&transaction, arrival, mode)
        })
        .await
    }

    async fn attempt_local(
        &self,
        transaction: &Arc<TransactionView>,
        arrival: u64,
        mode: LocalMode,
    ) -> Result<EntryCompleted, Error> {
        self.ensure_open()?;
        let capacity = match mode {
            LocalMode::Preview => self.try_direct_capacity(),
            LocalMode::Commit => self.direct_capacity().await,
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
            .map_err(|error| capacity_rejection(error.into()))?
            .map_err(capacity_rejection)?;
        self.ensure_open()?;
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
        self.settle_local_decision(ctx, decision, memory, mode)
            .await
    }

    pub(super) async fn ingest(
        &self,
        transaction: Arc<TransactionView>,
        source: Source,
    ) -> Result<(), Error> {
        loop {
            self.ensure_open()?;
            match self
                .commit_attempt(|| {
                    self.ensure_open()?;
                    ingress::commit_ingress(&self.store, Arc::clone(&transaction), source)
                })
                .await
            {
                Ok(batch) => return self.await_publication(batch).await,
                Err(Error::Stale) => tokio::task::yield_now().await,
                Err(Error::Full(reason)) => {
                    match self
                        .commit_attempt(|| {
                            self.ensure_open()?;
                            ingress::commit_capacity_refusal(
                                &self.store,
                                transaction.hash_ref(),
                                source,
                                reason,
                            )
                        })
                        .await
                    {
                        Ok(batch) => return self.await_publication(batch).await,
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
            if let Err(error) = self.ensure_open() {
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
        self.run_local_direct(LocalMode::Commit, |_| {
            self.attempt_local_enqueue_prepared(&transaction, arrival)
        })
        .await
    }

    async fn attempt_local_enqueue_prepared(
        &self,
        transaction: &Arc<TransactionView>,
        arrival: u64,
    ) -> Result<(), Error> {
        self.ensure_open()?;
        let (cpu, memory) = self.direct_capacity().await.map_err(capacity_rejection)?;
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
            .map_err(|error| capacity_rejection(error.into()))?
            .map_err(capacity_rejection)?;
        if ctx.before.is_some() {
            return Err(Error::Rejected(Reject::Duplicated(transaction.hash())));
        }
        let resolved = match resolved {
            Ok(resolved) => resolved,
            Err((reject, premises)) => {
                let view = ctx.view;
                drop((ctx, memory));
                return self
                    .settle_local_rejection(
                        view,
                        transaction.hash_ref(),
                        reject,
                        premises,
                        LocalMode::Commit,
                    )
                    .await;
            }
        };
        let hash = ctx.candidate.hash_bytes();
        let after = ctx
            .candidate
            .try_with_phase(Phase::Verify(Arc::clone(&resolved)))
            .map_err(capacity_rejection)?;
        let batch = self
            .commit_attempt(|| {
                self.ensure_open()?;
                let (_, batch) = self.store.commit_with(|tx| {
                    tx.state()
                        .validate_premises(resolved.view, &resolved.premises)?;
                    if tx.state().owner(&hash).is_some() {
                        return Err(Error::Stale);
                    }
                    tx.commit(
                        super::super::state::OwnerEdit::insert(Arc::clone(&after)),
                        Vec::new(),
                        super::super::store::CommitNotice::None,
                    )
                })?;
                Ok(batch)
            })
            .await
            .map_err(capacity_rejection)?;
        drop((after, resolved, ctx));
        drop(memory);
        self.await_publication(batch).await
    }

    pub(crate) async fn remove_local(
        &self,
        hash: &Byte32,
    ) -> Result<Result<bool, LocalRemovalCompetingProgress>, Error> {
        self.ensure_open()?;
        let Some(root) = self.store.state_read().owner(&hash_key(hash)).cloned() else {
            return Ok(Ok(false));
        };
        match self
            .commit_attempt(|| membership::commit_removal(&self.store, &root, &self.config, None))
            .await
        {
            Ok(batch) => {
                self.await_publication(batch).await?;
                Ok(Ok(true))
            }
            Err(Error::Stale) => Ok(Err(LocalRemovalCompetingProgress)),
            Err(error) => Err(error),
        }
    }
}
