//! Incremental non-proposed (`Pending` + `Gap`) rank index for
//! `get_pool_tx_detail_info`.
//!
//! Non-proposed accepted transactions are stored in sorted chunks of compact
//! [`AncestorRank`] keys paired with a direct hash map of inclusive ancestor
//! [`Aggregate`] totals. Together with the live owner they determine both the
//! public `AncestorsScoreSortKey` and the exact chunk sort key without keeping
//! duplicate priority structs in memory.

use super::{
    entry::{Accepted, Aggregate, Entry, Error, Status},
    graph,
};
use crate::component::sort_key::{AncestorRank, AncestorsScoreSortKey, TransactionPriority};
use crate::error::Reject;
use crate::util::{FastHashMap, fast_hash_map};
use ckb_snapshot::Snapshot;
use ckb_types::core::{Capacity, FeeRate, tx_pool::get_transaction_weight};

/// The stable part of the eviction order. At any fixed status a leaf has this
/// rank relative to other leaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct EvictionKey {
    fee: FeeRate,
    arrival: u64,
    pub(crate) hash: [u8; 32],
}

impl EvictionKey {
    pub(crate) fn new(value: &Accepted, arrival: u64, hash: [u8; 32]) -> Self {
        Self {
            fee: own_fee_rate(value),
            arrival,
            hash,
        }
    }

    pub(crate) fn at_status(self, status: Status) -> EvictionRank {
        EvictionRank {
            status,
            fee: self.fee,
            descendants: 1,
            arrival: self.arrival,
            hash: self.hash,
        }
    }
}

/// Smaller ranks are evicted first: pending before gap before proposed, then
/// lower fee rate, fewer descendants, earlier arrival and smaller hash.
/// Capacity trimming selects the minimum eligible family.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct EvictionRank {
    pub(crate) status: Status,
    pub(crate) fee: FeeRate,
    pub(crate) descendants: usize,
    pub(crate) arrival: u64,
    pub(crate) hash: [u8; 32],
}

impl EvictionRank {
    pub(crate) fn with_descendants(self, descendants: Aggregate) -> Self {
        let descendants_rate = FeeRate::calculate(
            descendants.fee(),
            get_transaction_weight(descendants.bytes, descendants.cycles),
        );
        Self {
            fee: self.fee.max(descendants_rate),
            descendants: descendants.count,
            ..self
        }
    }
}

pub(in crate::core) fn own_fee_rate(value: &Accepted) -> FeeRate {
    FeeRate::calculate(
        value.fee,
        get_transaction_weight(value.size, value.scripts.cycles()),
    )
}

/// Capacity refusals report the owner's own rate, even when its family
/// determined the eviction order.
pub(crate) fn capacity_rejection(value: &Accepted) -> Reject {
    let rate = own_fee_rate(value);
    Reject::Full(format!("the fee_rate for this transaction is: {rate}"))
}

type Priority = TransactionPriority<[u8; 32], AncestorRank>;

pub(crate) fn ancestor_rank(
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

pub(crate) fn score_parts(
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
pub(crate) fn score(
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

const CHUNK_TARGET: usize = 128;
const CHUNK_SPLIT: usize = CHUNK_TARGET * 2;
/// Maximum chunk count eligible for the non-blocking inline `ranked_detail`
/// fast path so summing trailing chunk lengths stays bounded on async workers.
const MAX_INLINE_CHUNKS: usize = 256;

#[derive(Default)]
pub(crate) struct RankedPriorities {
    longest: usize,
    chunks: Vec<Vec<Priority>>,
    by_hash: FastHashMap<[u8; 32], Aggregate>,
}

impl RankedPriorities {
    pub(in crate::core) fn covers(&self, limit: usize) -> bool {
        self.longest <= limit
    }

    pub(crate) fn ancestors(&self, limit: usize, hash: &[u8; 32]) -> Option<Aggregate> {
        self.covers(limit)
            .then(|| self.by_hash.get(hash).copied())
            .flatten()
    }

    /// A rank query sums chunk lengths after its binary search. Bound that
    /// work on an async worker even after sparse removals.
    pub(crate) fn fits_inline(&self) -> bool {
        self.chunks.len() <= MAX_INLINE_CHUNKS
    }

    /// Apply one accepted owner transition incrementally. Returns `false` when
    /// the projection cannot remain exact and must be retired by the caller.
    pub(in crate::core) fn update(
        &mut self,
        before: Option<(&Entry, Status)>,
        after: Option<(&Entry, Status)>,
        ancestors: Option<Aggregate>,
    ) -> bool {
        if let Some((owner, status)) = before
            && status != Status::Proposed
            && !self.remove(owner)
        {
            return false;
        }
        if let Some((owner, status)) = after
            && let Some(value) = owner.accepted()
        {
            let Some(sum) =
                ancestors.or_else(|| value.parents.is_empty().then(|| Aggregate::one(value)))
            else {
                return false;
            };
            self.longest = self.longest.max(sum.count);
            if status != Status::Proposed {
                let Ok(key) = priority(owner, sum) else {
                    return false;
                };
                return self.insert(key, sum);
            }
        }
        true
    }

    fn insert(&mut self, priority: Priority, sum: Aggregate) -> bool {
        let hash = priority.hash;
        if self.by_hash.insert(hash, sum).is_some() {
            return false;
        }
        if self.chunks.is_empty() {
            self.chunks.push(vec![priority]);
            return true;
        }
        let chunk_idx = self
            .chunks
            .partition_point(|chunk| chunk.last().is_some_and(|last| last < &priority))
            .min(self.chunks.len().saturating_sub(1));
        let Some(chunk) = self.chunks.get_mut(chunk_idx) else {
            return false;
        };
        let pos = chunk.partition_point(|entry| entry < &priority);
        chunk.insert(pos, priority);
        if chunk.len() >= CHUNK_SPLIT {
            let upper = chunk.split_off(CHUNK_TARGET);
            self.chunks.insert(chunk_idx.saturating_add(1), upper);
        }
        true
    }

    /// Retire one pending entry in O(log chunks + chunk_len) without a full
    /// scan. Returns `false` if the member was missing or inconsistent.
    pub(in crate::core) fn remove(&mut self, owner: &Entry) -> bool {
        let hash = owner.hash_bytes();
        let Some(sum) = self.by_hash.remove(&hash) else {
            return false;
        };
        let Ok(key) = priority(owner, sum) else {
            return false;
        };
        let chunk_idx = self
            .chunks
            .partition_point(|chunk| chunk.last().is_some_and(|last| last < &key));
        let Some(chunk) = self.chunks.get_mut(chunk_idx) else {
            return false;
        };
        let Ok(pos) = chunk.binary_search(&key) else {
            return false;
        };
        chunk.remove(pos);
        if chunk.is_empty() {
            self.chunks.remove(chunk_idx);
        }
        true
    }

    pub(crate) fn rank(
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
    pub(crate) fn rebuild(
        owners: &[std::sync::Arc<Entry>],
        snapshot: &Snapshot,
        limit: usize,
        pending_count: usize,
        target: &[u8; 32],
    ) -> Result<(Self, Aggregate), Error> {
        let status_lookup = snapshot.proposals().status_lookup(owners.len());
        let mut longest = 0usize;
        let mut pending = Vec::with_capacity(pending_count);
        let mut by_hash = fast_hash_map(pending_count);
        let mut target_ancestors = None;
        graph::visit_ancestors(owners, limit, |_, owner, value, _, sum| {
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
                longest,
                chunks,
                by_hash,
            },
            target_ancestors,
        ))
    }

    #[cfg(test)]
    pub(in crate::core) fn tracked_len_for_test(&self) -> usize {
        self.by_hash.len()
    }
}
