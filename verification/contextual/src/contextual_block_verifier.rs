use crate::uncles_verifier::{UncleProvider, UnclesVerifier};
use ckb_async_runtime::Handle;
use ckb_chain_spec::{
    consensus::{Consensus, ConsensusProvider},
    versionbits::VersionbitsIndexer,
};
use ckb_dao::DaoCalculator;
use ckb_dao_utils::DaoError;
use ckb_error::{Error, InternalErrorKind};
use ckb_logger::error_target;
use ckb_merkle_mountain_range::MMRStore;
use ckb_reward_calculator::RewardCalculator;
use ckb_store::{ChainStore, data_loader_wrapper::AsDataLoader};
use ckb_traits::HeaderProvider;
use ckb_types::{
    core::error::OutPointError,
    core::{
        BlockReward, BlockView, Capacity, Cycle, EpochExt, HeaderView, TransactionView,
        cell::{HeaderChecker, ResolvedTransaction},
    },
    packed::{Byte32, CellOutput, HeaderDigest, Script},
    prelude::*,
    utilities::merkle_mountain_range::ChainRootMMR,
};
use ckb_verification::cache::{
    Completed, ScriptVerificationOutcome, ScriptVerificationProof, TxVerificationCache,
};
use ckb_verification::{
    BlockErrorKind, CellbaseError, CommitError, ContextualTransactionVerifier,
    DaoScriptSizeVerifier, UnknownParentError,
};
use ckb_verification::{BlockTransactionsError, EpochError, TxVerifyEnv};
use ckb_verification_traits::Switch;
use rayon::iter::{IntoParallelIterator, ParallelIterator};
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Context for context-dependent block verification
pub struct VerifyContext<CS> {
    pub(crate) store: Arc<CS>,
    pub(crate) consensus: Arc<Consensus>,
}

impl<CS> Clone for VerifyContext<CS> {
    fn clone(&self) -> Self {
        VerifyContext {
            store: Arc::clone(&self.store),
            consensus: Arc::clone(&self.consensus),
        }
    }
}

impl<CS: ChainStore + VersionbitsIndexer> VerifyContext<CS> {
    /// Create new VerifyContext from `Store` and `Consensus`
    pub fn new(store: Arc<CS>, consensus: Arc<Consensus>) -> Self {
        VerifyContext { store, consensus }
    }

    fn finalize_block_reward(
        &self,
        parent: &HeaderView,
    ) -> Result<(Script, BlockReward), DaoError> {
        RewardCalculator::new(&self.consensus, self.store.as_ref()).block_reward_to_finalize(parent)
    }
}

impl<CS: ChainStore> HeaderProvider for VerifyContext<CS> {
    fn get_header(&self, hash: &Byte32) -> Option<HeaderView> {
        self.store.get_block_header(hash)
    }
}

impl<CS: ChainStore> HeaderChecker for VerifyContext<CS> {
    fn check_valid(&self, block_hash: &Byte32) -> Result<(), OutPointError> {
        if !self.store.is_main_chain(block_hash) {
            return Err(OutPointError::InvalidHeader(block_hash.clone()));
        }
        self.store
            .get_block_header(block_hash)
            .ok_or_else(|| OutPointError::InvalidHeader(block_hash.clone()))?;
        Ok(())
    }
}

impl<CS: ChainStore> ConsensusProvider for VerifyContext<CS> {
    fn get_consensus(&self) -> &Consensus {
        &self.consensus
    }
}

pub struct UncleVerifierContext<'a, 'b, CS> {
    epoch: &'b EpochExt,
    context: &'a VerifyContext<CS>,
}

impl<'a, 'b, CS: ChainStore> UncleVerifierContext<'a, 'b, CS> {
    pub(crate) fn new(context: &'a VerifyContext<CS>, epoch: &'b EpochExt) -> Self {
        UncleVerifierContext { epoch, context }
    }
}

impl<'a, 'b, CS: ChainStore> UncleProvider for UncleVerifierContext<'a, 'b, CS> {
    fn double_inclusion(&self, hash: &Byte32) -> bool {
        self.context.store.get_block_number(hash).is_some() || self.context.store.is_uncle(hash)
    }

    fn descendant(&self, uncle: &HeaderView) -> bool {
        let parent_hash = uncle.data().raw().parent_hash();
        let uncle_number = uncle.number();
        let store = &self.context.store;

        if store.get_block_number(&parent_hash).is_some() {
            return store
                .get_block_header(&parent_hash)
                .map(|parent| (parent.number() + 1) == uncle_number)
                .unwrap_or(false);
        }

        if let Some(uncle_parent) = store.get_uncle_header(&parent_hash) {
            return (uncle_parent.number() + 1) == uncle_number;
        }

        false
    }

    fn epoch(&self) -> &EpochExt {
        self.epoch
    }

    fn consensus(&self) -> &Consensus {
        &self.context.consensus
    }
}

pub struct TwoPhaseCommitVerifier<'a, CS> {
    context: &'a VerifyContext<CS>,
    block: &'a BlockView,
}

impl<'a, CS: ChainStore + VersionbitsIndexer> TwoPhaseCommitVerifier<'a, CS> {
    pub fn new(context: &'a VerifyContext<CS>, block: &'a BlockView) -> Self {
        TwoPhaseCommitVerifier { context, block }
    }

    pub fn verify(&self) -> Result<(), Error> {
        if self.block.is_genesis() {
            return Ok(());
        }
        let block_number = self.block.header().number();
        let proposal_window = self.context.consensus.tx_proposal_window();
        let proposal_start = block_number.saturating_sub(proposal_window.farthest());
        let mut proposal_end = block_number.saturating_sub(proposal_window.closest());

        let mut block_hash = self
            .context
            .store
            .get_block_hash(proposal_end)
            .ok_or(CommitError::AncestorNotFound)?;

        let mut proposal_txs_ids = HashSet::new();

        while proposal_end >= proposal_start {
            let header = self
                .context
                .store
                .get_block_header(&block_hash)
                .ok_or(CommitError::AncestorNotFound)?;
            if header.is_genesis() {
                break;
            }

            if let Some(ids) = self.context.store.get_block_proposal_txs_ids(&block_hash) {
                proposal_txs_ids.extend(ids);
            }
            if let Some(uncles) = self.context.store.get_block_uncles(&block_hash) {
                uncles
                    .data()
                    .into_iter()
                    .for_each(|uncle| proposal_txs_ids.extend(uncle.proposals()));
            }

            block_hash = header.data().raw().parent_hash();
            proposal_end -= 1;
        }

        let committed_ids: HashSet<_> = self
            .block
            .transactions()
            .iter()
            .skip(1)
            .map(TransactionView::proposal_short_id)
            .collect();

        if committed_ids.difference(&proposal_txs_ids).next().is_some() {
            error_target!(
                crate::LOG_TARGET,
                "BlockView {} {}",
                self.block.number(),
                self.block.hash()
            );
            error_target!(crate::LOG_TARGET, "proposal_window {:?}", proposal_window);
            error_target!(crate::LOG_TARGET, "Committed Ids:");
            for committed_id in committed_ids.iter() {
                error_target!(crate::LOG_TARGET, "    {:?}", committed_id);
            }
            error_target!(crate::LOG_TARGET, "Proposal Txs Ids:");
            for proposal_txs_id in proposal_txs_ids.iter() {
                error_target!(crate::LOG_TARGET, "    {:?}", proposal_txs_id);
            }
            return Err((CommitError::Invalid).into());
        }
        Ok(())
    }
}

pub struct RewardVerifier<'a, 'b, CS> {
    resolved: &'a [Arc<ResolvedTransaction>],
    parent: &'b HeaderView,
    context: &'a VerifyContext<CS>,
}

impl<'a, 'b, CS: ChainStore + VersionbitsIndexer> RewardVerifier<'a, 'b, CS> {
    pub fn new(
        context: &'a VerifyContext<CS>,
        resolved: &'a [Arc<ResolvedTransaction>],
        parent: &'b HeaderView,
    ) -> Self {
        RewardVerifier {
            parent,
            context,
            resolved,
        }
    }

    #[allow(clippy::int_plus_one)]
    pub fn verify(&self) -> Result<(), Error> {
        let cellbase = &self.resolved[0];
        let no_finalization_target =
            (self.parent.number() + 1) <= self.context.consensus.finalization_delay_length();

        let (target_lock, block_reward) = self.context.finalize_block_reward(self.parent)?;
        let output = CellOutput::new_builder()
            .capacity(block_reward.total)
            .lock(target_lock.clone())
            .build();
        let insufficient_reward_to_create_cell = output.is_lack_of_capacity(Capacity::zero())?;

        if no_finalization_target || insufficient_reward_to_create_cell {
            let ret = if cellbase.transaction.outputs().is_empty() {
                Ok(())
            } else {
                Err((CellbaseError::InvalidRewardTarget).into())
            };
            return ret;
        }

        if !insufficient_reward_to_create_cell {
            if cellbase.transaction.outputs_capacity()? != block_reward.total {
                return Err((CellbaseError::InvalidRewardAmount).into());
            }
            if cellbase
                .transaction
                .outputs()
                .get(0)
                .expect("cellbase should have output")
                .lock()
                != target_lock
            {
                return Err((CellbaseError::InvalidRewardTarget).into());
            }
        }

        Ok(())
    }
}

struct DaoHeaderVerifier<'a, 'b, 'c, CS> {
    context: &'a VerifyContext<CS>,
    resolved: &'a [Arc<ResolvedTransaction>],
    parent: &'b HeaderView,
    header: &'c HeaderView,
}

impl<'a, 'b, 'c, CS: ChainStore + VersionbitsIndexer> DaoHeaderVerifier<'a, 'b, 'c, CS> {
    pub fn new(
        context: &'a VerifyContext<CS>,
        resolved: &'a [Arc<ResolvedTransaction>],
        parent: &'b HeaderView,
        header: &'c HeaderView,
    ) -> Self {
        DaoHeaderVerifier {
            context,
            resolved,
            parent,
            header,
        }
    }

    pub fn verify(&self) -> Result<(), Error> {
        let dao = DaoCalculator::new(
            &self.context.consensus,
            &self.context.store.borrow_as_data_loader(),
        )
        .dao_field(self.resolved.iter().map(AsRef::as_ref), self.parent)
        .map_err(|e| {
            error_target!(
                crate::LOG_TARGET,
                "Error generating dao data for block {}: {:?}",
                self.header.hash(),
                e
            );
            e
        })?;

        if dao != self.header.dao() {
            return Err((BlockErrorKind::InvalidDAO).into());
        }
        Ok(())
    }
}

struct BlockTxsVerifier<'a, 'b, CS> {
    context: VerifyContext<CS>,
    header: HeaderView,
    handle: &'a Handle,
    txs_verify_cache: &'a Arc<RwLock<TxVerificationCache>>,
    parent: &'b HeaderView,
}

impl<'a, 'b, CS: ChainStore + VersionbitsIndexer + 'static> BlockTxsVerifier<'a, 'b, CS> {
    pub fn new(
        context: VerifyContext<CS>,
        header: HeaderView,
        handle: &'a Handle,
        txs_verify_cache: &'a Arc<RwLock<TxVerificationCache>>,
        parent: &'b HeaderView,
    ) -> Self {
        BlockTxsVerifier {
            context,
            header,
            handle,
            txs_verify_cache,
            parent,
        }
    }

    #[cfg(test)]
    fn verify_transaction(
        &self,
        tx: &Arc<ResolvedTransaction>,
        tx_env: &Arc<TxVerifyEnv>,
        skip_scripts: bool,
    ) -> Result<(Completed, Option<ScriptVerificationOutcome>), Error> {
        let verifier = ContextualTransactionVerifier::new(
            Arc::clone(tx),
            Arc::clone(&self.context.consensus),
            self.context.store.as_data_loader(),
            Arc::clone(tx_env),
        );
        if skip_scripts {
            let fee = verifier.verify_block_assume_valid()?;
            return Ok((Completed { fee, cycles: 0 }, None));
        }
        let proof = self
            .txs_verify_cache
            .try_read()
            .unwrap_or_else(|_| self.handle.block_on(self.txs_verify_cache.read()))
            .lookup(verifier.cache_key());
        let (outcome, fee) =
            verifier.verify_block(self.context.consensus.max_block_cycles(), proof)?;
        Ok((
            Completed {
                cycles: outcome.cycles(),
                fee,
            },
            Some(outcome),
        ))
    }

    fn verify_prepared(
        &self,
        index: usize,
        tx: &Arc<ResolvedTransaction>,
        verifier: ContextualTransactionVerifier<
            ckb_store::data_loader_wrapper::DataLoaderWrapper<CS>,
        >,
        proof: Option<ScriptVerificationProof>,
        skip_scripts: bool,
        rfc0044_active: bool,
    ) -> Result<(Completed, Option<ScriptVerificationProof>), Error> {
        let (completed, outcome) = if skip_scripts {
            let fee = verifier.verify_block_assume_valid().map_err(|error| {
                Error::from(BlockTransactionsError {
                    index: index as u32,
                    error,
                })
            })?;
            (Completed { fee, cycles: 0 }, None)
        } else {
            let (outcome, fee) = verifier
                .verify_block(self.context.consensus.max_block_cycles(), proof)
                .map_err(|error| {
                    Error::from(BlockTransactionsError {
                        index: index as u32,
                        error,
                    })
                })?;
            (
                Completed {
                    cycles: outcome.cycles(),
                    fee,
                },
                Some(outcome),
            )
        };
        if rfc0044_active {
            DaoScriptSizeVerifier::new(
                Arc::clone(tx),
                Arc::clone(&self.context.consensus),
                self.context.store.as_data_loader(),
            )
            .verify()?;
        }
        Ok((
            completed,
            outcome.and_then(ScriptVerificationOutcome::executed_proof),
        ))
    }

    fn update_cache(&self, proofs: Vec<ScriptVerificationProof>) {
        let txs_verify_cache = Arc::clone(self.txs_verify_cache);
        self.handle.spawn(async move {
            let guard = match txs_verify_cache.try_read() {
                Ok(guard) => guard,
                Err(_) => txs_verify_cache.read().await,
            };
            for proof in proofs {
                guard.insert_concurrent(proof);
            }
        });
    }

    fn verify<G>(
        &self,
        resolved: &'a [Arc<ResolvedTransaction>],
        skip_script_verify: bool,
        parallel_guard: impl FnOnce() -> G,
    ) -> Result<(Cycle, Vec<Completed>), Error> {
        let tx_env = Arc::new(TxVerifyEnv::new_commit(&self.header));
        let rfc0044_active = self
            .context
            .consensus
            .rfc0044_active(self.parent.epoch().number());
        let non_cellbase = resolved.get(1..).unwrap_or_default();
        let mut prepared = Vec::with_capacity(non_cellbase.len());
        // Gather each proof once. Release the cache guard before acquiring
        // parallel execution priority or running any verifier.
        let mut needs_scripts = false;
        {
            let cache = (!skip_script_verify && !non_cellbase.is_empty()).then(|| {
                self.txs_verify_cache
                    .try_read()
                    .unwrap_or_else(|_| self.handle.block_on(self.txs_verify_cache.read()))
            });
            for (offset, tx) in non_cellbase.iter().enumerate() {
                let verifier = ContextualTransactionVerifier::new(
                    Arc::clone(tx),
                    Arc::clone(&self.context.consensus),
                    self.context.store.as_data_loader(),
                    Arc::clone(&tx_env),
                );
                let proof = cache
                    .as_ref()
                    .and_then(|cache| cache.lookup(verifier.cache_key()));
                needs_scripts |= !skip_script_verify && proof.is_none();
                prepared.push((offset + 1, tx, verifier, proof));
            }
        }

        let verify = |(index, tx, verifier, proof)| {
            self.verify_prepared(
                index,
                tx,
                verifier,
                proof,
                skip_script_verify,
                rfc0044_active,
            )
        };
        let verified_transactions = if needs_scripts && prepared.len() > 1 {
            let _guard = parallel_guard();
            prepared
                .into_par_iter()
                .map(verify)
                .collect::<Result<Vec<_>, _>>()?
        } else {
            prepared
                .into_iter()
                .map(verify)
                .collect::<Result<Vec<_>, _>>()?
        };

        let sum: Cycle = verified_transactions
            .iter()
            .map(|(completed, _)| completed.cycles)
            .sum();
        let completed = verified_transactions
            .iter()
            .map(|(completed, _)| *completed)
            .collect();
        let proofs = verified_transactions
            .into_iter()
            .filter_map(|(_, proof)| proof)
            .collect::<Vec<_>>();
        if !proofs.is_empty() {
            self.update_cache(proofs);
        }

        if sum > self.context.consensus.max_block_cycles() {
            Err(BlockErrorKind::ExceededMaximumCycles.into())
        } else {
            Ok((sum, completed))
        }
    }
}
/// EpochVerifier
///
/// Check for block epoch
pub struct EpochVerifier<'a> {
    epoch: &'a EpochExt,
    block: &'a BlockView,
}

impl<'a> EpochVerifier<'a> {
    pub fn new(epoch: &'a EpochExt, block: &'a BlockView) -> Self {
        EpochVerifier { epoch, block }
    }

    pub fn verify(&self) -> Result<(), Error> {
        let header = self.block.header();
        let actual_epoch_with_fraction = header.epoch();
        let block_number = header.number();
        let epoch_with_fraction = self.epoch.number_with_fraction(block_number);
        if actual_epoch_with_fraction != epoch_with_fraction {
            return Err(EpochError::NumberMismatch {
                expected: epoch_with_fraction.full_value(),
                actual: actual_epoch_with_fraction.full_value(),
            }
            .into());
        }
        let actual_compact_target = header.compact_target();
        if self.epoch.compact_target() != actual_compact_target {
            return Err(EpochError::TargetMismatch {
                expected: self.epoch.compact_target(),
                actual: actual_compact_target,
            }
            .into());
        }
        Ok(())
    }
}

/// BlockExtensionVerifier.
///
/// Check block extension.
#[derive(Clone)]
pub struct BlockExtensionVerifier<'a, 'b, CS, MS> {
    context: &'a VerifyContext<CS>,
    chain_root_mmr: &'a ChainRootMMR<MS>,
    parent: &'b HeaderView,
}

impl<'a, 'b, CS: ChainStore + VersionbitsIndexer, MS: MMRStore<HeaderDigest>>
    BlockExtensionVerifier<'a, 'b, CS, MS>
{
    pub fn new(
        context: &'a VerifyContext<CS>,
        chain_root_mmr: &'a ChainRootMMR<MS>,
        parent: &'b HeaderView,
    ) -> Self {
        BlockExtensionVerifier {
            context,
            chain_root_mmr,
            parent,
        }
    }

    pub fn verify(&self, block: &BlockView) -> Result<(), Error> {
        let extra_fields_count = block.data().count_extra_fields();

        let mmr_active = self
            .context
            .consensus
            .rfc0044_active(self.parent.epoch().number());
        match extra_fields_count {
            0 => {
                if mmr_active {
                    return Err(BlockErrorKind::NoBlockExtension.into());
                }
            }
            1 => {
                let extension = if let Some(data) = block.extension() {
                    data
                } else {
                    return Err(BlockErrorKind::UnknownFields.into());
                };
                if extension.is_empty() {
                    return Err(BlockErrorKind::EmptyBlockExtension.into());
                }
                if extension.len() > 96 {
                    return Err(BlockErrorKind::ExceededMaximumBlockExtensionBytes.into());
                }
                if mmr_active {
                    if extension.len() < 32 {
                        return Err(BlockErrorKind::InvalidBlockExtension.into());
                    }

                    let chain_root = self
                        .chain_root_mmr
                        .get_root()
                        .map_err(|e| InternalErrorKind::MMR.other(e))?;
                    let actual_root_hash = chain_root.calc_mmr_hash();
                    let expected_root_hash =
                        Byte32::new_unchecked(extension.raw_data().slice(..32));
                    if actual_root_hash != expected_root_hash {
                        return Err(BlockErrorKind::InvalidChainRoot.into());
                    }
                }
            }
            _ => {
                return Err(BlockErrorKind::UnknownFields.into());
            }
        }

        let actual_extra_hash = block.calc_extra_hash().extra_hash();
        if actual_extra_hash != block.extra_hash() {
            return Err(BlockErrorKind::InvalidExtraHash.into());
        }
        Ok(())
    }
}

/// Context-dependent verification checks for block
///
/// Contains:
/// - [`EpochVerifier`](./struct.EpochVerifier.html)
/// - [`UnclesVerifier`](./struct.UnclesVerifier.html)
/// - [`TwoPhaseCommitVerifier`](./struct.TwoPhaseCommitVerifier.html)
/// - [`DaoHeaderVerifier`](./struct.DaoHeaderVerifier.html)
/// - [`RewardVerifier`](./struct.RewardVerifier.html)
/// - [`BlockTxsVerifier`](./struct.BlockTxsVerifier.html)
pub struct ContextualBlockVerifier<'a, CS, MS> {
    context: VerifyContext<CS>,
    switch: Switch,
    handle: &'a Handle,
    txs_verify_cache: Arc<RwLock<TxVerificationCache>>,
    chain_root_mmr: &'a ChainRootMMR<MS>,
}

impl<'a, CS: ChainStore + VersionbitsIndexer + 'static, MS: MMRStore<HeaderDigest>>
    ContextualBlockVerifier<'a, CS, MS>
{
    /// Create new ContextualBlockVerifier
    pub fn new(
        context: VerifyContext<CS>,
        handle: &'a Handle,
        switch: Switch,
        txs_verify_cache: Arc<RwLock<TxVerificationCache>>,
        chain_root_mmr: &'a ChainRootMMR<MS>,
    ) -> Self {
        ContextualBlockVerifier {
            context,
            handle,
            switch,
            txs_verify_cache,
            chain_root_mmr,
        }
    }

    /// Perform context-dependent verification checks for block
    pub fn verify(
        &'a self,
        resolved: &'a [Arc<ResolvedTransaction>],
        block: &'a BlockView,
    ) -> Result<(Cycle, Vec<Completed>), Error> {
        self.verify_with_parallel_script_guard(resolved, block, || ())
    }

    /// Verify the block, holding a caller-supplied guard only while running
    /// parallel transaction verification. Serial checks and cache hits require
    /// no guard. The guard is released on both success and error.
    pub fn verify_with_parallel_script_guard<G>(
        &'a self,
        resolved: &'a [Arc<ResolvedTransaction>],
        block: &'a BlockView,
        parallel_guard: impl FnOnce() -> G,
    ) -> Result<(Cycle, Vec<Completed>), Error> {
        let parent_hash = block.data().header().raw().parent_hash();
        let header = block.header();
        let parent = self
            .context
            .store
            .get_block_header(&parent_hash)
            .ok_or_else(|| UnknownParentError {
                parent_hash: parent_hash.clone(),
            })?;

        let epoch_ext = if block.is_genesis() {
            self.context.consensus.genesis_epoch_ext().to_owned()
        } else {
            self.context
                .consensus
                .next_epoch_ext(&parent, &self.context.store.borrow_as_data_loader())
                .ok_or_else(|| UnknownParentError {
                    parent_hash: parent.hash(),
                })?
                .epoch()
        };

        if !self.switch.disable_epoch() {
            EpochVerifier::new(&epoch_ext, block).verify()?;
        }

        if !self.switch.disable_uncles() {
            let uncle_verifier_context = UncleVerifierContext::new(&self.context, &epoch_ext);
            UnclesVerifier::new(uncle_verifier_context, block).verify()?;
        }

        if !self.switch.disable_two_phase_commit() {
            TwoPhaseCommitVerifier::new(&self.context, block).verify()?;
        }

        if !self.switch.disable_daoheader() {
            DaoHeaderVerifier::new(&self.context, resolved, &parent, &block.header()).verify()?;
        }

        if !self.switch.disable_reward() {
            RewardVerifier::new(&self.context, resolved, &parent).verify()?;
        }

        if !self.switch.disable_extension() {
            BlockExtensionVerifier::new(&self.context, self.chain_root_mmr, &parent)
                .verify(block)?;
        }

        BlockTxsVerifier::new(
            self.context.clone(),
            header,
            self.handle,
            &self.txs_verify_cache,
            &parent,
        )
        .verify(resolved, self.switch.disable_script(), parallel_guard)
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    use ckb_shared::SharedBuilder;
    use ckb_test_chain_utils::always_success_cell;
    use ckb_types::{
        bytes::Bytes,
        core::{TransactionBuilder, capacity_bytes, cell::CellMetaBuilder},
        packed::{CellDep, CellInput, OutPoint},
    };
    use ckb_verification::{TransactionError, cache::init_cache};

    #[test]
    fn cache_hits_keep_original_indices_across_misses_duplicates_and_cellbase() {
        let (shared, _package) = SharedBuilder::with_temp_db().build().unwrap();
        let context =
            VerifyContext::new(Arc::new(shared.store().clone()), shared.cloned_consensus());
        let parent = shared.consensus().genesis_block().header();
        let header = parent
            .as_advanced_builder()
            .number(1)
            .epoch(
                shared
                    .consensus()
                    .genesis_epoch_ext()
                    .number_with_fraction(1),
            )
            .build();
        let tx_env = Arc::new(TxVerifyEnv::new_commit(&header));
        let (code_cell, code, script) = always_success_cell();
        let code_out_point = OutPoint::new(Byte32::new([255; 32]), 0);
        let transaction = |marker: u8, output_capacity: Capacity| {
            let input_out_point = OutPoint::new(Byte32::new([marker; 32]), 0);
            let transaction = TransactionBuilder::default()
                .input(CellInput::new(input_out_point.clone(), 0))
                .cell_dep(
                    CellDep::new_builder()
                        .out_point(code_out_point.clone())
                        .build(),
                )
                .output(
                    CellOutput::new_builder()
                        .capacity(output_capacity)
                        .lock(script.clone())
                        .type_((marker == 2).then(|| script.clone()))
                        .build(),
                )
                .output_data(Bytes::new())
                .build();
            Arc::new(ResolvedTransaction {
                transaction,
                resolved_inputs: vec![
                    CellMetaBuilder::from_cell_output(
                        CellOutput::new_builder()
                            .capacity(capacity_bytes!(1_000))
                            .lock(script.clone())
                            .build(),
                        Bytes::new(),
                    )
                    .out_point(input_out_point)
                    .build(),
                ],
                resolved_cell_deps: vec![
                    CellMetaBuilder::from_cell_output(code_cell.clone(), code.clone())
                        .out_point(code_out_point.clone())
                        .build(),
                ],
                resolved_dep_groups: Vec::new(),
            })
        };
        let cellbase = Arc::new(ResolvedTransaction::dummy_resolve(
            TransactionBuilder::default()
                .input(CellInput::new_cellbase_input(1))
                .witness(script.clone().into_witness())
                .build(),
        ));
        assert!(cellbase.transaction.is_cellbase());
        assert!(cellbase.resolved_inputs.is_empty());
        let hit = transaction(1, capacity_bytes!(900));
        let miss = transaction(2, capacity_bytes!(800));
        let resolved = [cellbase, Arc::clone(&hit), miss, hit];

        // Every seed and expected result comes from canonical execution. The
        // miss has an extra script group and a different fee, making a shifted
        // or omitted transaction visible in the final result as well.
        let verified: Vec<_> = resolved[..3]
            .iter()
            .map(|tx| {
                let (outcome, fee) = ContextualTransactionVerifier::new(
                    Arc::clone(tx),
                    Arc::clone(&context.consensus),
                    context.store.as_data_loader(),
                    Arc::clone(&tx_env),
                )
                .verify_block(context.consensus.max_block_cycles(), None)
                .expect("the fixture must execute successfully without a cache");
                (
                    outcome.executed_proof().expect("a miss produces proof"),
                    Completed {
                        cycles: outcome.cycles(),
                        fee,
                    },
                )
            })
            .collect();
        assert_ne!(verified[1].1.cycles, verified[2].1.cycles);
        assert_ne!(verified[1].1.fee, verified[2].1.fee);

        let cache = Arc::new(RwLock::new(init_cache()));
        shared.async_handle().block_on(async {
            let mut guard = cache.write().await;
            guard.insert(verified[0].0);
            guard.insert(verified[1].0);
        });
        let verifier =
            BlockTxsVerifier::new(context, header, shared.async_handle(), &cache, &parent);
        // Duplicate transactions can reach the contextual API when callers
        // bypass non-contextual checks; each occurrence still needs its proof.
        let outcomes: Vec<_> = resolved
            .iter()
            .skip(1)
            .map(|tx| {
                verifier
                    .verify_transaction(tx, &tx_env, false)
                    .unwrap()
                    .1
                    .unwrap()
            })
            .collect();
        assert_eq!(
            outcomes,
            [
                ScriptVerificationOutcome::Reused(verified[1].0),
                ScriptVerificationOutcome::Executed(verified[2].0),
                ScriptVerificationOutcome::Reused(verified[1].0),
            ]
        );
        let pauses = std::cell::RefCell::new(0);
        let pause = || {
            if *pauses.borrow() == 0 {
                assert!(
                    cache.try_write().is_ok(),
                    "proof lookup must finish before the pause"
                );
            }
            let mut guard = pauses.borrow_mut();
            *guard += 1;
            guard
        };
        let expected = vec![verified[1].1, verified[2].1, verified[1].1];
        assert_eq!(
            verifier.verify(&resolved, false, pause).unwrap(),
            (
                expected.iter().map(|entry| entry.cycles).sum::<Cycle>(),
                expected,
            )
        );

        assert_eq!(*pauses.borrow(), 1);

        let warm = [
            Arc::clone(&resolved[0]),
            Arc::clone(&resolved[1]),
            Arc::clone(&resolved[3]),
        ];
        verifier.verify(&warm, false, pause).unwrap();
        verifier.verify(&resolved, true, pause).unwrap();
        let single = [
            Arc::clone(&resolved[0]),
            transaction(3, capacity_bytes!(900)),
        ];
        verifier.verify(&single, false, pause).unwrap();
        assert_eq!(*pauses.borrow(), 1);

        let invalid = [
            Arc::clone(&resolved[0]),
            Arc::clone(&resolved[1]),
            transaction(2, capacity_bytes!(2_000)),
            Arc::clone(&resolved[3]),
        ];
        ckb_error::assert_error_eq!(
            verifier.verify(&invalid, false, pause).unwrap_err(),
            BlockTransactionsError {
                index: 2,
                error: TransactionError::OutputsSumOverflow {
                    inputs_sum: capacity_bytes!(1_000),
                    outputs_sum: capacity_bytes!(2_000),
                }
                .into(),
            }
        );
        assert_eq!(*pauses.borrow(), 2, "parallel failure releases the guard");
        assert_eq!(
            verifier.verify(&resolved[..1], false, pause).unwrap(),
            (0, vec![])
        );
        assert_eq!(*pauses.borrow(), 2);
    }
}
