use crate::{Status, StatusCode};
use ckb_types::{core, packed};

pub struct BlockUnclesVerifier {}

impl BlockUnclesVerifier {
    pub(crate) fn verify(
        block: &packed::CompactBlock,
        indexes: &[u32],
        uncles: &[core::UncleBlockView],
    ) -> Status {
        let expected_uncles = block.uncles();
        let expected_ids: Vec<packed::Byte32> = indexes
            .iter()
            .filter_map(|index| expected_uncles.get(*index as usize))
            .collect();

        if expected_ids.len() != uncles.len() {
            return StatusCode::BlockUnclesLengthIsUnmatchedWithPendingCompactBlock.with_context(
                format!(
                    "Expected({}) != actual({})",
                    expected_ids.len(),
                    uncles.len(),
                ),
            );
        }

        for (expected_id, uncle) in expected_ids.into_iter().zip(uncles) {
            let hash = uncle.hash();
            if hash != expected_id {
                return StatusCode::BlockUnclesAreUnmatchedWithPendingCompactBlock
                    .with_context(format!("Expected({expected_id}) != actual({hash})"));
            }
            let proposals_hash = uncle.data().as_reader().calc_proposals_hash();
            let expected_proposals_hash = uncle.data().header().raw().proposals_hash();
            if proposals_hash != expected_proposals_hash {
                return StatusCode::BlockUnclesAreUnmatchedWithPendingCompactBlock.with_context(
                    format!(
                        "Uncle({hash}) proposals_hash mismatch: expected({expected_proposals_hash}) != actual({proposals_hash})"
                    ),
                );
            }
        }

        Status::ok()
    }
}
