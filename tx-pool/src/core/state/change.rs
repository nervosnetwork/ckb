//! Immutable owner-edit data types passed into [`super::AuthorityState`].
//!
//! Sealed constructors on [`OwnerEdit`] enforce legal owner transitions by
//! construction while remaining completely independent of how derived indexes
//! (`accounting`, `descendants`, `waiters`) react to those changes.

use crate::{
    core::{
        entry::{Accepted, Aggregate, Entry, Error, Status},
        ranks::EvictionKey,
    },
    util::FastHashSet,
};
use std::{collections::BTreeSet, sync::Arc};

pub(super) enum OwnerTransition {
    Insert(Arc<Entry>),
    Remove(Arc<Entry>),
    /// Any `Some -> Some` transition where at most one side is `Accepted`.
    Replace {
        before: Arc<Entry>,
        after: Arc<Entry>,
    },
    /// Promote `None` or a non-`Accepted` owner into `Accepted` with its
    /// precomputed inclusive ancestor aggregate, proposal status, and optional
    /// precomputed strict live ancestors for O(A) descendant updates.
    Admit {
        before: Option<Arc<Entry>>,
        after: Arc<Entry>,
        ancestors: Aggregate,
        status: Status,
        strict_ancestors: Option<FastHashSet<[u8; 32]>>,
    },
    /// The sole legal `Accepted -> Accepted` transition: adjust live pool
    /// parents while keeping transaction, arrival, source, resolution, fee,
    /// size, cycles, timestamp and proposal status identical by construction.
    UpdateAcceptedParents {
        before: Arc<Entry>,
        after: Arc<Entry>,
    },
}

/// One validated owner transition passed into `AuthorityState::apply_edits`.
///
/// Sealed constructors derive the owner hash directly from the entries and make
/// arbitrary `Accepted -> Accepted` drift unrepresentable: accepted owners can
/// only adjust live pool parents via [`OwnerEdit::update_accepted_parents`].
pub(crate) struct OwnerEdit {
    pub(crate) hash: [u8; 32],
    pub(super) transition: OwnerTransition,
}

impl OwnerEdit {
    pub(crate) fn insert(after: Arc<Entry>) -> Self {
        Self {
            hash: after.hash_bytes(),
            transition: OwnerTransition::Insert(after),
        }
    }

    pub(crate) fn remove(before: Arc<Entry>) -> Self {
        Self {
            hash: before.hash_bytes(),
            transition: OwnerTransition::Remove(before),
        }
    }

    pub(crate) fn replace(before: Arc<Entry>, after: Arc<Entry>) -> Result<Self, Error> {
        let hash = before.hash_bytes();
        if hash != after.hash_bytes() {
            return Err(Error::Fault("edit hash mismatch"));
        }
        if before.accepted().is_some() && after.accepted().is_some() {
            return Err(Error::Fault("illegal accepted-to-accepted replacement"));
        }
        Ok(Self {
            hash,
            transition: OwnerTransition::Replace { before, after },
        })
    }

    #[cfg(test)]
    pub(crate) fn from_pair(
        before: Option<Arc<Entry>>,
        after: Option<Arc<Entry>>,
    ) -> Result<Option<Self>, Error> {
        match (before, after) {
            (None, None) => Ok(None),
            (None, Some(after)) => Ok(Some(Self::insert(after))),
            (Some(before), None) => Ok(Some(Self::remove(before))),
            (Some(before), Some(after)) if Arc::ptr_eq(&before, &after) => Ok(None),
            (Some(before), Some(after)) => Self::replace(before, after).map(Some),
        }
    }

    pub(crate) fn admit(
        before: Option<Arc<Entry>>,
        after: Arc<Entry>,
        ancestors: Aggregate,
        status: Status,
        strict_ancestors: Option<FastHashSet<[u8; 32]>>,
    ) -> Result<Self, Error> {
        let hash = after.hash_bytes();
        if before.as_ref().is_some_and(|b| b.hash_bytes() != hash) {
            return Err(Error::Fault("edit hash mismatch"));
        }
        if before.as_deref().and_then(Entry::accepted).is_some() || after.accepted().is_none() {
            return Err(Error::Fault("illegal admission transition"));
        }
        Ok(Self {
            hash,
            transition: OwnerTransition::Admit {
                before,
                after,
                ancestors,
                status,
                strict_ancestors: strict_ancestors.filter(|set| !set.is_empty()),
            },
        })
    }

    pub(crate) fn update_accepted_parents(
        before: Arc<Entry>,
        parents: BTreeSet<[u8; 32]>,
    ) -> Result<Self, Error> {
        let after = before.try_with_parents(parents)?;
        Ok(Self {
            hash: before.hash_bytes(),
            transition: OwnerTransition::UpdateAcceptedParents { before, after },
        })
    }

    pub(crate) fn before_arc(&self) -> Option<&Arc<Entry>> {
        match &self.transition {
            OwnerTransition::Insert(_) => None,
            OwnerTransition::Remove(before)
            | OwnerTransition::Replace { before, .. }
            | OwnerTransition::UpdateAcceptedParents { before, .. } => Some(before),
            OwnerTransition::Admit { before, .. } => before.as_ref(),
        }
    }

    pub(crate) fn after_arc(&self) -> Option<&Arc<Entry>> {
        match &self.transition {
            OwnerTransition::Remove(_) => None,
            OwnerTransition::Insert(after)
            | OwnerTransition::Replace { after, .. }
            | OwnerTransition::Admit { after, .. }
            | OwnerTransition::UpdateAcceptedParents { after, .. } => Some(after),
        }
    }

    pub(crate) fn before(&self) -> Option<&Entry> {
        self.before_arc().map(Arc::as_ref)
    }

    pub(crate) fn after(&self) -> Option<&Entry> {
        self.after_arc().map(Arc::as_ref)
    }

    pub(crate) fn before_accepted(&self) -> Option<&Accepted> {
        self.before().and_then(Entry::accepted)
    }

    pub(crate) fn after_accepted(&self) -> Option<&Accepted> {
        self.after().and_then(Entry::accepted)
    }

    pub(crate) fn affects_accepted(&self) -> bool {
        self.before_accepted().is_some() || self.after_accepted().is_some()
    }

    pub(in crate::core) fn ancestors(&self) -> Option<Aggregate> {
        match self.transition {
            OwnerTransition::Admit { ancestors, .. } => Some(ancestors),
            _ => None,
        }
    }

    pub(super) fn take_strict_ancestors(&mut self) -> Option<FastHashSet<[u8; 32]>> {
        match &mut self.transition {
            OwnerTransition::Admit {
                strict_ancestors, ..
            } => strict_ancestors.take(),
            _ => None,
        }
    }

    pub(crate) fn is_parent_update(&self) -> bool {
        matches!(
            self.transition,
            OwnerTransition::UpdateAcceptedParents { .. }
        )
    }

    pub(crate) fn retires_accepted(&self) -> bool {
        self.before_accepted().is_some() && self.after_accepted().is_none()
    }
}

/// Stack-first batch of owner edits carrying an optional eviction boundary hint.
/// Keeping `One` and `Many` as disjoint enum variants keeps `EditBatch` compact
/// on the single-owner fast path with zero heap allocation.
pub(crate) enum EditBatch {
    One(OwnerEdit),
    Many {
        edits: Vec<OwnerEdit>,
        first_pending: Option<EvictionKey>,
    },
}

impl From<OwnerEdit> for EditBatch {
    fn from(edit: OwnerEdit) -> Self {
        Self::One(edit)
    }
}

impl From<Vec<OwnerEdit>> for EditBatch {
    fn from(edits: Vec<OwnerEdit>) -> Self {
        Self::many(edits)
    }
}

impl EditBatch {
    pub(crate) fn many(edits: Vec<OwnerEdit>) -> Self {
        Self::many_with_first_pending(edits, None)
    }

    pub(crate) fn many_with_first_pending(
        edits: Vec<OwnerEdit>,
        first_pending: Option<EvictionKey>,
    ) -> Self {
        Self::Many {
            edits,
            first_pending,
        }
    }

    pub(crate) fn as_slice(&self) -> &[OwnerEdit] {
        match self {
            Self::One(edit) => std::slice::from_ref(edit),
            Self::Many { edits, .. } => edits,
        }
    }

    pub(super) fn as_mut_slice(&mut self) -> &mut [OwnerEdit] {
        match self {
            Self::One(edit) => std::slice::from_mut(edit),
            Self::Many { edits, .. } => edits,
        }
    }
}
