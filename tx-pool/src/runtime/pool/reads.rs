//! Read-only RPC, relay, template, and fee-estimation query facade on `Pool`.

use super::{Error, Pool};
use crate::{
    policy::query::{self, DetailLookup},
    runtime::block_assembler::BoundedCandidateUncle,
    util::{block_offload, block_on_offload},
};
use ckb_async_runtime::Handle;
use ckb_error::AnyError;
use ckb_fee_estimator::FeeEstimator;
use ckb_types::{
    core::{
        Cycle, EstimateMode, TransactionView,
        tx_pool::{TransactionWithStatus, TxStatus},
    },
    packed::{Byte32, ProposalShortId},
};

impl Pool {
    pub(super) async fn read_permit(&self) -> Result<tokio::sync::SemaphorePermit<'_>, Error> {
        let permit = self
            .race_stop(self.reads.acquire())
            .await?
            .map_err(|_| Error::Closed)?;
        self.ensure_open()?;
        Ok(permit)
    }

    fn acquire_blocking<T, Fut: std::future::Future<Output = Result<T, Error>>>(
        &self,
        handle: &Handle,
        fast: Option<T>,
        slow: impl FnOnce() -> Fut,
    ) -> Result<T, Error> {
        if let Some(permit) = fast {
            self.ensure_open()?;
            Ok(permit)
        } else {
            block_on_offload(handle, slow())
        }
    }

    fn read_permit_blocking(
        &self,
        handle: &Handle,
    ) -> Result<tokio::sync::SemaphorePermit<'_>, Error> {
        self.acquire_blocking(handle, self.reads.try_acquire().ok(), || self.read_permit())
    }

    pub(super) async fn rank_rebuild_permit(
        &self,
    ) -> Result<tokio::sync::MutexGuard<'_, ()>, Error> {
        let guard = self.race_stop(self.rank_rebuild.lock()).await?;
        self.ensure_open()?;
        Ok(guard)
    }

    fn rank_rebuild_permit_blocking(
        &self,
        handle: &Handle,
    ) -> Result<tokio::sync::MutexGuard<'_, ()>, Error> {
        self.acquire_blocking(handle, self.rank_rebuild.try_lock().ok(), || {
            self.rank_rebuild_permit()
        })
    }

    /// Run a bounded read query inline when a read slot is immediately free,
    /// falling back to waiting on `self.reads` without duplicating sync/async paths.
    fn read_blocking<T, E: From<Error>>(
        &self,
        handle: &Handle,
        query: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let _permit = self.read_permit_blocking(handle)?;
        block_offload(query)
    }

    pub(crate) fn pool_info_sync(&self) -> Result<ckb_types::core::tx_pool::TxPoolInfo, Error> {
        self.ensure_open()?;
        query::summary(&self.store, &self.config)
    }

    pub(crate) fn pool_ids_blocking(
        &self,
        handle: &Handle,
    ) -> Result<ckb_types::core::tx_pool::TxPoolIds, Error> {
        self.read_blocking(handle, || Ok(query::ids(&self.store)))
    }

    pub(crate) fn input_snapshot_blocking(
        &self,
        handle: &Handle,
    ) -> Result<crate::policy::query::TxPoolInputSnapshot, Error> {
        self.read_blocking(handle, || self.input_snapshots.capture(&self.store))
    }

    pub(crate) fn entry_info_blocking(
        &self,
        handle: &Handle,
    ) -> Result<ckb_types::core::tx_pool::TxPoolEntryInfo, Error> {
        self.read_blocking(handle, || query::entry_info(&self.store, &self.config))
    }

    /// Cost-tiered `get_tx_detail`:
    fn try_detail_without_rebuild(
        &self,
        hash: &Byte32,
        limit: usize,
    ) -> Result<Option<ckb_types::core::tx_pool::PoolTxDetailInfo>, Error> {
        match self.store.try_detail_inline(hash, limit)? {
            DetailLookup::Ready(info) => Ok(Some(info)),
            DetailLookup::NeedsRebuild => Ok(None),
            DetailLookup::NeedsContendedRead => {
                block_offload(|| self.store.detail_without_rebuild_sync(hash, limit))
            }
        }
    }

    /// 1. Fast path (unknown/unaccepted hashes, hot rank cache, certified `Proposed`)
    ///    completes without touching `rank_rebuild` or `self.reads`.
    /// 2. Cold ranking rebuild acquires the single-flight `rank_rebuild` lock,
    ///    re-checks the cache (sharing any just-installed ranking), and only if
    ///    still cold acquires a heavy-read permit (`self.reads`) before capturing
    ///    the full accepted pool and running `RankedPriorities::rebuild`.
    pub(crate) fn detail_blocking(
        &self,
        handle: &Handle,
        hash: &Byte32,
    ) -> Result<ckb_types::core::tx_pool::PoolTxDetailInfo, Error> {
        self.ensure_open()?;
        let limit = self.config.max_ancestors_count;
        if let Some(info) = self.try_detail_without_rebuild(hash, limit)? {
            return Ok(info);
        }
        let _rebuild = self.rank_rebuild_permit_blocking(handle)?;
        if let Some(info) = self.try_detail_without_rebuild(hash, limit)? {
            return Ok(info);
        }
        self.read_blocking(handle, || self.store.rebuild_detail_permitted(hash, limit))
    }

    pub(crate) fn live_cell(
        &self,
        point: &ckb_types::packed::OutPoint,
        with_data: bool,
    ) -> Result<ckb_types::core::cell::CellStatus, AnyError> {
        self.ensure_open()?;
        Ok(block_offload(|| {
            query::live_cell(&self.store, point, with_data)
        }))
    }

    pub(crate) fn fresh_proposals(
        &self,
        ids: Vec<ProposalShortId>,
    ) -> Result<Vec<ProposalShortId>, Error> {
        self.ensure_open()?;
        Ok(self.store.filter_fresh_proposals(ids))
    }

    pub(crate) fn compact_transactions(
        &self,
        ids: &[ProposalShortId],
    ) -> Result<std::collections::HashMap<ProposalShortId, TransactionView>, Error> {
        self.ensure_open()?;
        Ok(block_offload(|| {
            query::compact_transactions(&self.store, ids)
        }))
    }

    pub(crate) fn accepted_with_cycles(
        &self,
        ids: &[Byte32],
    ) -> Result<query::AcceptedTransactionsWithCycles, Error> {
        self.ensure_open()?;
        Ok(query::accepted_with_cycles(&self.store, ids))
    }

    pub(crate) async fn block_template(
        &self,
        deadline: tokio::time::Instant,
    ) -> Result<ckb_jsonrpc_types::BlockTemplate, Error> {
        self.template
            .as_ref()
            .ok_or(Error::Full("block assembler disabled".into()))?
            .read(deadline)
            .await
    }

    pub(crate) fn uncle(&self, uncle: BoundedCandidateUncle) {
        if let Some(template) = &self.template {
            template.uncle(uncle);
        }
    }

    fn recent_reject(&self, hash: &Byte32) -> Result<Option<String>, AnyError> {
        if let Some(reject) = self.store.outbox.pending_reject(hash) {
            return Ok(Some(reject));
        }
        self.recent
            .as_ref()
            .map(|recent| recent.get(hash))
            .transpose()
            .map(Option::flatten)
    }

    pub(crate) fn transaction_status(
        &self,
        hash: &Byte32,
    ) -> Result<(TxStatus, Option<Cycle>), AnyError> {
        self.ensure_open()?;
        if let Some(result) = query::transaction_status(&self.store, hash) {
            return Ok(result);
        }
        Ok(self
            .recent_reject(hash)?
            .map_or((TxStatus::Unknown, None), |reason| {
                (TxStatus::Rejected(reason), None)
            }))
    }

    pub(crate) fn transaction_sync(
        &self,
        hash: &Byte32,
    ) -> Result<TransactionWithStatus, AnyError> {
        self.ensure_open()?;
        if let Some(result) = query::transaction(&self.store, hash, &self.config)? {
            return Ok(result);
        }
        Ok(self.recent_reject(hash)?.map_or_else(
            TransactionWithStatus::with_unknown,
            TransactionWithStatus::with_rejected,
        ))
    }

    pub(crate) fn recent_count(&self) -> Result<Option<u64>, Error> {
        self.ensure_open()?;
        Ok(self
            .recent
            .as_ref()
            .map(|recent| recent.get_estimate_total_keys_num()))
    }

    pub(crate) fn estimate_fee_blocking(
        &self,
        handle: &Handle,
        mode: EstimateMode,
        fallback: bool,
    ) -> Result<ckb_types::core::FeeRate, AnyError> {
        self.read_blocking(handle, || {
            match self
                .estimator
                .estimate_fee_rate_with_samples(mode, || query::fee_samples(&self.store))
            {
                Ok(rate) => Ok(rate),
                Err(error) if !fallback => Err(error.into()),
                Err(_) => {
                    let target = FeeEstimator::target_blocks_for_estimate_mode(mode);
                    Ok(query::estimate_fee(&self.store, &self.config, target)?)
                }
            }
        })
    }
}
