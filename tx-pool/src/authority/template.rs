//! One template driver builds outside Store guards and publishes only while
//! its lifecycle, selected owners and uncle source remain current.

use super::{
    model::{Entry, Error, hash_key},
    packing::{Cache, PackedOwners, TemplatePackingLimits, ValidatedDao},
    store::{Captured, Store, read_rwlock_until},
};
use crate::{
    block_assembler::{
        BlockAssembler, BlockTemplate, CandidateUnclePrune, CheckedPositions, CurrentTemplate,
        FittedOptionalContent,
    },
    component::entry::TxEntry,
    error::BlockAssemblerError,
    util::block_offload,
};
use ckb_error::{AnyError, prelude::thiserror};
use ckb_jsonrpc_types::BlockTemplate as JsonBlockTemplate;
use ckb_snapshot::Snapshot;
use ckb_store::ChainStore;
use ckb_systemtime::unix_time_as_millis;
use ckb_types::{
    core::{EpochExt, TransactionView},
    packed::Bytes as PackedBytes,
};
use ckb_verification::cache::{ScriptVerificationProof, TxVerificationCache};
use std::{
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Notify, RwLock},
    task::JoinSet,
};

/// Cap same-tip background template coalescing at 100 ms even when miner
/// delivery notifications are disabled (`update_interval_millis == 0`).
const MAX_COALESCE_INTERVAL_MILLIS: u64 = 100;

fn check_deadline(deadline: tokio::time::Instant) -> Result<(), Error> {
    if tokio::time::Instant::now() >= deadline {
        return Err(Error::Full("template refresh timeout".into()));
    }
    Ok(())
}

/// Validity follows the lifecycle and selected transaction/proposal owners.
/// When `removal_revision` matches `AuthorityState::accepted_detach_revision`,
/// no previously accepted owner could have been removed or replaced, enabling
/// O(1) validation without scanning `selected_owners`.
pub(crate) struct TemplateSource {
    pub(super) view: u64,
    pub(super) removal_revision: u64,
    pub(super) selected_owners: Vec<([u8; 32], Weak<Entry>)>,
}

impl TemplateSource {
    /// Build template validity sources and script proofs in one positional pass.
    ///
    /// `proposal_owners` (all `Pending`) and `packed_owners` (all `Proposed`)
    /// are disjoint, and `kept` holds strictly increasing positions into both
    /// `selected` and `packed_owners`. Accessing both directly by position
    /// avoids hash scanning while verifying bounds, order, and owner identity.
    fn from_selected<'s>(
        view: u64,
        removal_revision: u64,
        proposal_owners: impl IntoIterator<Item = &'s Arc<Entry>>,
        selected: &[TxEntry],
        packed_owners: &PackedOwners<'_>,
        kept: &CheckedPositions,
    ) -> Result<(Self, Vec<ScriptVerificationProof>), Error> {
        let proposal_iter = proposal_owners.into_iter();
        let mut selected_owners =
            Vec::with_capacity(proposal_iter.size_hint().0.saturating_add(kept.len()));
        for owner in proposal_iter {
            selected_owners.push((owner.hash_bytes(), Arc::downgrade(owner)));
        }
        let mut proofs = Vec::with_capacity(kept.len());
        let mut prev_pos: Option<usize> = None;
        for pos in kept.iter() {
            let ordered = prev_pos.is_none_or(|prev| pos > prev);
            prev_pos = Some(pos);
            let Some(tx) = ordered.then(|| selected.get(pos)).flatten() else {
                return Err(Error::Fault(
                    "selected transaction outside template candidates",
                ));
            };
            let target = hash_key(tx.transaction().hash_ref());
            let Some(owner) = packed_owners
                .get(pos)
                .filter(|owner| owner.hash_bytes() == target)
            else {
                ckb_logger::error!(
                    "selected transaction {} is outside template candidates",
                    tx.transaction().hash_ref()
                );
                return Err(Error::Fault(
                    "selected transaction outside template candidates",
                ));
            };
            if let Some(proof) = owner.accepted().and_then(|a| a.scripts.proof()) {
                proofs.push(proof);
            }
            selected_owners.push((target, Arc::downgrade(owner)));
        }
        Ok((
            Self {
                view,
                removal_revision,
                selected_owners,
            },
            proofs,
        ))
    }
}

/// Reusable view-scoped mandatory block header/body payloads.
struct MandatoryParts {
    cellbase: TransactionView,
    extension: Option<PackedBytes>,
}

/// Selected block payloads ready for DAO calculation and template assembly.
struct TemplatePayload<'t> {
    mandatory: MandatoryParts,
    selected: &'t [TxEntry],
    validated_dao: &'t mut Option<ValidatedDao>,
    optional: FittedOptionalContent,
    prune: CandidateUnclePrune,
}

/// One build and the exact sources that authorize its publication and pruning.
struct PreparedTemplate {
    current: Arc<CurrentTemplate>,
    prune: CandidateUnclePrune,
    proofs: Vec<ScriptVerificationProof>,
}

/// Pool(Stale) yields and retries; Pool(Fault) faults the generation. Other
/// errors mark this build failed for readers waiting on a refresh.
/// Assembly errors retain their original diagnostic without controlling the pool.
#[derive(Debug, thiserror::Error)]
enum BuildError {
    #[error(transparent)]
    Pool(#[from] Error),
    #[error(transparent)]
    Assembly(#[from] AnyError),
}

impl From<BlockAssemblerError> for BuildError {
    fn from(error: BlockAssemblerError) -> Self {
        Self::Assembly(error.into())
    }
}

pub(super) struct Driver {
    store: Arc<Store>,
    assembler: BlockAssembler,
    cache: Arc<RwLock<TxVerificationCache>>,
    max_ancestors: usize,
    pub(super) requested: Notify,
    notification: Notify,
    failed: AtomicBool,
    #[cfg(test)]
    build_response_hook: ckb_util::parking_lot::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}
impl Driver {
    pub(super) fn new(
        store: Arc<Store>,
        assembler: BlockAssembler,
        cache: Arc<RwLock<TxVerificationCache>>,
        max_ancestors: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            assembler,
            cache,
            max_ancestors,
            requested: Notify::new(),
            notification: Notify::new(),
            failed: AtomicBool::new(false),
            #[cfg(test)]
            build_response_hook: ckb_util::parking_lot::Mutex::new(None),
        })
    }

    #[cfg(test)]
    pub(super) fn set_build_response_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.build_response_hook.lock() = hook;
    }

    pub(super) fn start(self: &Arc<Self>, tasks: &mut JoinSet<Result<(), Error>>) {
        tasks.spawn(Arc::clone(self).run());
        if self.assembler.notifications_enabled() {
            tasks.spawn(Arc::clone(self).notify());
        }
    }

    pub(super) fn uncle(&self, uncle: crate::block_assembler::BoundedCandidateUncle) {
        match self
            .assembler
            .candidate_uncles
            .lock()
            .try_insert_bounded(uncle)
        {
            Ok(true) => self.requested.notify_one(),
            Ok(false) => {}
            Err(error) => ckb_logger::warn!("candidate uncle unavailable: {error:?}"),
        }
    }

    fn check_store_live(&self, context: &'static str) -> Result<(), Error> {
        if self.store.is_faulted() {
            Err(Error::Fault(context))
        } else if self.store.is_stopped() {
            Err(Error::Closed)
        } else {
            Ok(())
        }
    }

    /// Validate only the currently published template handle against the store,
    /// without cloning its JSON payload yet.
    fn current_validated(
        &self,
        deadline: tokio::time::Instant,
    ) -> Result<Option<Arc<CurrentTemplate>>, Error> {
        self.check_store_live("template generation")?;
        // Queueing and previous stale attempts already used this request's
        // time. An expired reader cannot start another refresh wait.
        check_deadline(deadline)?;
        let current = read_rwlock_until(
            &self.assembler.current,
            deadline,
            "template refresh timeout",
            || self.check_store_live("template generation"),
        )?
        .clone();
        let Some(current) = current else {
            return Ok(None);
        };
        let valid = match self
            .store
            .read_template_until(&current.source, deadline, || ())
        {
            Ok(()) => true,
            Err(Error::Stale) => false,
            Err(error) => return Err(error),
        };
        check_deadline(deadline)?;
        Ok(valid.then_some(current))
    }

    /// Deep-clone a validated template into an RPC response, enforcing the
    /// same absolute `deadline` both before and immediately after construction.
    fn materialize_response(
        &self,
        current: &CurrentTemplate,
        deadline: tokio::time::Instant,
    ) -> Result<JsonBlockTemplate, Error> {
        check_deadline(deadline)?;
        #[cfg(test)]
        {
            let hook = self.build_response_hook.lock().clone();
            if let Some(hook) = hook {
                hook();
            }
            check_deadline(deadline)?;
        }
        let mut output = current.json.clone();
        output.current_time = unix_time_as_millis()
            .max(u64::from(current.json.current_time))
            .into();
        check_deadline(deadline)?;
        Ok(output)
    }

    /// Validate only the currently published work and materialize its response
    /// within `deadline`. A stale or absent source leaves refresh scheduling
    /// to the waiting reader.
    #[cfg(test)]
    pub(super) fn current(
        &self,
        deadline: tokio::time::Instant,
    ) -> Result<Option<JsonBlockTemplate>, Error> {
        let Some(current) = self.current_validated(deadline)? else {
            return Ok(None);
        };
        self.materialize_response(&current, deadline).map(Some)
    }

    pub(super) async fn read(
        &self,
        deadline: tokio::time::Instant,
    ) -> Result<JsonBlockTemplate, Error> {
        let mut attempted = false;
        loop {
            let updated = self.store.template_updated.notified();
            if let Some(current) = self.current_validated(deadline)? {
                return block_offload(|| self.materialize_response(&current, deadline));
            }
            if attempted && self.failed.load(Ordering::SeqCst) {
                return Err(Error::Full("template build".into()));
            }
            self.requested.notify_one();
            attempted = true;
            tokio::time::timeout_at(deadline, updated)
                .await
                .map_err(|_| Error::Full("template refresh timeout".into()))?;
        }
    }

    /// Mandatory parts depend only on this lifecycle view and immutable
    /// assembler configuration. Clone compact payloads without retaining the
    /// previous template's transaction, proposal, or uncle collections.
    fn mandatory_parts(
        &self,
        view: u64,
        snapshot: &Snapshot,
    ) -> Result<MandatoryParts, BuildError> {
        let reused = {
            let current = self.assembler.current.read();
            current
                .as_ref()
                .filter(|current| current.source.view == view)
                .map(|current| MandatoryParts {
                    cellbase: current.cellbase.clone(),
                    extension: current.extension.clone(),
                })
        };
        match reused {
            Some(parts) => Ok(parts),
            None => Ok(MandatoryParts {
                cellbase: BlockAssembler::build_cellbase(&self.assembler.config, snapshot)?,
                extension: BlockAssembler::build_extension(snapshot)?,
            }),
        }
    }

    fn prepare(&self, packing: &mut Cache) -> Result<PreparedTemplate, BuildError> {
        let captured = self.store.capture_accepted();
        let selection = packing.selection_captured(&captured, self.max_ancestors)?;
        let snapshot = &captured.snapshot;
        let epoch = snapshot
            .consensus()
            .next_epoch_ext(snapshot.tip_header(), &snapshot.borrow_as_data_loader())
            .ok_or(BlockAssemblerError::MissingTipEpoch)?
            .epoch();
        let (prepared_uncles, prune) = self
            .assembler
            .prepare_uncles(snapshot, &epoch)
            .map_err(|error| {
                BuildError::Assembly(
                    ckb_error::OtherError::new(format!("uncle preparation: {error:?}")).into(),
                )
            })?
            .into_parts();
        let mandatory = self.mandatory_parts(captured.view, snapshot)?;
        let maximum = BlockAssembler::max_block_bytes(snapshot)?;
        let fixed_size = BlockAssembler::basic_block_size(
            mandatory.cellbase.data(),
            &[],
            std::iter::empty(),
            mandatory.extension.as_ref(),
        );
        if fixed_size > maximum {
            return Err(BlockAssemblerError::Overflow.into());
        }
        let (proposals, proposal_indices) = selection
            .proposal_short_ids_with_indices(snapshot.consensus().max_block_proposals_limit());
        let optional = BlockAssembler::fit_optional_content(
            snapshot,
            proposals,
            prepared_uncles,
            fixed_size,
            maximum,
        )
        .ok_or(BlockAssemblerError::Overflow)?;
        let limits = TemplatePackingLimits::new(
            maximum
                .checked_sub(optional.total_size)
                .ok_or(BlockAssemblerError::Overflow)?,
            snapshot.consensus().max_block_cycles(),
        );
        let (selected, validated_dao, packed_owners) =
            packing.pack_transactions(&selection, &captured, self.max_ancestors, limits)?;
        let candidates = selection.candidates();
        let proposal_owners = proposal_indices
            .iter()
            .take(optional.proposals.len())
            .filter_map(|&idx| candidates.get(idx).map(|c| c.owner()));
        self.assemble_template(
            &captured,
            &epoch,
            TemplatePayload {
                mandatory,
                selected,
                validated_dao,
                optional,
                prune,
            },
            proposal_owners,
            &packed_owners,
        )
    }

    fn assemble_template<'s>(
        &self,
        captured: &Captured,
        epoch: &EpochExt,
        payload: TemplatePayload<'_>,
        proposal_owners: impl IntoIterator<Item = &'s Arc<Entry>>,
        packed_owners: &PackedOwners<'_>,
    ) -> Result<PreparedTemplate, BuildError> {
        let TemplatePayload {
            mandatory,
            selected,
            validated_dao,
            optional,
            prune,
        } = payload;
        let snapshot = &captured.snapshot;
        let cellbase_hash = hash_key(&mandatory.cellbase.witness_hash());
        // Compute DAO only when not already validated for this exact
        // `(view, proposed_revision, cellbase, selected)` cut.
        let (dao, kept) = match validated_dao
            .as_ref()
            .and_then(|cached| cached.dao_for(cellbase_hash))
        {
            Some(dao) => (dao, CheckedPositions::All(selected.len())),
            None => {
                let (dao, kept) = BlockAssembler::calc_dao(
                    snapshot,
                    epoch,
                    mandatory.cellbase.clone(),
                    selected,
                    &self.assembler.cell_liveness_memo,
                )?;
                if kept.is_all() {
                    *validated_dao = Some(ValidatedDao::new(cellbase_hash, dao.clone()));
                }
                (dao, kept)
            }
        };
        let (source, proofs) = TemplateSource::from_selected(
            captured.view,
            captured.accepted_detach_revision,
            proposal_owners,
            selected,
            packed_owners,
            &kept,
        )?;
        // Work IDs and timestamp belong to this publication attempt, not the
        // reused mandatory parts.
        let template = BlockTemplate::new(
            snapshot,
            epoch,
            mandatory.cellbase,
            BlockAssembler::next_work_id(&self.assembler.work_id)?,
            dao,
            unix_time_as_millis(),
        )?;
        Ok(PreparedTemplate {
            current: Arc::new(CurrentTemplate::build(
                template,
                mandatory.extension,
                selected,
                &kept,
                &optional.proposals,
                &optional.uncles,
                source,
            )),
            prune,
            proofs,
        })
    }

    fn rebuild(&self, packing: &mut Cache) -> Result<(), BuildError> {
        block_offload(|| {
            self.publish(self.prepare(packing)?)?;
            Ok(())
        })
    }

    fn publish(&self, prepared: PreparedTemplate) -> Result<(), Error> {
        let PreparedTemplate {
            current,
            prune,
            proofs,
        } = prepared;
        // An accepted owner keeps its sealed proof even after shared-cache
        // eviction. Refresh only the final selected transactions before miners
        // can submit this template. Cache contention must not delay publication;
        // a miss still takes the canonical VM path. No Store guard is held here.
        if !proofs.is_empty()
            && let Ok(cache) = self.cache.try_read()
        {
            for proof in proofs {
                cache.insert_concurrent(proof);
            }
        }
        let retired: Result<_, CandidateUnclePrune> =
            self.store.read_template(&current.source, || {
                let mut uncles = self.assembler.candidate_uncles.lock();
                let pruned = uncles.try_prune(prune)?;
                // Cache pruning and output replacement are both internal bounded
                // synchronous mutations. Payload destruction follows guard release.
                Ok((
                    pruned,
                    self.assembler.current.write().replace(Arc::clone(&current)),
                ))
            })?;
        // A stale plan also owns uncle payloads; discard it only after the
        // selected-source guards have opened.
        let retired = retired.map_err(|_stale| Error::Stale)?;
        drop(retired);
        if self.assembler.notifications_enabled() {
            self.notification.notify_one();
        }
        Ok(())
    }

    async fn coalesce(&self, view: u64) {
        // Disabling miner delivery must leave the background batching bound
        // intact. Explicit requests and tip changes still bypass this wait.
        let millis = match self.assembler.config.update_interval_millis {
            0 => MAX_COALESCE_INTERVAL_MILLIS,
            interval => interval.min(MAX_COALESCE_INTERVAL_MILLIS),
        };
        let delay = tokio::time::sleep(Duration::from_millis(millis));
        let requested = self.requested.notified();
        tokio::pin!(delay, requested);
        requested.as_mut().enable();
        loop {
            // Lifecycle and terminal changes share this state wake with
            // maintenance. Recheck after subscribing; an unrelated state wake
            // must neither end the wait nor renew its deadline.
            let changed = self.store.changed.notified();
            if self.store.is_faulted() || self.store.is_stopped() || self.store.view() != view {
                return;
            }
            tokio::select! {
                _ = &mut requested => return,
                _ = &mut delay => return,
                _ = changed => {},
            }
        }
    }

    pub(super) async fn run(self: Arc<Self>) -> Result<(), Error> {
        let mut coalesce = false;
        let mut packing = Cache::default();
        loop {
            if coalesce {
                let view = self.store.view();
                let current_view = self
                    .assembler
                    .current
                    .read()
                    .as_ref()
                    .map(|current| current.source.view);
                if current_view == Some(view) {
                    self.coalesce(view).await;
                }
            }
            // The wait's subscriptions have been dropped. Subscribe again
            // before capture so changes during construction remain observable.
            let changed = self.store.template_changed.notified();
            let requested = self.requested.notified();
            tokio::pin!(changed, requested);
            if requested.as_mut().enable() {
                // This pending request is covered by the imminent capture.
                // Rearm once; later requests must not postpone that capture.
                requested.set(self.requested.notified());
                requested.as_mut().enable();
            }
            if self.store.is_faulted() {
                return Err(Error::Fault("template generation"));
            }
            if self.store.is_stopped() {
                return Ok(());
            }
            let outcome = self.rebuild(&mut packing);
            let stale = matches!(outcome, Err(BuildError::Pool(Error::Stale)));
            self.failed
                .store(outcome.is_err() && !stale, Ordering::SeqCst);
            match outcome {
                Ok(()) => {}
                Err(BuildError::Pool(Error::Stale)) => {
                    self.store.template_updated.notify_waiters();
                    // Only publication can become stale after a coherent capture.
                    // Let concurrent commits finish before recapturing, retaining
                    // the same-view coalescing policy for stale attempts.
                    coalesce = true;
                    tokio::task::yield_now().await;
                    continue;
                }
                Err(error) => {
                    if matches!(error, BuildError::Pool(Error::Fault(_))) {
                        self.store.fault();
                    }
                    ckb_logger::error!("template build failed: {error}");
                }
            }
            self.store.template_updated.notify_waiters();
            coalesce = tokio::select! {
                biased;
                _ = &mut requested => false,
                _ = &mut changed => true,
            };
        }
    }

    async fn notify(self: Arc<Self>) -> Result<(), Error> {
        let interval = Duration::from_millis(self.assembler.config.update_interval_millis);
        let cooldown = tokio::time::sleep(Duration::ZERO);
        tokio::pin!(cooldown);
        let mut cooling = false;
        loop {
            let changed = self.store.changed.notified();
            if self.store.is_stopped() {
                return Ok(());
            }
            if self.store.is_faulted() {
                return Err(Error::Fault("miner notification generation"));
            }
            // Leave the publication permit pending until the next delivery
            // slot. Notify coalesces intermediate templates into the latest.
            tokio::select! {
                _ = changed => {},
                _ = &mut cooldown, if cooling => cooling = false,
                _ = self.notification.notified(), if !cooling => {
                    cooldown.set(tokio::time::sleep(interval));
                    cooling = true;
                    self.assembler.notify().await;
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/authority/template_driver.rs"]
pub(super) mod tests;
