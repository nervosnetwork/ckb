//! Cross-crate `feature = "internal"` and test-only authority fixtures isolated
//! outside production source files.

use super::super::{
    jobs::Verified,
    model::{self, Error, OutPointKey, Premises, Resolved, Status, VerifiedScripts},
    packing::{BlockSelection, PackingError, Selection, TemplatePackingLimits},
    store::{DependencyFacts, Store},
};
use crate::{TxEntry, util::compact_packed};
use ckb_snapshot::Snapshot;
use ckb_types::{
    bytes::Bytes,
    core::{TransactionView, cell::ResolvedTransaction},
    packed::{Byte32, CellOutput},
    prelude::Entity,
};
use std::{collections::BTreeSet, sync::Arc, time::Duration};

#[cfg(feature = "internal")]
use super::super::{
    membership,
    model::{Entry, Phase, Source},
    store::Captured,
};
#[cfg(feature = "internal")]
use super::Pool;
#[cfg(feature = "internal")]
use crate::{service::BoundedTransaction, util::block_offload};

/// Detach cell views supplied by the test/internal verified-entry fixture.
///
/// This fixture bypasses Provider's bounded materialization boundary and may
/// supply slices backed by complete producer transactions or blocks.
pub(in crate::authority) fn compact_fixture_resolution(
    mut resolved: ResolvedTransaction,
) -> Arc<ResolvedTransaction> {
    for cell in resolved
        .resolved_inputs
        .iter_mut()
        .chain(resolved.resolved_cell_deps.iter_mut())
        .chain(resolved.resolved_dep_groups.iter_mut())
    {
        cell.cell_output =
            CellOutput::new_unchecked(Bytes::copy_from_slice(cell.cell_output.as_slice()));
        cell.out_point = compact_packed(&cell.out_point);
        if let Some(info) = &mut cell.transaction_info {
            info.block_hash = compact_packed(&info.block_hash);
        }
        if let Some(data) = &cell.mem_cell_data {
            cell.mem_cell_data = Some(Bytes::copy_from_slice(data));
        }
        if let Some(hash) = &cell.mem_cell_data_hash {
            cell.mem_cell_data_hash = Some(compact_packed(hash));
        }
    }
    Arc::new(resolved)
}

pub(in crate::authority) fn verified_fixture(
    view: u64,
    entry: &TxEntry,
    transaction: Arc<TransactionView>,
    premises: Premises,
    pool_cells: BTreeSet<OutPointKey>,
    status: Option<Status>,
) -> Verified {
    let mut resolved = entry.rtx.as_ref().clone();
    resolved.transaction = transaction.as_ref().clone();
    let compact = compact_fixture_resolution(resolved);
    let charge =
        super::super::budget::compute_resolved_amount(&transaction, &compact).unwrap_or_default();
    Verified {
        resolved: Arc::new(Resolved {
            transaction: compact,
            fee: entry.fee,
            view,
            premises,
            pool_cells,
            charge,
            #[cfg(test)]
            _live_guard: None,
        }),
        scripts: VerifiedScripts::Fixture(entry.cycles),
        timestamp: entry.timestamp,
        spent_cpu: Duration::ZERO,
        fixture: Some((status, entry.size)),
    }
}

impl Store {
    pub(in crate::authority) fn verify_observer_task(
        &self,
        hash: &Byte32,
    ) -> Option<Box<dyn FnOnce() + Send>> {
        let hook = self.verify_observer.lock().clone()?;
        let hash = hash.clone();
        Some(Box::new(move || hook(&hash)))
    }

    pub(in crate::authority) fn run_verify_observer(&self, hash: &Byte32) {
        let hook = self.verify_observer.lock().clone();
        if let Some(hook) = hook {
            hook(hash);
        }
    }
}

impl<'a> Selection<'a> {
    pub(in crate::authority) fn new(
        owners: &'a [Arc<model::Entry>],
        snapshot: &Snapshot,
        max_ancestors: usize,
    ) -> Result<Self, Error> {
        Self::new_with_facts(
            owners,
            Some(snapshot),
            max_ancestors,
            DependencyFacts::default(),
        )
    }
}

impl BlockSelection<'_, '_> {
    pub(in crate::authority) fn pack_transactions(
        self,
        limits: TemplatePackingLimits,
    ) -> Result<Vec<TxEntry>, PackingError> {
        let candidates = self.selection.candidates();
        let packed = self.pack_indices(limits)?;
        Ok(packed
            .indices
            .into_iter()
            .filter_map(|index| candidates.get(index))
            .map(|candidate| {
                let owner = candidate.owner();
                let accepted = candidate.accepted;
                TxEntry::new_with_timestamp(
                    Arc::new(
                        accepted
                            .resolution
                            .to_resolved_transaction(&owner.transaction),
                    ),
                    accepted.scripts.cycles(),
                    accepted.fee,
                    accepted.size,
                    accepted.timestamp,
                )
            })
            .collect())
    }
}

#[cfg(feature = "internal")]
impl Pool {
    pub(crate) fn set_verify_observer(
        &self,
        hook: Option<super::super::store::VerifyObserverHook>,
    ) {
        *self.store.verify_observer.lock() = hook;
    }

    async fn read<T>(&self, query: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
        let _permit = self.read_permit().await?;
        block_offload(query)
    }

    pub(crate) async fn package_transactions(
        &self,
        bytes: Option<u64>,
    ) -> Result<Vec<TxEntry>, Error> {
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

    pub(crate) async fn plug(
        &self,
        entries: Vec<TxEntry>,
        target: crate::PlugTarget,
    ) -> Result<(), Error> {
        let status = match target {
            crate::PlugTarget::Pending => Status::Pending,
            crate::PlugTarget::Proposed => Status::Proposed,
        };
        for entry in entries {
            let transaction = BoundedTransaction::try_new(entry.transaction().clone())
                .map_err(|_| Error::Full("internal transaction materialization".into()))?
                .into_transaction();
            let point_keys: Vec<_> = entry
                .rtx
                .resolved_inputs
                .iter()
                .chain(&entry.rtx.resolved_cell_deps)
                .chain(&entry.rtx.resolved_dep_groups)
                .map(|cell| OutPointKey::from_out_point(&cell.out_point))
                .collect();
            loop {
                let (_, _memory) = self.direct_capacity().await?;
                let mut premises = Premises::default();
                let obs = self.store.observe_resolution(
                    Some(transaction.hash_ref()),
                    &point_keys,
                    &mut premises,
                )?;
                if obs.before.as_ref().is_some_and(|e| e.accepted().is_some()) {
                    break;
                }
                if obs.before.is_some() {
                    return Err(Error::Full(
                        "internal insertion would displace an owner".into(),
                    ));
                }
                let pool_cells: BTreeSet<_> = point_keys
                    .iter()
                    .copied()
                    .filter(|key| obs.pool_owners.contains_key(key.tx_hash()))
                    .collect();
                let verified = verified_fixture(
                    obs.view,
                    &entry,
                    Arc::clone(&transaction),
                    premises,
                    pool_cells,
                    Some(status),
                );
                let candidate = Entry::try_new(
                    Arc::clone(&transaction),
                    self.store.next_arrival()?,
                    Source::Local,
                    Phase::Resolve,
                )?;
                let prepared =
                    membership::PreparedAdmissionInput::new(&candidate, &verified, &self.config)?;
                match self
                    .commit_attempt(|| {
                        let receipt = prepared.plug(&self.store, None)?;
                        receipt
                            .verdict
                            .map(|()| receipt.notice)
                            .map_err(Error::Rejected)
                    })
                    .await
                {
                    Ok(batch) => {
                        self.await_publication(batch).await?;
                        break;
                    }
                    Err(Error::Stale) => continue,
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
impl super::Pool {
    pub(crate) fn active_total_for_test(&self) -> usize {
        self.store.budget.active_total()
    }

    pub(crate) fn active_jobs_limit_for_test(&self) -> usize {
        self.store.budget.limits.concurrency.active_jobs
    }

    pub(crate) fn cache_for_test(
        &self,
    ) -> Arc<tokio::sync::RwLock<ckb_verification::cache::TxVerificationCache>> {
        Arc::clone(&self.cache)
    }

    pub(crate) fn exhaust_trusted_outbox_for_test(&self) -> impl Drop + use<> {
        self.store
            .outbox
            .exhaust_quota_for_test(super::super::notice::Class::Trusted)
    }

    pub(crate) fn accepted_arrival_for_test(&self, hash: &Byte32) -> Option<u64> {
        self.store
            .state_read()
            .owner(&model::hash_key(hash))
            .filter(|entry| entry.accepted().is_some())
            .map(|entry| entry.arrival)
    }

    pub(crate) fn arrival_counter_for_test(&self) -> u64 {
        self.store.arrival_counter_for_test()
    }

    pub(crate) fn live_resolved_for_test(&self) -> usize {
        self.store.live_resolved_for_test()
    }

    pub(crate) fn outbox_closed_for_test(&self) -> bool {
        self.store.outbox.is_closed()
    }
}
