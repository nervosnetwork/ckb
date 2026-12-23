//! Test and `feature = "internal"` packing selection constructors and helpers.

use super::{Selection, TemplatePackingLimits};
use crate::{
    TxEntry,
    core::{
        capture::DependencyFacts,
        entry::{self as model, Error},
        graph::GraphError as PackingError,
    },
};
use ckb_snapshot::Snapshot;
use std::sync::Arc;

impl<'a> Selection<'a> {
    pub(crate) fn new(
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

impl Selection<'_> {
    pub(crate) fn pack_transactions(
        &self,
        limits: TemplatePackingLimits,
    ) -> Result<Vec<TxEntry>, PackingError> {
        let candidates = self.candidates();
        let packed = self.pack_indices(limits)?;
        Ok(packed
            .selected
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
