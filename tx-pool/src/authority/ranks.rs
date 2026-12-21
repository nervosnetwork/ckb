//! Incremental non-proposed (`Pending` + `Gap`) rank index for
//! `get_pool_tx_detail_info`.
//!
//! Non-proposed accepted transactions are stored in sorted chunks of compact
//! [`AncestorRank`] keys paired with a direct hash map of inclusive ancestor
//! [`Aggregate`] totals. Together with the live owner they determine both the
//! public `AncestorsScoreSortKey` and the exact chunk sort key without keeping
//! duplicate priority structs in memory.

use super::{
    membership::{self, Aggregate},
    model::{Accepted, Entry, Error, Status},
};
use crate::component::sort_key::{AncestorRank, AncestorsScoreSortKey, TransactionPriority};
use crate::util::{FastHashMap, fast_hash_map};
use ckb_snapshot::Snapshot;
use ckb_types::core::{Capacity, tx_pool::get_transaction_weight};

type Priority = TransactionPriority<[u8; 32], AncestorRank>;

pub(super) fn ancestor_rank(
    value: &Accepted,
    entries: usize,
    ancestors_fee: Capacity,
    ancestors_bytes: usize,
    ancestors_cycles: u64,
) -> AncestorRank {
    let weight = get_transaction_weight(value.size, value.scripts.cycles());
    if entries == 1 {
        AncestorRank::from_leaf(value.fee, weight)
    } else {
        AncestorsScoreSortKey {
            fee: value.fee,
            weight,
            ancestors_fee,
            ancestors_weight: get_transaction_weight(ancestors_bytes, ancestors_cycles),
        }
        .rank()
    }
}

pub(super) fn score_parts(
    fee: Capacity,
    size: usize,
    cycles: u64,
    ancestors: Aggregate,
) -> Result<AncestorsScoreSortKey, Error> {
    Ok(AncestorsScoreSortKey {
        fee,
        weight: get_transaction_weight(size, cycles),
        ancestors_fee: Capacity::shannons(
            u64::try_from(ancestors.fee).map_err(|_| Error::Full("query fee".into()))?,
        ),
        ancestors_weight: get_transaction_weight(ancestors.bytes, ancestors.cycles),
    })
}

#[cfg(test)]
pub(super) fn score(
    value: &Accepted,
    ancestors: Aggregate,
) -> Result<AncestorsScoreSortKey, Error> {
    score_parts(value.fee, value.size, value.scripts.cycles(), ancestors)
}

fn priority(owner: &Entry, sum: Aggregate) -> Result<Priority, Error> {
    let value = owner.accepted().ok_or(Error::Stale)?;
    let ancestors_fee = if sum.count == 1 {
        value.fee
    } else {
        Capacity::shannons(u64::try_from(sum.fee).map_err(|_| Error::Full("query fee".into()))?)
    };
    let rank = ancestor_rank(value, sum.count, ancestors_fee, sum.bytes, sum.cycles);
    Ok(Priority {
        score: rank,
        arrival: owner.arrival,
        hash: owner.hash_bytes(),
    })
}

const INVALID_GENERATION: u64 = u64::MAX;
const CHUNK_TARGET: usize = 128;
const CHUNK_SPLIT: usize = CHUNK_TARGET * 2;
/// Maximum chunk count eligible for the non-blocking inline `ranked_detail`
/// fast path so summing trailing chunk lengths stays bounded on async workers.
const MAX_INLINE_CHUNKS: usize = 256;

pub(super) struct RankedPriorities {
    generation: u64,
    longest: usize,
    chunks: Vec<Vec<Priority>>,
    by_hash: FastHashMap<[u8; 32], Aggregate>,
}

impl RankedPriorities {
    pub(super) fn empty(generation: u64) -> Self {
        Self {
            generation,
            longest: 0,
            chunks: Vec::new(),
            by_hash: FastHashMap::default(),
        }
    }

    pub(super) fn invalid() -> Self {
        Self::empty(INVALID_GENERATION)
    }

    /// Detach any non-empty rank index into `retired` for off-lock drop and
    /// mark this slot invalid. Once invalid, repeated calls are no-ops so an
    /// already-retired index is never overwritten within one commit.
    pub(super) fn invalidate_into(&mut self, retired: &mut Option<Self>) {
        if self.generation != INVALID_GENERATION
            || !self.by_hash.is_empty()
            || !self.chunks.is_empty()
        {
            let old = std::mem::replace(self, Self::invalid());
            if retired.is_none() {
                *retired = Some(old);
            }
        }
    }

    pub(super) fn is_current(&self, generation: u64, limit: usize) -> bool {
        generation != INVALID_GENERATION && self.generation == generation && self.longest <= limit
    }

    pub(super) fn ancestors(
        &self,
        generation: u64,
        limit: usize,
        hash: &[u8; 32],
    ) -> Option<Aggregate> {
        if !self.is_current(generation, limit) {
            return None;
        }
        self.by_hash.get(hash).copied()
    }

    /// A rank query sums chunk lengths after its binary search. Bound that
    /// work on an async worker even after sparse removals.
    pub(super) fn fits_inline(&self) -> bool {
        self.chunks.len() <= MAX_INLINE_CHUNKS
    }

    pub(super) fn update(
        &mut self,
        generation: u64,
        before: Option<(&Entry, Status)>,
        after: Option<(&Entry, Status)>,
        ancestors: Option<Aggregate>,
        retired: &mut Option<Self>,
    ) {
        if !self.is_current(generation, usize::MAX) {
            self.invalidate_into(retired);
            return;
        }
        if let Some((owner, status)) = before
            && status != Status::Proposed
            && !self.remove(owner, retired)
        {
            return;
        }
        if let Some((owner, status)) = after
            && let Some(value) = owner.accepted()
        {
            let Some(sum) =
                ancestors.or_else(|| value.parents.is_empty().then(|| Aggregate::one(value)))
            else {
                self.invalidate_into(retired);
                return;
            };
            self.longest = self.longest.max(sum.count);
            if status != Status::Proposed {
                let Ok(key) = priority(owner, sum) else {
                    self.invalidate_into(retired);
                    return;
                };
                self.insert(key, sum, retired);
            }
        }
    }

    fn insert(&mut self, priority: Priority, sum: Aggregate, retired: &mut Option<Self>) {
        let hash = priority.hash;
        if self.by_hash.insert(hash, sum).is_some() {
            // Unexpected duplicate priority key invalidates the projection.
            self.invalidate_into(retired);
            return;
        }
        if self.chunks.is_empty() {
            self.chunks.push(vec![priority]);
            return;
        }
        let chunk_idx = self
            .chunks
            .partition_point(|chunk| chunk.last().is_some_and(|last| last < &priority))
            .min(self.chunks.len().saturating_sub(1));
        let Some(chunk) = self.chunks.get_mut(chunk_idx) else {
            self.invalidate_into(retired);
            return;
        };
        let pos = chunk.partition_point(|entry| entry < &priority);
        chunk.insert(pos, priority);
        if chunk.len() >= CHUNK_SPLIT {
            let upper = chunk.split_off(CHUNK_TARGET);
            self.chunks.insert(chunk_idx.saturating_add(1), upper);
        }
    }

    /// Retire one pending entry in O(log chunks + chunk_len) without a full
    /// scan. A missing member invalidates the projection into `retired`.
    pub(super) fn remove(&mut self, owner: &Entry, retired: &mut Option<Self>) -> bool {
        let hash = owner.hash_bytes();
        let Some(sum) = self.by_hash.remove(&hash) else {
            self.invalidate_into(retired);
            return false;
        };
        let Ok(key) = priority(owner, sum) else {
            self.invalidate_into(retired);
            return false;
        };
        let chunk_idx = self
            .chunks
            .partition_point(|chunk| chunk.last().is_some_and(|last| last < &key));
        let Some(chunk) = self.chunks.get_mut(chunk_idx) else {
            self.invalidate_into(retired);
            return false;
        };
        let Ok(pos) = chunk.binary_search(&key) else {
            self.invalidate_into(retired);
            return false;
        };
        chunk.remove(pos);
        if chunk.is_empty() {
            self.chunks.remove(chunk_idx);
        }
        true
    }

    pub(super) fn rank(
        &self,
        hash: [u8; 32],
        arrival: u64,
        score: &AncestorsScoreSortKey,
    ) -> usize {
        let key = Priority {
            hash,
            arrival,
            score: score.rank(),
        };
        self.ahead(&key).saturating_add(1)
    }

    /// Number of indexed pending entries strictly ahead of `target`.
    fn ahead(&self, target: &Priority) -> usize {
        let chunk_idx = self
            .chunks
            .partition_point(|chunk| chunk.last().is_some_and(|last| last <= target));
        let Some((first, tail)) = self.chunks.get(chunk_idx..).and_then(|s| s.split_first()) else {
            return 0;
        };
        let pos = first.partition_point(|entry| entry <= target);
        first
            .len()
            .saturating_sub(pos)
            .saturating_add(tail.iter().map(Vec::len).sum())
    }

    /// Rebuild the complete pending rank index off-lock from a captured accepted
    /// cut, returning both the index and the queried `target` transaction's
    /// inclusive ancestor aggregate from the same single traversal.
    pub(super) fn rebuild(
        owners: &[std::sync::Arc<Entry>],
        snapshot: &Snapshot,
        generation: u64,
        limit: usize,
        pending_count: usize,
        target: &[u8; 32],
    ) -> Result<(Self, Aggregate), Error> {
        let status_lookup = snapshot.proposals().status_lookup(owners.len());
        let mut longest = 0usize;
        let mut pending = Vec::with_capacity(pending_count);
        let mut by_hash = fast_hash_map(pending_count);
        let mut target_ancestors = None;
        membership::visit_ancestors(owners, limit, |root, _, sum| {
            let Some(owner) = owners.get(root) else {
                return Err(Error::Fault("rank rebuild ordinal"));
            };
            let value = owner.accepted().ok_or(Error::Stale)?;
            longest = longest.max(sum.count);
            if owner.hash_bytes() == *target {
                target_ancestors = Some(sum);
            }
            if value.status_with(|| status_lookup(owner.transaction.proposal_short_id_reader()))
                != Status::Proposed
            {
                let key = priority(owner, sum)?;
                by_hash.insert(key.hash, sum);
                pending.push(key);
            }
            Ok(())
        })?;
        let target_ancestors = target_ancestors.ok_or(Error::Stale)?;
        pending.sort_unstable();
        let chunks = pending
            .chunks(CHUNK_TARGET)
            .map(|slice| slice.to_vec())
            .collect();
        Ok((
            Self {
                generation,
                longest,
                chunks,
                by_hash,
            },
            target_ancestors,
        ))
    }
}

#[cfg(test)]
#[path = "../tests/authority/ranks.rs"]
mod tests;
