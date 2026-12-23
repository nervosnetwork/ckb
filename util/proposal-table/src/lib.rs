//! The CKB proposal history projection for two-step transaction confirmation.

use ckb_chain_spec::consensus::ProposalWindow;
use ckb_types::{
    core::BlockNumber,
    packed::{ProposalShortId, ProposalShortIdReader},
    prelude::Reader,
};
use imbl::OrdMap;
use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, Weak},
};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, Default)]
struct BandCounts {
    proposed: BlockNumber,
    gap: BlockNumber,
}

impl BandCounts {
    const fn is_empty(self) -> bool {
        self.proposed == 0 && self.gap == 0
    }

    const fn status(self) -> ProposalStatus {
        if self.proposed != 0 {
            ProposalStatus::Proposed
        } else if self.gap != 0 {
            ProposalStatus::Gap
        } else {
            ProposalStatus::Pending
        }
    }
}

/// A transaction's phase in one proposal-history projection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProposalStatus {
    /// No occurrence in either retained band.
    Pending,
    /// An occurrence in the Gap band, with none in the Proposed band.
    Gap,
    /// At least one occurrence in the Proposed band, regardless of Gap occurrences.
    Proposed,
}

/// Inline protocol identity. Packed accessors may share the complete block or
/// uncle backing; retaining them as index keys would make the memory bound
/// depend on an unrelated envelope instead of the fixed 10-byte short id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct ProposalKey([u8; 10]);

impl ProposalKey {
    fn from_packed(id: &ProposalShortId) -> Self {
        Self::from_reader(id.as_reader())
    }

    fn from_reader(id: ProposalShortIdReader<'_>) -> Self {
        let mut bytes = [0; 10];
        bytes.copy_from_slice(id.as_slice());
        Self(bytes)
    }

    fn sorted_unique(ids: impl IntoIterator<Item = ProposalShortId>) -> Vec<Self> {
        let mut ids = ids
            .into_iter()
            .map(|id| Self::from_packed(&id))
            .collect::<Vec<_>>();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    fn into_packed(self) -> ProposalShortId {
        ProposalShortId::new(self.0)
    }
}

#[derive(Debug)]
struct SuccessorDelta {
    origin: Weak<OrdMap<ProposalKey, BandCounts>>,
    changes: Box<[(ProposalKey, ProposalStatus, ProposalStatus)]>,
}

/// An immutable point-in-time projection of canonical proposal history.
///
/// Reference counts preserve repeated proposal ids across heights and across
/// the Gap/Proposed bands. `OrdMap` gives structural sharing, constant-time
/// snapshot cloning and deterministic logarithmic hostile-input work. The
/// consensus verifier does not consume this rebuildable projection.
#[derive(Clone, Debug)]
pub struct ProposalView {
    counts: Arc<OrdMap<ProposalKey, BandCounts>>,
    delta: Option<Arc<SuccessorDelta>>,
}

impl Default for ProposalView {
    fn default() -> Self {
        Self::from_counts(OrdMap::new())
    }
}

enum RawStatusChangesIter<'a, I>
where
    I: Iterator<Item = (&'a ProposalKey, &'a BandCounts)>,
{
    Empty,
    Delta(std::slice::Iter<'a, (ProposalKey, ProposalStatus, ProposalStatus)>),
    Merge {
        before: std::iter::Peekable<I>,
        after: std::iter::Peekable<I>,
    },
}

impl<'a, I> Iterator for RawStatusChangesIter<'a, I>
where
    I: Iterator<Item = (&'a ProposalKey, &'a BandCounts)>,
{
    type Item = (
        [u8; ProposalShortId::TOTAL_SIZE],
        ProposalStatus,
        ProposalStatus,
    );

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::Delta(iter) => iter.next().map(|&(id, old, new)| (id.0, old, new)),
            Self::Merge { before, after } => loop {
                let id = match (before.peek().copied(), after.peek().copied()) {
                    (Some((left, _)), Some((right, _))) => left.min(right),
                    (Some((id, _)), None) | (None, Some((id, _))) => id,
                    (None, None) => return None,
                };
                let old = before
                    .next_if(|(key, _)| *key == id)
                    .map_or(ProposalStatus::Pending, |(_, counts)| counts.status());
                let new = after
                    .next_if(|(key, _)| *key == id)
                    .map_or(ProposalStatus::Pending, |(_, counts)| counts.status());
                if old != new {
                    return Some((id.0, old, new));
                }
            },
        }
    }
}

impl ProposalView {
    fn from_counts(counts: OrdMap<ProposalKey, BandCounts>) -> Self {
        Self {
            counts: Arc::new(counts),
            delta: None,
        }
    }

    fn from_successor(
        counts: OrdMap<ProposalKey, BandCounts>,
        origin: &Self,
        changes: Box<[(ProposalKey, ProposalStatus, ProposalStatus)]>,
    ) -> Self {
        Self {
            counts: Arc::new(counts),
            delta: Some(Arc::new(SuccessorDelta {
                origin: Arc::downgrade(&origin.counts),
                changes,
            })),
        }
    }

    /// Constructs an exact view from materialized bands.
    pub fn new(
        gap: impl IntoIterator<Item = ProposalShortId>,
        set: impl IntoIterator<Item = ProposalShortId>,
    ) -> Self {
        let mut counts: OrdMap<ProposalKey, BandCounts> = OrdMap::new();
        for id in ProposalKey::sorted_unique(set) {
            let mut next = counts.get(&id).copied().unwrap_or_default();
            next.proposed = 1;
            counts.insert(id, next);
        }
        for id in ProposalKey::sorted_unique(gap) {
            let mut next = counts.get(&id).copied().unwrap_or_default();
            next.gap = 1;
            counts.insert(id, next);
        }
        Self::from_counts(counts)
    }

    /// Iterates ids with at least one occurrence in the Gap band.
    pub fn gap_ids(&self) -> impl Iterator<Item = ProposalShortId> + '_ {
        self.counts
            .iter()
            .filter(|(_, counts)| counts.gap != 0)
            .map(|(id, _)| id.into_packed())
    }

    /// Iterates ids with at least one occurrence in the Proposed band.
    pub fn proposed_ids(&self) -> impl Iterator<Item = ProposalShortId> + '_ {
        self.counts
            .iter()
            .filter(|(_, counts)| counts.proposed != 0)
            .map(|(id, _)| id.into_packed())
    }

    /// Iterates the exact retained id universe in deterministic order.
    pub fn ids(&self) -> impl Iterator<Item = ProposalShortId> + '_ {
        self.counts.keys().map(|id| id.into_packed())
    }

    /// Returns true if an id has any occurrence in the Proposed band.
    pub fn contains_proposed(&self, id: &ProposalShortId) -> bool {
        self.counts
            .get(&ProposalKey::from_packed(id))
            .is_some_and(|counts| counts.proposed != 0)
    }

    /// Returns true if an id has any occurrence in the Gap band.
    pub fn contains_gap(&self, id: &ProposalShortId) -> bool {
        self.counts
            .get(&ProposalKey::from_packed(id))
            .is_some_and(|counts| counts.gap != 0)
    }

    /// Projects an id with Proposed taking precedence over Gap.
    pub fn status(&self, id: &ProposalShortId) -> ProposalStatus {
        self.status_reader(id.as_reader())
    }

    /// Projects a borrowed id without retaining or copying its packed backing.
    pub fn status_reader(&self, id: ProposalShortIdReader<'_>) -> ProposalStatus {
        self.status_key(ProposalKey::from_reader(id))
    }

    fn status_key(&self, id: ProposalKey) -> ProposalStatus {
        self.counts.get(&id).copied().unwrap_or_default().status()
    }

    /// Iterates phase changes in id order as stack-owned raw 10-byte short IDs,
    /// avoiding per-ID `Bytes` allocations when callers only index fixed keys.
    pub fn status_changes_raw<'a>(
        &'a self,
        next: &'a Self,
        population: usize,
    ) -> Option<
        impl Iterator<
            Item = (
                [u8; ProposalShortId::TOTAL_SIZE],
                ProposalStatus,
                ProposalStatus,
            ),
        > + 'a,
    > {
        if self.counts.ptr_eq(&next.counts) {
            return Some(RawStatusChangesIter::Empty);
        }
        if let Some(delta) = &next.delta
            && self.same_identity(&delta.origin)
        {
            if delta.changes.len() > population.saturating_mul(4) {
                return None;
            }
            return Some(RawStatusChangesIter::Delta(delta.changes.iter()));
        }
        if self.counts.len().max(next.counts.len()) > population.saturating_mul(2) {
            return None;
        }
        // OrdMap::diff can skip an update at a shared leaf boundary. Merge the
        // entries directly; the sparse-change regression covers that boundary.
        Some(RawStatusChangesIter::Merge {
            before: self.counts.iter().peekable(),
            after: next.counts.iter().peekable(),
        })
    }

    /// Unbounded variant of [`Self::status_changes_raw`] for incremental
    /// projections that always update from the full phase delta.
    pub fn status_changes_all_raw<'a>(
        &'a self,
        next: &'a Self,
    ) -> impl Iterator<
        Item = (
            [u8; ProposalShortId::TOTAL_SIZE],
            ProposalStatus,
            ProposalStatus,
        ),
    > + 'a {
        if self.counts.ptr_eq(&next.counts) {
            return RawStatusChangesIter::Empty;
        }
        if let Some(delta) = &next.delta
            && self.same_identity(&delta.origin)
        {
            return RawStatusChangesIter::Delta(delta.changes.iter());
        }
        RawStatusChangesIter::Merge {
            before: self.counts.iter().peekable(),
            after: next.counts.iter().peekable(),
        }
    }

    /// Iterates phase changes in id order, ignoring counts within one phase.
    /// Direct successor transitions carry an exact precomputed delta bounded by
    /// the changing heights; other pairs scan at most twice the caller's
    /// population in each view. Returns `None` when the caller should query its
    /// smaller population by id. Shared unchanged views need no scan and are
    /// accepted even with a zero limit.
    pub fn status_changes<'a>(
        &'a self,
        next: &'a Self,
        population: usize,
    ) -> Option<impl Iterator<Item = (ProposalShortId, ProposalStatus, ProposalStatus)> + 'a> {
        self.status_changes_raw(next, population)
            .map(|iter| iter.map(|(id, old, new)| (ProposalKey(id).into_packed(), old, new)))
    }

    /// Creates a temporary lookup for repeated phase queries against this view.
    ///
    /// A compact sorted copy avoids repeatedly traversing persistent tree nodes
    /// when there are at least as many queries as retained ids. It holds at most
    /// `expected_queries` inline keys and phases; smaller reads use the tree.
    /// The hint affects cost only, and every lookup keeps this snapshot's meaning.
    /// Inputs are borrowed readers; looking up an id requires no owned short id.
    pub fn status_lookup(
        &self,
        expected_queries: usize,
    ) -> impl Fn(ProposalShortIdReader<'_>) -> ProposalStatus + '_ {
        let flat = (self.counts.len() <= expected_queries && expected_queries != 0).then(|| {
            self.counts
                .iter()
                .map(|(id, counts)| (*id, counts.status()))
                .collect::<Vec<_>>()
        });
        move |id| {
            let id = ProposalKey::from_reader(id);
            match &flat {
                Some(flat) => flat
                    .binary_search_by_key(&id, |(key, _)| *key)
                    .ok()
                    .and_then(|index| flat.get(index))
                    .map_or(ProposalStatus::Pending, |(_, status)| *status),
                None => self.status_key(id),
            }
        }
    }

    fn same_identity(&self, state: &Weak<OrdMap<ProposalKey, BandCounts>>) -> bool {
        // The table's `Weak` keeps the predecessor control block allocated,
        // so an unrelated `Arc` cannot reuse this address while it is retained.
        state.as_ptr() == Arc::as_ptr(&self.counts)
    }
}

/// Invalid trusted proposal-window configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProposalTableError {
    /// The closest distance is zero or exceeds the farthest distance.
    InvalidWindow {
        /// First legal proposal distance declared by consensus.
        closest: BlockNumber,
        /// Last legal proposal distance declared by consensus.
        farthest: BlockNumber,
    },
}

impl fmt::Display for ProposalTableError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidWindow { closest, farthest } => write!(
                formatter,
                "invalid proposal window: closest={closest}, farthest={farthest}"
            ),
        }
    }
}

impl std::error::Error for ProposalTableError {}

#[derive(Debug)]
enum PendingTransition {
    Clean(FinalizedIdentity),
    SuccessorInsert(FinalizedIdentity),
    Rebuild,
}

#[derive(Debug)]
struct FinalizedIdentity {
    number: BlockNumber,
    state: Weak<OrdMap<ProposalKey, BandCounts>>,
}

/// Canonical primitive proposal ids indexed by block height.
#[derive(Debug)]
pub struct ProposalTable {
    table: BTreeMap<BlockNumber, Box<[ProposalKey]>>,
    proposal_window: ProposalWindow,
    pending: PendingTransition,
}

impl ProposalTable {
    /// Creates a table from a validated consensus proposal window.
    pub fn new(proposal_window: ProposalWindow) -> Result<Self, ProposalTableError> {
        if proposal_window.closest() == 0 || proposal_window.closest() > proposal_window.farthest()
        {
            return Err(ProposalTableError::InvalidWindow {
                closest: proposal_window.closest(),
                farthest: proposal_window.farthest(),
            });
        }
        Ok(Self {
            proposal_window,
            table: BTreeMap::new(),
            pending: PendingTransition::Rebuild,
        })
    }

    /// Inserts or replaces primitive ids at one canonical height.
    pub fn insert(
        &mut self,
        number: BlockNumber,
        ids: impl IntoIterator<Item = ProposalShortId>,
    ) -> bool {
        let ids = ProposalKey::sorted_unique(ids);
        let absent = self.table.insert(number, ids.into_boxed_slice()).is_none();
        self.pending = match (
            std::mem::replace(&mut self.pending, PendingTransition::Rebuild),
            absent,
        ) {
            (PendingTransition::Clean(finalized), true)
                if finalized.number.checked_add(1) == Some(number) =>
            {
                PendingTransition::SuccessorInsert(finalized)
            }
            _ => PendingTransition::Rebuild,
        };
        absent
    }

    /// Removes primitive ids at one height and invalidates incremental succession.
    pub fn remove(&mut self, number: BlockNumber) -> bool {
        let removed = self.table.remove(&number).is_some();
        if removed {
            self.pending = PendingTransition::Rebuild;
        }
        removed
    }

    fn height_position(
        proposal_window: ProposalWindow,
        tip: BlockNumber,
        height: BlockNumber,
    ) -> HeightPosition {
        // TwoPhaseCommitVerifier reaches genesis but stops before collecting
        // that header's proposals. The rebuildable tx-pool projection must
        // therefore never turn height zero into commit evidence.
        if height == 0 {
            return HeightPosition::Outside;
        }
        let Some(candidate) = tip.checked_add(1) else {
            return HeightPosition::Outside;
        };
        if candidate <= proposal_window.closest() {
            return if height <= tip {
                HeightPosition::Gap
            } else {
                HeightPosition::Outside
            };
        }
        let start = candidate.saturating_sub(proposal_window.farthest());
        let end = candidate.saturating_sub(proposal_window.closest());
        if (start..=end).contains(&height) {
            HeightPosition::Proposed
        } else if height > end && height <= tip {
            HeightPosition::Gap
        } else {
            HeightPosition::Outside
        }
    }

    fn adjust(
        counts: &mut OrdMap<ProposalKey, BandCounts>,
        id: ProposalKey,
        position: HeightPosition,
        add: bool,
    ) -> bool {
        if matches!(position, HeightPosition::Outside) {
            return true;
        }
        let mut next = counts.get(&id).copied().unwrap_or_default();
        let coordinate = match position {
            HeightPosition::Proposed => &mut next.proposed,
            HeightPosition::Gap => &mut next.gap,
            HeightPosition::Outside => return true,
        };
        *coordinate = if add {
            let Some(value) = coordinate.checked_add(1) else {
                return false;
            };
            value
        } else {
            let Some(value) = coordinate.checked_sub(1) else {
                return false;
            };
            value
        };
        if next.is_empty() {
            counts.remove(&id);
        } else {
            counts.insert(id, next);
        }
        true
    }

    fn rebuild_view(&self, number: BlockNumber) -> ProposalView {
        let mut counts = OrdMap::new();
        for (&height, ids) in &self.table {
            let position = Self::height_position(self.proposal_window, number, height);
            for id in ids {
                // There cannot be more occurrences than distinct u64 heights;
                // an overflow would require u64::MAX + 1 table entries.
                let inserted = Self::adjust(&mut counts, *id, position, true);
                debug_assert!(inserted, "distinct height count is representable");
            }
        }
        ProposalView::from_counts(counts)
    }

    fn successor_view(&self, origin: &ProposalView, number: BlockNumber) -> Option<ProposalView> {
        let PendingTransition::SuccessorInsert(finalized) = &self.pending else {
            return None;
        };
        if finalized.number.checked_add(1) != Some(number)
            || !origin.same_identity(&finalized.state)
        {
            return None;
        }
        let old_number = finalized.number;
        let old_candidate = old_number.checked_add(1)?;
        let new_candidate = number.checked_add(1)?;
        let mut heights = [
            old_number,
            number,
            old_candidate.saturating_sub(self.proposal_window.farthest()),
            old_candidate.saturating_sub(self.proposal_window.closest()),
            new_candidate.saturating_sub(self.proposal_window.farthest()),
            new_candidate.saturating_sub(self.proposal_window.closest()),
        ];
        heights.sort_unstable();

        let mut counts = (*origin.counts).clone();
        let mut touched = Vec::new();
        let mut previous_height = None;
        for height in heights {
            if previous_height == Some(height) {
                continue;
            }
            previous_height = Some(height);
            let old_position = Self::height_position(self.proposal_window, old_number, height);
            let new_position = Self::height_position(self.proposal_window, number, height);
            if old_position == new_position {
                continue;
            }
            if let Some(ids) = self.table.get(&height) {
                touched.extend_from_slice(ids);
                for id in ids {
                    if !Self::adjust(&mut counts, *id, old_position, false)
                        || !Self::adjust(&mut counts, *id, new_position, true)
                    {
                        return None;
                    }
                }
            }
        }
        touched.sort_unstable();
        touched.dedup();
        let mut changes = Vec::with_capacity(touched.len());
        for id in touched {
            let old = origin.status_key(id);
            let new = counts.get(&id).copied().unwrap_or_default().status();
            if old != new {
                changes.push((id, old, new));
            }
        }
        Some(ProposalView::from_successor(
            counts,
            origin,
            changes.into_boxed_slice(),
        ))
    }

    fn prune(&mut self, number: BlockNumber) {
        let Some(candidate) = number.checked_add(1) else {
            self.table.clear();
            return;
        };
        let proposal_start = candidate.saturating_sub(self.proposal_window.farthest());
        if proposal_start > 0 {
            self.table = self.table.split_off(&proposal_start.max(1));
        }
    }

    /// Advances the exact immutable projection for an installed canonical tip.
    ///
    /// Ordinary successors update only changing height classes. Any mutation,
    /// identity mismatch, discontinuity or terminal height rebuilds exactly
    /// from the bounded primitive table.
    /// Before a rollback, callers must restore any pruned canonical history
    /// needed by the new proposal window; rebuilding uses only the current table.
    pub fn finalize(&mut self, origin: &ProposalView, number: BlockNumber) -> ProposalView {
        let next = self
            .successor_view(origin, number)
            .unwrap_or_else(|| self.rebuild_view(number));

        self.prune(number);
        self.pending = PendingTransition::Clean(FinalizedIdentity {
            number,
            state: Arc::downgrade(&next.counts),
        });
        ckb_logger::trace!(
            "[proposal_finalize] number {} retained heights {} distinct ids {}",
            number,
            self.table.len(),
            next.counts.len()
        );
        next
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeightPosition {
    Proposed,
    Gap,
    Outside,
}
