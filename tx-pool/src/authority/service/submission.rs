//! Direct and queued submission, removal and internal fixture admission.

use super::super::model::{Premises, Resolved, hash_key};
use super::{membership::Admission, *};
use ckb_snapshot::Snapshot;

/// Submissions may wait for capacity. A preview must return immediately if full.
#[derive(Clone, Copy)]
enum LocalRequest {
    Commit,
    Preview,
}

// Verification/admission capacity is an ordinary local refusal. Errors from
// publication keep their service-failure meaning and do not pass this boundary.
fn capacity_rejection(error: Error) -> Error {
    match error {
        Error::Full(reason) => Error::Rejected(Reject::Full(reason.to_string())),
        error => error,
    }
}

struct LocalContext {
    candidate: Arc<Entry>,
    before: Option<Arc<Entry>>,
    view: u64,
    snapshot: Arc<Snapshot>,
}

type LocalResolution = Result<Arc<Resolved>, (Reject, Premises)>;

enum LocalPrepared {
    Verified(Result<Verified, Error>, Arc<Resolved>),
    // Only unfinished verification keeps its CPU permit across the handoff.
    NeedsAsyncVerify(Arc<Resolved>, ComputePermit),
    ResolveRejected(Reject, Premises),
}

enum LocalDecision {
    Admit(Verified),
    Reject(Reject, Premises),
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
    /// Needs full async retry/wait (verification paused, async VM fallback,
    /// outbox temporarily full, or repeated view churn).
    FallbackAsync(BoundedTransaction),
}

async fn consume_batch_coop(count: usize) {
    for _ in 0..count {
        tokio::task::coop::consume_budget().await;
    }
}

fn prepare_local_with(
    store: &Store,
    config: &TxPoolConfig,
    transaction: &Arc<TransactionView>,
    arrival: u64,
) -> Result<(LocalContext, LocalResolution), Error> {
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
    Ok((
        LocalContext {
            candidate,
            before: obs.before,
            view: obs.view,
            snapshot: obs.snapshot,
        },
        resolved,
    ))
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
    cpu: ComputePermit,
) -> Result<(LocalContext, LocalPrepared), Error> {
    let (ctx, resolved) = prepare_local_with(store, config, transaction, arrival)?;
    let outcome = match resolved {
        Err((reject, premises)) => LocalPrepared::ResolveRejected(reject, premises),
        Ok(resolved) => match jobs::try_verify_local_sync(
            #[cfg(any(test, feature = "internal"))]
            store,
            &ctx.snapshot,
            &ctx.candidate,
            Arc::clone(&resolved),
            cache,
            local_commands,
        ) {
            Some(verified) => LocalPrepared::Verified(verified, resolved),
            None => LocalPrepared::NeedsAsyncVerify(resolved, cpu),
        },
    };
    Ok((ctx, outcome))
}

impl Pool {
    /// A script rejection, like a resolution rejection, can only be published
    /// if the observed inputs and the candidate's own slot are still current.
    fn local_verification_decision(
        &self,
        ctx: &LocalContext,
        resolved: Arc<Resolved>,
        result: Result<Verified, Error>,
    ) -> Result<LocalDecision, Error> {
        self.open()?;
        match result {
            Ok(verified) => Ok(LocalDecision::Admit(verified)),
            Err(Error::Rejected(reject)) => {
                let mut premises = resolved.premises.clone();
                premises
                    .observe_owner(ctx.candidate.transaction.hash_ref(), ctx.before.as_ref())?;
                Ok(LocalDecision::Reject(reject, premises))
            }
            Err(error) => Err(capacity_rejection(error)),
        }
    }

    fn admit_local(
        &self,
        ctx: &LocalContext,
        verified: &Verified,
        admission: Admission,
    ) -> Result<(Option<Arc<Batch>>, Option<Reject>), Error> {
        self.open()?;
        membership::commit_admission(
            &self.store,
            &ctx.candidate,
            ctx.before.clone(),
            verified,
            &self.config,
            admission,
        )
    }

    fn commit_local_rejection(
        &self,
        view: u64,
        hash: &Byte32,
        reject: &Reject,
        premises: &Premises,
    ) -> Result<Option<Arc<Batch>>, Error> {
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

    async fn reject_local(
        &self,
        view: u64,
        hash: &Byte32,
        reject: Reject,
        premises: Premises,
        action: LocalRequest,
    ) -> Result<Reject, Error> {
        match action {
            LocalRequest::Preview => self.store.validate_preview_premises(view, &premises)?,
            LocalRequest::Commit => {
                let batch = self
                    .commit_attempt(|| self.commit_local_rejection(view, hash, &reject, &premises))
                    .await?;
                self.published(batch).await?;
            }
        }
        Ok(reject)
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
                Err(FastCapacityError::Suspended) => return LocalFastOutcome::FallbackAsync(tx),
                Err(FastCapacityError::Other(error)) => return LocalFastOutcome::Done(Err(error)),
            };
            let outcome = self.attempt_local_inline(tx.as_transaction(), arrival, cpu);
            drop(memory);
            return match outcome {
                Ok(Some(outcome)) => outcome,
                Ok(None) | Err(Error::Full(FullReason::NoticeOutbox)) => {
                    LocalFastOutcome::FallbackAsync(tx)
                }
                Err(Error::Stale) => continue,
                Err(Error::Rejected(reject)) => LocalFastOutcome::Done(Ok(Err(reject))),
                Err(error) => LocalFastOutcome::Done(Err(error)),
            };
        }
        LocalFastOutcome::FallbackAsync(tx)
    }

    /// Synchronous counterpart to `attempt_local`. Returns `Ok(None)` or
    /// `Err(Error::Full(FullReason::NoticeOutbox))` to hand off to the async
    /// path before commit; once a batch exists, only its publication remains.
    fn attempt_local_inline(
        &self,
        transaction: &Arc<TransactionView>,
        arrival: u64,
        cpu: ComputePermit,
    ) -> Result<Option<LocalFastOutcome>, Error> {
        let (ctx, prepared) = prepare_and_verify_local_with(
            &self.store,
            &self.config,
            &self.cache,
            &self.local_commands,
            transaction,
            arrival,
            cpu,
        )
        .map_err(capacity_rejection)?;
        let decision = match prepared {
            LocalPrepared::NeedsAsyncVerify(..) => return Ok(None),
            LocalPrepared::ResolveRejected(reject, premises) => {
                LocalDecision::Reject(reject, premises)
            }
            LocalPrepared::Verified(result, resolved) => {
                self.local_verification_decision(&ctx, resolved, result)?
            }
        };
        let (batch, rejection) = match decision {
            LocalDecision::Admit(verified) => self
                .admit_local(&ctx, &verified, Admission::CommitInline)
                .map_err(|error| match error {
                    Error::Full(FullReason::NoticeOutbox) => Error::Full(FullReason::NoticeOutbox),
                    other => capacity_rejection(other),
                })?,
            LocalDecision::Reject(reject, premises) => {
                let batch = self.commit_local_rejection(
                    ctx.view,
                    transaction.hash_ref(),
                    &reject,
                    &premises,
                )?;
                (batch, Some(reject))
            }
        };
        let result = rejection.map_or(Ok(()), Err);
        Ok(Some(match batch {
            Some(batch) if !batch.is_published() => LocalFastOutcome::WaitPublish { result, batch },
            _ => LocalFastOutcome::Done(Ok(result)),
        }))
    }

    /// Reply after verification, admission and publication complete.
    pub(crate) async fn submit_local(
        &self,
        transaction: BoundedTransaction,
    ) -> Result<Result<EntryCompleted, Reject>, Error> {
        self.process_local(transaction, LocalRequest::Commit).await
    }

    /// Verify admission without changing membership or waiting for capacity.
    pub(crate) async fn test_accept(
        &self,
        transaction: BoundedTransaction,
    ) -> Result<Result<EntryCompleted, Reject>, Error> {
        self.process_local(transaction, LocalRequest::Preview).await
    }

    async fn process_local(
        &self,
        transaction: BoundedTransaction,
        action: LocalRequest,
    ) -> Result<Result<EntryCompleted, Reject>, Error> {
        let transaction = transaction.into_transaction();
        let arrival = self.store.next_arrival()?;
        // `_direct` outlives `_memory` inside `attempt_local`, guaranteeing the
        // next FIFO waiter wakes strictly after this submission's `ActivePermit`
        // has been released.
        let _direct = match action {
            LocalRequest::Commit => {
                match self.acquire_direct_slot().await.map_err(capacity_rejection) {
                    Ok(slot) => Some(slot),
                    Err(Error::Rejected(reject)) => return Ok(Err(reject)),
                    Err(error) => return Err(error),
                }
            }
            LocalRequest::Preview => None,
        };
        loop {
            match self.attempt_local(&transaction, arrival, action).await {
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
        action: LocalRequest,
    ) -> Result<EntryCompleted, Error> {
        self.open()?;
        let capacity = match action {
            LocalRequest::Commit => self.direct_capacity().await,
            LocalRequest::Preview => self.try_direct_capacity(),
        };
        let (cpu, memory) = capacity.map_err(capacity_rejection)?;
        let (ctx, outcome) = {
            let store = Arc::clone(&self.store);
            let config = Arc::clone(&self.config);
            let cache = Arc::clone(&self.cache);
            let local_commands = self.local_commands.clone();
            let tx = Arc::clone(transaction);
            self.compute
                .run_permitted(move || {
                    prepare_and_verify_local_with(
                        &store,
                        &config,
                        &cache,
                        &local_commands,
                        &tx,
                        arrival,
                        cpu,
                    )
                })
                .await
                .map_err(capacity_rejection)?
                .map_err(capacity_rejection)?
        };
        let decision = match outcome {
            LocalPrepared::ResolveRejected(reject, premises) => {
                LocalDecision::Reject(reject, premises)
            }
            LocalPrepared::Verified(result, resolved) => {
                self.local_verification_decision(&ctx, resolved, result)?
            }
            LocalPrepared::NeedsAsyncVerify(resolved, cpu) => {
                let mut local_commands = self.local_commands.clone();
                let verified = jobs::verify_with_snapshot(
                    #[cfg(any(test, feature = "internal"))]
                    &self.store,
                    Arc::clone(&ctx.snapshot),
                    &ctx.candidate,
                    Arc::clone(&resolved),
                    &self.config,
                    crate::verification::VerifyRuntime::new(
                        &self.cache,
                        &mut local_commands,
                        Some(&self.compute),
                    ),
                )
                .await;
                drop(cpu);
                self.local_verification_decision(&ctx, resolved, verified)?
            }
        };
        let verified = match decision {
            LocalDecision::Admit(verified) => verified,
            LocalDecision::Reject(reject, premises) => {
                let view = ctx.view;
                drop((ctx, memory));
                let reject = self
                    .reject_local(view, transaction.hash_ref(), reject, premises, action)
                    .await?;
                return Err(Error::Rejected(reject));
            }
        };
        let completed = EntryCompleted {
            cycles: verified.cycles(),
            fee: verified.resolved().fee,
        };
        let (batch, rejection) = match action {
            LocalRequest::Preview => self.admit_local(&ctx, &verified, Admission::Preview),
            LocalRequest::Commit => {
                let prepared = membership::PreparedAdmissionInput::new(
                    &ctx.candidate,
                    &verified,
                    &self.config,
                    Admission::Commit,
                )
                .map_err(capacity_rejection)?;
                self.commit_attempt(|| {
                    self.open()?;
                    prepared.commit(&self.store, ctx.before.clone())
                })
                .await
            }
        }
        .map_err(capacity_rejection)?;
        drop((ctx, verified, memory));
        self.published(batch).await?;
        match rejection {
            Some(reject) => Err(Error::Rejected(reject)),
            None => Ok(completed),
        }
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
            match self.attempt_local_enqueue(&transaction, arrival).await {
                Err(Error::Stale) => continue,
                Err(Error::Rejected(reject)) => return Ok(Err(reject)),
                result => return result.map(Ok),
            }
        }
    }

    async fn attempt_local_enqueue(
        &self,
        transaction: &Arc<TransactionView>,
        arrival: u64,
    ) -> Result<(), Error> {
        let (cpu, _memory) = self.direct_capacity().await.map_err(capacity_rejection)?;
        let store = Arc::clone(&self.store);
        let config = Arc::clone(&self.config);
        let tx = Arc::clone(transaction);
        let prepared = self
            .compute
            .run_permitted(move || {
                let prepared = prepare_local_with(&store, &config, &tx, arrival);
                drop(cpu);
                prepared
            })
            .await
            .map_err(capacity_rejection)?;
        let (ctx, resolved) = prepared.map_err(capacity_rejection)?;
        if ctx.before.is_some() {
            return Err(Error::Rejected(Reject::Duplicated(transaction.hash())));
        }
        let resolved = match resolved {
            Ok(resolved) => resolved,
            Err((reject, premises)) => {
                let reject = self
                    .reject_local(
                        ctx.view,
                        transaction.hash_ref(),
                        reject,
                        premises,
                        LocalRequest::Commit,
                    )
                    .await?;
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

    #[cfg(feature = "internal")]
    pub(crate) async fn plug(
        &self,
        entries: Vec<crate::TxEntry>,
        target: crate::PlugTarget,
    ) -> Result<(), Error> {
        use super::super::model::{OutPointKey, Status};
        let status = match target {
            crate::PlugTarget::Pending => Status::Pending,
            crate::PlugTarget::Proposed => Status::Proposed,
        };
        for entry in entries {
            let transaction = BoundedTransaction::try_new(entry.transaction().clone())
                .map_err(|_| Error::Full("internal transaction materialization".into()))?
                .into_transaction();
            let cell_points: Vec<_> = entry
                .rtx
                .resolved_inputs
                .iter()
                .chain(&entry.rtx.resolved_cell_deps)
                .chain(&entry.rtx.resolved_dep_groups)
                .map(|cell| cell.out_point.clone())
                .collect();
            let point_keys: Vec<_> = cell_points
                .iter()
                .map(OutPointKey::from_out_point)
                .collect();
            loop {
                let (_, _memory) = self.direct_capacity().await?;
                let mut premises = Premises::default();
                let obs = self.store.observe_resolution(
                    Some(transaction.hash_ref()),
                    &point_keys,
                    &mut premises,
                )?;
                if obs.before.as_ref().is_some_and(|e| e.accepted().is_some()) {
                    break;
                }
                if obs.before.is_some() {
                    return Err(Error::Full(
                        "internal insertion would displace an owner".into(),
                    ));
                }
                let pool_cells: BTreeSet<_> = cell_points
                    .iter()
                    .zip(&point_keys)
                    .filter(|(_, key)| obs.pool_owners.contains_key(key.tx_hash()))
                    .map(|(point, _)| point.clone())
                    .collect();
                let verified = jobs::fixture(
                    obs.view,
                    &entry,
                    Arc::clone(&transaction),
                    premises,
                    pool_cells,
                    status,
                );
                let candidate = Entry::try_new(
                    Arc::clone(&transaction),
                    self.store.next_arrival()?,
                    Source::Local,
                    Phase::Resolve,
                )?;
                let prepared = membership::PreparedAdmissionInput::new(
                    &candidate,
                    &verified,
                    &self.config,
                    Admission::Plug,
                )?;
                match self
                    .commit_attempt(|| {
                        let (batch, reject) = prepared.commit(&self.store, None)?;
                        reject.map_or(Ok(batch), |r| Err(Error::Rejected(r)))
                    })
                    .await
                {
                    Ok(batch) => {
                        self.published(batch).await?;
                        break;
                    }
                    Err(Error::Stale) => continue,
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }
}
