//! Direct request execution context, fault/unwind escalation, and template
//! deadline coordination shared across [`super::TxPoolController`] operations.

use crate::error::recv_closed_error;
use crate::runtime::pool::{Error, Pool};
use crate::service::gate::RequestPermit;
use crate::service::{
    AdmissionLane, BoundedTransaction, BoundedTransactionError, RemoteTxBatchOutcome, RequestGate,
};
use crate::util::block_on_offload;
use ckb_async_runtime::Handle;
use ckb_error::{AnyError, OtherError};
use ckb_jsonrpc_types::BlockTemplate;
use ckb_network::PeerIndex;
use ckb_types::core::{Cycle, TransactionView};
use futures_util::FutureExt;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Weak};
use tokio_util::sync::CancellationToken;

/// Direct execution context owned by [`super::TxPoolController`] and cloned
/// only when an admitted request crosses a task boundary.
///
/// Holds `Weak<Pool>` so external handles and queued retries never extend
/// generation lifetime past shutdown. Synchronous paths borrow `&self.direct`
/// with zero reference-count traffic.
#[derive(Clone)]
pub(crate) struct DirectContext {
    pub(in crate::service) pool: Weak<Pool>,
    pub(crate) gate: Arc<RequestGate>,
    pub(in crate::service) signal: CancellationToken,
}

impl DirectContext {
    pub(in crate::service) fn upgrade(&self) -> Result<Arc<Pool>, AnyError> {
        self.pool.upgrade().ok_or_else(|| Error::Closed.into())
    }

    pub(in crate::service) fn escalate_fault(&self, pool: &Pool) {
        pool.fault();
        self.gate.close();
        self.signal.cancel();
    }

    pub(super) fn escalate_if_fault(&self, pool: &Pool, error: &Error) {
        if matches!(error, Error::Fault(_)) {
            self.escalate_fault(pool);
        }
    }

    pub(super) fn fault_on_unwind(&self, pool: &Pool) -> AnyError {
        crate::metrics::record_failure(crate::metrics::FailureBoundary::HandlerUnwind);
        self.escalate_fault(pool);
        Error::Fault("tx-pool request handler panicked").into()
    }

    pub(super) fn settle_error<T, E: Into<AnyError>>(
        &self,
        pool: &Pool,
        result: Result<T, E>,
    ) -> Result<T, AnyError> {
        result.map_err(|error| {
            let error: AnyError = error.into();
            if matches!(error.downcast_ref::<Error>(), Some(Error::Fault(_))) {
                self.escalate_fault(pool);
            }
            error
        })
    }

    pub(super) fn run_sync<T, E: Into<AnyError>>(
        &self,
        pool: &Pool,
        operation: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, AnyError> {
        match std::panic::catch_unwind(AssertUnwindSafe(operation)) {
            Ok(result) => self.settle_error(pool, result),
            Err(_) => Err(self.fault_on_unwind(pool)),
        }
    }

    pub(super) async fn run_async<T, E: Into<AnyError>>(
        &self,
        pool: &Pool,
        operation: impl Future<Output = Result<T, E>>,
    ) -> Result<T, AnyError> {
        match AssertUnwindSafe(operation).catch_unwind().await {
            Ok(result) => self.settle_error(pool, result),
            Err(_) => Err(self.fault_on_unwind(pool)),
        }
    }

    pub(super) async fn execute_async<T, E, F, Fut>(
        &self,
        permit: &RequestPermit,
        operation: F,
    ) -> Result<T, AnyError>
    where
        E: Into<AnyError>,
        F: FnOnce(Arc<Pool>) -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        permit.wait_ready().await?;
        let pool = self.upgrade()?;
        self.run_async(&pool, operation(Arc::clone(&pool))).await
    }

    pub(super) async fn submit_remote_batch(
        &self,
        permit: &RequestPermit,
        peer: PeerIndex,
        submissions: Vec<(BoundedTransaction, Cycle)>,
    ) -> Result<RemoteTxBatchOutcome, AnyError> {
        permit.wait_ready().await?;
        let pool = self.upgrade()?;
        let offered = submissions.len();
        match AssertUnwindSafe(pool.submit_remote_batch(peer, submissions))
            .catch_unwind()
            .await
        {
            Ok(Ok(())) => Ok(RemoteTxBatchOutcome::complete(offered)),
            Ok(Err((completed, error))) => {
                self.escalate_if_fault(&pool, &error);
                Ok(RemoteTxBatchOutcome::failed(
                    offered,
                    completed,
                    error.into(),
                ))
            }
            Err(_) => {
                let error = self.fault_on_unwind(&pool);
                Ok(RemoteTxBatchOutcome::failed(offered, 0, error))
            }
        }
    }
}

/// Bounded block-template request encapsulating its absolute deadline,
/// pre-start vs refresh timeout mapping, and service-owned `RequestPermit`
/// lifetime.
///
/// The background task retains `permit` until refresh work finishes so
/// shutdown draining remains exact even when the caller exits early at the
/// deadline.
pub(super) struct TemplateRequest {
    direct: DirectContext,
    deadline: tokio::time::Instant,
}

impl TemplateRequest {
    pub(super) fn run(
        direct: &DirectContext,
        handle: &Handle,
        deadline: tokio::time::Instant,
    ) -> Result<Result<BlockTemplate, AnyError>, AnyError> {
        let permit = direct.gate.try_admit(AdmissionLane::for_ordinary())?;
        let lane = permit.lane();
        if Self::expired(deadline) {
            drop(permit);
            return Self::timeout_outcome(direct, lane);
        }
        let request = Self {
            direct: direct.clone(),
            deadline,
        };
        let task = handle.spawn(async move {
            let settled = request.fetch(&permit).await;
            // Release admission/drain accounting before completing the task
            // so callers observing a normal completion see `inflight` reclaimed.
            drop(permit);
            settled
        });
        block_on_offload(handle, Self::await_reply(direct, lane, deadline, task))
    }

    fn expired(deadline: tokio::time::Instant) -> bool {
        tokio::time::Instant::now() >= deadline
    }

    fn prestart_timeout() -> AnyError {
        OtherError::new("block template response unavailable: timed out".to_owned()).into()
    }

    fn refresh_timeout() -> Result<BlockTemplate, AnyError> {
        Err(Error::Full("template refresh timeout".into()).into())
    }

    fn timeout_outcome(
        direct: &DirectContext,
        lane: AdmissionLane,
    ) -> Result<Result<BlockTemplate, AnyError>, AnyError> {
        if !lane.allows_prestart() && !direct.gate.is_open() {
            Err(Self::prestart_timeout())
        } else {
            Ok(Self::refresh_timeout())
        }
    }

    async fn fetch(
        &self,
        permit: &RequestPermit,
    ) -> Result<Result<BlockTemplate, AnyError>, AnyError> {
        match tokio::time::timeout_at(self.deadline, permit.wait_ready()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(error),
            Err(_) => return Err(Self::prestart_timeout()),
        }
        let pool = self.direct.upgrade()?;
        Ok(self
            .direct
            .run_async(&pool, pool.block_template(self.deadline))
            .await)
    }

    async fn await_reply(
        direct: &DirectContext,
        lane: AdmissionLane,
        deadline: tokio::time::Instant,
        task: tokio::task::JoinHandle<Result<Result<BlockTemplate, AnyError>, AnyError>>,
    ) -> Result<Result<BlockTemplate, AnyError>, AnyError> {
        match tokio::time::timeout_at(deadline, await_spawned(task)).await {
            Ok(Ok(Ok(_))) if Self::expired(deadline) => Ok(Self::refresh_timeout()),
            Ok(response) => response,
            Err(_) => Self::timeout_outcome(direct, lane),
        }
    }
}

pub(in crate::service) fn reject_callback_mutation(operation: &str) -> Result<(), AnyError> {
    if crate::callback::in_callback() {
        return Err(OtherError::new(format!(
            "tx-pool callback cannot synchronously invoke mutating controller operation {operation}"
        ))
        .into());
    }
    Ok(())
}

pub(super) fn bounded_direct_transaction(
    transaction: TransactionView,
) -> Result<Result<BoundedTransaction, ckb_types::core::tx_pool::Reject>, AnyError> {
    match BoundedTransaction::try_new(transaction) {
        Ok(transaction) => Ok(Ok(transaction)),
        Err(BoundedTransactionError::TooLarge { actual, maximum }) => Ok(Err(
            ckb_types::core::tx_pool::Reject::ExceededTransactionSizeLimit(actual, maximum),
        )),
        Err(BoundedTransactionError::Allocation) => Err(OtherError::new(
            "tx-pool transaction ingress allocation unavailable".to_owned(),
        )
        .into()),
    }
}

pub(super) async fn await_spawned<T>(
    task: tokio::task::JoinHandle<Result<T, AnyError>>,
) -> Result<T, AnyError> {
    task.await
        .map_err(|_| AnyError::from(recv_closed_error()))?
}
