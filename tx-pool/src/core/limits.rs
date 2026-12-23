//! Static capacity bounds, account identities, and concurrency sizing derived
//! once from configuration and canonical consensus.

use super::entry::{
    ACCEPTED_ENTRY_INDEX_BASE_CHARGE, Amount, ENTRY_BYTES, Entry, Error, FullReason,
    INDEX_SLOT_BYTES, PIPELINE_ITEM_BASE_BYTES,
};
use crate::constants::ResidencyLimits;
use ckb_app_config::TxPoolConfig;
use ckb_chain_spec::consensus::Consensus;
use ckb_network::PeerIndex;

/// Active off-lock jobs reserve one quarter of the raw pipeline budget before
/// queued residency.
const ACTIVE_PIPELINE_DIVISOR: usize = 4;
/// Minimum serialized bytes per dependency edge when capping per-job edges from
/// consensus `max_block_bytes`.
const MIN_EDGE_SERIALIZED_BYTES: usize = 32;
/// Remote traffic may occupy up to 7/8 of pipeline residency, leaving 1/8 for
/// trusted local/recovery/proposal work; each single peer gets 1/8 of remote.
const REMOTE_SHARE: (usize, usize) = (7, 8);
const PEER_SHARE_OF_REMOTE: (usize, usize) = (1, 8);
/// At most one quarter of remote active job slots may belong to a single peer.
const PEER_ACTIVE_DIVISOR: usize = 4;
/// Optional replacement history uses at most 1/16 of pipeline capacity, capped
/// to bounded item and byte ceilings.
const HISTORY_PIPELINE_DIVISOR: usize = 16;
const HISTORY_MAX_ITEMS: usize = 10_000;
const HISTORY_MAX_BYTES: usize = 50_000_000;

/// A bounded observation made while preparing a rejection.
#[derive(Clone, Copy)]
pub(crate) struct AccountSnapshot {
    pub(in crate::core) account: &'static str,
    pub(in crate::core) usage: Amount,
    pub(in crate::core) limit: Amount,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::core) enum Account {
    Accepted,
    Pipeline,
    Remote,
    Peer(PeerIndex),
    History,
}

impl Account {
    pub(in crate::core) fn full_reason(self) -> FullReason {
        match self {
            Self::Accepted => FullReason::Accepted,
            Self::Pipeline => FullReason::Pipeline,
            Self::Remote => FullReason::Other("remote pipeline"),
            Self::Peer(_) => FullReason::Other("peer pipeline"),
            Self::History => FullReason::History,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct MaterializationLimits {
    pub(crate) bytes: usize,
    pub(crate) edges: usize,
}

/// Shared concurrency derivation for both active-job memory budgets
/// (`Limits`) and runtime compute permits (`Pool`).
///
/// - Shared/background compute permits: `bg_compute = max(1, min(W + 1, N))`.
/// - Remote active-job memory slots: `remote_active_jobs = W + 1`.
/// - Trusted local headroom compute permits: when `W > 0`, up to 2 extra local
///   compute permits when the multi-thread runtime still keeps at least 3
///   workers reserved for control/RPC I/O, chain/template/publisher, and
///   OS/network scheduling headroom so CPU-bound VM threads do not preempt the
///   HTTP reactor (`N.saturating_sub(bg_compute + 3).min(2)`). When `W == 0`,
///   no extra local compute permit is needed (`bg_compute == 1` already serves
///   local RPC).
/// - Active-job memory slots: retains the baseline `W + 2` slots (`W` verify +
///   `1` resolve + `1` trusted local/settlement slot), and reserves the second
///   extra slot (`W + 3`) only when the runtime actually grants the second
///   trusted local compute permit (`local_headroom == 2`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ConcurrencyPlan {
    pub(crate) bg_compute: usize,
    pub(crate) local_headroom: usize,
    pub(crate) total_compute: usize,
    pub(in crate::core) remote_active_jobs: usize,
    pub(crate) active_jobs: usize,
}

impl ConcurrencyPlan {
    pub(crate) fn derive(workers: usize, runtime_workers: Option<usize>) -> Result<Self, Error> {
        let remote_active_jobs = workers
            .checked_add(1)
            .ok_or_else(|| Self::worker_limit_error(workers))?;
        let (bg_compute, local_headroom) = match runtime_workers {
            Some(runtime_workers) => {
                let runtime_workers = runtime_workers.max(1);
                let bg = remote_active_jobs.min(runtime_workers).max(1);
                let headroom = if workers == 0 {
                    0
                } else {
                    runtime_workers.saturating_sub(bg.saturating_add(3)).min(2)
                };
                (bg, headroom)
            }
            None => (remote_active_jobs, 0),
        };
        let extra_active = usize::from(local_headroom == 2);
        let active_jobs = workers
            .checked_add(2)
            .and_then(|slots| slots.checked_add(extra_active))
            .filter(|slots| *slots <= tokio::sync::Semaphore::MAX_PERMITS)
            .ok_or_else(|| Self::worker_limit_error(workers))?;
        let total_compute = bg_compute
            .checked_add(local_headroom)
            .filter(|permits| *permits <= active_jobs)
            .ok_or_else(|| Self::worker_limit_error(workers))?;
        Ok(Self {
            bg_compute,
            local_headroom,
            total_compute,
            remote_active_jobs,
            active_jobs,
        })
    }

    fn worker_limit_error(workers: usize) -> Error {
        let reason = "max_tx_verify_workers exceeds the supported worker count";
        ckb_logger::error!(
            "{reason}: {workers}; maximum is {}",
            tokio::sync::Semaphore::MAX_PERMITS.saturating_sub(3),
        );
        Error::Full(reason.into())
    }
}

/// Limits are derived once from existing configuration and canonical consensus.
#[derive(Clone, Debug)]
pub(crate) struct Limits {
    pub(crate) accepted: Amount,
    pub(crate) pipeline: Amount,
    pub(in crate::core) remote: Amount,
    pub(in crate::core) peer: Amount,
    pub(crate) history: Amount,
    pub(crate) concurrency: ConcurrencyPlan,
    pub(in crate::core) peer_active_jobs: usize,
    pub(crate) per_job: MaterializationLimits,
    pub(crate) workers: usize,
    pub(in crate::core) max_block_bytes: usize,
    pub(in crate::core) max_owners: usize,
}

impl Limits {
    pub(in crate::core) fn with_runtime_workers(
        config: &TxPoolConfig,
        consensus: &Consensus,
        runtime_workers: Option<usize>,
    ) -> Result<Self, Error> {
        let residency = ResidencyLimits::from_pool_size(config.max_tx_pool_size)
            .ok_or_else(|| Error::Full("transaction-pool residency bound overflow".into()))?;
        Self::with_residency_for_runtime(config, consensus, residency, runtime_workers)
    }

    pub(crate) fn with_residency_for_runtime(
        config: &TxPoolConfig,
        consensus: &Consensus,
        residency: ResidencyLimits,
        runtime_workers: Option<usize>,
    ) -> Result<Self, Error> {
        let bad = || Error::Full("transaction-pool resource bound arithmetic overflow".into());
        let workers = config.max_tx_verify_workers;
        let concurrency = ConcurrencyPlan::derive(workers, runtime_workers)?;
        let active_items = concurrency.active_jobs;
        let remote_items = concurrency.remote_active_jobs;
        let pipeline_bytes = residency.pipeline;
        let max_block_bytes = usize::try_from(consensus.max_block_bytes()).map_err(|_| bad())?;
        let raw_edges = pipeline_bytes / INDEX_SLOT_BYTES;
        // Keep one job for each VM worker, one resolver and baseline trusted
        // headroom (adding a second extra slot only when runtime concurrency
        // grants a second trusted local compute permit). Extra active envelopes
        // come from queued residency, not a smaller per-job cap.
        let (job_bytes, job_edges) = (|| {
            let job_bytes = (pipeline_bytes / ACTIVE_PIPELINE_DIVISOR).checked_div(remote_items)?;
            let max_edges = max_block_bytes
                .checked_div(MIN_EDGE_SERIALIZED_BYTES)?
                .checked_add(1)?;
            let job_edges = (raw_edges / ACTIVE_PIPELINE_DIVISOR)
                .checked_div(remote_items)?
                .min(max_edges);
            Some((job_bytes, job_edges))
        })()
        .ok_or_else(bad)?;
        if job_bytes <= ENTRY_BYTES || job_edges == 0 {
            return Err(Error::Full("per-job memory is too small; reduce max_tx_verify_workers or increase max_tx_pool_size".into()));
        }
        if config.max_ancestors_count == 0 {
            return Err(Error::Full("max_ancestors_count must be positive".into()));
        }
        if config.max_tx_verify_time().is_zero() {
            return Err(Error::Full(
                "internal network verification time cap must be positive (test override)".into(),
            ));
        }
        let accepted = Amount {
            items: residency.accepted / ACCEPTED_ENTRY_INDEX_BASE_CHARGE,
            bytes: residency.accepted,
            edges: usize::MAX,
            serialized: config.max_tx_pool_size,
            cycles: u64::MAX,
        };
        let (pipeline, remote, peer, max_owners) = (|| {
            let active_bytes = job_bytes.checked_mul(active_items)?;
            let active_edges = job_edges.checked_mul(active_items)?;
            let pipeline = Amount {
                items: pipeline_bytes / PIPELINE_ITEM_BASE_BYTES,
                bytes: pipeline_bytes.checked_sub(active_bytes)?,
                edges: raw_edges.checked_sub(active_edges)?,
                ..Amount::default()
            };
            let remote = pipeline.retention_share(REMOTE_SHARE.0, REMOTE_SHARE.1)?;
            let peer = remote.retention_share(PEER_SHARE_OF_REMOTE.0, PEER_SHARE_OF_REMOTE.1)?;
            let max_owners = accepted.items.checked_add(pipeline.items)?;
            Some((pipeline, remote, peer, max_owners))
        })()
        .ok_or_else(bad)?;
        let peer_items = remote_items.div_ceil(PEER_ACTIVE_DIVISOR);
        let history = Amount {
            items: (pipeline.items / HISTORY_PIPELINE_DIVISOR).clamp(1, HISTORY_MAX_ITEMS),
            bytes: (pipeline.bytes / HISTORY_PIPELINE_DIVISOR).clamp(1, HISTORY_MAX_BYTES),
            edges: (pipeline.edges / HISTORY_PIPELINE_DIVISOR).max(1),
            ..Amount::default()
        };
        Ok(Self {
            accepted,
            pipeline,
            remote,
            peer,
            history,
            concurrency,
            peer_active_jobs: peer_items,
            per_job: MaterializationLimits {
                bytes: job_bytes,
                edges: job_edges,
            },
            workers,
            max_block_bytes,
            max_owners,
        })
    }

    pub(in crate::core) fn for_account(&self, account: Account) -> Amount {
        match account {
            Account::Accepted => self.accepted,
            Account::Pipeline => self.pipeline,
            Account::Remote => self.remote,
            Account::Peer(_) => self.peer,
            Account::History => self.history,
        }
    }

    /// Check that an owner's retained charge fits within the per-job active
    /// materialization envelope.
    pub(crate) fn fits_per_job(&self, entry: &Entry) -> Result<(), Error> {
        self.amount_fits_per_job(entry.charge())
    }

    pub(crate) fn amount_fits_per_job(&self, amount: Amount) -> Result<(), Error> {
        if amount.bytes > self.per_job.bytes || amount.edges > self.per_job.edges {
            return Err(Error::Full(
                "transaction exceeds the active materialization envelope".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "../tests/authority/budget.rs"]
pub(in crate::core) mod tests;
#[cfg(test)]
pub(crate) use tests::OwnerUsage;
