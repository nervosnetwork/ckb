//! Single-writer in-memory transaction-pool authority state.
//!
//! `AuthorityState` owns every live owner, derived index, live owner accounting,
//! global eviction lower bounds, pending ranks and the paired chain snapshot.
//! Every mutation runs in pure memory under one short write guard and returns
//! displaced payloads in `Retired` for destruction after lock release.

mod accounting;
mod change;
mod descendants;
mod edits;
mod waiters;

pub(in crate::core) use accounting::AccountUsage;
pub(crate) use change::{EditBatch, OwnerEdit};
pub(crate) use descendants::sum_ancestors_with_scratch;
pub(in crate::core) use waiters::{WAKE_PAGE, WaitRow};

use super::{
    entry::{
        Accepted, Aggregate, Entry, Error, OutPointKey, Phase, Premises, Status, matches_weak,
        proposal_key,
    },
    limits::Limits,
    queue::{Queues, RetiredQueues},
    ranks::{EvictionKey, RankedPriorities},
};
use crate::util::{FastHashMap, FastHashSet, fast_hash_set};
use ckb_network::PeerIndex;
use ckb_snapshot::Snapshot;
use ckb_types::{core::BlockView, packed::ProposalShortId, prelude::*};
use std::{
    collections::{BTreeSet, HashMap, VecDeque, hash_map::Entry as MapEntry},
    hash::{BuildHasher, Hash},
    sync::Arc,
    time::Instant,
};

pub(in crate::core) const COMMITTED_HASH_CACHE_CAPACITY: usize = 100_000;
pub(in crate::core) type CommittedHashes =
    lru::LruCache<[u8; ProposalShortId::TOTAL_SIZE], [u8; 32]>;
pub(in crate::core) type RawProposalChange = ([u8; ProposalShortId::TOTAL_SIZE], Status, Status);

/// Precomputed proposal-window transitions applied inside `AuthorityState::apply_lifecycle`.
pub(crate) enum LifecycleProposals {
    /// Bounded short-ID delta from `ProposalView::status_changes_raw`, looked up
    /// against the post-edit `proposals` map (covering short-ID handoffs).
    Raw(Vec<RawProposalChange>),
    /// Exact surviving accepted-owner transitions collected under `state.read()`
    /// when the proposal window jumped beyond the bounded raw delta, avoiding an
    /// O(N) owner scan under `state.write()`.
    Owners(Vec<([u8; 32], Status, Status)>),
}

impl LifecycleProposals {
    pub(crate) const EMPTY: Self = Self::Raw(Vec::new());
}

/// Compact reader/child set: zero heap allocation for the common singleton
/// case and O(1) insert/remove for heavily shared system cell-deps.
#[derive(Debug)]
pub(crate) enum ReaderSet {
    One([u8; 32]),
    Many(FastHashSet<[u8; 32]>),
}

impl ReaderSet {
    fn insert(&mut self, hash: [u8; 32]) {
        match self {
            Self::One(existing) if *existing != hash => {
                let mut set = fast_hash_set(4);
                set.insert(*existing);
                set.insert(hash);
                *self = Self::Many(set);
            }
            Self::One(_) => {}
            Self::Many(set) => {
                set.insert(hash);
            }
        }
    }

    /// Remove `hash` and return `true` if the set is now empty.
    fn remove(&mut self, hash: &[u8; 32]) -> bool {
        match self {
            Self::One(existing) => existing == hash,
            Self::Many(set) => {
                set.remove(hash);
                set.is_empty()
            }
        }
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Self::One(_) => 1,
            Self::Many(set) => set.len(),
        }
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &[u8; 32]> + '_ {
        let (one, many) = match self {
            Self::One(hash) => (Some(hash), None),
            Self::Many(set) => (None, Some(set.iter())),
        };
        one.into_iter().chain(many.into_iter().flatten())
    }
}

/// Insert `hash` into `map[key]` and return `true` iff `key` was newly created.
fn insert_reader<K: Eq + Hash>(
    map: &mut HashMap<K, ReaderSet, impl BuildHasher>,
    key: K,
    hash: [u8; 32],
) -> bool {
    match map.entry(key) {
        MapEntry::Occupied(mut entry) => {
            entry.get_mut().insert(hash);
            false
        }
        MapEntry::Vacant(entry) => {
            entry.insert(ReaderSet::One(hash));
            true
        }
    }
}

/// Remove `key` from `map` if currently owned by `hash`; return `true` iff removed.
fn clear_if_owner<K: Eq + Hash>(
    map: &mut HashMap<K, [u8; 32], impl BuildHasher>,
    key: K,
    hash: [u8; 32],
) -> bool {
    if let MapEntry::Occupied(entry) = map.entry(key)
        && *entry.get() == hash
    {
        entry.remove();
        true
    } else {
        false
    }
}

fn checked_inc(counter: &mut usize, context: &'static str) -> Result<(), Error> {
    *counter = counter.checked_add(1).ok_or(Error::Fault(context))?;
    Ok(())
}

fn checked_dec(counter: &mut usize, context: &'static str) -> Result<(), Error> {
    *counter = counter.checked_sub(1).ok_or(Error::Fault(context))?;
    Ok(())
}

/// Remove `hash` from `map[key]`; drop the entry and return `true` iff it became empty.
fn remove_reader<K: Eq + Hash>(
    map: &mut HashMap<K, ReaderSet, impl BuildHasher>,
    key: K,
    hash: &[u8; 32],
) -> bool {
    if let MapEntry::Occupied(mut entry) = map.entry(key)
        && entry.get_mut().remove(hash)
    {
        entry.remove();
        true
    } else {
        false
    }
}

/// Displaced payloads kept alive until the authority write lock is released.
#[derive(Default)]
pub(in crate::core) struct Retired {
    pub(in crate::core) owners: Vec<Arc<Entry>>,
    pub(in crate::core) state: Option<Box<AuthorityState>>,
    pub(in crate::core) queues: Option<RetiredQueues>,
    pub(in crate::core) snapshot: Option<Arc<Snapshot>>,
    pub(in crate::core) ranks: Option<RankedPriorities>,
}

/// Bounded fork recovery payload selected in place and installed into a fresh
/// generation by [`AuthorityState::replace_generation`].
pub(in crate::core) struct RecoverySeed<'a> {
    pub(in crate::core) attached_blocks: &'a [Arc<BlockView>],
    pub(in crate::core) entries: &'a [Arc<Entry>],
    pub(in crate::core) usage: AccountUsage,
}

impl<'a> RecoverySeed<'a> {
    /// Filter `candidates` in place into an order-preserving surviving prefix
    /// that satisfies active peer bans, proposal short-ID uniqueness, and
    /// `limits`, accumulating the exact `AccountUsage` for that prefix.
    ///
    /// Unselected entries remain in the tail of `candidates` so the caller's
    /// plan drops them strictly after `state.write()` unlocks.
    pub(in crate::core) fn select(
        candidates: &'a mut [Arc<Entry>],
        attached_blocks: &'a [Arc<BlockView>],
        state: &AuthorityState,
        limits: &Limits,
        now: Instant,
    ) -> Result<Self, Error> {
        let mut usage = AccountUsage::default();
        let mut selected_len = 0usize;
        if !candidates.is_empty() {
            let mut seen_proposals = FastHashSet::default();
            for index in 0..candidates.len() {
                let Some(entry) = candidates.get(index) else {
                    break;
                };
                let keep = !entry
                    .preaccepted_peer()
                    .is_some_and(|peer| state.is_peer_banned(peer, now))
                    && seen_proposals.insert(proposal_key(&entry.hash_bytes()))
                    && usage.try_add_entry(entry, limits);
                if keep {
                    candidates.swap(selected_len, index);
                    selected_len = selected_len.saturating_add(1);
                }
            }
        }
        let (entries, _) = candidates
            .split_at_checked(selected_len)
            .ok_or(Error::Fault("recovery prefix"))?;
        Ok(Self {
            attached_blocks,
            entries,
            usage,
        })
    }
}

/// Summary of post-lock notifications required after a committed mutation.
#[derive(Default)]
pub(crate) struct CommitOutcome {
    pub(in crate::core) template_changed: bool,
    pub(in crate::core) maintenance_ready: bool,
    pub(in crate::core) work_ready: bool,
    pub(in crate::core) retired: Retired,
}

pub(crate) const MAX_RECENT_LEAF_INSERTS: usize = 256;

pub(crate) struct AuthorityState {
    pub(crate) snapshot: Arc<Snapshot>,
    pub(crate) view: u64,
    mutation_epoch: u64,
    recent_leaf_inserts: VecDeque<[u8; 32]>,
    pub(crate) owners: FastHashMap<[u8; 32], Arc<Entry>>,
    pub(crate) proposals: FastHashMap<[u8; ProposalShortId::TOTAL_SIZE], [u8; 32]>,
    pub(crate) spenders: FastHashMap<OutPointKey, [u8; 32]>,
    pub(crate) cell_deps: FastHashMap<OutPointKey, ReaderSet>,
    /// Exact cardinality of `spenders.keys() ∩ cell_deps.keys()`, maintained in
    /// O(1) so template packing skips read-before-spend scanning whenever zero.
    pub(crate) spent_deps_count: usize,
    pub(crate) children: FastHashMap<[u8; 32], ReaderSet>,
    /// Live descendant closure aggregates for accepted owners with at least one
    /// accepted child (`count > 1`). Leaves are omitted (`Aggregate::one`).
    pub(crate) descendants: FastHashMap<[u8; 32], Aggregate>,
    pub(crate) waiters: FastHashMap<OutPointKey, WaitRow>,
    pub(crate) dirty_wakes: BTreeSet<OutPointKey>,
    /// Monotonic high-water mark across retired `WaitRow` lifetimes so a newly
    /// recreated row never aliases an in-flight wake page's pass number.
    pub(in crate::core) wake_epoch: u64,
    pub(crate) waiting_owners: BTreeSet<[u8; 32]>,
    pub(crate) preaccepted_owners: FastHashSet<[u8; 32]>,
    pub(crate) peer_members: HashMap<PeerIndex, BTreeSet<[u8; 32]>>,
    pub(crate) bans: HashMap<PeerIndex, Instant>,
    pub(crate) deadlines: BTreeSet<(Instant, [u8; 32])>,
    pub(crate) accepted_times: BTreeSet<(u64, [u8; 32])>,
    /// Optional recovery records, oldest original arrival first.
    pub(crate) history_by_arrival: BTreeSet<(u64, [u8; 32])>,
    pub(crate) usage: AccountUsage,
    pub(crate) gap_count: usize,
    pub(crate) proposed_count: usize,
    pub(crate) accepted_revision: u64,
    pub(crate) accepted_detach_revision: u64,
    pub(in crate::core) proposed_revision: u64,
    pub(crate) eviction_bounds: BTreeSet<EvictionKey>,
    /// All lower keys are outside Pending in this view. Removing entries
    /// preserves that fact, even when the boundary itself is evicted.
    pub(crate) pending_eviction_start: Option<EvictionKey>,
    pub(crate) unproposed_ranks: Option<RankedPriorities>,
    pub(crate) committed: CommittedHashes,
    #[cfg(test)]
    pub(crate) strict_ancestor_walks: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    pub(crate) ancestor_sum_calls: std::sync::atomic::AtomicUsize,
}

impl AuthorityState {
    pub(crate) fn new(snapshot: Arc<Snapshot>) -> Self {
        Self {
            snapshot,
            view: 0,
            mutation_epoch: 0,
            recent_leaf_inserts: VecDeque::new(),
            owners: FastHashMap::default(),
            proposals: FastHashMap::default(),
            spenders: FastHashMap::default(),
            cell_deps: FastHashMap::default(),
            spent_deps_count: 0,
            children: FastHashMap::default(),
            descendants: FastHashMap::default(),
            waiters: FastHashMap::default(),
            dirty_wakes: BTreeSet::new(),
            wake_epoch: 0,
            waiting_owners: BTreeSet::new(),
            preaccepted_owners: FastHashSet::default(),
            peer_members: HashMap::new(),
            bans: HashMap::new(),
            deadlines: BTreeSet::new(),
            accepted_times: BTreeSet::new(),
            history_by_arrival: BTreeSet::new(),
            usage: AccountUsage::default(),
            gap_count: 0,
            proposed_count: 0,
            accepted_revision: 0,
            accepted_detach_revision: 0,
            proposed_revision: 0,
            eviction_bounds: BTreeSet::new(),
            pending_eviction_start: None,
            unproposed_ranks: None,
            committed: CommittedHashes::new(COMMITTED_HASH_CACHE_CAPACITY),
            #[cfg(test)]
            strict_ancestor_walks: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            ancestor_sum_calls: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    pub(crate) fn mutation_epoch(&self) -> u64 {
        self.mutation_epoch
    }

    // The log is the consecutive suffix of mutations that inserted one independent
    // leaf. Any other mutation breaks that suffix, even if later inserts refill it.
    fn record_mutation(&mut self, leaf: Option<[u8; 32]>) {
        self.mutation_epoch = self.mutation_epoch.wrapping_add(1);
        if let Some(hash) = leaf {
            if self.recent_leaf_inserts.len() == MAX_RECENT_LEAF_INSERTS {
                self.recent_leaf_inserts.pop_front();
            }
            self.recent_leaf_inserts.push_back(hash);
        } else {
            self.recent_leaf_inserts.clear();
        }
    }

    /// A gap means a non-leaf edit or an overwritten insertion. Either needs a new plan.
    pub(crate) fn leaf_inserts_since(
        &self,
        epoch: u64,
    ) -> Result<impl Iterator<Item = &[u8; 32]>, Error> {
        let count =
            usize::try_from(self.mutation_epoch.wrapping_sub(epoch)).map_err(|_| Error::Stale)?;
        let start = self
            .recent_leaf_inserts
            .len()
            .checked_sub(count)
            .ok_or(Error::Stale)?;
        Ok(self.recent_leaf_inserts.range(start..))
    }

    pub(crate) fn owner(&self, hash: &[u8; 32]) -> Option<&Arc<Entry>> {
        self.owners.get(hash)
    }

    pub(crate) fn accepted_owner(&self, hash: &[u8; 32]) -> Option<&Accepted> {
        self.owners.get(hash).and_then(|entry| entry.accepted())
    }

    pub(crate) fn is_owner(&self, entry: &Arc<Entry>) -> bool {
        self.owners
            .get(&entry.hash_bytes())
            .is_some_and(|current| Arc::ptr_eq(current, entry))
    }

    pub(crate) fn unproposed_ranks(&self, limit: usize) -> Option<&RankedPriorities> {
        self.unproposed_ranks
            .as_ref()
            .filter(|ranks| ranks.covers(limit))
    }

    pub(in crate::core) fn invalidate_ranks(&mut self, retired: &mut Option<RankedPriorities>) {
        if let Some(old) = self.unproposed_ranks.take()
            && retired.is_none()
        {
            *retired = Some(old);
        }
    }

    /// Snapshot live owners into a flat `Vec`, avoiding per-entry filtering
    /// whenever every owner in `self.owners` is already accepted.
    pub(crate) fn collect_owners(&self, accepted_only: bool) -> Vec<Arc<Entry>> {
        let all_accepted = self.usage.accepted.items == self.owners.len();
        let capacity = if accepted_only {
            self.usage.accepted.items
        } else {
            self.owners.len()
        };
        let mut owners = Vec::with_capacity(capacity);
        if !accepted_only || all_accepted {
            owners.extend(self.owners.values().cloned());
        } else {
            owners.extend(
                self.owners
                    .values()
                    .filter(|entry| entry.accepted().is_some())
                    .cloned(),
            );
        }
        owners
    }

    pub(crate) fn proposal_owner(
        &self,
        id: &[u8; ProposalShortId::TOTAL_SIZE],
    ) -> Option<&Arc<Entry>> {
        self.owners.get(self.proposals.get(id)?)
    }

    pub(crate) fn next_view(&self) -> Result<u64, Error> {
        self.view.checked_add(1).ok_or(Error::Fault("view counter"))
    }

    pub(in crate::core) fn add_proposal_band(&mut self, status: Status) -> Result<(), Error> {
        match status {
            Status::Gap => checked_inc(&mut self.gap_count, "proposal band count"),
            Status::Proposed => checked_inc(&mut self.proposed_count, "proposal band count"),
            Status::Pending => Ok(()),
        }
    }

    pub(in crate::core) fn remove_proposal_band(&mut self, status: Status) -> Result<(), Error> {
        match status {
            Status::Gap => checked_dec(&mut self.gap_count, "proposal band count"),
            Status::Proposed => checked_dec(&mut self.proposed_count, "proposal band count"),
            Status::Pending => Ok(()),
        }
    }

    /// Accepted owners strictly in `Status::Pending` (excluding `Gap` and `Proposed`).
    pub(crate) fn pending_only_count(&self) -> Option<usize> {
        self.usage
            .accepted
            .items
            .checked_sub(self.gap_count)
            .and_then(|count| count.checked_sub(self.proposed_count))
    }

    /// Accepted owners not yet `Status::Proposed` (`Pending + Gap`, matching
    /// RPC `PoolTxDetailInfo::pending_count` and `unproposed_ranks`).
    pub(crate) fn unproposed_count(&self) -> usize {
        self.usage
            .accepted
            .items
            .saturating_sub(self.proposed_count)
    }

    pub(crate) fn is_peer_banned(&self, peer: PeerIndex, now: Instant) -> bool {
        self.bans.get(&peer).is_some_and(|until| *until > now)
    }

    /// True iff `hash` (and its proposal short ID) is absent from live owners
    /// and its optional remote peer is not banned at `now`.
    pub(crate) fn is_fresh_for_peer(
        &self,
        now: Instant,
        peer: Option<PeerIndex>,
        hash: [u8; 32],
    ) -> bool {
        !peer.is_some_and(|p| self.is_peer_banned(p, now))
            && self.owner(&hash).is_none()
            && !self.proposals.contains_key(&proposal_key(&hash))
    }

    /// Install the longest contiguous fresh, unbanned, within-budget
    /// `Phase::Resolve` prefix directly into live indexes and the resolve queue
    /// under one resolve-lane lock, returning the committed prefix length.
    pub(in crate::core) fn install_fresh_resolve_prefix(
        &mut self,
        prepared: &[Arc<Entry>],
        limits: &Limits,
        now: Instant,
        mut can_admit: impl FnMut(&Entry) -> bool,
        queues: &Queues,
        outcome: &mut CommitOutcome,
    ) -> usize {
        let mut count = 0usize;
        for entry in prepared {
            let hash = entry.hash_bytes();
            if !matches!(entry.phase, Phase::Resolve)
                || !can_admit(entry)
                || !self.is_fresh_for_peer(now, entry.preaccepted_peer(), hash)
                || !self.usage.try_add_entry(entry, limits)
            {
                break;
            }
            self.sync_owner_common_indexes(hash, None, Some(entry));
            self.owners.insert(hash, Arc::clone(entry));
            count = count.saturating_add(1);
        }
        if count > 0 {
            if let Some(committed) = prepared.get(..count) {
                queues.insert_resolve_batch(committed);
            }
            outcome.work_ready = true;
            self.record_mutation(None);
        }
        count
    }

    pub(crate) fn validate_premises(&self, view: u64, premises: &Premises) -> Result<(), Error> {
        if self.view != view {
            return Err(Error::Stale);
        }
        for (hash, expected) in premises.owners() {
            if !matches_weak(expected, self.owners.get(hash)) {
                return Err(Error::Stale);
            }
        }
        for (point, expected) in premises.spenders() {
            if self.spenders.get(point).copied() != *expected {
                return Err(Error::Stale);
            }
        }
        Ok(())
    }

    /// Iterate over all accepted input and cell-dep readers of `point` in O(k)
    /// without allocating. `ReaderSet` already deduplicates `cell_deps`, so at
    /// most the sole `spender` can overlap with it.
    pub(crate) fn accepted_readers(
        &self,
        point: &OutPointKey,
    ) -> impl Iterator<Item = [u8; 32]> + '_ {
        let spender = self.spenders.get(point).copied();
        let deps = self
            .cell_deps
            .get(point)
            .into_iter()
            .flat_map(ReaderSet::iter)
            .copied()
            .filter(move |reader| spender != Some(*reader));
        spender.into_iter().chain(deps)
    }

    pub(in crate::core) fn apply_ban(&mut self, peer: PeerIndex, deadline: Instant, now: Instant) {
        self.bans.retain(|_, until| *until > now);
        if self.bans.len() >= crate::constants::PEER_BAN_FENCE_CAPACITY
            && !self.bans.contains_key(&peer)
            && let Some(oldest) = self
                .bans
                .iter()
                .min_by_key(|(_, until)| **until)
                .map(|(peer, _)| *peer)
        {
            self.bans.remove(&oldest);
        }
        self.bans
            .entry(peer)
            .and_modify(|current| *current = (*current).max(deadline))
            .or_insert(deadline);
        self.record_mutation(None);
    }

    fn apply_proposal_transition(
        &mut self,
        hash: [u8; 32],
        before: Status,
        after: Status,
        outcome: &mut CommitOutcome,
    ) -> Result<(), Error> {
        let (before, after) = {
            let Some(owner) = self.owners.get(&hash) else {
                return Ok(());
            };
            let Some(value) = owner.accepted() else {
                return Ok(());
            };
            (value.status_with(|| before), value.status_with(|| after))
        };
        if before == after {
            return Ok(());
        }
        self.remove_proposal_band(before)?;
        self.add_proposal_band(after)?;
        if before == Status::Proposed {
            self.invalidate_ranks(&mut outcome.retired.ranks);
        } else if after == Status::Proposed
            && let Some(ranks) = &mut self.unproposed_ranks
            && self
                .owners
                .get(&hash)
                .is_some_and(|owner| !ranks.remove(owner))
        {
            self.invalidate_ranks(&mut outcome.retired.ranks);
        }
        Ok(())
    }

    /// Advance proposal-band counts and pending ranks, install the new snapshot,
    /// and cache committed hashes as one lifecycle cut.
    pub(in crate::core) fn apply_lifecycle(
        &mut self,
        next_snapshot: Arc<Snapshot>,
        next_view: u64,
        proposals: &LifecycleProposals,
        attached_blocks: &[Arc<BlockView>],
        outcome: &mut CommitOutcome,
    ) -> Result<(), Error> {
        self.pending_eviction_start = None;
        match proposals {
            LifecycleProposals::Raw(changes) => {
                for &(id, before, after) in changes {
                    if let Some(&hash) = self.proposals.get(&id) {
                        self.apply_proposal_transition(hash, before, after, outcome)?;
                    }
                }
            }
            LifecycleProposals::Owners(changes) => {
                for &(hash, before, after) in changes {
                    self.apply_proposal_transition(hash, before, after, outcome)?;
                }
            }
        }
        outcome.retired.snapshot = Some(std::mem::replace(&mut self.snapshot, next_snapshot));
        self.view = next_view;
        self.proposed_revision = self.proposed_revision.wrapping_add(1);
        self.record_mutation(None);
        self.record_committed_blocks(attached_blocks);
        outcome.template_changed = true;
        outcome.maintenance_ready = true;
        outcome.work_ready = true;
        Ok(())
    }

    fn record_committed_blocks(&mut self, attached_blocks: &[Arc<BlockView>]) {
        for block in attached_blocks {
            for tx_hash in block.tx_hashes().iter().skip(1) {
                let hash: [u8; 32] = tx_hash.unpack();
                self.committed.put(proposal_key(&hash), hash);
            }
        }
    }

    /// Replace the entire generation while advancing `view`, optionally
    /// seeding it from a bounded fork recovery. Displaced state and queues
    /// return in `Retired` for off-lock drop.
    pub(in crate::core) fn replace_generation(
        &mut self,
        next_snapshot: Arc<Snapshot>,
        next_view: u64,
        recovery: Option<RecoverySeed<'_>>,
        queues: &Queues,
        outcome: &mut CommitOutcome,
    ) {
        let mut fresh = Self::new(next_snapshot);
        fresh.view = next_view;
        fresh.mutation_epoch = self.mutation_epoch.wrapping_add(1);
        fresh.proposed_revision = self.proposed_revision.wrapping_add(1);
        fresh.bans = std::mem::take(&mut self.bans);
        let preserve_pacing = recovery.is_some();
        let resolve_entries: &[Arc<Entry>] = match recovery {
            None => &[],
            Some(RecoverySeed {
                attached_blocks,
                entries,
                usage,
            }) => {
                std::mem::swap(&mut fresh.committed, &mut self.committed);
                fresh.record_committed_blocks(attached_blocks);
                if !entries.is_empty() {
                    fresh.owners.reserve(entries.len());
                    for entry in entries {
                        let hash = entry.hash_bytes();
                        fresh.sync_owner_common_indexes(hash, None, Some(entry));
                        fresh.owners.insert(hash, Arc::clone(entry));
                    }
                    fresh.usage = usage;
                }
                entries
            }
        };
        outcome.retired.state = Some(Box::new(std::mem::replace(self, fresh)));
        outcome.retired.queues = Some(if preserve_pacing {
            queues.take_lanes()
        } else {
            queues.take()
        });
        if !resolve_entries.is_empty() {
            queues.insert_resolve_batch(resolve_entries);
        }
        outcome.template_changed = true;
        outcome.maintenance_ready = true;
        outcome.work_ready = true;
    }

    pub(crate) fn last_updated(&self) -> u64 {
        self.accepted_times
            .last()
            .map_or(0, |(timestamp, _)| *timestamp)
    }
}
