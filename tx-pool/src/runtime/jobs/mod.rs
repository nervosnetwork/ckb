//! Off-lock resolution and canonical script verification entrypoints over
//! [`crate::core::store::Store`] and [`crate::core::entry::Verified`].

use crate::{
    core::{
        entry::{
            Entry, Error, Resolved, Source, VerificationContext, Verified, status, verify_env,
        },
        store::Store,
    },
    error::Reject,
    runtime::verification::{
        VerifyRuntime, script_group_count, try_verify_bound_sync,
        verification_time_limit_for_groups, verify_bound_with_loader,
    },
};
use ckb_app_config::TxPoolConfig;
use ckb_script::ChunkCommand;
use ckb_snapshot::Snapshot;
use ckb_store::data_loader_wrapper::AsDataLoader;
use ckb_verification::cache::TxVerificationCache;
use std::{sync::Arc, time::Duration};
use tokio::sync::{RwLock, watch};

mod resolution;
pub(in crate::runtime) use resolution::PrefetchedResolution;
pub(crate) use resolution::resolve;

/// Synchronous local verification executed inside the caller's existing
/// compute or offloaded blocking frame, avoiding a second runtime offload and
/// redundant `snapshot_checked` read lock. Returns `None` if the outer cache
/// `RwLock` is write-locked or local verification is suspended/stopped.
pub(super) fn try_verify_local_sync(
    #[cfg(any(test, feature = "internal"))] store: &Store,
    snapshot: &Arc<Snapshot>,
    entry: &Entry,
    resolved: Arc<Resolved>,
    cache: &RwLock<TxVerificationCache>,
    local_commands: &watch::Receiver<ChunkCommand>,
) -> Option<Result<Verified, Error>> {
    #[cfg(any(test, feature = "internal"))]
    store.run_verify_observer(entry.transaction.hash_ref());
    let environment = Arc::new(verify_env(status(snapshot, &entry.proposal()), snapshot));
    let max_cycles = snapshot.consensus().max_block_cycles();
    let consensus = snapshot.cloned_consensus();
    let data_loader = snapshot.as_data_loader();
    let (identity, verifier) = VerificationContext::bind(
        resolved,
        Arc::clone(&consensus),
        data_loader.clone(),
        environment,
    );
    let result = try_verify_bound_sync(
        consensus,
        data_loader,
        &identity.resolved().transaction,
        verifier,
        cache,
        local_commands,
        max_cycles,
    )?;
    Some(match result {
        Ok((outcome, timestamp)) => {
            if let Some(proof) = outcome.executed_proof()
                && let Ok(guard) = cache.try_read()
            {
                guard.insert_concurrent(proof);
            }
            identity.seal(outcome.proof(), timestamp, Duration::ZERO)
        }
        Err(reject) => Err(reject.into()),
    })
}

/// Verify `resolved` against `snapshot` (or check `resolved.premises` to
/// capture the paired snapshot when `snapshot` is `None`).
pub(super) async fn verify(
    store: &Store,
    snapshot: Option<Arc<Snapshot>>,
    entry: &Entry,
    resolved: Arc<Resolved>,
    config: &TxPoolConfig,
    runtime: VerifyRuntime<'_>,
) -> Result<Verified, Error> {
    let snapshot = match snapshot {
        Some(snapshot) => snapshot,
        None => store.snapshot_checked(resolved.view, &resolved.premises)?,
    };
    let cache = runtime.cache;
    #[cfg(any(test, feature = "internal"))]
    let mut runtime = runtime;
    #[cfg(any(test, feature = "internal"))]
    if runtime.before_prepare.is_none() {
        runtime.before_prepare = store.verify_observer_task(entry.transaction.hash_ref());
    }
    let _ = store;
    let environment = Arc::new(verify_env(status(&snapshot, &entry.proposal()), &snapshot));
    let max_cycles = entry
        .source
        .declared_cycles()
        .unwrap_or_else(|| snapshot.consensus().max_block_cycles());
    let time_limit = verification_time_limit_for_groups(entry.source, config, || {
        script_group_count(&resolved.transaction)
    });
    let consensus = snapshot.cloned_consensus();
    let data_loader = snapshot.as_data_loader();
    let (identity, verifier) = VerificationContext::bind(
        resolved,
        Arc::clone(&consensus),
        data_loader.clone(),
        environment,
    );
    let rtx = Arc::clone(&identity.resolved().transaction);
    let (outcome, timestamp, spent_cpu) = match verify_bound_with_loader(
        consensus,
        data_loader,
        rtx,
        verifier,
        max_cycles,
        time_limit,
        runtime,
    )
    .await
    {
        Ok(result) => result,
        Err(Reject::ExcessiveVerifyTime) => {
            crate::metrics::record_verify_time_budget_exceeded(matches!(
                entry.source,
                Source::Proposal { .. }
            ));
            return Err(Reject::ExcessiveVerifyTime.into());
        }
        Err(reject) => return Err(reject.into()),
    };
    if let Some(declared) = entry.source.declared_cycles()
        && outcome.cycles() != declared
    {
        return Err(Reject::DeclaredWrongCycles(declared, outcome.cycles()).into());
    }
    if let Some(proof) = outcome.executed_proof() {
        match cache.try_read() {
            Ok(guard) => guard.insert_concurrent(proof),
            Err(_) => cache.read().await.insert_concurrent(proof),
        }
    }
    identity.seal(outcome.proof(), timestamp, spent_cpu)
}

#[cfg(test)]
#[path = "../../tests/authority/verification.rs"]
pub(crate) mod tests;
