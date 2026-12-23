//! Published block template state and direct JSON-RPC assembly.

use crate::{
    block_assembler::FittedOptionalContent,
    core::{capture::TemplateSource, entry::Entry},
    error::BlockAssemblerError,
};
use ckb_jsonrpc_types::{
    BlockTemplate as JsonBlockTemplate, CellbaseTemplate, TransactionTemplate, UncleTemplate,
};
use ckb_snapshot::Snapshot;
use ckb_types::{
    core::{BlockNumber, EpochExt, TransactionView, UncleBlockView},
    packed::{Byte32, Bytes},
};
use std::sync::Arc;

pub(crate) struct CurrentTemplate {
    pub(crate) json: JsonBlockTemplate,
    pub(crate) cellbase: TransactionView,
    pub(crate) extension: Option<Bytes>,
    pub(crate) source: TemplateSource,
}

pub(crate) struct TemplateWork<'a> {
    pub(crate) snapshot: &'a Snapshot,
    pub(crate) epoch: &'a EpochExt,
    pub(crate) cellbase: TransactionView,
    pub(crate) extension: Option<Bytes>,
    pub(crate) work_id: u64,
    pub(crate) dao: Byte32,
    pub(crate) current_time: u64,
}

impl CurrentTemplate {
    /// Validate candidate block header bounds (number, monotonic timestamp,
    /// uncle limit) for `snapshot` and `current_time`.
    pub(crate) fn header_bounds(
        snapshot: &Snapshot,
        current_time: u64,
    ) -> Result<(BlockNumber, u64, u64), BlockAssemblerError> {
        let current_time = current_time.max(
            snapshot
                .tip_header()
                .timestamp()
                .checked_add(1)
                .ok_or(BlockAssemblerError::Overflow)?,
        );
        let candidate_number = snapshot
            .tip_header()
            .number()
            .checked_add(1)
            .ok_or(BlockAssemblerError::Overflow)?;
        let uncles_count_limit = u64::try_from(snapshot.consensus().max_uncles_num())
            .map_err(|_| BlockAssemblerError::Overflow)?;
        Ok((candidate_number, uncles_count_limit, current_time))
    }

    /// Assemble the published JSON-RPC template directly from borrowed final
    /// accepted owners, proposals and uncles without cloning transaction views.
    pub(crate) fn build(
        work: TemplateWork<'_>,
        selected: &[Arc<Entry>],
        optional: &FittedOptionalContent,
        source: TemplateSource,
    ) -> Result<Self, BlockAssemblerError> {
        let TemplateWork {
            snapshot,
            epoch,
            cellbase,
            extension,
            work_id,
            dao,
            current_time,
        } = work;
        let (candidate_number, uncles_count_limit, current_time) =
            Self::header_bounds(snapshot, current_time)?;
        let consensus = snapshot.consensus();
        let transactions = selected
            .iter()
            .map(|owner| {
                let (transaction, cycles) = owner.template_tx();
                TransactionTemplate {
                    hash: transaction.hash_ref().into(),
                    required: false, // not supported by CKB
                    cycles: Some(cycles.into()),
                    depends: None, // not supported by CKB
                    data: transaction.data().into(),
                }
            })
            .collect();
        let json = JsonBlockTemplate {
            version: consensus.block_version().into(),
            compact_target: epoch.compact_target().into(),
            number: candidate_number.into(),
            epoch: epoch.number_with_fraction(candidate_number).into(),
            parent_hash: (&snapshot.tip_hash()).into(),
            cycles_limit: consensus.max_block_cycles().into(),
            bytes_limit: consensus.max_block_bytes().into(),
            uncles_count_limit: uncles_count_limit.into(),
            uncles: optional.uncles.iter().map(uncle_to_template).collect(),
            transactions,
            proposals: optional.proposals.iter().map(Into::into).collect(),
            cellbase: CellbaseTemplate {
                hash: cellbase.hash_ref().into(),
                cycles: None,
                data: cellbase.data().into(),
            },
            work_id: work_id.into(),
            dao: dao.into(),
            current_time: current_time.into(),
            extension: extension.as_ref().map(Into::into),
        };
        Ok(Self {
            json,
            cellbase,
            extension,
            source,
        })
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
