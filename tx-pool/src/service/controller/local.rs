//! Whole-request ownership and reply handoff for fast-path local submissions.

use super::direct::DirectContext;
use crate::authority::pool::{Batch, Error, LocalFastOutcome, Pool};
use crate::compute::{LocalStep, LocalTask, PushErrorKind};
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

/// One admitted local RPC submission with its first-assigned `arrival`,
/// `RequestPermit`, and reply channel.
///
/// Retains only `Weak<Pool>` inside `direct`, never `Arc<Pool>`, so queued
/// retries cannot pin the compute pool alive past shutdown. Consuming methods
/// transfer ownership cleanly per [`LocalFastOutcome`].
struct LocalSubmission {
    tx: BoundedTransaction,
    arrival: Option<u64>,
    permit: RequestPermit,
    reply: oneshot::Sender<LocalFastReply>,
    direct: DirectContext,
    handle: Handle,
}

impl LocalSubmission {
    fn finish_error(self, error: AnyError) -> LocalStep {
        drop(self.permit);
        let _ = self.reply.send(LocalFastReply::Done(Err(error)));
        LocalStep::Finished
    }

    fn finish_done(self, pool: &Pool, result: Result<Result<(), Reject>, Error>) -> LocalStep {
        let settled = self.direct.settle_error(pool, result);
        drop(self.permit);
        let _ = self.reply.send(LocalFastReply::Done(settled));
        LocalStep::Finished
    }

    fn finish_wait_publish(self, result: Result<(), Reject>, batch: Arc<Batch>) -> LocalStep {
        let _ = self.reply.send(LocalFastReply::WaitPublish {
            result,
            batch,
            permit: self.permit,
        });
        LocalStep::Finished
    }

    fn fallback_async(self, pool: Arc<Pool>) -> LocalStep {
        let Self {
            tx,
            arrival,
            permit,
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
            // Release admission accounting before signalling the caller so
            // normal completions immediately observe `inflight` freed.
            drop(permit);
            let _ = reply.send(LocalFastReply::Done(result));
        });
        LocalStep::Finished
    }

    fn finish_unwind(self, pool: &Pool) -> LocalStep {
        let error = self.direct.fault_on_unwind(pool);
        self.finish_error(error)
    }

    fn into_fast_task(self) -> LocalTask {
        let mut pending = Some(self);
        Box::new(move || {
            let Some(mut submission) = pending.take() else {
                return LocalStep::Finished;
            };
            let pool = match submission.direct.upgrade() {
                Ok(pool) => pool,
                Err(error) => return submission.finish_error(error),
            };
            match std::panic::catch_unwind(AssertUnwindSafe(|| {
                pool.try_execute_local_fast(&submission.tx, &mut submission.arrival)
            })) {
                Ok(LocalFastOutcome::RetryCapacity) => {
                    pending = Some(submission);
                    LocalStep::RetryOnCapacity
                }
                Ok(LocalFastOutcome::Done(result)) => submission.finish_done(&pool, result),
                Ok(LocalFastOutcome::WaitPublish { result, batch }) => {
                    submission.finish_wait_publish(result, batch)
                }
                Ok(LocalFastOutcome::FallbackAsync) => submission.fallback_async(pool),
                Err(_) => submission.finish_unwind(&pool),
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
    let (reply_tx, reply_rx) = oneshot::channel::<LocalFastReply>();
    let job = LocalSubmission {
        tx,
        arrival: None,
        permit,
        reply: reply_tx,
        direct: direct.clone(),
        handle: handle.clone(),
    }
    .into_fast_task();
    match pool.push_local_fast(job) {
        Ok(()) => match reply_rx.await {
            Ok(LocalFastReply::Done(result)) => result,
            Ok(LocalFastReply::WaitPublish {
                result,
                batch,
                permit,
            }) => {
                let _permit = permit;
                direct.settle_error(&pool, pool.wait_batch(batch).await)?;
                Ok(result)
            }
            Err(_) => Err(AnyError::from(recv_closed_error())),
        },
        Err((PushErrorKind::Closed, job)) => {
            drop(job);
            Err(crate::service::gate::closed_gate_error())
        }
        Err((PushErrorKind::WorkerSpawnFailed, job)) => {
            drop(job);
            Ok(Err(Reject::Full("compute worker unavailable".into())))
        }
    }
}
