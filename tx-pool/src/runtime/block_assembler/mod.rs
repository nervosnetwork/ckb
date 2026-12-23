//! Generate a new block

mod candidate_uncles;
mod cell_liveness;
mod dao;
mod notify;
mod template;

#[cfg(any(test, feature = "internal"))]
#[path = "../../tests/block_assembler/internal.rs"]
mod internal;

#[cfg(test)]
#[path = "../../tests/block_assembler/mod.rs"]
mod tests;

use crate::error::BlockAssemblerError;
use crate::util::block_offload;
pub(crate) use candidate_uncles::BoundedCandidateUncle;
pub use candidate_uncles::CandidateUncles;
pub(in crate::runtime) use candidate_uncles::{CandidateUncleMutationError, CandidateUnclePrune};
use cell_liveness::CellLivenessMemo;
use ckb_app_config::BlockAssemblerConfig;
use ckb_error::{AnyError, InternalErrorKind};
use ckb_reward_calculator::RewardCalculator;
use ckb_snapshot::Snapshot;
use ckb_store::ChainStore;
use ckb_systemtime::unix_time_as_millis;
use ckb_types::{
    bytes,
    core::{
        Capacity, EpochExt, ScriptHashType, TransactionBuilder, TransactionView, UncleBlockView,
    },
    packed::{
        self, Bytes, CellInput, CellOutput, CellbaseWitness, ProposalShortId, Script, Transaction,
    },
    prelude::*,
};
use ckb_util::{Mutex, RwLock};
use http_body_util::Full;
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use std::collections::HashSet;
use std::iter;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

pub(in crate::runtime) use template::{CurrentTemplate, TemplateWork};

/// Single source of truth for optional block-template byte budgets: derives
/// the exact proposal-slot cap once and fits compatible uncles into the
/// remaining bytes without duplicating byte arithmetic.
#[derive(Clone, Copy)]
pub(crate) struct OptionalContentBudget {
    base_total_size: usize,
    max_block_bytes: usize,
    proposal_slots: usize,
}

impl OptionalContentBudget {
    pub(crate) fn new(
        snapshot: &Snapshot,
        base_total_size: usize,
        max_block_bytes: usize,
    ) -> Option<Self> {
        let available = max_block_bytes.checked_sub(base_total_size)?;
        let by_bytes = available.checked_div(ProposalShortId::serialized_size())?;
        let by_consensus =
            usize::try_from(snapshot.consensus().max_block_proposals_limit()).unwrap_or(usize::MAX);
        Some(Self {
            base_total_size,
            max_block_bytes,
            proposal_slots: by_bytes.min(by_consensus),
        })
    }

    pub(crate) fn proposal_slots(self) -> usize {
        self.proposal_slots
    }

    /// Fit compatible uncles into the bytes left after `proposals`. Fails loudly
    /// (`None`) if the caller passes more proposals than [`Self::proposal_slots`].
    pub(crate) fn fit_uncles(
        self,
        snapshot: &Snapshot,
        proposals: Vec<ProposalShortId>,
        prepared_uncles: Vec<UncleBlockView>,
    ) -> Option<FittedOptionalContent> {
        if proposals.len() > self.proposal_slots {
            return None;
        }
        let proposal_bytes = ProposalShortId::serialized_size();
        let used = self
            .base_total_size
            .checked_add(proposals.len().checked_mul(proposal_bytes)?)?;
        // Uncle proposal payloads do not count toward the canonical byte size.
        let uncle_bytes = UncleBlockView::serialized_size_in_block();
        let slots = self
            .max_block_bytes
            .checked_sub(used)?
            .checked_div(uncle_bytes)?;
        let uncles = BlockAssembler::fit_uncles(snapshot, prepared_uncles, &proposals, slots);
        let total_size = used.saturating_add(uncles.len().saturating_mul(uncle_bytes));
        Some(FittedOptionalContent {
            proposals,
            uncles,
            total_size,
        })
    }

    pub(in crate::runtime) fn remaining_tx_bytes(
        self,
        optional: &FittedOptionalContent,
    ) -> Option<usize> {
        self.max_block_bytes.checked_sub(optional.total_size)
    }
}

/// Deterministic optional-content prefix compiled against one exact block-byte
/// budget. Proposals retain score order, uncles follow candidate iteration, and
/// only proposals that actually fit may exclude a conflicting uncle.
pub(crate) struct FittedOptionalContent {
    pub(crate) proposals: Vec<ProposalShortId>,
    pub(crate) uncles: Vec<UncleBlockView>,
    pub(in crate::runtime) total_size: usize,
}

/// Shared immutable facts across both stages of one template build pass
/// (`TemplateDraft` -> `FittedTemplate`).
struct TemplateContext<'a> {
    assembler: &'a BlockAssembler,
    snapshot: &'a Snapshot,
    epoch: EpochExt,
    cellbase: TransactionView,
    extension: Option<packed::Bytes>,
    prune: CandidateUnclePrune,
}

/// Initial block-template draft owned by one build pass of
/// `authority::template::Driver`.
///
/// Consuming [`TemplateDraft::fit_proposals`] transitions to
/// [`FittedTemplate`], encoding the build order
/// (`begin_template -> fit_proposals -> calc_dao -> finish`) in types so
/// calling `finish` before fitting or fitting twice is impossible to express.
pub(in crate::runtime) struct TemplateDraft<'a> {
    context: TemplateContext<'a>,
    budget: OptionalContentBudget,
    prepared_uncles: Vec<UncleBlockView>,
}

impl<'a> TemplateDraft<'a> {
    pub(in crate::runtime) fn proposal_slots(&self) -> usize {
        self.budget.proposal_slots()
    }

    /// Fit `proposals` and compatible candidate uncles into this block's byte
    /// budget, consuming the draft and returning a [`FittedTemplate`] carrying
    /// the remaining transaction packing limits.
    pub(in crate::runtime) fn fit_proposals(
        self,
        proposals: Vec<ProposalShortId>,
    ) -> Result<FittedTemplate<'a>, BlockAssemblerError> {
        let optional = self
            .budget
            .fit_uncles(self.context.snapshot, proposals, self.prepared_uncles)
            .ok_or(BlockAssemblerError::Overflow)?;
        let tx_bytes = self
            .budget
            .remaining_tx_bytes(&optional)
            .ok_or(BlockAssemblerError::Overflow)?;
        let tx_cycles = self.context.snapshot.consensus().max_block_cycles();
        Ok(FittedTemplate {
            context: self.context,
            optional,
            tx_bytes,
            tx_cycles,
        })
    }
}

/// Block template after proposals and uncles have been fitted against the
/// block byte budget, exposing remaining transaction limits, DAO validation,
/// and finalization.
pub(in crate::runtime) struct FittedTemplate<'a> {
    context: TemplateContext<'a>,
    optional: FittedOptionalContent,
    tx_bytes: usize,
    tx_cycles: u64,
}

impl FittedTemplate<'_> {
    /// Remaining `(serialized_bytes, cycles)` capacity available for packed transactions.
    pub(in crate::runtime) fn tx_limits(&self) -> (usize, u64) {
        (self.tx_bytes, self.tx_cycles)
    }

    pub(in crate::runtime) fn cellbase_hash(&self) -> [u8; 32] {
        self.context.cellbase.witness_hash().unpack()
    }

    pub(crate) fn calc_dao(
        &self,
        owners: &mut Vec<Arc<crate::core::entry::Entry>>,
    ) -> Result<packed::Byte32, AnyError> {
        BlockAssembler::calc_dao(
            self.context.snapshot,
            &self.context.epoch,
            self.context.cellbase.clone(),
            owners,
            &self.context.assembler.cell_liveness_memo,
        )
    }

    pub(crate) fn finish(
        self,
        selected: &[Arc<crate::core::entry::Entry>],
        dao: packed::Byte32,
        source: crate::core::capture::TemplateSource,
    ) -> Result<(Arc<CurrentTemplate>, CandidateUnclePrune), BlockAssemblerError> {
        let work_id = BlockAssembler::next_work_id(&self.context.assembler.work_id)?;
        let current = CurrentTemplate::build(
            TemplateWork {
                snapshot: self.context.snapshot,
                epoch: &self.context.epoch,
                cellbase: self.context.cellbase,
                extension: self.context.extension,
                work_id,
                dao,
                current_time: unix_time_as_millis(),
            },
            selected,
            &self.optional,
            source,
        )?;
        Ok((Arc::new(current), self.context.prune))
    }
}

/// Block generator
#[derive(Clone)]
pub struct BlockAssembler {
    pub(in crate::runtime) config: Arc<BlockAssemblerConfig>,
    pub(in crate::runtime) work_id: Arc<AtomicU64>,
    /// Bounded optional uncle cache. Preparation clones its bounded candidate
    /// snapshot under this short synchronous lock and performs chain lookups
    /// after releasing it. Pruning occurs only during a successful template
    /// publication.
    pub(in crate::runtime) candidate_uncles: Arc<Mutex<CandidateUncles>>,
    /// Published template and its validated source, absent until first publication.
    /// Readers clone the inner `Arc` under a read lock; updaters build without
    /// holding the lock, then swap the `Arc` under a write lock.
    pub(in crate::runtime) current: Arc<RwLock<Option<Arc<CurrentTemplate>>>>,
    /// Shared per-tip memo of chain-cell liveness for `calc_dao`. Its short
    /// synchronous critical sections never cross `.await`.
    pub(in crate::runtime) cell_liveness_memo: Arc<Mutex<CellLivenessMemo>>,
    poster: Option<Arc<Client<HttpConnector, Full<bytes::Bytes>>>>,
}

impl BlockAssembler {
    pub(in crate::runtime) fn max_block_bytes(
        snapshot: &Snapshot,
    ) -> Result<usize, BlockAssemblerError> {
        usize::try_from(snapshot.consensus().max_block_bytes())
            .map_err(|_| BlockAssemblerError::Overflow)
    }

    pub(in crate::runtime) fn next_epoch(
        snapshot: &Snapshot,
    ) -> Result<EpochExt, BlockAssemblerError> {
        snapshot
            .consensus()
            .next_epoch_ext(snapshot.tip_header(), &snapshot.borrow_as_data_loader())
            .map(|ext| ext.epoch())
            .ok_or(BlockAssemblerError::MissingTipEpoch)
    }

    /// Construct new block generator
    pub fn new(config: BlockAssemblerConfig, snapshot: Arc<Snapshot>) -> Result<Self, AnyError> {
        block_offload(|| {
            let current_epoch = Self::next_epoch(&snapshot)?;

            let work_id = AtomicU64::new(0);
            let cell_liveness_memo = Arc::new(Mutex::new(CellLivenessMemo::for_block_bytes(
                Self::max_block_bytes(&snapshot)?,
            )));
            Self::validate_initial_template(
                &config,
                &work_id,
                snapshot,
                &current_epoch,
                &cell_liveness_memo,
            )?;
            let poster = (!config.notify.is_empty()).then(|| {
                Arc::new(
                    Client::builder(hyper_util::rt::TokioExecutor::new())
                        .build(HttpConnector::new()),
                )
            });
            Ok(Self {
                config: Arc::new(config),
                work_id: Arc::new(work_id),
                candidate_uncles: Arc::new(Mutex::new(CandidateUncles::new())),
                current: Arc::new(RwLock::new(None)),
                cell_liveness_memo,
                poster,
            })
        })
    }

    /// Validate an empty template before the driver starts, preserving
    /// initialization errors and consuming the initial work ID. Only the driver
    /// can pair a template with a source for publication.
    fn validate_initial_template(
        config: &BlockAssemblerConfig,
        work_id: &AtomicU64,
        snapshot: Arc<Snapshot>,
        current_epoch: &EpochExt,
        memo: &Mutex<CellLivenessMemo>,
    ) -> Result<(), AnyError> {
        let cellbase = Self::build_cellbase(config, &snapshot)?;
        let extension = Self::build_extension(&snapshot)?;
        let fixed_size =
            Self::basic_block_size(cellbase.data(), &[], iter::empty(), extension.as_ref());
        if fixed_size > Self::max_block_bytes(&snapshot)? {
            return Err(BlockAssemblerError::Overflow.into());
        }

        let mut empty = Vec::new();
        let _ = Self::calc_dao(&snapshot, current_epoch, cellbase, &mut empty, memo)?;
        let _ = Self::next_work_id(work_id)?;
        let _ = CurrentTemplate::header_bounds(&snapshot, unix_time_as_millis())?;
        Ok(())
    }

    /// Begin staging one template build for `(snapshot, view)`, reusing
    /// view-scoped cellbase and extension payloads when `self.current` matches
    /// `view`.
    pub(in crate::runtime) fn begin_template<'a>(
        &'a self,
        snapshot: &'a Snapshot,
        view: u64,
    ) -> Result<TemplateDraft<'a>, AnyError> {
        let epoch = Self::next_epoch(snapshot)?;
        let (prepared_uncles, prune) = self
            .prepare_uncles(snapshot, &epoch)
            .map_err(|error| ckb_error::OtherError::new(format!("uncle preparation: {error:?}")))?;
        let reused = {
            let current = self.current.read();
            current
                .as_ref()
                .filter(|current| current.source.view() == view)
                .map(|current| (current.cellbase.clone(), current.extension.clone()))
        };
        let (cellbase, extension) = match reused {
            Some(parts) => parts,
            None => (
                Self::build_cellbase(&self.config, snapshot)?,
                Self::build_extension(snapshot)?,
            ),
        };
        let maximum_bytes = Self::max_block_bytes(snapshot)?;
        let fixed_size =
            Self::basic_block_size(cellbase.data(), &[], iter::empty(), extension.as_ref());
        let budget = OptionalContentBudget::new(snapshot, fixed_size, maximum_bytes)
            .ok_or(BlockAssemblerError::Overflow)?;
        Ok(TemplateDraft {
            context: TemplateContext {
                assembler: self,
                snapshot,
                epoch,
                cellbase,
                extension,
                prune,
            },
            budget,
            prepared_uncles,
        })
    }

    pub(in crate::runtime) fn insert_uncle(
        &self,
        uncle: BoundedCandidateUncle,
    ) -> Result<bool, CandidateUncleMutationError> {
        self.candidate_uncles.lock().try_insert_bounded(uncle)
    }

    pub(in crate::runtime) fn current_view(&self) -> Option<u64> {
        self.current
            .read()
            .as_ref()
            .map(|current| current.source.view())
    }

    pub(in crate::runtime) fn update_interval_millis(&self) -> u64 {
        self.config.update_interval_millis
    }

    pub(in crate::runtime) fn publish_template(
        &self,
        prune: CandidateUnclePrune,
        current: &Arc<CurrentTemplate>,
    ) -> Result<(Vec<UncleBlockView>, Option<Arc<CurrentTemplate>>), CandidateUnclePrune> {
        // Lock order: `candidate_uncles -> current`. Returned payloads drop after unlock.
        let mut uncles = self.candidate_uncles.lock();
        let pruned = uncles.try_prune(prune)?;
        Ok((pruned, self.current.write().replace(Arc::clone(current))))
    }

    pub(in crate::runtime) fn next_work_id(
        work_id: &AtomicU64,
    ) -> Result<u64, BlockAssemblerError> {
        work_id
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
                value.checked_add(1)
            })
            .map_err(|_| BlockAssemblerError::CounterExhausted("work id"))
    }

    pub(in crate::runtime) fn build_cellbase_witness(
        config: &BlockAssemblerConfig,
        snapshot: &Snapshot,
    ) -> CellbaseWitness {
        let hash_type: ScriptHashType = config.hash_type.into();
        let cellbase_lock = Script::new_builder()
            .args(config.args.as_bytes())
            .code_hash(&config.code_hash)
            .hash_type(hash_type)
            .build();
        let tip = snapshot.tip_header();

        let mut message = vec![];
        if let Some(version) = snapshot.compute_versionbits(tip) {
            message.extend_from_slice(&version.to_le_bytes());
            message.extend_from_slice(b" ");
        }
        if config.use_binary_version_as_message_prefix {
            message.extend_from_slice(config.binary_version.as_bytes());
        }
        if !config.message.is_empty() {
            message.extend_from_slice(b" ");
            message.extend_from_slice(config.message.as_bytes());
        }

        CellbaseWitness::new_builder()
            .lock(cellbase_lock)
            .message(message)
            .build()
    }

    /// Miner mined block H(c), the block reward will be finalized at H(c + w_far + 1).
    /// Miner specify own lock in cellbase witness.
    /// The cellbase have only one output,
    /// miner should collect the block reward for finalize target H(max(0, c - w_far - 1))
    pub(in crate::runtime) fn build_cellbase(
        config: &BlockAssemblerConfig,
        snapshot: &Snapshot,
    ) -> Result<TransactionView, AnyError> {
        let tip = snapshot.tip_header();
        let candidate_number = tip
            .number()
            .checked_add(1)
            .ok_or(BlockAssemblerError::Overflow)?;
        let cellbase_witness = Self::build_cellbase_witness(config, snapshot);

        let (target_lock, block_reward) =
            RewardCalculator::new(snapshot.consensus(), snapshot).block_reward_to_finalize(tip)?;
        let input = CellInput::new_cellbase_input(candidate_number);
        let output = CellOutput::new_builder()
            .capacity(block_reward.total)
            .lock(target_lock)
            .build();

        let witness = cellbase_witness.as_bytes();
        let no_finalization_target =
            candidate_number <= snapshot.consensus().finalization_delay_length();
        let tx_builder = TransactionBuilder::default().input(input).witness(witness);
        let insufficient_reward_to_create_cell = output.is_lack_of_capacity(Capacity::zero())?;
        if no_finalization_target || insufficient_reward_to_create_cell {
            Ok(tx_builder.build())
        } else {
            Ok(tx_builder
                .output(output)
                .output_data(Bytes::default())
                .build())
        }
    }

    pub(in crate::runtime) fn build_extension(
        snapshot: &Snapshot,
    ) -> Result<Option<packed::Bytes>, AnyError> {
        let tip_header = snapshot.tip_header();
        // The use of the epoch number of the tip here leads to an off-by-one bug,
        // so be careful, it needs to be preserved for consistency reasons and not fixed directly.
        let mmr_activate = snapshot
            .consensus()
            .rfc0044_active(tip_header.epoch().number());
        if mmr_activate {
            let chain_root = snapshot
                .chain_root_mmr(tip_header.number())
                .get_root()
                .map_err(|e| InternalErrorKind::MMR.other(e))?;
            let bytes = chain_root.calc_mmr_hash().as_bytes().into();
            Ok(Some(bytes))
        } else {
            Ok(None)
        }
    }

    pub(in crate::runtime) fn prepare_uncles(
        &self,
        snapshot: &Snapshot,
        current_epoch: &EpochExt,
    ) -> Result<(Vec<UncleBlockView>, CandidateUnclePrune), CandidateUncleMutationError> {
        // Capture only the bounded candidate values and exact source version
        // while holding the cache lock. Chain lookups and selection then run
        // on the detached snapshot without retaining mutation authority.
        let candidates = self.candidate_uncles.lock().try_snapshot()?;
        candidates.prepare_uncles(snapshot, current_epoch)
    }

    /// Keep proposal selection live even when miners omit optional uncles.
    ///
    /// Pending transactions are selected as top-level proposals first. Any
    /// template uncle carrying one of those short ids is omitted from this
    /// template so the proposal remains present if a miner drops optional
    /// uncles. Descendants of an omitted uncle are also omitted unless
    /// their parent is independently known on the main chain or as an already
    /// embedded uncle.
    fn fit_uncles(
        snapshot: &Snapshot,
        uncles: Vec<UncleBlockView>,
        proposals: &[ProposalShortId],
        slots: usize,
    ) -> Vec<UncleBlockView> {
        if uncles.is_empty() || slots == 0 {
            return Vec::new();
        }
        let proposals: HashSet<_> = proposals.iter().collect();
        let mut included = HashSet::with_capacity(uncles.len().min(slots));
        uncles
            .into_iter()
            .filter(|uncle| {
                if uncle
                    .data()
                    .proposals()
                    .into_iter()
                    .any(|id| proposals.contains(&id))
                {
                    return false;
                }
                let parent = uncle.header().parent_hash();
                let connected = included.contains(&parent)
                    || snapshot.is_main_chain(&parent)
                    || snapshot.is_uncle(&parent);
                if connected {
                    included.insert(uncle.hash());
                }
                connected
            })
            .take(slots)
            .collect()
    }

    pub(in crate::runtime) fn basic_block_size<'a>(
        cellbase: Transaction,
        uncles: &[UncleBlockView],
        proposals: impl Iterator<Item = &'a ProposalShortId>,
        extension_opt: Option<&packed::Bytes>,
    ) -> usize {
        let empty_dao = packed::Byte32::default();
        let raw_header = packed::RawHeader::new_builder().dao(empty_dao).build();
        let header = packed::Header::new_builder().raw(raw_header).build();
        let block = if let Some(extension) = extension_opt {
            packed::BlockV1::new_builder()
                .header(header)
                .transactions(vec![cellbase])
                .uncles(uncles.iter().map(|u| u.data()).collect::<Vec<_>>())
                .proposals(proposals.cloned().collect::<Vec<_>>())
                .extension(extension.clone())
                .build()
                .as_v0()
        } else {
            packed::Block::new_builder()
                .header(header)
                .transactions(vec![cellbase])
                .uncles(uncles.iter().map(|u| u.data()).collect::<Vec<_>>())
                .proposals(proposals.cloned().collect::<Vec<_>>())
                .build()
        };
        block.serialized_size_without_uncle_proposals()
    }
}
