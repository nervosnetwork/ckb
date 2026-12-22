//! Block template header metadata, published state and direct JSON-RPC assembly.

use crate::{
    block_assembler::CheckedPositions, component::entry::TxEntry, error::BlockAssemblerError,
};
use ckb_jsonrpc_types::{
    BlockTemplate as JsonBlockTemplate, CellbaseTemplate, TransactionTemplate, UncleTemplate,
};
use ckb_snapshot::Snapshot;
use ckb_types::{
    core::{
        BlockNumber, Cycle, EpochExt, EpochNumberWithFraction, TransactionView, UncleBlockView,
        Version,
    },
    packed::{Byte32, Bytes, ProposalShortId},
};

pub(crate) struct BlockTemplate {
    pub(crate) version: Version,
    pub(crate) compact_target: u32,
    pub(crate) number: BlockNumber,
    pub(crate) epoch: EpochNumberWithFraction,
    pub(crate) parent_hash: Byte32,
    pub(crate) cycles_limit: Cycle,
    pub(crate) bytes_limit: u64,
    pub(crate) uncles_count_limit: u64,
    pub(crate) cellbase: TransactionView,
    pub(crate) work_id: u64,
    pub(crate) dao: Byte32,
    pub(crate) current_time: u64,
}

impl BlockTemplate {
    /// Construct mining work whose timestamp is strictly after its parent,
    /// using the caller's current time when it is later.
    pub(crate) fn new(
        snapshot: &Snapshot,
        current_epoch: &EpochExt,
        cellbase: TransactionView,
        work_id: u64,
        dao: Byte32,
        current_time: u64,
    ) -> Result<Self, BlockAssemblerError> {
        let current_time = current_time.max(
            snapshot
                .tip_header()
                .timestamp()
                .checked_add(1)
                .ok_or(BlockAssemblerError::Overflow)?,
        );
        let consensus = snapshot.consensus();
        let candidate_number = snapshot
            .tip_header()
            .number()
            .checked_add(1)
            .ok_or(BlockAssemblerError::Overflow)?;
        let uncles_count_limit =
            u64::try_from(consensus.max_uncles_num()).map_err(|_| BlockAssemblerError::Overflow)?;
        Ok(Self {
            version: consensus.block_version(),
            compact_target: current_epoch.compact_target(),
            number: candidate_number,
            epoch: current_epoch.number_with_fraction(candidate_number),
            parent_hash: snapshot.tip_hash(),
            cycles_limit: consensus.max_block_cycles(),
            bytes_limit: consensus.max_block_bytes(),
            uncles_count_limit,
            cellbase,
            work_id,
            dao,
            current_time,
        })
    }
}

pub(crate) struct CurrentTemplate {
    pub(crate) json: JsonBlockTemplate,
    pub(crate) cellbase: TransactionView,
    pub(crate) extension: Option<Bytes>,
    pub(crate) source: crate::authority::TemplateSource,
}

impl CurrentTemplate {
    /// Assemble the published JSON-RPC template directly from borrowed final
    /// transactions, proposals and uncles without cloning transaction views.
    pub(crate) fn build(
        template: BlockTemplate,
        extension: Option<Bytes>,
        selected: &[TxEntry],
        kept: &CheckedPositions,
        proposals: &[ProposalShortId],
        uncles: &[UncleBlockView],
        source: crate::authority::TemplateSource,
    ) -> Self {
        let mut transactions = Vec::with_capacity(kept.len());
        for pos in kept.iter() {
            if let Some(entry) = selected.get(pos) {
                let transaction = entry.transaction();
                transactions.push(TransactionTemplate {
                    hash: transaction.hash_ref().into(),
                    required: false, // not supported by CKB
                    cycles: Some(entry.cycles.into()),
                    depends: None, // not supported by CKB
                    data: transaction.data().into(),
                });
            }
        }
        let json = JsonBlockTemplate {
            version: template.version.into(),
            compact_target: template.compact_target.into(),
            number: template.number.into(),
            epoch: template.epoch.into(),
            parent_hash: (&template.parent_hash).into(),
            cycles_limit: template.cycles_limit.into(),
            bytes_limit: template.bytes_limit.into(),
            uncles_count_limit: template.uncles_count_limit.into(),
            uncles: uncles.iter().map(uncle_to_template).collect(),
            transactions,
            proposals: proposals.iter().map(Into::into).collect(),
            cellbase: cellbase_to_template(&template.cellbase),
            work_id: template.work_id.into(),
            dao: template.dao.into(),
            current_time: template.current_time.into(),
            extension: extension.as_ref().map(Into::into),
        };
        Self {
            json,
            cellbase: template.cellbase,
            extension,
            source,
        }
    }
}

fn uncle_to_template(uncle: &UncleBlockView) -> UncleTemplate {
    UncleTemplate {
        hash: (&uncle.hash()).into(),
        required: false,
        proposals: uncle
            .data()
            .proposals()
            .into_iter()
            .map(Into::into)
            .collect(),
        header: uncle.data().header().into(),
    }
}

fn cellbase_to_template(tx: &TransactionView) -> CellbaseTemplate {
    CellbaseTemplate {
        hash: tx.hash_ref().into(),
        cycles: None,
        data: tx.data().into(),
    }
}
