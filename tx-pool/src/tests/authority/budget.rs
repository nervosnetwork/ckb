//! Pure Layer 1 (`core::limits` + `core::entry::Amount`) capacity bounds and
//! wide-arithmetic tests with zero dependency on `Store`, `State`, or `Queue`.

use super::Limits;
use crate::{
    constants::ResidencyLimits,
    core::entry::{Amount, Error},
    tests::common::txs::config,
};
use ckb_app_config::TxPoolConfig;
use ckb_chain_spec::consensus::Consensus;

impl Limits {
    pub(crate) fn new(config: &TxPoolConfig, consensus: &Consensus) -> Result<Self, Error> {
        Self::with_runtime_workers(config, consensus, None)
    }

    pub(crate) fn with_residency(
        config: &TxPoolConfig,
        consensus: &Consensus,
        residency: ResidencyLimits,
    ) -> Result<Self, Error> {
        Self::with_residency_for_runtime(config, consensus, residency, None)
    }
}

#[test]
fn resource_coordinates_match_wide_arithmetic_at_every_machine_boundary() {
    let values = [
        0u64,
        1,
        2,
        u32::MAX as u64,
        u64::MAX / 2,
        u64::MAX - 1,
        u64::MAX,
    ];
    for a in values {
        for b in values {
            for coord in 0..5 {
                let make = |v: u64| {
                    let mut amount = Amount::default();
                    match coord {
                        0 => amount.items = v as usize,
                        1 => amount.bytes = v as usize,
                        2 => amount.edges = v as usize,
                        3 => amount.serialized = v as usize,
                        _ => amount.cycles = v,
                    }
                    amount
                };
                let max = if coord == 4 {
                    u64::MAX as u128
                } else {
                    usize::MAX as u128
                };
                let (a, b) = (a.min(max as u64), b.min(max as u64));
                let sum = a as u128 + b as u128;
                assert_eq!(
                    make(a).checked_add(make(b)),
                    (sum <= max).then(|| make(sum as u64))
                );
                assert_eq!(make(a).checked_sub(make(b)), (a >= b).then(|| make(a - b)));
                assert_eq!(make(a).fits(make(b)), a <= b);
            }
        }
    }
}

#[test]
fn serialized_capacity_and_invalid_policy_configs_enforced_before_ownership() {
    let snapshot = crate::test_support::genesis_snapshot();
    for serialized in [0, 2_000, 180_000_000, 360_000_000] {
        let cfg = ckb_app_config::TxPoolConfig {
            max_tx_pool_size: serialized,
            max_tx_verify_workers: 2,
            ..Default::default()
        };
        let scale = if serialized > 180_000_000 { 2 } else { 1 };
        for (rt_workers, active_jobs) in [(None, 4usize), (Some(8), 5)] {
            let limits =
                Limits::with_runtime_workers(&cfg, snapshot.consensus(), rt_workers).unwrap();
            assert_eq!(limits.accepted.serialized, serialized);
            assert_eq!(limits.accepted.bytes, 1_000_000_000 * scale);
            assert_eq!(limits.concurrency.active_jobs, active_jobs);
            assert_eq!(limits.per_job.bytes, 32_000_000 * scale);
            assert_eq!(
                limits.pipeline.bytes + limits.per_job.bytes * active_jobs,
                384_000_000 * scale
            );
        }
    }
    for cfg in [
        ckb_app_config::TxPoolConfig {
            max_tx_verify_time_ms: 0,
            ..config()
        },
        ckb_app_config::TxPoolConfig {
            max_tx_pool_size: usize::MAX,
            ..config()
        },
        ckb_app_config::TxPoolConfig {
            max_tx_verify_workers: usize::MAX,
            ..config()
        },
        ckb_app_config::TxPoolConfig {
            max_ancestors_count: 0,
            ..config()
        },
    ] {
        assert!(Limits::new(&cfg, snapshot.consensus()).is_err());
    }
    assert!(
        Limits::with_residency(
            &config(),
            snapshot.consensus(),
            ResidencyLimits {
                accepted: 32_000_000,
                pipeline: 1
            },
        )
        .is_err()
    );
}
