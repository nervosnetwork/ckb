//! Whole-request ownership and reply handoff for fast-path local submissions.

use super::direct::DirectContext;
use crate::error::{Reject, recv_closed_error};
use crate::runtime::compute::{ComputeError, LocalStep, LocalTask};
use crate::runtime::pool::{Batch, LocalFastOutcome, Pool};
use crate::service::BoundedTransaction;
use crate::service::gate::RequestPermit;
use ckb_async_runtime::Handle;
use ckb_error::AnyError;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use tokio::sync::oneshot;

type LocalResult = Result<Result<(), Reject>, AnyError>;

/// Owned reply-and-permit pair enforcing exact permit-release ordering by type:
/// [`Self::complete`] always drops `permit` before signalling the caller, and
/// [`Self::closed`] detects caller cancellation so a detached publication wait
/// releases `permit` immediately without waiting for `Outbox` completion.
struct LocalReply {
    permit: RequestPermit,
    sender: oneshot::Sender<LocalResult>,
}

impl LocalReply {
    fn complete(self, result: LocalResult) {
        drop(self.permit);
        let _ = self.sender.send(result);
    }

    async fn closed(&mut self) {
        self.sender.closed().await;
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
            // Drop `Arc<Pool>` strictly before releasing `RequestPermit`
            // inside `reply.complete` so the async fallback task never keeps
            // `Pool` alive past `gate.wait_drained()`.
            drop(pool);
            reply.complete(result);
        });
        LocalStep::Finished
    }

    /// Await ordered outbox publication on a service-owned task rather than
    /// sending `RequestPermit` through the caller oneshot: if the caller stops
    /// polling without dropping the future, `permit` still releases as soon as
    /// `batch` finishes publishing; if the caller drops the future, `closed()`
    /// releases `permit` immediately while `Outbox` completes publication.
    fn wait_publish(
        self,
        pool: Arc<Pool>,
        result: Result<(), Reject>,
        batch: Arc<Batch>,
    ) -> LocalStep {
        let Self {
            mut reply,
            direct,
            handle,
            ..
        } = self;
        handle.spawn(async move {
            #[cfg(test)]
            pool.record_wait_publish_for_test();
            let settled = tokio::select! {
                wait = direct.run_async(&pool, pool.wait_batch(batch)) => Some(wait.map(|()| result)),
                _ = reply.closed() => None,
            };
            // Drop `Arc<Pool>` strictly before releasing `RequestPermit`
            // (whether replying or exiting on `reply.closed()`).
            drop(pool);
            if let Some(settled) = settled {
                reply.complete(settled);
            }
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
                    drop(pool);
                    submission.reply.complete(settled);
                    LocalStep::Finished
                }
                Ok(LocalFastOutcome::WaitPublish { result, batch }) => {
                    submission.wait_publish(pool, result, batch)
                }
                Ok(LocalFastOutcome::FallbackAsync) => submission.fallback_async(pool),
                Err(_) => {
                    let error = submission.direct.fault_on_unwind(&pool);
                    drop(pool);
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
) -> LocalResult {
    let (sender, reply_rx) = oneshot::channel();
    let job = LocalSubmission {
        tx,
        arrival: None,
        reply: LocalReply { permit, sender },
        direct: direct.clone(),
        handle: handle.clone(),
    }
    .into_fast_task();
    let pushed = pool.push_local_fast(job);
    // Drop the caller's transient `Arc<Pool>` immediately after enqueueing
    // (before awaiting `reply_rx`) so unpolled or timed-out caller futures
    // never pin `Pool` and its `ComputePool` threads past shutdown.
    drop(pool);
    match pushed {
        Ok(()) => reply_rx
            .await
            .unwrap_or_else(|_| Err(AnyError::from(recv_closed_error()))),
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
