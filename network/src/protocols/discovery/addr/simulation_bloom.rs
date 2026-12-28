use super::{BLOOM_BUCKET_BITS, BLOOM_FALSE_POSITIVE_RATE};
use bloom_filters::DefaultBuildHashKernels;

// Simulation-only equivalent of bloom-filters 0.1.2 StableBloomFilter. The
// dependency uses thread randomness on every insert and has no RNG hook.
// Keep this implementation in sync with upstream changes.
pub(super) struct SimulatedAddrKnown {
    buckets: Vec<u8>,
    hashes: bloom_filters::DefaultHashKernels<bloom_filters::DefaultBuildHasher>,
    decrement_count: usize,
    rng: rand::rngs::StdRng,
}

impl SimulatedAddrKnown {
    #[cfg(all(test, not(target_family = "wasm")))]
    pub(super) fn buckets(&self) -> &[u8] {
        &self.buckets
    }

    pub(super) fn new(buckets: usize, seed: u64) -> Self {
        use bloom_filters::BuildHashKernels;
        use rand::{RngCore, SeedableRng};

        let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
        let false_positive_rate = BLOOM_FALSE_POSITIVE_RATE;
        let hash_count = (false_positive_rate.log2().abs().ceil() as usize)
            .min(buckets)
            .max(1);
        let max_value = f64::from((1_u8 << BLOOM_BUCKET_BITS) - 1);
        let m = buckets as f64;
        let k = hash_count as f64;
        let sub_denom = (1.0 - false_positive_rate.powf(1.0 / k)).powf(1.0 / max_value);
        let denom = (1.0 / sub_denom - 1.0) * (1.0 / k - 1.0 / m);
        let decrement_count = (1.0 / denom).ceil().max(1.0) as usize;
        let hashes = DefaultBuildHashKernels::new(
            rng.next_u64() as usize,
            bloom_filters::DefaultBuildHasher,
        )
        .with_k(hash_count, buckets);
        Self {
            buckets: vec![0; buckets],
            hashes,
            decrement_count,
            rng,
        }
    }

    pub(super) fn insert<T: std::hash::Hash>(&mut self, key: &T) {
        use bloom_filters::HashKernels;
        use rand::RngCore;

        let start = self.rng.next_u64() as usize;
        for i in 0..self.decrement_count {
            let bucket = start.wrapping_add(i) % self.buckets.len();
            self.buckets[bucket] = self.buckets[bucket].saturating_sub(1);
        }
        for bucket in self.hashes.hash_iter(key) {
            self.buckets[bucket] = (1_u8 << BLOOM_BUCKET_BITS) - 1;
        }
    }

    pub(super) fn contains<T: std::hash::Hash>(&self, key: &T) -> bool {
        use bloom_filters::HashKernels;
        self.hashes
            .hash_iter(key)
            .all(|bucket| self.buckets[bucket] > 0)
    }
}
