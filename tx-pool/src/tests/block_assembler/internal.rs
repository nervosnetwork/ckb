//! Cross-crate `feature = "internal"` and test-only candidate-uncle fixtures
//! isolated outside production source files.

use crate::runtime::block_assembler::{
    CandidateUncleMutationError, CandidateUnclePrune, CandidateUncles,
};
use ckb_snapshot::Snapshot;
use ckb_types::core::{EpochExt, UncleBlockView};

impl CandidateUncles {
    /// Get uncles from snapshot and current states.
    pub(in crate::runtime) fn prepare_uncles(
        &self,
        snapshot: &Snapshot,
        current_epoch_ext: &EpochExt,
    ) -> Result<(Vec<UncleBlockView>, CandidateUnclePrune), CandidateUncleMutationError> {
        self.try_snapshot()?
            .prepare_uncles(snapshot, current_epoch_ext)
    }

    /// Exercise the complete successful-publication behavior from a
    /// cross-crate test without exposing internal read-only preparation or
    /// version-checked pruning primitives in production builds.
    #[cfg(feature = "internal")]
    #[doc(hidden)]
    pub fn prepare_and_commit_for_test(
        &mut self,
        snapshot: &Snapshot,
        current_epoch_ext: &EpochExt,
    ) -> Option<Vec<UncleBlockView>> {
        let (selected, prune) = self.prepare_uncles(snapshot, current_epoch_ext).ok()?;
        self.try_prune(prune).ok()?;
        Some(selected)
    }
}
