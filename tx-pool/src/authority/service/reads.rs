//! Read-only RPC, relay, template, and fee-estimation query facade on `Pool`.

#[cfg(feature = "internal")]
use super::super::{
    packing::{Selection, TemplatePackingLimits},
    store::Captured,
};
use super::{Error, Pool, query};
use crate::{block_assembler::BoundedCandidateUncle, util::block_offload};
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
#[cfg(test)]
use std::sync::Arc;

impl Pool {
    async fn read_permit(&self) -> Result<tokio::sync::SemaphorePermit<'_>, Error> {
        let permit = tokio::select! {
            permit = self.reads.acquire() => permit.map_err(|_| Error::Closed)?,
            _ = self.stopped.cancelled() => return Err(Error::Closed)
        };
        self.open()?;
        Ok(permit)
    }

    #[cfg(any(test, feature = "internal"))]
    async fn read<T>(&self, query: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
        let _permit = self.read_permit().await?;
        block_offload(query)
    }

    fn read_permit_blocking(
        &self,
        handle: &Handle,
    ) -> Result<tokio::sync::SemaphorePermit<'_>, Error> {
        match self.reads.try_acquire() {
            Ok(permit) => {
                self.open()?;
                Ok(permit)
            }
            Err(_) => block_offload(|| handle.block_on(self.read_permit())),
        }
    }

    async fn rank_rebuild_permit(&self) -> Result<tokio::sync::MutexGuard<'_, ()>, Error> {
        let guard = tokio::select! {
            guard = self.rank_rebuild.lock() => guard,
            _ = self.stopped.cancelled() => return Err(Error::Closed)
        };
        self.open()?;
        Ok(guard)
    }

    fn rank_rebuild_permit_blocking(
        &self,
        handle: &Handle,
    ) -> Result<tokio::sync::MutexGuard<'_, ()>, Error> {
        match self.rank_rebuild.try_lock() {
            Ok(guard) => {
                self.open()?;
                Ok(guard)
            }
            Err(_) => block_offload(|| handle.block_on(self.rank_rebuild_permit())),
        }
    }

    /// Run a bounded read query inline when a read slot is immediately free,
    /// falling back to waiting on `self.reads` without duplicating sync/async paths.
    fn read_blocking<T>(
        &self,
        handle: &Handle,
        query: impl FnOnce() -> Result<T, Error>,
    ) -> Result<T, Error> {
        let _permit = self.read_permit_blocking(handle)?;
        block_offload(query)
    }

    pub(crate) fn pool_info_sync(&self) -> Result<ckb_types::core::tx_pool::TxPoolInfo, Error> {
        self.open()?;
        query::summary(&self.store, &self.config)
    }

    #[cfg(test)]
    pub(crate) async fn pool_info(&self) -> Result<ckb_types::core::tx_pool::TxPoolInfo, Error> {
        self.read(|| query::summary(&self.store, &self.config))
            .await
    }

    pub(crate) fn pool_ids_blocking(
        &self,
        handle: &Handle,
    ) -> Result<ckb_types::core::tx_pool::TxPoolIds, Error> {
        self.read_blocking(handle, || Ok(query::ids(&self.store)))
    }

    #[cfg(test)]
    pub(crate) async fn pool_ids(&self) -> Result<ckb_types::core::tx_pool::TxPoolIds, Error> {
        self.read(|| Ok(query::ids(&self.store))).await
    }

    pub(crate) fn input_snapshot_blocking(
        &self,
        handle: &Handle,
    ) -> Result<crate::TxPoolInputSnapshot, Error> {
        self.read_blocking(handle, || self.input_snapshots.capture(&self.store))
    }

    pub(crate) fn entry_info_blocking(
        &self,
        handle: &Handle,
    ) -> Result<ckb_types::core::tx_pool::TxPoolEntryInfo, Error> {
        self.read_blocking(handle, || query::entry_info(&self.store, &self.config))
    }

    /// Cost-tiered `get_tx_detail`:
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
        self.open()?;
        let limit = self.config.max_ancestors_count;
        if let Some(info) = self.store.try_detail_without_rebuild(hash, limit)? {
            return Ok(info);
        }
        let _rebuild = self.rank_rebuild_permit_blocking(handle)?;
        if let Some(info) = self.store.try_detail_without_rebuild(hash, limit)? {
            return Ok(info);
        }
        self.read_blocking(handle, || self.store.rebuild_detail_permitted(hash, limit))
    }

    #[cfg(test)]
    pub(crate) async fn detail(
        &self,
        hash: &Byte32,
    ) -> Result<ckb_types::core::tx_pool::PoolTxDetailInfo, Error> {
        self.open()?;
        let limit = self.config.max_ancestors_count;
        if let Some(info) = self.store.try_detail_without_rebuild(hash, limit)? {
            return Ok(info);
        }
        let _rebuild = self.rank_rebuild_permit().await?;
        if let Some(info) = self.store.try_detail_without_rebuild(hash, limit)? {
            return Ok(info);
        }
        self.read(|| self.store.rebuild_detail_permitted(hash, limit))
            .await
    }

    pub(crate) fn live_cell(
        &self,
        point: &ckb_types::packed::OutPoint,
        with_data: bool,
    ) -> Result<ckb_types::core::cell::CellStatus, AnyError> {
        self.open()?;
        Ok(block_offload(|| {
            query::live_cell(&self.store, point, with_data)
        }))
    }

    pub(crate) fn fresh_proposals(
        &self,
        ids: Vec<ProposalShortId>,
    ) -> Result<Vec<ProposalShortId>, Error> {
        self.open()?;
        Ok(self.store.filter_fresh_proposals(ids))
    }

    pub(crate) fn compact_transactions(
        &self,
        ids: &[ProposalShortId],
    ) -> Result<std::collections::HashMap<ProposalShortId, TransactionView>, Error> {
        self.open()?;
        Ok(block_offload(|| {
            query::compact_transactions(&self.store, ids)
        }))
    }

    pub(crate) fn accepted_with_cycles(
        &self,
        ids: &[Byte32],
    ) -> Result<query::AcceptedTransactionsWithCycles, Error> {
        self.open()?;
        Ok(query::accepted_with_cycles(&self.store, ids))
    }

    #[cfg(test)]
    pub(crate) fn set_template_response_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        if let Some(template) = &self.template {
            template.set_build_response_hook(hook);
        }
    }

    #[cfg(test)]
    pub(crate) fn current_block_template(
        &self,
        deadline: tokio::time::Instant,
    ) -> Result<Option<ckb_jsonrpc_types::BlockTemplate>, Error> {
        self.template
            .as_ref()
            .ok_or(Error::Full("block assembler disabled".into()))?
            .current(deadline)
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
        self.open()?;
        if let Some(result) = query::transaction_status(&self.store, hash) {
            return Ok(result);
        }
        Ok(self
            .recent_reject(hash)?
            .map_or((TxStatus::Unknown, None), |reason| {
                (TxStatus::Rejected(reason), None)
            }))
    }

    fn finish_transaction_lookup(
        &self,
        hash: &Byte32,
        found: Option<TransactionWithStatus>,
    ) -> Result<TransactionWithStatus, AnyError> {
        if let Some(result) = found {
            return Ok(result);
        }
        Ok(self.recent_reject(hash)?.map_or_else(
            TransactionWithStatus::with_unknown,
            TransactionWithStatus::with_rejected,
        ))
    }

    pub(crate) fn transaction_sync(
        &self,
        hash: &Byte32,
    ) -> Result<TransactionWithStatus, AnyError> {
        self.open()?;
        let found = query::transaction(&self.store, hash, &self.config)?;
        self.finish_transaction_lookup(hash, found)
    }

    #[cfg(test)]
    pub(crate) async fn transaction(
        &self,
        hash: &Byte32,
    ) -> Result<TransactionWithStatus, AnyError> {
        self.transaction_sync(hash)
    }

    pub(crate) fn recent_count(&self) -> Option<u64> {
        self.recent
            .as_ref()
            .map(|recent| recent.get_estimate_total_keys_num())
    }

    pub(crate) fn estimate_fee_blocking(
        &self,
        handle: &Handle,
        mode: EstimateMode,
        fallback: bool,
    ) -> Result<ckb_types::core::FeeRate, AnyError> {
        let _permit = self.read_permit_blocking(handle)?;
        block_offload(|| {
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

    #[cfg(feature = "internal")]
    pub(crate) async fn package_transactions(
        &self,
        bytes: Option<u64>,
    ) -> Result<Vec<crate::TxEntry>, Error> {
        self.read(|| {
            let Captured {
                snapshot, owners, ..
            } = self.store.capture_accepted();
            let selection = Selection::new(&owners, &snapshot, self.config.max_ancestors_count)?;
            selection
                .for_block()
                .map_err(Error::from)?
                .pack_transactions(TemplatePackingLimits::new(
                    bytes.unwrap_or_else(|| snapshot.consensus().max_block_bytes()) as usize,
                    snapshot.consensus().max_block_cycles(),
                ))
                .map_err(Error::from)
        })
        .await
    }
}
