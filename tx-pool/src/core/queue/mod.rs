//! Two factual queues with separate locks. Pop releases its lane before acquiring owner guards.
mod active;

pub(in crate::core) use active::ActiveBudget;
pub(crate) use active::ActivePermit;

use super::entry::{Entry, Error, FullReason, Phase, Source};
use crate::{error::Reject, util::DeadlineCache};
use ckb_app_config::VerifyOrdering;
use ckb_network::PeerIndex;
use ckb_util::parking_lot::Mutex;
use std::{
    cmp::Ordering,
    collections::{BTreeMap, btree_map::Entry as BTreeEntry},
    ops::Bound::{Excluded, Unbounded},
    sync::{
        Arc, Weak,
        atomic::{AtomicUsize, Ordering as AtomicOrdering},
    },
    time::{Duration, Instant},
};

const PEER_PACING_CAPACITY: usize = 256;
/// Remote transactions burning at least this much VM CPU trigger work-conserving
/// soft pacing on their originating peer so honest peers are never starved.
const PEER_PACING_CPU_THRESHOLD: Duration = Duration::from_secs(1);
const PEER_PACING_MIN_DELAY: Duration = Duration::from_millis(200);
const PEER_PACING_MAX_DELAY: Duration = Duration::from_secs(2);

/// Compute the work-conserving soft pacing penalty for a completed remote
/// transaction verification that consumed heavy VM CPU.
pub(crate) fn peer_pacing_for_cpu(
    source: Source,
    spent: Duration,
) -> Option<(PeerIndex, Duration)> {
    if spent < PEER_PACING_CPU_THRESHOLD {
        return None;
    }
    let Source::Remote { origin, .. } = source else {
        return None;
    };
    let delay = spent
        .checked_div(2)
        .unwrap_or(PEER_PACING_MAX_DELAY)
        .clamp(PEER_PACING_MIN_DELAY, PEER_PACING_MAX_DELAY);
    Some((origin.peer, delay))
}

/// Compute the work-conserving soft pacing penalty for a remote transaction
/// that exhausted the per-transaction VM CPU time budget.
pub(crate) fn peer_pacing_for_timeout(
    source: Source,
    reject: &Reject,
) -> Option<(PeerIndex, Duration)> {
    if !matches!(reject, Reject::ExcessiveVerifyTime) {
        return None;
    }
    let Source::Remote { origin, .. } = source else {
        return None;
    };
    Some((origin.peer, PEER_PACING_MAX_DELAY))
}

/// The queue projection of a runnable owner phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkStage {
    Resolve,
    Verify,
}

impl WorkStage {
    pub(in crate::core) fn for_phase(phase: &Phase) -> Option<Self> {
        match phase {
            Phase::Resolve => Some(Self::Resolve),
            Phase::Verify(_) => Some(Self::Verify),
            Phase::Waiting(_) | Phase::Accepted(_) | Phase::Replaced(_) => None,
        }
    }
}

/// A worker's selection range. `Any` compares both queues by their normal key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkSelection {
    SmallOnly,
    Any,
}

#[derive(Clone, Copy)]
enum PacingPass {
    UnpacedOnly,
    All,
}

const PACED_PASSES: [PacingPass; 2] = [PacingPass::UnpacedOnly, PacingPass::All];
const ALL_PASS: [PacingPass; 1] = [PacingPass::All];

#[derive(Clone, Copy)]
enum SizeClass {
    Small,
    Large,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum WorkOwner {
    Trusted,
    Peer(PeerIndex),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Key {
    source_priority: u8,
    fee_and_size: Option<(u64, u64)>,
    arrival: u64,
    hash: [u8; 32],
}
impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        self.source_priority
            .cmp(&other.source_priority)
            .then_with(|| match (self.fee_and_size, other.fee_and_size) {
                (Some((fee_a, size_a)), Some((fee_b, size_b))) => {
                    crate::util::fee_rate_cross_product(fee_b, size_a)
                        .cmp(&crate::util::fee_rate_cross_product(fee_a, size_b))
                        .then_with(|| fee_b.cmp(&fee_a))
                }
                (a, b) => a.cmp(&b),
            })
            .then_with(|| self.arrival.cmp(&other.arrival))
            .then_with(|| self.hash.cmp(&other.hash))
    }
}
impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Default)]
struct OwnerQueue {
    small: BTreeMap<Key, Weak<Entry>>,
    large: BTreeMap<Key, Weak<Entry>>,
}
impl OwnerQueue {
    fn is_empty(&self) -> bool {
        self.small.is_empty() && self.large.is_empty()
    }

    /// The lowest key across the selected size classes for this owner.
    fn front(&self, selection: WorkSelection) -> Option<(SizeClass, &Weak<Entry>)> {
        let small = self
            .small
            .first_key_value()
            .map(|(key, entry)| (SizeClass::Small, key, entry));
        let large = match selection {
            WorkSelection::SmallOnly => None,
            WorkSelection::Any => self.large.first_key_value(),
        }
        .map(|(key, entry)| (SizeClass::Large, key, entry));
        small
            .into_iter()
            .chain(large)
            .min_by(|(_, a, _), (_, b, _)| a.cmp(b))
            .map(|(size, _, entry)| (size, entry))
    }

    fn entries_mut(&mut self, size: SizeClass) -> &mut BTreeMap<Key, Weak<Entry>> {
        match size {
            SizeClass::Small => &mut self.small,
            SizeClass::Large => &mut self.large,
        }
    }
}

/// Drained queue lanes kept alive until post-lock drop frees their `BTreeMap`s.
pub(in crate::core) struct RetiredQueues {
    _resolve: Lane,
    _verify: Lane,
}

struct Placement {
    stage: WorkStage,
    size: SizeClass,
    owner: WorkOwner,
    key: Key,
}

#[derive(Default)]
struct Lane {
    owners: BTreeMap<WorkOwner, OwnerQueue>,
    cursor: Option<WorkOwner>,
}

impl Lane {
    fn insert(&mut self, placement: &Placement, entry: &Arc<Entry>) -> bool {
        self.owners
            .entry(placement.owner)
            .or_default()
            .entries_mut(placement.size)
            .insert(placement.key, Arc::downgrade(entry))
            .is_none()
    }

    /// Remove an exact entry by key and settle its owner row.
    fn remove(&mut self, placement: &Placement, expected: &Arc<Entry>) -> bool {
        let BTreeEntry::Occupied(mut owner_entry) = self.owners.entry(placement.owner) else {
            return false;
        };
        let entries = owner_entry.get_mut().entries_mut(placement.size);
        let removed = match entries.entry(placement.key) {
            BTreeEntry::Occupied(entry)
                if std::ptr::eq(entry.get().as_ptr(), Arc::as_ptr(expected)) =>
            {
                entry.remove();
                true
            }
            _ => false,
        };
        if owner_entry.get().is_empty() {
            owner_entry.remove();
        }
        removed
    }
}

pub(crate) struct Queues {
    resolve: Mutex<Lane>,
    verify: Mutex<Lane>,
    total_len: AtomicUsize,
    verify_len: AtomicUsize,
    paced_peers: DeadlineCache<PeerIndex>,
    #[cfg(test)]
    pace_events: Mutex<Vec<(PeerIndex, bool)>>,
    order: VerifyOrdering,
    large_threshold: u64,
}

impl Queues {
    pub(crate) fn new(order: VerifyOrdering, large_threshold: u64) -> Self {
        Self {
            resolve: Mutex::new(Lane::default()),
            verify: Mutex::new(Lane::default()),
            total_len: AtomicUsize::new(0),
            verify_len: AtomicUsize::new(0),
            paced_peers: DeadlineCache::new(PEER_PACING_CAPACITY),
            #[cfg(test)]
            pace_events: Mutex::new(Vec::new()),
            order,
            large_threshold,
        }
    }

    /// Softly deprioritize a remote peer for `delay` from `now` after heavy or
    /// over-budget VM CPU consumption. Scheduling remains strictly
    /// work-conserving: if only paced peers have runnable work, they are still
    /// served immediately. Production callers invoke this strictly under
    /// `Store`'s commit write lock (`Commit::pace_peer`) so full generation
    /// resets linearize cleanly with pacing updates.
    pub(in crate::core) fn pace_peer_at(&self, peer: PeerIndex, delay: Duration, now: Instant) {
        if delay.is_zero() {
            return;
        }
        let Some(deadline) = now.checked_add(delay) else {
            return;
        };
        #[cfg(test)]
        self.pace_events
            .lock()
            .push((peer, crate::util::in_state_write_for_test()));
        self.paced_peers.record(peer, deadline);
    }

    #[cfg(test)]
    pub(in crate::core) fn take_pace_events(&self) -> Vec<(PeerIndex, bool)> {
        std::mem::take(&mut *self.pace_events.lock())
    }

    #[cfg(test)]
    pub(in crate::core) fn pace_peer(&self, peer: PeerIndex, delay: Duration) {
        self.pace_peer_at(peer, delay, Instant::now());
    }

    fn add_len(&self, stage: WorkStage, count: usize) {
        if count == 0 {
            return;
        }
        // Publish `verify_len` before `total_len` so any caller observing
        // non-empty work via `total_len` also sees `has_verify_work()`.
        if stage == WorkStage::Verify {
            self.verify_len.fetch_add(count, AtomicOrdering::AcqRel);
        }
        self.total_len.fetch_add(count, AtomicOrdering::AcqRel);
    }

    fn increment_len(&self, stage: WorkStage) {
        self.add_len(stage, 1);
    }

    fn decrement_len(&self, stage: WorkStage) {
        self.total_len.fetch_sub(1, AtomicOrdering::AcqRel);
        if stage == WorkStage::Verify {
            self.verify_len.fetch_sub(1, AtomicOrdering::AcqRel);
        }
    }

    fn stage_non_empty(&self, stage: WorkStage) -> bool {
        match stage {
            WorkStage::Resolve => !self.is_empty(),
            WorkStage::Verify => self.has_verify_work(),
        }
    }

    pub(in crate::core) fn is_empty(&self) -> bool {
        self.total_len.load(AtomicOrdering::Acquire) == 0
    }

    pub(in crate::core) fn has_verify_work(&self) -> bool {
        self.verify_len.load(AtomicOrdering::Acquire) > 0
    }

    /// Remaining work in both queues; selected jobs have already been removed.
    pub(crate) fn queued_len(&self) -> usize {
        self.total_len.load(AtomicOrdering::Acquire)
    }

    /// Retire resolve and verify lanes while keeping per-peer pacing policy
    /// intact (used by bounded fork recovery, where queued transactions must
    /// re-resolve without forgetting peers' recent heavy VM CPU usage).
    pub(in crate::core) fn take_lanes(&self) -> RetiredQueues {
        let mut resolve = self.resolve.lock();
        let mut verify = self.verify.lock();
        let taken_resolve = std::mem::take(&mut *resolve);
        let taken_verify = std::mem::take(&mut *verify);
        self.total_len.store(0, AtomicOrdering::Release);
        self.verify_len.store(0, AtomicOrdering::Release);
        RetiredQueues {
            _resolve: taken_resolve,
            _verify: taken_verify,
        }
    }

    /// Retire both lanes and reset peer pacing state (used by full generation
    /// clear/reset).
    pub(in crate::core) fn take(&self) -> RetiredQueues {
        let retired = self.take_lanes();
        self.paced_peers.clear();
        retired
    }

    fn lane(&self, stage: WorkStage) -> &Mutex<Lane> {
        match stage {
            WorkStage::Resolve => &self.resolve,
            WorkStage::Verify => &self.verify,
        }
    }

    fn placement(&self, entry: &Entry) -> Option<Placement> {
        let stage = WorkStage::for_phase(&entry.phase)?;
        let fee_and_size = match (&entry.phase, self.order) {
            (Phase::Verify(resolved), VerifyOrdering::FeeRate) => Some((
                resolved.fee.as_u64(),
                u64::try_from(entry.transaction.data().serialized_size_in_block()).ok()?,
            )),
            _ => None,
        };
        let size = if entry
            .source
            .declared_cycles()
            .is_some_and(|cycles| cycles > self.large_threshold)
        {
            SizeClass::Large
        } else {
            SizeClass::Small
        };
        let owner = entry
            .source
            .compute_peer()
            .map_or(WorkOwner::Trusted, WorkOwner::Peer);
        Some(Placement {
            stage,
            size,
            owner,
            key: Key {
                source_priority: entry.source.priority(),
                fee_and_size,
                arrival: entry.arrival,
                hash: entry.hash_bytes(),
            },
        })
    }

    pub(in crate::core) fn insert(&self, entry: &Arc<Entry>) {
        let Some(placement) = self.placement(entry) else {
            return;
        };
        let mut lane = self.lane(placement.stage).lock();
        if lane.insert(&placement, entry) {
            self.increment_len(placement.stage);
        }
    }

    /// Enqueue a batch of freshly installed `Phase::Resolve` entries under one
    /// resolve-lane lock and one atomic length publish.
    pub(in crate::core) fn insert_resolve_batch(&self, entries: &[Arc<Entry>]) {
        if entries.is_empty() {
            return;
        }
        let mut lane = self.resolve.lock();
        let mut added = 0usize;
        for entry in entries {
            if let Some(placement) = self.placement(entry) {
                debug_assert_eq!(placement.stage, WorkStage::Resolve);
                if lane.insert(&placement, entry) {
                    added = added.saturating_add(1);
                }
            }
        }
        self.add_len(WorkStage::Resolve, added);
    }

    pub(in crate::core) fn remove(&self, entry: &Arc<Entry>) {
        let Some(stage) = WorkStage::for_phase(&entry.phase) else {
            return;
        };
        if !self.stage_non_empty(stage) {
            return;
        }
        let Some(placement) = self.placement(entry) else {
            return;
        };
        let mut lane = self.lane(stage).lock();
        if lane.remove(&placement, entry) {
            self.decrement_len(stage);
        }
    }

    /// Synchronize queue membership across one owner transition, returning
    /// `true` iff `after` entered a runnable work stage.
    ///
    /// Skips key construction and lane locking when the old stage is already
    /// empty, and reuses a single lane mutex when `before` and `after` occupy
    /// the same work stage.
    pub(in crate::core) fn transition(
        &self,
        before: Option<&Arc<Entry>>,
        after: Option<&Arc<Entry>>,
    ) -> bool {
        let old_stage = before.and_then(|entry| WorkStage::for_phase(&entry.phase));
        let new_stage = after.and_then(|entry| WorkStage::for_phase(&entry.phase));
        match (before.zip(old_stage), after.zip(new_stage)) {
            (Some((old, stage)), Some((new, next_stage))) if stage == next_stage => {
                let remove_placement = self
                    .stage_non_empty(stage)
                    .then(|| self.placement(old))
                    .flatten();
                let insert_placement = self.placement(new);
                let mut lane = self.lane(stage).lock();
                let removed = remove_placement
                    .as_ref()
                    .is_some_and(|placement| lane.remove(placement, old));
                let inserted = insert_placement
                    .as_ref()
                    .is_some_and(|placement| lane.insert(placement, new));
                match (removed, inserted) {
                    (true, false) => self.decrement_len(stage),
                    (false, true) => self.increment_len(stage),
                    _ => {}
                }
                true
            }
            (old, new) => {
                if let Some((old, _)) = old {
                    self.remove(old);
                }
                if let Some((new, _)) = new {
                    self.insert(new);
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Active memory/peer capacity is reserved before removing the exact item.
    /// Neither this queue nor the budget mutex ever waits for an owner lock.
    pub(in crate::core) fn pop(
        &self,
        stage: WorkStage,
        selection: WorkSelection,
        budget: &Arc<ActiveBudget>,
    ) -> Result<Option<(Arc<Entry>, ActivePermit)>, Error> {
        if !self.stage_non_empty(stage) {
            return Ok(None);
        }
        let mut lane = self.lane(stage).lock();
        if lane.owners.is_empty() {
            return Ok(None);
        }
        let now = self.paced_peers.active_now();
        let passes: &[PacingPass] = if now.is_some() {
            &PACED_PASSES
        } else {
            &ALL_PASS
        };
        for &pass in passes {
            let mut cursor = lane.cursor;
            let bound = lane.owners.len();
            for _ in 0..bound {
                let Some(owner) = lane
                    .owners
                    .range((cursor.map_or(Unbounded, Excluded), Unbounded))
                    .next()
                    .or_else(|| lane.owners.first_key_value())
                    .map(|(owner, _)| *owner)
                else {
                    return Ok(None);
                };
                cursor = Some(owner);
                if matches!(pass, PacingPass::UnpacedOnly)
                    && let WorkOwner::Peer(peer) = owner
                    && let Some(now) = now
                    && self.paced_peers.is_active(&peer, now)
                {
                    continue;
                }
                let BTreeEntry::Occupied(mut owner_entry) = lane.owners.entry(owner) else {
                    continue;
                };
                let mut selected = None;
                loop {
                    let Some((size, entry)) = owner_entry
                        .get()
                        .front(selection)
                        .map(|(size, entry)| (size, entry.upgrade()))
                    else {
                        break;
                    };
                    let outcome = match entry {
                        Some(entry) => match budget.active(entry.source) {
                            Ok(reservation) => Some((entry, reservation)),
                            // Total capacity blocks every peer and both work stages.
                            Err(error @ Error::Full(FullReason::Active)) => return Err(error),
                            Err(Error::Full(_)) => break,
                            Err(error) => return Err(error),
                        },
                        None => None,
                    };
                    if owner_entry
                        .get_mut()
                        .entries_mut(size)
                        .pop_first()
                        .is_some()
                    {
                        self.decrement_len(stage);
                    }
                    if outcome.is_some() {
                        selected = outcome;
                        break;
                    }
                }
                if owner_entry.get().is_empty() {
                    owner_entry.remove();
                }
                if let Some(selected) = selected {
                    lane.cursor = Some(owner);
                    return Ok(Some(selected));
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
#[path = "../../tests/authority/queue.rs"]
mod tests;
