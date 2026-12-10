use std::collections::hash_map::RandomState;

use bloom_filters::{BloomFilter, DefaultBuildHashKernels, StableBloomFilter};
use p2p::{ProtocolId, SessionId, context::SessionContext, multiaddr::Multiaddr};

use crate::Flags;

pub(crate) const DEFAULT_BUCKETS_NUM: usize = 5000;
const BLOOM_BUCKET_BITS: u8 = 3;
const BLOOM_FALSE_POSITIVE_RATE: f64 = 0.03;

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum Misbehavior {
    // Already received GetNodes message
    DuplicateGetNodes,
    // Already received Nodes(announce=false) message
    DuplicateFirstNodes,
    // Nodes message include too many items
    TooManyItems { announce: bool, length: usize },
    // Too many address in one item
    TooManyAddresses(usize),
    // Decode message error
    InvalidData,
}

/// Misbehavior report result
pub enum MisbehaveResult {
    /// Disconnect this peer
    Disconnect,
}

impl MisbehaveResult {
    pub fn is_disconnect(&self) -> bool {
        match self {
            MisbehaveResult::Disconnect => true,
            // _ => false,
        }
    }
}

// FIXME: Should be peer store?
pub trait AddressManager {
    fn register(&self, id: SessionId, pid: ProtocolId, version: &str) -> bool;
    fn unregister(&self, id: SessionId, pid: ProtocolId);
    fn is_valid_addr(&self, addr: &Multiaddr) -> bool;
    fn add_new_addr(&mut self, session_id: SessionId, addr: (Multiaddr, Flags));
    fn add_new_addrs(&mut self, session_id: SessionId, addrs: Vec<(Multiaddr, Flags)>);
    fn misbehave(&mut self, session: &SessionContext, kind: &Misbehavior) -> MisbehaveResult;
    fn get_random(&mut self, n: usize, target: Flags) -> Vec<(Multiaddr, Flags)>;
    fn required_flags(&self) -> Flags;
    fn node_flags(&self, id: SessionId) -> Option<Flags>;
}

// bitcoin: bloom.h, bloom.cpp => CRollingBloomFilter
pub struct AddrKnown {
    filter: KnownFilter,
}

enum KnownFilter {
    Native(StableBloomFilter<DefaultBuildHashKernels<RandomState>>),
    #[cfg(feature = "simulation")]
    Simulated(Box<SimulatedAddrKnown>),
}

impl AddrKnown {
    pub(crate) fn new(buckets_num: usize) -> AddrKnown {
        #[cfg(feature = "simulation")]
        if crate::seeded_network_rng_active() {
            return AddrKnown {
                filter: KnownFilter::Simulated(Box::new(SimulatedAddrKnown::new(
                    buckets_num,
                    crate::with_network_rng(|rng| rng.next_u64()),
                ))),
            };
        }
        AddrKnown {
            filter: KnownFilter::Native(StableBloomFilter::new(
                buckets_num,
                BLOOM_BUCKET_BITS,
                BLOOM_FALSE_POSITIVE_RATE,
                DefaultBuildHashKernels::new(rand::random(), RandomState::default()),
            )),
        }
    }

    pub(crate) fn insert<T: ::std::hash::Hash>(&mut self, key: T) {
        match &mut self.filter {
            KnownFilter::Native(filter) => filter.insert(&key),
            #[cfg(feature = "simulation")]
            KnownFilter::Simulated(filter) => filter.insert(&key),
        }
    }

    pub(crate) fn extend<'a, T: 'a + ::std::hash::Hash>(
        &mut self,
        keys: impl Iterator<Item = &'a T>,
    ) {
        for key in keys {
            self.insert(key)
        }
    }

    pub(crate) fn contains<T: ::std::hash::Hash>(&self, addr: &T) -> bool {
        match &self.filter {
            KnownFilter::Native(filter) => filter.contains(addr),
            #[cfg(feature = "simulation")]
            KnownFilter::Simulated(filter) => filter.contains(addr),
        }
    }
}

// Simulation-only equivalent of bloom-filters 0.1.2 StableBloomFilter. The
// dependency uses thread randomness on every insert and has no RNG hook.
// Keep the production filter above; changes upstream must also be reflected here.
#[cfg(feature = "simulation")]
struct SimulatedAddrKnown {
    buckets: Vec<u8>,
    hashes: bloom_filters::DefaultHashKernels<bloom_filters::DefaultBuildHasher>,
    decrement_count: usize,
    rng: rand::rngs::StdRng,
}

#[cfg(feature = "simulation")]
impl SimulatedAddrKnown {
    fn new(buckets: usize, seed: u64) -> Self {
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

    fn insert<T: std::hash::Hash>(&mut self, key: &T) {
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

    fn contains<T: std::hash::Hash>(&self, key: &T) -> bool {
        use bloom_filters::HashKernels;
        self.hashes
            .hash_iter(key)
            .all(|bucket| self.buckets[bucket] > 0)
    }
}

impl Default for AddrKnown {
    fn default() -> AddrKnown {
        AddrKnown::new(DEFAULT_BUCKETS_NUM)
    }
}

#[cfg(all(test, feature = "simulation"))]
mod simulation_tests {
    use super::{AddrKnown, KnownFilter};

    #[test]
    fn seeded_filter_preserves_membership_and_unseeded_filter_is_unchanged() {
        let mut ordinary = AddrKnown::new(5000);
        assert!(matches!(ordinary.filter, KnownFilter::Native(_)));
        ordinary.insert(1_u64);
        assert!(ordinary.contains(&1_u64));

        crate::with_simulation_seed(7, || {
            let mut filter = AddrKnown::new(5000);
            assert!(matches!(filter.filter, KnownFilter::Simulated(_)));
            for key in 0_u64..500 {
                filter.insert(key);
                assert!(filter.contains(&key));
            }
            let keys = [501_u64, 502, 503];
            filter.extend(keys.iter());
            assert!(keys.iter().all(|key| filter.contains(key)));
        });
    }

    #[test]
    fn discovery_filter_replays_across_processes() {
        const CHILD: &str = "CKB_DISCOVERY_FILTER_SEED";
        if let Ok(seed) = std::env::var(CHILD) {
            crate::with_simulation_seed(seed.parse().unwrap(), || {
                let mut filter = AddrKnown::new(128);
                for key in 0_u64..500 {
                    filter.insert(key);
                }
                let results: Vec<_> = (0_u64..600).map(|key| filter.contains(&key)).collect();
                let KnownFilter::Simulated(simulated) = &filter.filter else {
                    panic!("seeded simulation must use the simulated filter");
                };
                let buckets = &simulated.buckets;
                eprintln!("DISCOVERY_FILTER={buckets:?}:{results:?}");
            });
            return;
        }
        let run = |seed: u64| {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "protocols::discovery::addr::simulation_tests::discovery_filter_replays_across_processes",
                    "--nocapture",
                ])
                .env(CHILD, seed.to_string())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stderr = String::from_utf8(output.stderr).unwrap();
            stderr
                .lines()
                .find(|line| line.starts_with("DISCOVERY_FILTER="))
                .unwrap()
                .to_owned()
        };
        let first = run(7);
        assert_eq!(first, run(7));
        assert_ne!(first, run(19));
    }
}
