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

pub(super) fn score(
    value: &Accepted,
    ancestors: Aggregate,
) -> Result<AncestorsScoreSortKey, Error> {
    Ok(AncestorsScoreSortKey {
        fee: value.fee,
        weight: get_transaction_weight(value.size, value.scripts.cycles()),
        ancestors_fee: Capacity::shannons(
            u64::try_from(ancestors.fee).map_err(|_| Error::Full("query fee".into()))?,
        ),
        ancestors_weight: get_transaction_weight(ancestors.bytes, ancestors.cycles),
    })
}

fn priority(owner: &Entry, sum: Aggregate) -> Result<Priority, Error> {
    let value = owner.accepted().ok_or(Error::Stale)?;
    let rank = if sum.count == 1 {
        let weight = get_transaction_weight(value.size, value.scripts.cycles());
        AncestorRank::from_leaf(value.fee, weight)
    } else {
        score(value, sum)?.rank()
    };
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

#[derive(Default)]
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

    pub(super) fn invalidate(&mut self) {
        if self.generation != INVALID_GENERATION || !self.by_hash.is_empty() {
            *self = Self::invalid();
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
    ) {
        if !self.is_current(generation, usize::MAX) {
            self.invalidate();
            return;
        }
        if let Some((owner, status)) = before
            && status != Status::Proposed
            && !self.remove(owner)
        {
            return;
        }
        if let Some((owner, status)) = after
            && let Some(value) = owner.accepted()
        {
            let Some(sum) =
                ancestors.or_else(|| value.parents.is_empty().then(|| Aggregate::one(value)))
            else {
                self.invalidate();
                return;
            };
            self.longest = self.longest.max(sum.count);
            if status != Status::Proposed {
                let Ok(key) = priority(owner, sum) else {
                    self.invalidate();
                    return;
                };
                self.insert(key, sum);
            }
        }
    }

    #[expect(
        clippy::arithmetic_side_effects,
        reason = "Chunk split indices are bounded by CHUNK_SPLIT."
    )]
    fn insert(&mut self, priority: Priority, sum: Aggregate) {
        let hash = priority.hash;
        if self.by_hash.insert(hash, sum).is_some() {
            // Unexpected duplicate priority key invalidates the projection.
            self.invalidate();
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
            self.invalidate();
            return;
        };
        let pos = chunk.partition_point(|entry| entry < &priority);
        chunk.insert(pos, priority);
        if chunk.len() >= CHUNK_SPLIT {
            let upper = chunk.split_off(CHUNK_TARGET);
            self.chunks.insert(chunk_idx + 1, upper);
        }
    }

    /// Retire one pending entry in O(log chunks + chunk_len) without a full
    /// scan. A missing member invalidates the projection.
    pub(super) fn remove(&mut self, owner: &Entry) -> bool {
        let hash = owner.hash_bytes();
        let Some(sum) = self.by_hash.remove(&hash) else {
            self.invalidate();
            return false;
        };
        let Ok(key) = priority(owner, sum) else {
            self.invalidate();
            return false;
        };
        let chunk_idx = self
            .chunks
            .partition_point(|chunk| chunk.last().is_some_and(|last| last < &key));
        let Some(chunk) = self.chunks.get_mut(chunk_idx) else {
            self.invalidate();
            return false;
        };
        let Ok(pos) = chunk.binary_search(&key) else {
            self.invalidate();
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
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "Counts are bounded by the chunked pending population."
    )]
    fn ahead(&self, target: &Priority) -> usize {
        let chunk_idx = self
            .chunks
            .partition_point(|chunk| chunk.last().is_some_and(|last| last <= target));
        let Some((first, tail)) = self.chunks.get(chunk_idx..).and_then(|s| s.split_first()) else {
            return 0;
        };
        let pos = first.partition_point(|entry| entry <= target);
        (first.len() - pos) + tail.iter().map(Vec::len).sum::<usize>()
    }

    /// Rebuild the complete pending rank index off-lock from a captured accepted cut.
    pub(super) fn rebuild(
        owners: &[std::sync::Arc<Entry>],
        snapshot: &Snapshot,
        generation: u64,
        limit: usize,
        pending_count: usize,
    ) -> Result<Self, Error> {
        let entries: Vec<&Entry> = owners.iter().map(std::sync::Arc::as_ref).collect();
        let mut longest = 0usize;
        let mut pending = Vec::with_capacity(pending_count);
        let mut by_hash = fast_hash_map(pending_count);
        membership::visit_ancestors(&entries, limit, |root, _, sum| {
            let Some(owner) = owners.get(root) else {
                return Err(Error::Fault("rank rebuild ordinal"));
            };
            let value = owner.accepted().ok_or(Error::Stale)?;
            longest = longest.max(sum.count);
            if value.status(&owner.transaction, snapshot) != Status::Proposed {
                let key = priority(owner, sum)?;
                by_hash.insert(key.hash, sum);
                pending.push(key);
            }
            Ok(())
        })?;
        pending.sort_unstable();
        let chunks = pending
            .chunks(CHUNK_TARGET)
            .map(|slice| slice.to_vec())
            .collect();
        Ok(Self {
            generation,
            longest,
            chunks,
            by_hash,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::tests::common::{accept, store, tx};
    use ckb_types::packed::Byte32;

    #[test]
    fn chunked_ranks_match_sorted_reference_across_splits_and_removals() {
        let store = store();
        let mut ranks = RankedPriorities::empty(0);
        let mut reference = Vec::new();
        let mut owners = Vec::new();
        for i in 0..1_000u32 {
            let fee = u64::from((i * 37) % 113);
            let mut hash = [0u8; 32];
            hash[..4].copy_from_slice(&i.to_be_bytes());
            let id = accept(
                &store,
                tx(i).fake_hash(Byte32::new(hash)),
                fee,
                1,
                Status::Pending,
            );
            let owner = store.point(&id).1.unwrap();
            let value = owner.accepted().unwrap();
            let weight = get_transaction_weight(value.size, 1);
            let score = AncestorsScoreSortKey {
                fee: Capacity::shannons(fee),
                weight,
                ancestors_fee: Capacity::shannons(fee),
                ancestors_weight: weight,
            };
            ranks.update(0, None, Some((&owner, Status::Pending)), None);
            reference.push(TransactionPriority {
                hash,
                arrival: owner.arrival,
                score,
            });
            owners.push(owner);
        }
        reference.sort();
        for (idx, p) in reference.iter().enumerate() {
            assert_eq!(
                ranks.rank(p.hash, p.arrival, &p.score),
                reference.len() - idx
            );
        }
        for owner in owners.iter().step_by(2) {
            assert!(ranks.remove(owner));
            assert!(ranks.ancestors(0, 1, &owner.hash_bytes()).is_none());
            reference.retain(|p| p.hash != owner.hash_bytes());
        }
        assert!(ranks.is_current(0, usize::MAX));
        for (idx, p) in reference.iter().enumerate() {
            assert_eq!(
                ranks.rank(p.hash, p.arrival, &p.score),
                reference.len() - idx
            );
        }
    }
}
