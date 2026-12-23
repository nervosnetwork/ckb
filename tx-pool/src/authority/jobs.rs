//! Queue selection gives one worker its exact owner and active reservation
//! through admission/discard. Selection does not rewrite the immutable owner.
use super::{
    budget::ActivePermit,
    model::{
        Entry, Error, OutPointKey, Premises, Resolved, Source, Status, VerifiedScripts, status,
    },
    store::Store,
};
use crate::{
    error::Reject,
    verification::{
        VerifyRuntime, script_group_count, try_verify_rtx_sync, verify_rtx_with_compute,
    },
};
use ckb_app_config::TxPoolConfig;
use ckb_script::ChunkCommand;
use ckb_snapshot::Snapshot;
use ckb_verification::{TxVerifyEnv, cache::TxVerificationCache};
use std::{collections::BTreeSet, sync::Arc, time::Duration};
use tokio::sync::{RwLock, watch};

mod resolution;
pub(super) use resolution::{PrefetchedResolution, resolve};

pub(super) struct Job {
    pub(super) store: Arc<Store>,
    pub(super) entry: Arc<Entry>,
    pub(super) view: u64,
    _memory: ActivePermit,
    handled: bool,
}
impl Job {
    /// Store constructs this only from an item removed by its queue. The
    /// active reservation and non-Clone Job carry that selection to completion.
    pub(super) fn new(
        store: Arc<Store>,
        entry: Arc<Entry>,
        view: u64,
        memory: ActivePermit,
    ) -> Self {
        Self {
            store,
            entry,
            view,
            _memory: memory,
            handled: false,
        }
    }

    /// The worker acknowledges successful settlement before leaving its frame.
    /// The active reservation remains held until Job and its results drop.
    pub(super) fn mark_handled(&mut self) {
        self.handled = true;
    }

    pub(super) fn current(&self) -> bool {
        self.store.is_current(&self.entry)
    }
}
impl Drop for Job {
    fn drop(&mut self) {
        // Selection removed the queue item. Abandoning its still-current owner
        // would strand that work; a successor already owns its own scheduling.
        if !self.handled && self.current() {
            self.store.fault();
        }
    }
}

pub(super) enum Resolution {
    Ready(Arc<Resolved>),
    Waiting(BTreeSet<OutPointKey>, Premises),
    Rejected(Reject, Premises),
}

/// Only canonical contextual/VM verification (or internal test fixtures)
/// constructs a successful result.
#[derive(Clone)]
pub(super) struct Verified {
    resolved: Arc<Resolved>,
    scripts: VerifiedScripts,
    timestamp: u64,
    spent_cpu: Duration,
    // Trusted internal fixtures supply optional status override and serialized
    // size before policy planning; live verification derives both from the chain.
    #[cfg(any(test, feature = "internal"))]
    fixture: Option<(Option<Status>, usize)>,
}
impl Verified {
    fn from_vm(
        resolved: Arc<Resolved>,
        proof: ckb_verification::cache::ScriptVerificationProof,
        timestamp: u64,
        spent_cpu: Duration,
    ) -> Self {
        Self {
            resolved,
            scripts: VerifiedScripts::Vm(proof),
            timestamp,
            spent_cpu,
            #[cfg(any(test, feature = "internal"))]
            fixture: None,
        }
    }

    #[cfg(any(test, feature = "internal"))]
    pub(super) fn from_fixture(
        resolved: Arc<Resolved>,
        cycles: u64,
        timestamp: u64,
        forced_status: Option<Status>,
        size: usize,
    ) -> Self {
        Self {
            resolved,
            scripts: VerifiedScripts::Fixture(cycles),
            timestamp,
            spent_cpu: Duration::ZERO,
            fixture: Some((forced_status, size)),
        }
    }

    #[cfg(test)]
    pub(super) fn with_spent_cpu(mut self, spent_cpu: Duration) -> Self {
        self.spent_cpu = spent_cpu;
        self
    }

    pub(super) fn resolved(&self) -> &Arc<Resolved> {
        &self.resolved
    }

    pub(super) fn cycles(&self) -> u64 {
        self.scripts.cycles()
    }

    pub(super) fn scripts(&self) -> VerifiedScripts {
        self.scripts
    }

    pub(super) fn spent_cpu(&self) -> Duration {
        self.spent_cpu
    }

    #[cfg(any(test, feature = "internal"))]
    pub(super) fn forced_status(&self) -> Option<Status> {
        self.fixture.and_then(|(status, _)| status)
    }

    pub(super) fn serialized_size(&self) -> usize {
        #[cfg(any(test, feature = "internal"))]
        if let Some((_, size)) = self.fixture {
            return size;
        }
        self.resolved
            .transaction
            .transaction
            .data()
            .serialized_size_in_block()
    }

    pub(super) fn timestamp(&self) -> u64 {
        self.timestamp
    }
}

pub(super) fn environment(status: Status, snapshot: &Snapshot) -> TxVerifyEnv {
    let tip = snapshot.tip_header();
    let closest = snapshot.consensus().tx_proposal_window().closest();
    // The oldest proposal in Gap can enter Proposed at the next tip.
    // A proposal cannot predate block one, even in a long custom window.
    let age = match status {
        Status::Pending => return TxVerifyEnv::new_submit(tip),
        Status::Gap => closest
            .saturating_sub(2)
            .min(tip.number().saturating_sub(1)),
        Status::Proposed => closest.saturating_sub(1),
    };
    TxVerifyEnv::new_proposed(tip, age)
}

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
    let environment = Arc::new(environment(status(snapshot, &entry.proposal()), snapshot));
    let max_cycles = snapshot.consensus().max_block_cycles();
    let result = try_verify_rtx_sync(
        snapshot,
        &resolved.transaction,
        environment,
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
            Ok(Verified::from_vm(
                resolved,
                outcome.proof(),
                timestamp,
                Duration::ZERO,
            ))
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
    let environment = Arc::new(environment(status(&snapshot, &entry.proposal()), &snapshot));
    let max_cycles = entry
        .source
        .declared_cycles()
        .unwrap_or_else(|| snapshot.consensus().max_block_cycles());
    let time_limit = entry
        .source
        .verification_time_limit_for_groups(config, || script_group_count(&resolved.transaction));
    let (outcome, timestamp, spent_cpu) = match verify_rtx_with_compute(
        snapshot,
        Arc::clone(&resolved.transaction),
        environment,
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
    Ok(Verified::from_vm(
        resolved,
        outcome.proof(),
        timestamp,
        spent_cpu,
    ))
}

#[cfg(test)]
#[path = "../tests/authority/verification.rs"]
pub(super) mod tests;
