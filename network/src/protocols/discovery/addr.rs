use std::collections::hash_map::RandomState;

use bloom_filters::{BloomFilter, DefaultBuildHashKernels, StableBloomFilter};
use p2p::{ProtocolId, SessionId, context::SessionContext, multiaddr::Multiaddr};

use crate::Flags;

#[cfg(feature = "simulation")]
mod simulation_bloom;
#[cfg(feature = "simulation")]
use simulation_bloom::SimulatedAddrKnown;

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

/// Result of registering a session with the Discovery protocol
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegisterResult {
    /// Registered non-anchor peer that participates in discovery
    Registered,
    /// Anchor (block-relay-only) peer: keep connected, skip discovery
    Anchor,
    /// Unregistered session (or active feeler): disconnect immediately
    Unregistered,
}

// FIXME: Should be peer store?
pub trait AddressManager {
    fn register(&self, id: SessionId, pid: ProtocolId, version: &str) -> RegisterResult;
    fn is_registered(&self, id: SessionId) -> bool;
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

    #[cfg(not(target_family = "wasm"))]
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
                let buckets = simulated.buckets();
                eprintln!("DISCOVERY_FILTER={buckets:?}:{results:?}");
            });
            return;
        }
        let run = |seed: u64| {
            let output = crate::simulation_test_process::run_trace_child(
                "protocols::discovery::addr::simulation_tests::discovery_filter_replays_across_processes",
                CHILD,
                &seed.to_string(),
                std::time::Duration::from_secs(30),
            ).unwrap();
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
