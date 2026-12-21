use crate::util::fee_rate_cross_product;
use ckb_types::core::{Capacity, tx_pool::AncestorsScoreSortKey as CoreAncestorsScoreSortKey};
use std::cmp::Ordering;

/// Full transaction and ancestor scores exposed by the pool.
#[derive(Eq, PartialEq, Clone, Debug)]
pub struct AncestorsScoreSortKey {
    pub fee: Capacity,
    pub weight: u64,
    pub ancestors_fee: Capacity,
    pub ancestors_weight: u64,
}

impl AncestorsScoreSortKey {
    /// Return the lower of the two fee rates without rounding.
    pub(crate) fn min_fee_and_weight(&self) -> (Capacity, u64) {
        // Avoid division a_fee/a_weight > b_fee/b_weight.
        let tx_weight = fee_rate_cross_product(self.fee.as_u64(), self.ancestors_weight);
        let ancestors_weight = fee_rate_cross_product(self.ancestors_fee.as_u64(), self.weight);

        if tx_weight < ancestors_weight {
            (self.fee, self.weight)
        } else {
            (self.ancestors_fee, self.ancestors_weight)
        }
    }

    pub(crate) fn rank(&self) -> AncestorRank {
        let (fee, weight) = self.min_fee_and_weight();
        AncestorRank {
            fee: fee.as_u64(),
            weight,
            ancestors_weight: self.ancestors_weight,
        }
    }
}

impl PartialOrd for AncestorsScoreSortKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for AncestorsScoreSortKey {
    fn cmp(&self, other: &Self) -> Ordering {
        self.rank().cmp(&other.rank())
    }
}

/// Compact sort key retaining only the limiting fee rate and ancestor weight
/// tie-breaker so repeated rank-index comparisons take 2 `u128` multiplies
/// instead of 6.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AncestorRank {
    fee: u64,
    weight: u64,
    ancestors_weight: u64,
}

impl AncestorRank {
    /// Construct directly for a parentless leaf (`ancestors == own`) without
    /// redundant fee-rate cross-product comparisons.
    #[inline]
    pub(crate) fn from_leaf(fee: Capacity, weight: u64) -> Self {
        Self {
            fee: fee.as_u64(),
            weight,
            ancestors_weight: weight,
        }
    }
}

impl PartialEq for AncestorRank {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for AncestorRank {}

impl PartialOrd for AncestorRank {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for AncestorRank {
    fn cmp(&self, other: &Self) -> Ordering {
        fee_rate_cross_product(self.fee, other.weight)
            .cmp(&fee_rate_cross_product(other.fee, self.weight))
            .then_with(|| self.ancestors_weight.cmp(&other.ancestors_weight))
    }
}

impl From<AncestorsScoreSortKey> for CoreAncestorsScoreSortKey {
    fn from(val: AncestorsScoreSortKey) -> Self {
        CoreAncestorsScoreSortKey {
            fee: val.fee,
            weight: val.weight,
            ancestors_fee: val.ancestors_fee,
            ancestors_weight: val.ancestors_weight,
        }
    }
}

impl std::fmt::Display for AncestorsScoreSortKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "fee: {:#02X}, ancestors_fee: {:#02X}, weight: {:#02X}, ancestors_weight: {:#02X}",
            self.fee.as_u64(),
            self.ancestors_fee.as_u64(),
            self.weight,
            self.ancestors_weight
        )
    }
}

/// Higher priority wins: ancestor score, then earlier arrival and smaller hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TransactionPriority<H, S = AncestorsScoreSortKey> {
    pub(crate) score: S,
    pub(crate) arrival: u64,
    pub(crate) hash: H,
}

impl<H: Ord, S: Ord> Ord for TransactionPriority<H, S> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.score
            .cmp(&other.score)
            .then_with(|| other.arrival.cmp(&self.arrival))
            .then_with(|| other.hash.cmp(&self.hash))
    }
}

impl<H: Ord, S: Ord> PartialOrd for TransactionPriority<H, S> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ancestor_rank_eq_is_consistent_with_ord() {
        let a = AncestorRank {
            fee: 100,
            weight: 100,
            ancestors_weight: 200,
        };
        let b = AncestorRank {
            fee: 200,
            weight: 200,
            ancestors_weight: 200,
        };
        assert_eq!(a.cmp(&b), Ordering::Equal);
        assert_eq!(a, b);
    }
}
