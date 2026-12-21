//! Canonical transaction verification adapters and node-local execution budgets.

pub(crate) mod calibration;
mod cpu_clock;
mod execution;

#[cfg(test)]
#[path = "tests/verification/mod.rs"]
pub(crate) mod tests;

use crate::{
    authority::service::{ComputePool, PermitLease, current_worker_pause},
    error::Reject,
    util::block_offload_future,
};
use ckb_chain_spec::consensus::{Consensus, TYPE_ID_CODE_HASH};
use ckb_dao::DaoCalculator;
use ckb_script::{
    ChunkCommand, RunMode, Scheduler, SchedulerRunner,
    types::{DebugPrinter, Machine, TerminatedResult},
};
use ckb_snapshot::Snapshot;
use ckb_store::ChainStore;
use ckb_store::data_loader_wrapper::AsDataLoader;
#[cfg(test)]
use ckb_types::packed::Byte32;
use ckb_types::{
    core::{
        Capacity, Cycle, FeeRate, ScriptHashType, TransactionView, cell::ResolvedTransaction,
        tx_pool::TRANSACTION_SIZE_LIMIT,
    },
    packed::ScriptReader,
    prelude::Reader,
};
use ckb_verification::{
    CellDataProvider, ContextualTransactionVerifier, DaoScriptSizeVerifier, EpochProvider,
    ExtensionProvider, HeaderFieldsProvider, HeaderProvider, NonContextualTransactionVerifier,
    TxVerifyEnv,
    cache::{ScriptVerificationOutcome, TxVerificationCache},
};
use ckb_vm::machine::Pause;
use futures_util::FutureExt;
use std::{collections::HashSet, sync::Arc, time::Duration};
use tokio::sync::{RwLock, watch};

/// Count distinct non-TypeID VM script groups executed for a resolved transaction.
///
/// Deduplicates canonical Molecule script byte slices directly (bijective with
/// `calc_script_hash()`, avoiding per-script Blake2b hashing) while retaining
/// standard SipHash `HashSet` resistance against attacker-controlled script args.
pub(crate) fn script_group_count(rtx: &ResolvedTransaction) -> usize {
    let type_id_hash = TYPE_ID_CODE_HASH.as_bytes();
    let type_hash_type: u8 = ScriptHashType::Type.into();
    let is_type_id = |script: ScriptReader<'_>| {
        script.code_hash().raw_data() == type_id_hash
            && script.hash_type().as_slice() == [type_hash_type]
    };
    let mut locks: HashSet<&[u8]> = HashSet::new();
    let mut types: HashSet<&[u8]> = HashSet::new();
    for input in &rtx.resolved_inputs {
        let cell = input.cell_output.as_reader();
        locks.insert(cell.lock().as_slice());
        if let Some(script) = cell.type_().to_opt()
            && !is_type_id(script)
        {
            types.insert(script.as_slice());
        }
    }
    let tx_data = rtx.transaction.data();
    let outputs = tx_data.as_reader().raw().outputs();
    for output in outputs.iter() {
        if let Some(script) = output.type_().to_opt()
            && !is_type_id(script)
        {
            types.insert(script.as_slice());
        }
    }
    locks.len().saturating_add(types.len()).max(1)
}

pub(crate) fn check_tx_fee_with_min_fee_rate(
    snapshot: &Snapshot,
    rtx: &ResolvedTransaction,
    tx_size: usize,
    min_fee_rate: FeeRate,
) -> Result<Capacity, Reject> {
    let fee = DaoCalculator::new(snapshot.consensus(), &snapshot.borrow_as_data_loader())
        .transaction_fee(rtx)
        .map_err(|err| {
            Reject::Malformed(
                format!("{err}"),
                "expect (outputs capacity) <= (inputs capacity)".to_owned(),
            )
        })?;
    // This early admission floor uses serialized size. Cycle-weighted ordering
    // is computed after verification has established the transaction's cycles.
    let min_fee = min_fee_rate.fee(tx_size as u64);
    if fee < min_fee {
        let reject = Reject::LowFeeRate(min_fee_rate, min_fee.as_u64(), fee.as_u64());
        ckb_logger::debug!("Reject tx {}", reject);
        return Err(reject);
    }
    Ok(fee)
}

pub(crate) fn non_contextual_verify(
    consensus: &Consensus,
    tx: &TransactionView,
) -> Result<(), Reject> {
    NonContextualTransactionVerifier::new(tx, consensus)
        .verify()
        .map_err(Reject::Verification)?;

    // Apply the pool's individual transaction size limit in addition to
    // canonical verification; a loose transaction must remain packable.
    let tx_size = tx.data().serialized_size_in_block() as u64;
    if tx_size > TRANSACTION_SIZE_LIMIT {
        return Err(Reject::ExceededTransactionSizeLimit(
            tx_size,
            TRANSACTION_SIZE_LIMIT,
        ));
    }
    // cellbase is only valid in a block, not as a loose transaction
    if tx.is_cellbase() {
        return Err(Reject::Malformed(
            "cellbase like".to_owned(),
            Default::default(),
        ));
    }

    Ok(())
}

struct SyncPauseRunner {
    pause: Pause,
}

impl<DL> SchedulerRunner<Scheduler<DL, DebugPrinter, Machine>> for SyncPauseRunner
where
    DL: CellDataProvider + HeaderProvider + ExtensionProvider + Send + Sync + Clone + 'static,
{
    async fn run(
        &mut self,
        mut scheduler: Scheduler<DL, DebugPrinter, Machine>,
        max_cycles: Cycle,
    ) -> Result<Option<TerminatedResult>, ckb_vm::Error> {
        let remaining = max_cycles
            .checked_sub(scheduler.consumed_cycles())
            .ok_or(ckb_vm::Error::CyclesExceeded)?;
        match scheduler.run(RunMode::Pause(self.pause.clone(), remaining)) {
            Ok(result) => Ok(Some(result)),
            Err(ckb_vm::Error::Pause) => Ok(None),
            Err(err) => Err(err),
        }
    }
}

/// Synchronous fast path for uncapped local transaction verification when the
/// sharded proof cache read lock is immediately available and local
/// verification is running. Returns `None` if the cache lock is contended or
/// `VerificationControl` interrupts execution via the worker's reusable
/// [`Pause`] token, allowing the caller to fall back cleanly to async `VmRunner`.
pub(crate) fn try_verify_rtx_sync(
    snapshot: &Arc<Snapshot>,
    rtx: &Arc<ResolvedTransaction>,
    tx_env: Arc<TxVerifyEnv>,
    cache: &RwLock<TxVerificationCache>,
    local_commands: &watch::Receiver<ChunkCommand>,
    max_cycles: Cycle,
) -> Option<Result<(ScriptVerificationOutcome, u64), Reject>> {
    // Dekker barrier against `VerificationControl::{set_paused, stop}`: clear
    // this worker's reusable Pause token BEFORE observing `local_commands`.
    let mut pause = current_worker_pause().unwrap_or_default();
    pause.free();
    if *local_commands.borrow() != ChunkCommand::Resume {
        return None;
    }
    let guard = cache.try_read().ok()?;
    let consensus = snapshot.cloned_consensus();
    let verifier = ContextualTransactionVerifier::new(
        Arc::clone(rtx),
        Arc::clone(&consensus),
        snapshot.as_data_loader(),
        tx_env,
    );
    let cache_entry = guard.lookup(verifier.cache_key());
    drop(guard);
    let timestamp = ckb_systemtime::unix_time_as_millis();
    if let Err(err) =
        DaoScriptSizeVerifier::new(Arc::clone(rtx), consensus, snapshot.borrow_as_data_loader())
            .verify()
    {
        return Some(Err(Reject::Verification(err)));
    }
    let prepared = match verifier.prepare_for_runner(max_cycles, cache_entry) {
        Ok(prepared) => prepared,
        Err(err) => return Some(Err(Reject::Verification(err))),
    };
    let mut runner = SyncPauseRunner { pause };
    let outcome = match prepared.verify_with_runner(&mut runner).now_or_never()? {
        Ok(Some(outcome)) => outcome,
        Ok(None) => return None,
        Err(err) => return Some(Err(Reject::Verification(err))),
    };
    if let Some(proof) = outcome.executed_proof()
        && let Ok(guard) = cache.try_read()
    {
        guard.insert_concurrent(proof);
    }
    Some(Ok((outcome, timestamp)))
}

fn map_compute_dispatch_error(error: crate::authority::service::Error) -> Reject {
    match error {
        crate::authority::service::Error::Full(reason) => Reject::Full(reason.to_string()),
        _ => Reject::Verification(ckb_script::ScriptError::Interrupts.unknown_source().into()),
    }
}

/// Borrowed verification runtime resources shared across contextual checks and VM execution.
pub(crate) struct VerifyRuntime<'a> {
    pub(crate) cache: &'a RwLock<TxVerificationCache>,
    pub(crate) command_rx: &'a mut watch::Receiver<ChunkCommand>,
    pub(crate) compute: Option<&'a ComputePool>,
    pub(crate) permit: Option<PermitLease<'a>>,
    #[cfg(any(test, feature = "internal"))]
    pub(crate) before_prepare: Option<Box<dyn FnOnce() + Send>>,
}

impl<'a> VerifyRuntime<'a> {
    pub(crate) fn new(
        cache: &'a RwLock<TxVerificationCache>,
        command_rx: &'a mut watch::Receiver<ChunkCommand>,
        compute: Option<&'a ComputePool>,
    ) -> Self {
        Self {
            cache,
            command_rx,
            compute,
            permit: None,
            #[cfg(any(test, feature = "internal"))]
            before_prepare: None,
        }
    }

    pub(crate) fn with_permit(
        cache: &'a RwLock<TxVerificationCache>,
        command_rx: &'a mut watch::Receiver<ChunkCommand>,
        compute: Option<&'a ComputePool>,
        permit: PermitLease<'a>,
    ) -> Self {
        Self {
            cache,
            command_rx,
            compute,
            permit: Some(permit),
            #[cfg(any(test, feature = "internal"))]
            before_prepare: None,
        }
    }
}

/// Pool expiry and RPC metadata use the time verification starts, after waiting
/// for the proof cache and before contextual checks or VM execution.
#[cfg(test)]
pub(crate) async fn verify_rtx(
    snapshot: Arc<Snapshot>,
    rtx: Arc<ResolvedTransaction>,
    tx_env: Arc<TxVerifyEnv>,
    cache: &RwLock<TxVerificationCache>,
    max_cycles: Cycle,
    command_rx: &mut watch::Receiver<ChunkCommand>,
    cpu_time: Option<Duration>,
) -> Result<(ScriptVerificationOutcome, u64), Reject> {
    verify_rtx_with_compute(
        snapshot,
        rtx,
        tx_env,
        max_cycles,
        cpu_time,
        VerifyRuntime::new(cache, command_rx, None),
    )
    .await
    .map(|(outcome, timestamp, _)| (outcome, timestamp))
}

/// Pool verification returning `(outcome, start_timestamp_ms, vm_cpu_spent)`.
///
/// When `runtime.compute` is supplied, both synchronous contextual/script preparation
/// (DAO check, time-relative/header checks, cell-dep data-hash loading, and
/// script grouping) and budgeted VM slices run on the pool's dedicated
/// `ComputePool` workers rather than blocking Tokio runtime worker threads.
pub(crate) async fn verify_rtx_with_compute(
    snapshot: Arc<Snapshot>,
    rtx: Arc<ResolvedTransaction>,
    tx_env: Arc<TxVerifyEnv>,
    max_cycles: Cycle,
    cpu_time: Option<Duration>,
    runtime: VerifyRuntime<'_>,
) -> Result<(ScriptVerificationOutcome, u64, Duration), Reject> {
    let consensus = snapshot.cloned_consensus();
    let data_loader = snapshot.as_data_loader();
    verify_rtx_with_loader(
        consensus,
        data_loader,
        rtx,
        tx_env,
        max_cycles,
        cpu_time,
        runtime,
    )
    .await
}

fn run_dao_preflight<DL>(
    rtx: Arc<ResolvedTransaction>,
    consensus: Arc<Consensus>,
    data_loader: DL,
    #[cfg(any(test, feature = "internal"))] before_prepare: Option<Box<dyn FnOnce() + Send>>,
) -> Result<(), Reject>
where
    DL: CellDataProvider
        + HeaderProvider
        + ExtensionProvider
        + HeaderFieldsProvider
        + EpochProvider
        + Clone,
{
    #[cfg(any(test, feature = "internal"))]
    if let Some(hook) = before_prepare {
        hook();
    }
    DaoScriptSizeVerifier::new(rtx, consensus, data_loader)
        .verify()
        .map_err(Reject::Verification)
}

fn finish_verified_run(
    outcome: Option<ScriptVerificationOutcome>,
    timestamp: u64,
    cpu_time: Option<Duration>,
    remaining: Option<Duration>,
) -> Result<(ScriptVerificationOutcome, u64, Duration), Reject> {
    match cpu_time {
        Some(budget) => {
            let spent = budget.saturating_sub(remaining.unwrap_or(Duration::ZERO));
            crate::metrics::record_verify_cpu_budget_ratio(spent, budget);
            let outcome = outcome.ok_or(Reject::ExcessiveVerifyTime)?;
            Ok((outcome, timestamp, spent))
        }
        None => {
            let outcome = outcome.ok_or_else(|| {
                Reject::Verification(ckb_script::ScriptError::Interrupts.unknown_source().into())
            })?;
            Ok((outcome, timestamp, Duration::ZERO))
        }
    }
}

pub(crate) async fn verify_rtx_with_loader<DL>(
    consensus: Arc<Consensus>,
    data_loader: DL,
    rtx: Arc<ResolvedTransaction>,
    tx_env: Arc<TxVerifyEnv>,
    max_cycles: Cycle,
    cpu_time: Option<Duration>,
    runtime: VerifyRuntime<'_>,
) -> Result<(ScriptVerificationOutcome, u64, Duration), Reject>
where
    DL: CellDataProvider
        + HeaderProvider
        + ExtensionProvider
        + HeaderFieldsProvider
        + EpochProvider
        + Send
        + Sync
        + Clone
        + 'static,
{
    let VerifyRuntime {
        cache,
        command_rx,
        compute,
        permit,
        #[cfg(any(test, feature = "internal"))]
        before_prepare,
    } = runtime;
    let verifier = ContextualTransactionVerifier::new(
        Arc::clone(&rtx),
        Arc::clone(&consensus),
        data_loader.clone(),
        tx_env,
    );
    let cache_entry = match cache.try_read() {
        Ok(guard) => guard.lookup(verifier.cache_key()),
        Err(_) => cache.read().await.lookup(verifier.cache_key()),
    };
    let timestamp = ckb_systemtime::unix_time_as_millis();
    let prepare = move || {
        run_dao_preflight(
            rtx,
            consensus,
            data_loader,
            #[cfg(any(test, feature = "internal"))]
            before_prepare,
        )?;
        verifier
            .prepare_for_runner(max_cycles, cache_entry)
            .map_err(Reject::Verification)
    };
    if let Some(compute) = compute {
        let prepared = compute
            .run_permitted(prepare)
            .await
            .map_err(map_compute_dispatch_error)??;
        let mut runner = execution::VmRunner {
            command: command_rx,
            remaining: cpu_time,
            compute: Some(compute),
            permit,
        };
        let outcome = prepared
            .verify_with_runner(&mut runner)
            .await
            .map_err(Reject::Verification)?;
        finish_verified_run(outcome, timestamp, cpu_time, runner.remaining)
    } else {
        block_offload_future(async move {
            let prepared = prepare()?;
            let mut runner = execution::VmRunner {
                command: command_rx,
                remaining: cpu_time,
                compute: None,
                permit,
            };
            let outcome = prepared
                .verify_with_runner(&mut runner)
                .await
                .map_err(Reject::Verification)?;
            finish_verified_run(outcome, timestamp, cpu_time, runner.remaining)
        })
        .await
    }
}
