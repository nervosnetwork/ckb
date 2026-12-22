//! Public controller facade backed by [`DirectContext`] (`Weak<Pool>`,
//! `RequestGate`, shutdown signal) and the sole ordered `ChainControl` lane.
//!
//! Public methods are ordered by business domain right below
//! [`TxPoolController`]: Submission, Queries, Mining, and Chain/Lifecycle/Admin.
//! Execution guards and fast-path local request ownership live in [`direct`]
//! and [`local`].

mod direct;
mod local;

pub(in crate::service) use direct::{DirectContext, reject_callback_mutation};

use crate::authority::pool::{AcceptedTransactionsWithCycles, Error, Pool};
use crate::block_assembler::BoundedCandidateUncle;
use crate::compute::{PauseScope, VerificationControl};
use crate::error::{Reject, handle_recv_error, handle_send_cmd_error, recv_closed_error};
use crate::service::gate::RequestPermit;
use crate::service::message::ClearScope;
use crate::service::{
    AdministrationGate, AdmissionLane, ChainControl, ChainReorgArgs, ChainReorgPayloadLimit,
    RemoteTxBatchOutcome, bound_fixed_ids, bound_notify_txs, bound_remote_txs,
};
use crate::util::{block_offload, block_on_offload};
use ckb_async_runtime::Handle;
use ckb_channel::oneshot;
use ckb_error::{AnyError, OtherError};
use ckb_jsonrpc_types::BlockTemplate;
use ckb_logger::info;
use ckb_network::PeerIndex;
use ckb_snapshot::Snapshot;
use ckb_types::{
    core::{
        BlockView, Cycle, EstimateMode, FeeRate, TransactionView, UncleBlockView, Version,
        cell::CellStatus,
        tx_pool::{
            EntryCompleted, PoolTxDetailInfo, TransactionWithStatus, TxPoolEntryInfo, TxPoolIds,
            TxPoolInfo, TxStatus,
        },
    },
    packed::{Byte32, OutPoint, ProposalShortId},
};
use direct::{await_spawned, bounded_direct_transaction};
use futures_util::FutureExt;
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use tokio::sync::mpsc;

/// Cloneable handle to one tx-pool service generation.
///
/// Holds `Weak<Pool>` inside `direct` so external handles never extend
/// generation lifetime past runtime shutdown. Pure reads and mutations execute
/// directly against `Pool` under `RequestGate` backpressure and drain control;
/// only causal chain/administration commands cross the bounded ordered
/// `ChainControl` lane.
#[derive(Clone)]
pub struct TxPoolController {
    pub(crate) direct: DirectContext,
    pub(crate) chain_control_sender: mpsc::Sender<ChainControl>,
    pub(crate) verification_command: VerificationControl,
    pub(crate) handle: Handle,
    pub(crate) administration_gate: AdministrationGate,
    pub(crate) chain_reorg_payload_limit: ChainReorgPayloadLimit,
    pub(crate) candidate_uncle_payload_limit: usize,
}

impl TxPoolController {
    // ── Submission ───────────────────────────────────────────────────────────

    /// Submit local tx to tx-pool
    pub fn submit_local_tx(&self, tx: TransactionView) -> Result<Result<(), Reject>, AnyError> {
        let mut submission = std::pin::pin!(self.submit_local_tx_async(tx));
        // Admission refusals need no blocking runtime boundary. Only an
        // admitted operation whose response is still pending needs to wait.
        match submission.as_mut().now_or_never() {
            Some(result) => result,
            None => block_on_offload(&self.handle, submission),
        }
    }

    /// Submit a local transaction and await verification, admission and publication.
    ///
    /// Dropping this future after admission abandons only its reply, not the
    /// admitted operation (matching the HTTP 408 timeout contract).
    pub async fn submit_local_tx_async(
        &self,
        tx: TransactionView,
    ) -> Result<Result<(), Reject>, AnyError> {
        reject_callback_mutation("submit_local_tx")?;
        let tx = match bounded_direct_transaction(tx)? {
            Ok(tx) => tx,
            Err(reason) => return Ok(Err(reason)),
        };
        let permit = self.direct.gate.try_admit(AdmissionLane::Ordinary)?;
        if self.direct.gate.is_open()
            && let Some(pool) = self.direct.pool.upgrade()
        {
            return local::submit_local_fast(&self.direct, &self.handle, pool, tx, permit).await;
        }
        await_spawned(self.spawn_admitted(permit, move |pool| async move {
            pool.submit_local(tx).await.map(|result| result.map(|_| ()))
        }))
        .await
    }

    /// Check admission without inserting the transaction or relaying it.
    pub fn test_accept_tx(
        &self,
        tx: TransactionView,
    ) -> Result<Result<EntryCompleted, Reject>, AnyError> {
        let tx = match bounded_direct_transaction(tx)? {
            Ok(tx) => tx,
            Err(reason) => return Ok(Err(reason)),
        };
        let callback = crate::callback::in_callback();
        self.run_blocking_async(
            AdmissionLane::for_ordinary(callback),
            callback,
            move |pool| async move { pool.test_accept(tx).await },
        )
    }

    /// Remove tx from tx-pool
    pub fn remove_local_tx(&self, tx_hash: Byte32) -> Result<bool, AnyError> {
        reject_callback_mutation("remove_local_tx")?;
        self.run_blocking_async(AdmissionLane::Ordinary, false, move |pool| async move {
            pool.remove_local(&tx_hash)
                .await
                .map_err(AnyError::from)
                .and_then(|result| result.map_err(AnyError::from))
        })
    }

    /// Submit remote tx with declared cycles and origin to tx-pool
    pub async fn submit_remote_tx(
        &self,
        tx: TransactionView,
        declared_cycles: Cycle,
        peer: PeerIndex,
    ) -> Result<(), AnyError> {
        reject_callback_mutation("submit_remote_tx")?;
        let transaction = bounded_direct_transaction(tx)?.map_err(AnyError::from)?;
        let permit = self.direct.gate.try_admit(AdmissionLane::Ordinary)?;
        await_spawned(self.spawn_admitted(permit, move |pool| async move {
            pool.submit_remote(transaction, declared_cycles, peer).await
        }))
        .await
    }

    /// Submit one already-bounded network relay batch through one bounded
    /// admission slot.
    ///
    /// The service handles a canonical input prefix, including rejection notices.
    /// Completion does not mean the transactions passed verification or entered
    /// the accepted pool. Validation and non-blocking admission finish before
    /// this method returns; admitted work is owned by the service runtime so
    /// holding or dropping the returned response future never pins permits or
    /// cancels admitted work.
    pub fn submit_remote_txs(
        &self,
        submissions: Vec<(TransactionView, Cycle)>,
        peer: PeerIndex,
    ) -> Result<
        impl Future<Output = Result<RemoteTxBatchOutcome, AnyError>> + Send + 'static,
        AnyError,
    > {
        reject_callback_mutation("submit_remote_txs")?;
        let task = if submissions.is_empty() {
            None
        } else {
            let submissions = bound_remote_txs(submissions)?;
            let permit = self.direct.gate.try_admit(AdmissionLane::Ordinary)?;
            let direct = self.direct.clone();
            Some(self.handle.spawn(async move {
                let _permit = permit;
                direct.gate.wait_ready(false).await?;
                let pool = direct.upgrade()?;
                let offered = submissions.len();
                match AssertUnwindSafe(pool.submit_remote_batch(peer, submissions))
                    .catch_unwind()
                    .await
                {
                    Ok(Ok(())) => Ok(RemoteTxBatchOutcome::complete(offered)),
                    Ok(Err((completed, error))) => {
                        direct.escalate_if_fault(&pool, &error);
                        Ok(RemoteTxBatchOutcome::failed(
                            offered,
                            completed,
                            error.into(),
                        ))
                    }
                    Err(_) => {
                        let error = direct.fault_on_unwind(&pool);
                        Ok(RemoteTxBatchOutcome::failed(offered, 0, error))
                    }
                }
            }))
        };
        Ok(async move {
            match task {
                Some(task) => await_spawned(task).await,
                None => Ok(RemoteTxBatchOutcome::complete(0)),
            }
        })
    }

    /// Admit bounded transaction notifications for asynchronous proposal ingress.
    /// Success reports admission under `RequestGate`, not completion of verification.
    pub fn notify_txs(&self, txs: Vec<TransactionView>) -> Result<(), AnyError> {
        let transactions = bound_notify_txs(txs)?;
        let permit = self.direct.gate.try_admit(AdmissionLane::Ordinary)?;
        drop(self.spawn_admitted(permit, move |pool| async move {
            pool.submit_proposal_batch(transactions).await
        }));
        Ok(())
    }

    /// Admit bounded transaction notifications for asynchronous proposal ingress.
    /// Success reports admission under `RequestGate`, not completion of verification.
    pub async fn notify_txs_async(&self, txs: Vec<TransactionView>) -> Result<(), AnyError> {
        self.notify_txs(txs)
    }

    /// Resolve a transaction through the integration-test RPC and enqueue its
    /// script verification. Success acknowledges the queue, not final validity.
    pub fn submit_local_test_tx(
        &self,
        tx: TransactionView,
    ) -> Result<Result<(), Reject>, AnyError> {
        reject_callback_mutation("submit_local_test_tx")?;
        let tx = match bounded_direct_transaction(tx)? {
            Ok(tx) => tx,
            Err(reason) => return Ok(Err(reason)),
        };
        self.run_blocking_async(AdmissionLane::Ordinary, false, move |pool| async move {
            pool.enqueue_local_test(tx).await
        })
    }

    // ── Queries ──────────────────────────────────────────────────────────────

    /// Return tx-pool information
    pub fn get_tx_pool_info(&self) -> Result<TxPoolInfo, AnyError> {
        self.run_read_sync(|pool| pool.pool_info_sync())
    }

    /// Return cell status from the pool and chain snapshot.
    pub fn get_live_cell(
        &self,
        out_point: OutPoint,
        with_data: bool,
    ) -> Result<CellStatus, AnyError> {
        self.run_read_sync(|pool| pool.live_cell(&out_point, with_data))
    }

    /// Return fresh proposals
    pub async fn fresh_proposals_filter(
        &self,
        proposals: Vec<ProposalShortId>,
    ) -> Result<Vec<ProposalShortId>, AnyError> {
        let bounded = bound_fixed_ids(proposals.into_iter(), false)?;
        self.run_read_async(|pool| pool.fresh_proposals(bounded))
            .await
    }

    /// Return tx_status for rpc (get_transaction verbosity = 1)
    pub fn get_tx_status(
        &self,
        hash: Byte32,
    ) -> Result<Result<(TxStatus, Option<Cycle>), AnyError>, AnyError> {
        self.run_read_sync_nested(|pool| pool.transaction_status(&hash))
    }

    /// Return transaction_with_status for rpc (get_transaction verbosity = 2)
    pub fn get_transaction_with_status(
        &self,
        hash: Byte32,
    ) -> Result<Result<TransactionWithStatus, AnyError>, AnyError> {
        self.run_read_sync_nested(|pool| pool.transaction_sync(&hash))
    }

    /// Mainly used for compact block reconstruction and block proposal pre-broadcasting
    /// Orphan/conflicted/etc transactions that are returned for compact block reconstruction.
    pub async fn fetch_txs(
        &self,
        short_ids: HashSet<ProposalShortId>,
    ) -> Result<HashMap<ProposalShortId, TransactionView>, AnyError> {
        let bounded = bound_fixed_ids(short_ids.into_iter(), true)?;
        self.run_read_async(|pool| pool.compact_transactions(&bounded))
            .await
    }

    /// Return accepted transactions with cycles by complete raw transaction
    /// hash. This identity is distinct from compact-block proposal IDs.
    pub async fn fetch_txs_with_cycles(
        &self,
        tx_hashes: HashSet<Byte32>,
    ) -> Result<AcceptedTransactionsWithCycles, AnyError> {
        let bounded = bound_fixed_ids(tx_hashes.into_iter(), true)?;
        self.run_read_async(|pool| pool.accepted_with_cycles(&bounded))
            .await
    }

    /// Returns information about all transactions in the pool.
    pub fn get_all_entry_info(&self) -> Result<TxPoolEntryInfo, AnyError> {
        self.run_read_sync(|pool| pool.entry_info_blocking(&self.handle))
    }

    /// Returns the IDs of all transactions in the pool.
    pub fn get_all_ids(&self) -> Result<TxPoolIds, AnyError> {
        self.run_read_sync(|pool| pool.pool_ids_blocking(&self.handle))
    }

    /// Capture accepted inputs and their chain tip for a rebuildable read view.
    /// Unchanged membership reuses the same immutable snapshot.
    pub fn input_snapshot(&self) -> Result<crate::TxPoolInputSnapshot, AnyError> {
        self.run_read_sync(|pool| pool.input_snapshot_blocking(&self.handle))
    }

    /// query the details of a transaction in the pool
    pub fn get_tx_detail(&self, tx_hash: Byte32) -> Result<PoolTxDetailInfo, AnyError> {
        self.run_read_sync(|pool| pool.detail_blocking(&self.handle, &tx_hash))
    }

    /// Estimates fee rate.
    pub fn estimate_fee_rate(
        &self,
        estimate_mode: EstimateMode,
        enable_fallback: bool,
    ) -> Result<Result<FeeRate, AnyError>, AnyError> {
        self.run_read_sync_nested(|pool| {
            pool.estimate_fee_blocking(&self.handle, estimate_mode, enable_fallback)
        })
    }

    /// get total recent reject num
    pub fn get_total_recent_reject_num(&self) -> Result<Option<u64>, AnyError> {
        self.run_read_sync(|pool| {
            pool.ensure_open()?;
            Ok::<_, Error>(pool.recent_count())
        })
    }

    // ── Mining ───────────────────────────────────────────────────────────────

    /// Return a block template within one deadline, including startup/refresh waits.
    pub fn get_block_template(
        &self,
        _bytes_limit: Option<u64>,
        _proposals_limit: Option<u64>,
        _max_version: Option<Version>,
    ) -> Result<Result<BlockTemplate, AnyError>, AnyError> {
        let deadline = tokio::time::Instant::now()
            .checked_add(crate::constants::BLOCK_TEMPLATE_TIMEOUT)
            .ok_or_else(|| OtherError::new("block template deadline overflow".to_owned()))?;
        self.get_block_template_at(deadline)
    }

    pub(crate) fn get_block_template_at(
        &self,
        deadline: tokio::time::Instant,
    ) -> Result<Result<BlockTemplate, AnyError>, AnyError> {
        let callback = crate::callback::in_callback();
        let permit = self
            .direct
            .gate
            .try_admit(AdmissionLane::for_ordinary(callback))?;
        if tokio::time::Instant::now() >= deadline {
            drop(permit);
            return self.direct.template_timeout_outcome(callback);
        }
        let direct = self.direct.clone();
        let (reply_tx, reply_rx) =
            tokio::sync::oneshot::channel::<Result<Result<BlockTemplate, AnyError>, AnyError>>();
        // Run validation, refresh and response construction inside one bounded
        // task that retains `permit` until work finishes. The caller awaits
        // `reply_rx` independently against the same absolute `deadline`; if the
        // caller exits early on timeout, `permit` stays held through completion
        // (preserving shutdown drain and lane accounting) and the late response
        // is discarded when `reply_tx.send` sees the receiver closed.
        self.handle.spawn(async move {
            let settled = direct.fetch_block_template(deadline, callback).await;
            // Release admission/drain accounting before signalling the caller
            // so callers observing a normal completion see `inflight` reclaimed.
            drop(permit);
            let _ = reply_tx.send(settled);
        });
        block_on_offload(&self.handle, async move {
            match tokio::time::timeout_at(deadline, reply_rx).await {
                Ok(Ok(response)) => {
                    if response.as_ref().is_ok_and(Result::is_ok)
                        && tokio::time::Instant::now() >= deadline
                    {
                        Ok(Err(Error::Full("template refresh timeout".into()).into()))
                    } else {
                        response
                    }
                }
                Ok(Err(_)) => Err(recv_closed_error().into()),
                Err(_) => self.direct.template_timeout_outcome(callback),
            }
        })
    }

    /// Notify new uncle
    pub fn notify_new_uncle(&self, uncle: UncleBlockView) -> Result<(), AnyError> {
        let uncle = BoundedCandidateUncle::try_new(uncle, self.candidate_uncle_payload_limit)
            .map_err(|error| {
                OtherError::new(format!(
                    "tx-pool candidate-uncle ingress rejected: {error:?}"
                ))
            })?;
        let permit = self.direct.gate.try_admit(AdmissionLane::Ordinary)?;
        if self.direct.gate.is_open() {
            let pool = self.direct.upgrade()?;
            self.direct.run_sync(&pool, || {
                pool.uncle(uncle);
                Ok::<(), Error>(())
            })?;
            drop(permit);
            return Ok(());
        }
        drop(self.spawn_admitted(permit, move |pool| async move {
            pool.uncle(uncle);
            Ok::<(), Error>(())
        }));
        Ok(())
    }

    // ── Chain, Lifecycle & Administration ────────────────────────────────────

    /// Return whether tx-pool service is started
    pub fn service_started(&self) -> bool {
        self.direct.gate.is_open()
    }

    /// Whether chain publication still has an owner, including before startup.
    /// Chain-only import/replay drops the pool builder and closes this lane.
    pub fn accepts_chain_updates(&self) -> bool {
        !self.chain_control_sender.is_closed()
    }

    /// Return reference of tokio runtime handle
    pub fn handle(&self) -> &Handle {
        &self.handle
    }

    /// Request graceful shutdown of the service and its background workers.
    /// Returning only confirms cancellation was signalled; workers may still be joining.
    pub fn stop(&self) {
        self.direct.signal.cancel();
    }

    /// Make tx-pool consistent after a reorg, by re-adding or recursively erasing
    /// detached block transactions from the tx-pool, and also removing any
    /// other transactions from the tx-pool that are no longer valid given the new
    /// tip/height.
    pub fn update_tx_pool_for_reorg(
        &self,
        detached_blocks: VecDeque<BlockView>,
        attached_blocks: VecDeque<BlockView>,
        snapshot: Arc<Snapshot>,
    ) -> Result<(), AnyError> {
        reject_callback_mutation("update_tx_pool_for_reorg")?;
        let args = ChainReorgArgs::bounded(
            detached_blocks,
            attached_blocks,
            snapshot,
            self.chain_reorg_payload_limit,
        );
        self.send_chain_control(|reply| ChainControl::Reconcile { args, reply })
    }

    /// Updates IBD state.
    pub fn update_ibd_state(&self, in_ibd: bool) -> Result<(), AnyError> {
        reject_callback_mutation("update_ibd_state")?;
        self.send_chain_control(|reply| ChainControl::UpdateIBDState { in_ibd, reply })
    }

    /// Clear all transactions and install an explicit replacement snapshot.
    pub fn clear_pool(&self, new_snapshot: Arc<Snapshot>) -> Result<(), AnyError> {
        self.send_admitted_clear("clear_pool", ClearScope::ResetTo(new_snapshot))
    }

    /// Clear all transactions at the tip current in the ordered control lane.
    pub fn clear_current_pool(&self) -> Result<(), AnyError> {
        self.send_admitted_clear("clear_current_pool", ClearScope::All)
    }

    /// Clears every preaccepted transaction and retained replacement history without
    /// touching the already-accepted pool. The method name is retained for
    /// controller API compatibility.
    pub fn clear_verify_queue(&self) -> Result<(), AnyError> {
        self.send_admitted_clear("clear_verify_queue", ClearScope::Unaccepted)
    }

    /// Saves tx pool into disk.
    pub fn save_pool(&self) -> Result<(), AnyError> {
        reject_callback_mutation("save_pool")?;
        info!("Please be patient, tx-pool are saving data into disk ...");
        self.run_blocking_async(AdmissionLane::Ordinary, false, |pool| async move {
            pool.save().await
        })
    }

    /// Pause new pool computation and request suspension of running pool VMs.
    /// Does not wait for in-flight computation to become idle.
    pub fn suspend_chunk_process(&self) -> Result<(), AnyError> {
        self.set_verification_paused(PauseScope::External, true)
    }

    /// Resume pool computation unless this service generation has stopped.
    pub fn continue_chunk_process(&self) -> Result<(), AnyError> {
        self.set_verification_paused(PauseScope::External, false)
    }

    /// Pause background pool queue verification across a queued chain backlog
    /// without stalling local RPC submissions during single-threaded chain work.
    pub fn suspend_background_verification(&self) -> Result<(), AnyError> {
        self.set_verification_paused(PauseScope::Background, true)
    }

    /// Release the background pool queue pause when chain backlog drains.
    pub fn resume_background_verification(&self) -> Result<(), AnyError> {
        self.set_verification_paused(PauseScope::Background, false)
    }

    /// Pause both background and local pool VM execution while parallel block
    /// script verification runs.
    pub fn suspend_block_script_verification(&self) -> Result<(), AnyError> {
        self.set_verification_paused(PauseScope::BlockScripts, true)
    }

    /// Release the block-script pool VM pause after contextual block
    /// verification returns.
    pub fn resume_block_script_verification(&self) -> Result<(), AnyError> {
        self.set_verification_paused(PauseScope::BlockScripts, false)
    }

    // ── Private Dispatch Helpers ─────────────────────────────────────────────

    fn run_read_sync_nested<T, E: Into<AnyError>>(
        &self,
        operation: impl FnOnce(&Pool) -> Result<T, E>,
    ) -> Result<Result<T, AnyError>, AnyError> {
        let callback = crate::callback::in_callback();
        let _permit = self
            .direct
            .gate
            .try_admit(AdmissionLane::for_read(callback))?;
        self.direct.wait_ready_blocking(&self.handle, callback)?;
        let pool = self.direct.upgrade()?;
        Ok(self.direct.run_sync(&pool, || operation(&pool)))
    }

    fn run_read_sync<T, E: Into<AnyError>>(
        &self,
        operation: impl FnOnce(&Pool) -> Result<T, E>,
    ) -> Result<T, AnyError> {
        self.run_read_sync_nested(operation)?
    }

    async fn run_read_async<T, E: Into<AnyError>>(
        &self,
        operation: impl FnOnce(&Pool) -> Result<T, E>,
    ) -> Result<T, AnyError> {
        let callback = crate::callback::in_callback();
        let _permit = self
            .direct
            .gate
            .try_admit(AdmissionLane::for_read(callback))?;
        self.direct.gate.wait_ready(callback).await?;
        let pool = self.direct.upgrade()?;
        self.direct.run_sync(&pool, || operation(&pool))
    }

    pub(in crate::service) fn run_blocking_async<T, E, F, Fut>(
        &self,
        lane: AdmissionLane,
        allow_prestart: bool,
        operation: F,
    ) -> Result<T, AnyError>
    where
        E: Into<AnyError>,
        F: FnOnce(Arc<Pool>) -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        let _permit = self.direct.gate.try_admit(lane)?;
        let direct = self.direct.clone();
        block_on_offload(&self.handle, async move {
            direct.execute_async(allow_prestart, operation).await
        })
    }

    /// Spawn an already-admitted async operation whose lifetime and `permit`
    /// are owned by the service runtime (so dropping the caller's awaiter
    /// abandons only its reply, never the admitted work).
    fn spawn_admitted<T, E, F, Fut>(
        &self,
        permit: RequestPermit,
        operation: F,
    ) -> tokio::task::JoinHandle<Result<T, AnyError>>
    where
        T: Send + 'static,
        E: Into<AnyError> + 'static,
        F: FnOnce(Arc<Pool>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, E>> + Send + 'static,
    {
        let direct = self.direct.clone();
        self.handle.spawn(async move {
            let _permit = permit;
            direct.execute_async(false, operation).await
        })
    }

    fn send_chain_control(
        &self,
        build: impl FnOnce(oneshot::Sender<()>) -> ChainControl,
    ) -> Result<(), AnyError> {
        let (reply, response) = oneshot::channel();
        let command = build(reply);
        // Chain completion must remain available while transaction operations
        // await Resume. Backpressure preserves every ordered control, even
        // when the bounded lane is occupied by an earlier transition.
        block_on_offload(&self.handle, self.chain_control_sender.send(command)).map_err(
            |error| OtherError::new(format!("send ordered chain control fails: {error}")),
        )?;
        block_offload(|| response.recv())
            .map_err(handle_recv_error)
            .map_err(Into::into)
    }

    fn send_admitted_clear(&self, operation: &str, scope: ClearScope) -> Result<(), AnyError> {
        reject_callback_mutation(operation)?;
        let admission = self
            .administration_gate
            .try_acquire()
            .ok_or_else(|| -> AnyError {
                OtherError::new("another tx-pool administration is already admitted".to_owned())
                    .into()
            })?;
        self.send_chain_control(|reply| ChainControl::Clear {
            admission,
            scope,
            reply,
        })
    }

    fn set_verification_paused(&self, scope: PauseScope, paused: bool) -> Result<(), AnyError> {
        self.verification_command
            .set_paused(scope, paused)
            .map_err(handle_send_cmd_error)
            .map_err(Into::into)
    }
}

#[cfg(test)]
#[path = "../tests/service/controller.rs"]
mod tests;
