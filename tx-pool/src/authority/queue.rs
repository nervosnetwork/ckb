//! Two factual queues with separate locks. Pop releases its lane before acquiring owner guards.
use super::{
    budget::{ActiveBudget, ActivePermit},
    model::{Entry, Error, FullReason, Phase},
};
use crate::util::DeadlineCache;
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

/// The queue projection of a runnable owner phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WorkStage {
    Resolve,
    Verify,
}

impl WorkStage {
    pub(super) fn for_phase(phase: &Phase) -> Option<Self> {
        match phase {
            Phase::Resolve => Some(Self::Resolve),
            Phase::Verify(_) => Some(Self::Verify),
            Phase::Waiting(_) | Phase::Accepted(_) | Phase::Replaced(_) => None,
        }
    }
}

/// A worker's selection range. `Any` compares both queues by their normal key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WorkSelection {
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
#[allow(
    dead_code,
    reason = "Owned solely to defer deallocating drained lane maps until after lock release."
)]
pub(super) struct RetiredQueues(Lane, Lane);

#[cfg(test)]
impl RetiredQueues {
    pub(super) fn queued_len(&self) -> usize {
        self.0.len.saturating_add(self.1.len)
    }

    pub(super) fn lane_len(&self, stage: WorkStage) -> usize {
        match stage {
            WorkStage::Resolve => self.0.len,
            WorkStage::Verify => self.1.len,
        }
    }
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
    // Exact entries across small/large maps, including uncollected stale Weak values.
    len: usize,
}

impl Lane {
    /// Remove an exact entry by key and settle its owner row and lane count together.
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "Each successful removal owns one entry already included in the lane count."
    )]
    fn remove(
        &mut self,
        owner: WorkOwner,
        size: SizeClass,
        key: &Key,
        expected: &Arc<Entry>,
    ) -> bool {
        let BTreeEntry::Occupied(mut owner_entry) = self.owners.entry(owner) else {
            return false;
        };
        let entries = owner_entry.get_mut().entries_mut(size);
        let removed = match entries.entry(*key) {
            BTreeEntry::Occupied(entry)
                if std::ptr::eq(entry.get().as_ptr(), Arc::as_ptr(expected)) =>
            {
                entry.remove();
                true
            }
            _ => false,
        };
        if removed {
            self.len -= 1;
        }
        if owner_entry.get().is_empty() {
            owner_entry.remove();
        }
        removed
    }

    #[expect(
        clippy::arithmetic_side_effects,
        reason = "Popping the first entry of a non-empty owner map removes one counted entry."
    )]
    fn pop_owner_front(&mut self, owner: WorkOwner, size: SizeClass) -> bool {
        let BTreeEntry::Occupied(mut owner_entry) = self.owners.entry(owner) else {
            return false;
        };
        let popped = owner_entry
            .get_mut()
            .entries_mut(size)
            .pop_first()
            .is_some();
        if popped {
            self.len -= 1;
        }
        if owner_entry.get().is_empty() {
            owner_entry.remove();
        }
        popped
    }
}

pub(super) struct Queues {
    resolve: Mutex<Lane>,
    verify: Mutex<Lane>,
    total_len: AtomicUsize,
    verify_len: AtomicUsize,
    paced_peers: DeadlineCache<PeerIndex>,
    order: VerifyOrdering,
    large_threshold: u64,
}

impl Queues {
    pub(super) fn new(order: VerifyOrdering, large_threshold: u64) -> Self {
        Self {
            resolve: Mutex::new(Lane::default()),
            verify: Mutex::new(Lane::default()),
            total_len: AtomicUsize::new(0),
            verify_len: AtomicUsize::new(0),
            paced_peers: DeadlineCache::new(PEER_PACING_CAPACITY),
            order,
            large_threshold,
        }
    }

    /// Softly deprioritize a remote peer for `delay` after heavy or over-budget
    /// VM CPU consumption. Scheduling remains strictly work-conserving: if only
    /// paced peers have runnable work, they are still served immediately.
    pub(super) fn pace_peer(&self, peer: PeerIndex, delay: Duration) {
        if delay.is_zero() {
            return;
        }
        let Some(deadline) = Instant::now().checked_add(delay) else {
            return;
        };
        self.paced_peers.record_max(peer, deadline);
    }

    fn decrement_len(&self, stage: WorkStage) {
        self.total_len.fetch_sub(1, AtomicOrdering::AcqRel);
        if stage == WorkStage::Verify {
            self.verify_len.fetch_sub(1, AtomicOrdering::AcqRel);
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.total_len.load(AtomicOrdering::Acquire) == 0
    }

    pub(super) fn has_verify_work(&self) -> bool {
        self.verify_len.load(AtomicOrdering::Acquire) > 0
    }

    /// Remaining work in both queues; selected jobs have already been removed.
    pub(super) fn queued_len(&self) -> usize {
        self.total_len.load(AtomicOrdering::Acquire)
    }

    pub(super) fn take(&self) -> RetiredQueues {
        let mut resolve = self.resolve.lock();
        let mut verify = self.verify.lock();
        let taken_resolve = std::mem::take(&mut *resolve);
        let taken_verify = std::mem::take(&mut *verify);
        self.total_len.store(0, AtomicOrdering::Release);
        self.verify_len.store(0, AtomicOrdering::Release);
        self.paced_peers.clear();
        RetiredQueues(taken_resolve, taken_verify)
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

    #[expect(
        clippy::arithmetic_side_effects,
        reason = "The count grows only for a newly allocated map entry; live entries cannot exceed usize."
    )]
    pub(super) fn insert(&self, entry: &Arc<Entry>) {
        let Some(Placement {
            stage,
            size,
            owner,
            key,
        }) = self.placement(entry)
        else {
            return;
        };
        let mut lane = self.lane(stage).lock();
        let queue = lane.owners.entry(owner).or_default();
        let entries = queue.entries_mut(size);
        if entries.insert(key, Arc::downgrade(entry)).is_none() {
            lane.len += 1;
            self.total_len.fetch_add(1, AtomicOrdering::AcqRel);
            if stage == WorkStage::Verify {
                self.verify_len.fetch_add(1, AtomicOrdering::AcqRel);
            }
        }
    }

    pub(super) fn remove(&self, entry: &Arc<Entry>) {
        let Some(Placement {
            stage,
            size,
            owner,
            key,
        }) = self.placement(entry)
        else {
            return;
        };
        if self.lane(stage).lock().remove(owner, size, &key, entry) {
            self.decrement_len(stage);
        }
    }

    /// Active memory/peer capacity is reserved before removing the exact item.
    /// Neither this queue nor the budget mutex ever waits for an owner lock.
    pub(super) fn pop(
        &self,
        stage: WorkStage,
        selection: WorkSelection,
        budget: &Arc<ActiveBudget>,
    ) -> Result<Option<(Arc<Entry>, ActivePermit)>, Error> {
        let mut lane = self.lane(stage).lock();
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
                loop {
                    let head = lane.owners.get(&owner).and_then(|queue| {
                        queue
                            .front(selection)
                            .map(|(size, entry)| (size, entry.upgrade()))
                    });
                    let Some((size, entry)) = head else {
                        break;
                    };
                    let selected = match entry {
                        Some(entry) => match budget.active(entry.source) {
                            Ok(reservation) => Some((entry, reservation)),
                            // Total capacity blocks every peer and both work stages.
                            Err(error @ Error::Full(FullReason::Active)) => return Err(error),
                            Err(Error::Full(_)) => break,
                            Err(error) => return Err(error),
                        },
                        None => None,
                    };
                    if lane.pop_owner_front(owner, size) {
                        self.decrement_len(stage);
                    }
                    if let Some(selected) = selected {
                        lane.cursor = Some(owner);
                        return Ok(Some(selected));
                    }
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
impl Queues {
    /// Preserve stale Weak entries in the observation so tests can detect them.
    pub(super) fn queued_owners(&self) -> [Vec<Weak<Entry>>; 2] {
        [&self.resolve, &self.verify].map(|lane| {
            let lane = lane.lock();
            assert!(
                lane.owners
                    .values()
                    .all(|owner| !owner.small.is_empty() || !owner.large.is_empty())
            );
            lane.owners
                .values()
                .flat_map(|owner| owner.small.values().chain(owner.large.values()))
                .cloned()
                .collect()
        })
    }
}

#[cfg(test)]
#[path = "../tests/authority/queue.rs"]
mod tests;
