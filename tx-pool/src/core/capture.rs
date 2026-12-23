//! Coherent read-only capture and template-selection facts decoupled from
//! live `AuthorityState` locks and `TemplateDriver`.

use super::entry::Entry;
use ckb_snapshot::Snapshot;
use ckb_verification::cache::ScriptVerificationProof;
use std::sync::{Arc, Weak};

/// Independent proofs from the same cut as the accepted owners. An
/// uncertified relationship must be derived from the captured bodies.
#[derive(Clone, Copy, Default)]
pub(crate) struct DependencyFacts {
    pub(crate) no_pool_parents: bool,
    pub(crate) no_spent_deps: bool,
}

/// Coherent snapshot of owners without retaining any authority lock.
pub(crate) struct Captured {
    pub(crate) view: u64,
    pub(crate) snapshot: Arc<Snapshot>,
    pub(crate) owners: Vec<Arc<Entry>>,
    pub(crate) accepted_count: usize,
    pub(crate) proposed_count: usize,
    pub(crate) accepted_revision: u64,
    pub(crate) accepted_detach_revision: u64,
    pub(crate) proposed_revision: u64,
    pub(crate) dependencies: DependencyFacts,
}

/// Validity follows the lifecycle and selected transaction/proposal owners.
/// When `removal_revision` matches `AuthorityState::accepted_detach_revision`,
/// no previously accepted owner could have been removed or replaced, enabling
/// O(1) validation without scanning `selected_owners`.
pub(crate) struct TemplateSource {
    pub(crate) view: u64,
    pub(in crate::core) removal_revision: u64,
    pub(crate) selected_owners: Vec<([u8; 32], Weak<Entry>)>,
}

impl TemplateSource {
    pub(crate) fn view(&self) -> u64 {
        self.view
    }

    /// Build template validity sources and script proofs directly from the
    /// disjoint proposal (`Pending`) and final selected (`Proposed`) owners.
    pub(crate) fn from_selected<'s>(
        view: u64,
        removal_revision: u64,
        proposal_owners: impl IntoIterator<Item = &'s Arc<Entry>>,
        selected: &[Arc<Entry>],
    ) -> (Self, Vec<ScriptVerificationProof>) {
        let proposal_iter = proposal_owners.into_iter();
        let mut selected_owners =
            Vec::with_capacity(proposal_iter.size_hint().0.saturating_add(selected.len()));
        for owner in proposal_iter {
            selected_owners.push((owner.hash_bytes(), Arc::downgrade(owner)));
        }
        let mut proofs = Vec::with_capacity(selected.len());
        for owner in selected {
            if let Some(proof) = owner.accepted().and_then(|a| a.scripts.proof()) {
                proofs.push(proof);
            }
            selected_owners.push((owner.hash_bytes(), Arc::downgrade(owner)));
        }
        (
            Self {
                view,
                removal_revision,
                selected_owners,
            },
            proofs,
        )
    }
}
