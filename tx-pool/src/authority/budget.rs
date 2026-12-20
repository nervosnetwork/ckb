//! Checked owner charges, inline authority-state accounting and active-job limits.
//!
//! Owner usage lives directly inside `AuthorityState` so every quota check and
//! live update settles atomically under the same write guard with zero two-phase
//! reservation locking. Active off-lock work retains its fixed envelope through
//! `ActivePermit`.

mod active;
mod charges;
mod usage;

pub(super) use active::{ActiveBudget, ActivePermit};
#[cfg(test)]
pub(super) use charges::owner_amount;
pub(super) use charges::{
    compute_accepted_base_amount, compute_owner_amount, compute_resolved_amount,
    compute_unresolved_amount, finish_accepted_amount, owner_accounts,
};
pub(super) use usage::AccountUsage;
#[cfg(test)]
pub(super) use usage::OwnerUsage;

use super::{
    model::{Entry, Error, FullReason},
    residency::ACCEPTED_ENTRY_INDEX_BASE_CHARGE,
};
use crate::constants::ResidencyLimits;
use ckb_app_config::TxPoolConfig;
use ckb_chain_spec::consensus::Consensus;
use ckb_network::PeerIndex;
use std::sync::Arc;

/// Conservative per-index-slot footprint used to size edge budgets and
/// per-owner preaccepted/parent-link charges.
const INDEX_SLOT_BYTES: usize = 160;
const PIPELINE_ITEM_BASE_BYTES: usize = 768;
const ENTRY_BYTES: usize = PIPELINE_ITEM_BASE_BYTES + INDEX_SLOT_BYTES * 5;
const EDGE_BYTES: usize = INDEX_SLOT_BYTES * 7;
const PARENT_EDGE_BYTES: usize = INDEX_SLOT_BYTES;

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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Amount {
    pub(super) items: usize,
    pub(super) bytes: usize,
    pub(super) edges: usize,
    pub(super) serialized: usize,
    pub(super) cycles: u64,
}

/// A bounded observation made while preparing a rejection.
#[derive(Clone, Copy)]
pub(super) struct AccountSnapshot {
    pub(super) account: &'static str,
    pub(super) usage: Amount,
    pub(super) limit: Amount,
}

impl Amount {
    pub(super) fn checked_add(self, rhs: Self) -> Option<Self> {
        Some(Self {
            items: self.items.checked_add(rhs.items)?,
            bytes: self.bytes.checked_add(rhs.bytes)?,
            edges: self.edges.checked_add(rhs.edges)?,
            serialized: self.serialized.checked_add(rhs.serialized)?,
            cycles: self.cycles.checked_add(rhs.cycles)?,
        })
    }

    pub(super) fn checked_sub(self, rhs: Self) -> Option<Self> {
        Some(Self {
            items: self.items.checked_sub(rhs.items)?,
            bytes: self.bytes.checked_sub(rhs.bytes)?,
            edges: self.edges.checked_sub(rhs.edges)?,
            serialized: self.serialized.checked_sub(rhs.serialized)?,
            cycles: self.cycles.checked_sub(rhs.cycles)?,
        })
    }

    pub(super) fn positive_difference(self, rhs: Self) -> Self {
        Self {
            items: self.items.saturating_sub(rhs.items),
            bytes: self.bytes.saturating_sub(rhs.bytes),
            edges: self.edges.saturating_sub(rhs.edges),
            serialized: self.serialized.saturating_sub(rhs.serialized),
            cycles: self.cycles.saturating_sub(rhs.cycles),
        }
    }

    pub(super) fn fits(self, limit: Self) -> bool {
        self.items <= limit.items
            && self.bytes <= limit.bytes
            && self.edges <= limit.edges
            && self.serialized <= limit.serialized
            && self.cycles <= limit.cycles
    }

    fn retention_share(self, numerator: usize, denominator: usize) -> Option<Self> {
        // Subquotas partition retained resources; serialized bytes and cycles
        // keep the whole-pool ceilings rather than becoming peer admission policy.
        Some(Self {
            items: self
                .items
                .checked_mul(numerator)?
                .checked_div(denominator)?,
            bytes: self
                .bytes
                .checked_mul(numerator)?
                .checked_div(denominator)?,
            edges: self
                .edges
                .checked_mul(numerator)?
                .checked_div(denominator)?,
            serialized: self.serialized,
            cycles: self.cycles,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Account {
    Accepted,
    Pipeline,
    Remote,
    Peer(PeerIndex),
    History,
}

impl Account {
    fn full_reason(self) -> FullReason {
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
pub(super) struct MaterializationLimits {
    pub(super) bytes: usize,
    pub(super) edges: usize,
}

/// Shared concurrency derivation for both active-job memory budgets
/// (`Limits`) and runtime compute permits (`service::Pool`).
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
pub(super) struct ConcurrencyPlan {
    pub(super) bg_compute: usize,
    pub(super) local_headroom: usize,
    pub(super) total_compute: usize,
    pub(super) remote_active_jobs: usize,
    pub(super) active_jobs: usize,
}

impl ConcurrencyPlan {
    pub(super) fn derive(workers: usize, runtime_workers: Option<usize>) -> Result<Self, Error> {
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
pub(super) struct Limits {
    pub(super) accepted: Amount,
    pub(super) pipeline: Amount,
    pub(super) remote: Amount,
    pub(super) peer: Amount,
    pub(super) history: Amount,
    pub(super) concurrency: ConcurrencyPlan,
    peer_active_jobs: usize,
    pub(super) per_job: MaterializationLimits,
    pub(super) workers: usize,
    pub(super) max_block_bytes: usize,
    pub(super) max_owners: usize,
}

impl Limits {
    #[cfg(test)]
    pub(super) fn new(config: &TxPoolConfig, consensus: &Consensus) -> Result<Self, Error> {
        Self::with_runtime_workers(config, consensus, None)
    }

    pub(super) fn with_runtime_workers(
        config: &TxPoolConfig,
        consensus: &Consensus,
        runtime_workers: Option<usize>,
    ) -> Result<Self, Error> {
        let residency = ResidencyLimits::from_pool_size(config.max_tx_pool_size)
            .ok_or_else(|| Error::Full("transaction-pool residency bound overflow".into()))?;
        Self::with_residency_for_runtime(config, consensus, residency, runtime_workers)
    }

    #[cfg(test)]
    pub(super) fn with_residency(
        config: &TxPoolConfig,
        consensus: &Consensus,
        residency: ResidencyLimits,
    ) -> Result<Self, Error> {
        Self::with_residency_for_runtime(config, consensus, residency, None)
    }

    pub(super) fn with_residency_for_runtime(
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
        let job_bytes = (pipeline_bytes / ACTIVE_PIPELINE_DIVISOR)
            .checked_div(remote_items)
            .ok_or_else(bad)?;
        let job_edges = (raw_edges / ACTIVE_PIPELINE_DIVISOR)
            .checked_div(remote_items)
            .ok_or_else(bad)?
            .min(
                max_block_bytes
                    .checked_div(MIN_EDGE_SERIALIZED_BYTES)
                    .and_then(|n| n.checked_add(1))
                    .ok_or_else(bad)?,
            );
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
        let active = MaterializationLimits {
            bytes: job_bytes.checked_mul(active_items).ok_or_else(bad)?,
            edges: job_edges.checked_mul(active_items).ok_or_else(bad)?,
        };
        let pipeline = Amount {
            items: pipeline_bytes / PIPELINE_ITEM_BASE_BYTES,
            bytes: pipeline_bytes.checked_sub(active.bytes).ok_or_else(bad)?,
            edges: raw_edges.checked_sub(active.edges).ok_or_else(bad)?,
            ..Amount::default()
        };
        let remote = pipeline
            .retention_share(REMOTE_SHARE.0, REMOTE_SHARE.1)
            .ok_or_else(bad)?;
        let peer = remote
            .retention_share(PEER_SHARE_OF_REMOTE.0, PEER_SHARE_OF_REMOTE.1)
            .ok_or_else(bad)?;
        let peer_items = remote_items.div_ceil(PEER_ACTIVE_DIVISOR);
        let history = Amount {
            items: (pipeline.items / HISTORY_PIPELINE_DIVISOR).clamp(1, HISTORY_MAX_ITEMS),
            bytes: (pipeline.bytes / HISTORY_PIPELINE_DIVISOR).clamp(1, HISTORY_MAX_BYTES),
            edges: (pipeline.edges / HISTORY_PIPELINE_DIVISOR).max(1),
            ..Amount::default()
        };
        let accepted = Amount {
            items: residency.accepted / ACCEPTED_ENTRY_INDEX_BASE_CHARGE,
            bytes: residency.accepted,
            edges: usize::MAX,
            serialized: config.max_tx_pool_size,
            cycles: u64::MAX,
        };
        let max_owners = accepted.items.checked_add(pipeline.items).ok_or_else(bad)?;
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

    pub(super) fn for_account(&self, account: Account) -> Amount {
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
    pub(super) fn fits_per_job(&self, entry: &Entry) -> Result<(), Error> {
        self.amount_fits_per_job(entry.charge())
    }

    pub(super) fn amount_fits_per_job(&self, amount: Amount) -> Result<(), Error> {
        if amount.bytes > self.per_job.bytes || amount.edges > self.per_job.edges {
            return Err(Error::Full(
                "transaction exceeds the active materialization envelope".into(),
            ));
        }
        Ok(())
    }

    /// Select a bounded recovery population in the caller's dependency order.
    pub(super) fn retain_fitting(&self, entries: &mut Vec<Arc<Entry>>) -> Result<(), Error> {
        let mut usage = AccountUsage::default();
        let mut failure = None;
        entries.retain(|entry| {
            if failure.is_some() {
                return false;
            }
            let accounts = owner_accounts(entry);
            for (account, charge) in accounts.iter().flatten() {
                let Some(projected) = usage.get(*account).checked_add(*charge) else {
                    failure = Some(Error::Full("recovery accounting arithmetic".into()));
                    return false;
                };
                if !projected.fits(self.for_account(*account)) {
                    return false;
                }
            }
            for (account, charge) in accounts.into_iter().flatten() {
                if usage.add_account(account, charge).is_err() {
                    failure = Some(Error::Full("recovery accounting arithmetic".into()));
                    return false;
                }
            }
            true
        });
        failure.map_or(Ok(()), Err)
    }
}
