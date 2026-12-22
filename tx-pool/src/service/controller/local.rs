//! Whole-request ownership and reply handoff for fast-path local submissions.

use super::direct::DirectContext;
use crate::authority::pool::{Batch, LocalFastOutcome, Pool};
use crate::compute::{ComputeError, LocalStep, LocalTask};
use crate::error::{Reject, recv_closed_error};
use crate::service::BoundedTransaction;
use crate::service::gate::RequestPermit;
use ckb_async_runtime::Handle;
use ckb_error::AnyError;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use tokio::sync::oneshot;

/// Remaining completion work returned from the compute worker to the awaiting
/// caller. Distinct from [`LocalFastOutcome`], which expresses scheduling.
enum LocalFastReply {
    /// Request settled completely (permit already released before signalling).
    Done(Result<Result<(), Reject>, AnyError>),
    /// Authority commit succeeded and reserved an outbox batch; caller now owns
    /// `permit` while awaiting ordered publication (dropping `reply_rx` on
    /// timeout releases `permit` immediately while `batch` still publishes).
    WaitPublish {
        result: Result<(), Reject>,
        batch: Arc<Batch>,
        permit: RequestPermit,
    },
}

/// Owned reply-and-permit pair enforcing exact permit-release ordering by type:
/// [`Self::complete`] always drops `permit` before signalling the caller, while
/// [`Self::wait_publish`] transfers `permit` alongside the reserved batch.
struct LocalReply {
    permit: RequestPermit,
    sender: oneshot::Sender<LocalFastReply>,
}

impl LocalReply {
    fn complete(self, result: Result<Result<(), Reject>, AnyError>) {
        drop(self.permit);
        let _ = self.sender.send(LocalFastReply::Done(result));
    }

    fn wait_publish(self, result: Result<(), Reject>, batch: Arc<Batch>) {
        let _ = self.sender.send(LocalFastReply::WaitPublish {
            result,
            batch,
            permit: self.permit,
        });
    }
}

/// One admitted local RPC submission with its first-assigned `arrival`,
/// `LocalReply` (`RequestPermit` + oneshot), and weak `DirectContext`.
///
/// Retains only `Weak<Pool>` inside `direct`, never `Arc<Pool>`, so queued
/// retries cannot pin the compute pool alive past shutdown.
struct LocalSubmission {
    tx: BoundedTransaction,
    arrival: Option<u64>,
    reply: LocalReply,
    direct: DirectContext,
    handle: Handle,
}

impl LocalSubmission {
    fn fallback_async(self, pool: Arc<Pool>) -> LocalStep {
        let Self {
            tx,
            arrival,
            reply,
            direct,
            handle,
        } = self;
        handle.spawn(async move {
            let result = direct
                .run_async(&pool, async {
                    pool.submit_local_with_arrival(tx, arrival)
                        .await
                        .map(|result| result.map(|_| ()))
                })
                .await;
            reply.complete(result);
        });
        LocalStep::Finished
    }

    fn into_fast_task(self) -> LocalTask {
        let mut pending = Some(self);
        Box::new(move || {
            let Some(mut submission) = pending.take() else {
                return LocalStep::Finished;
            };
            let pool = match submission.direct.upgrade() {
                Ok(pool) => pool,
                Err(error) => {
                    submission.reply.complete(Err(error));
                    return LocalStep::Finished;
                }
            };
            match std::panic::catch_unwind(AssertUnwindSafe(|| {
                pool.try_execute_local_fast(&submission.tx, &mut submission.arrival)
            })) {
                Ok(LocalFastOutcome::RetryCapacity) => {
                    pending = Some(submission);
                    LocalStep::RetryOnCapacity
                }
                Ok(LocalFastOutcome::Done(result)) => {
                    let settled = submission.direct.settle_error(&pool, result);
                    submission.reply.complete(settled);
                    LocalStep::Finished
                }
                Ok(LocalFastOutcome::WaitPublish { result, batch }) => {
                    submission.reply.wait_publish(result, batch);
                    LocalStep::Finished
                }
                Ok(LocalFastOutcome::FallbackAsync) => submission.fallback_async(pool),
                Err(_) => {
                    let error = submission.direct.fault_on_unwind(&pool);
                    submission.reply.complete(Err(error));
                    LocalStep::Finished
                }
            }
        })
    }
}

pub(super) async fn submit_local_fast(
    direct: &DirectContext,
    handle: &Handle,
    pool: Arc<Pool>,
    tx: BoundedTransaction,
    permit: RequestPermit,
) -> Result<Result<(), Reject>, AnyError> {
    let (sender, reply_rx) = oneshot::channel::<LocalFastReply>();
    let job = LocalSubmission {
        tx,
        arrival: None,
        reply: LocalReply { permit, sender },
        direct: direct.clone(),
        handle: handle.clone(),
    }
    .into_fast_task();
    let pushed = pool.push_local_fast(job);
    // Drop `Arc<Pool>` strictly before awaiting `reply_rx` so an unpolled or
    // timed-out caller future never pins `Pool` and its `ComputePool` threads
    // past generation shutdown.
    drop(pool);
    match pushed {
        Ok(()) => match reply_rx.await {
            Ok(LocalFastReply::Done(result)) => result,
            Ok(LocalFastReply::WaitPublish {
                result,
                batch,
                permit,
            }) => {
                let _permit = permit;
                let pool = direct.upgrade()?;
                direct.settle_error(&pool, pool.wait_batch(batch).await)?;
                Ok(result)
            }
            Err(_) => Err(AnyError::from(recv_closed_error())),
        },
        Err((ComputeError::Closed, job)) => {
            drop(job);
            Err(crate::service::gate::closed_gate_error())
        }
        Err((ComputeError::WorkerSpawnFailed, job)) => {
            drop(job);
            Ok(Err(Reject::Full("compute worker unavailable".into())))
        }
    }
}
