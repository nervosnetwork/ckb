use super::{Account, AccountUsage, ActiveBudget, Amount, Limits};
use crate::{
    authority::{
        model::{Error, FullReason, Phase, Source, Status},
        state::OwnerEdit,
        store::Store,
        tests::common::*,
    },
    constants::ResidencyLimits,
};
use ckb_app_config::TxPoolConfig;
use ckb_chain_spec::consensus::Consensus;
use ckb_network::PeerIndex;
use std::{collections::BTreeMap, sync::Arc};

#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::authority) struct OwnerUsage {
    pub(in crate::authority) accepted: Amount,
    pub(in crate::authority) pipeline: Amount,
    pub(in crate::authority) remote: Amount,
    pub(in crate::authority) history: Amount,
    pub(in crate::authority) peers: BTreeMap<PeerIndex, Amount>,
}

impl AccountUsage {
    pub(in crate::authority) fn to_owner_usage(&self) -> OwnerUsage {
        OwnerUsage {
            accepted: self.accepted,
            pipeline: self.pipeline,
            remote: self.remote,
            history: self.history,
            peers: self.peers.iter().map(|(k, v)| (*k, *v)).collect(),
        }
    }
}

impl Limits {
    pub(in crate::authority) fn new(
        config: &TxPoolConfig,
        consensus: &Consensus,
    ) -> Result<Self, Error> {
        Self::with_runtime_workers(config, consensus, None)
    }

    pub(in crate::authority) fn with_residency(
        config: &TxPoolConfig,
        consensus: &Consensus,
        residency: ResidencyLimits,
    ) -> Result<Self, Error> {
        Self::with_residency_for_runtime(config, consensus, residency, None)
    }
}

impl ActiveBudget {
    pub(in crate::authority) fn active_is_empty_for_test(&self) -> bool {
        let active = self.active.lock();
        active.total == 0 && active.remote == 0 && active.peers.is_empty()
    }
}

#[test]
fn inline_account_usage_and_fault_signaling_track_exact_owner_release() {
    let store = store();
    let candidate = entry(&store, tx(12), Source::Local);
    let mut active_changed = NotifiedProbe::new(&store.budget.active_changed);
    assert!(!active_changed.is_ready());
    let (_, reject) =
        commit_admission(&store, &candidate, 1, 1, Status::Pending, &config()).unwrap();
    assert!(reject.is_none());
    let accepted = store.must_owner(&candidate.hash());
    assert_eq!(store.accepted_usage(), accepted.charge());
    delete(&store, accepted).unwrap();
    assert_eq!(store.accepted_usage().items, 0);
    assert!(!active_changed.is_ready());

    // Releasing an uncharged owner fails with a structural fault; store.fault() wakes active waiters.
    let uncharged = entry(&store, tx(13), Source::Local);
    let edit = OwnerEdit::remove(uncharged.hash_bytes(), uncharged);
    assert!(matches!(
        AccountUsage::default().plan_edits(&[edit], &store.budget.limits),
        Err(Error::Fault("quota counter"))
    ));
    store.fault();
    assert!(active_changed.is_ready());
    assert!(store.budget.faulted());
    assert!(matches!(
        store.budget.active(Source::Local),
        Err(Error::Fault("quota counter"))
    ));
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
fn active_pipeline_reserves_execution_population_within_the_derived_budget() {
    let snapshot = crate::test_support::genesis_snapshot();
    for workers in [0, 1, 2, 8, 16] {
        let mut cfg = config();
        cfg.max_tx_verify_workers = workers;
        let total_bytes = crate::constants::ResidencyLimits::from_pool_size(cfg.max_tx_pool_size)
            .unwrap()
            .pipeline;

        for runtime_workers in [None, Some(2), Some(workers + 5), Some(workers + 6)] {
            let expected_active =
                if workers > 0 && runtime_workers.is_some_and(|n| n >= workers + 6) {
                    workers + 3
                } else {
                    workers + 2
                };
            let store =
                Store::with_runtime_workers(Arc::clone(&snapshot), &cfg, runtime_workers).unwrap();
            let limits = &store.budget.limits;
            assert_eq!(limits.concurrency.active_jobs, expected_active);
            assert_eq!(limits.per_job.bytes, total_bytes / 4 / (workers + 1));
            assert_eq!(
                limits.pipeline.bytes + limits.per_job.bytes * expected_active,
                total_bytes
            );
            assert_eq!(
                limits.pipeline.edges + limits.per_job.edges * expected_active,
                total_bytes / 160
            );
            if workers == 0 {
                assert_eq!(limits.pipeline.bytes, total_bytes / 2);
            }
            let mut remote_jobs: Vec<_> = (0..=workers)
                .map(|i| store.budget.active(remote(i % 4, 1)).unwrap())
                .collect();
            assert!(matches!(
                store.budget.active(remote(5, 1)),
                Err(Error::Full(FullReason::Other("remote active work")))
            ));
            let trusted: Vec<_> = (0..expected_active - (workers + 1))
                .map(|_| store.budget.active(Source::Local).unwrap())
                .collect();
            assert!(matches!(
                store.budget.active(Source::Local),
                Err(Error::Full(FullReason::Active))
            ));
            drop(remote_jobs.pop());
            let replacement = store.budget.active(remote(5, 1)).unwrap();
            drop((remote_jobs, replacement, trusted));
            let peer_jobs: Vec<_> = (0..(workers + 1).div_ceil(4))
                .map(|_| store.budget.active(remote(1, 1)).unwrap())
                .collect();
            assert!(matches!(
                store.budget.active(remote(1, 1)),
                Err(Error::Full(FullReason::Other(
                    "peer active work" | "remote active work"
                )))
            ));
            drop(peer_jobs);
            assert!(!store.budget.faulted());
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
        assert!(Store::new(Arc::clone(&snapshot), &cfg).is_err());
    }
    assert!(
        Limits::with_residency(
            &config(),
            snapshot.consensus(),
            crate::constants::ResidencyLimits {
                accepted: 32_000_000,
                pipeline: 1
            },
        )
        .is_err()
    );
}

#[test]
fn plan_edits_and_apply_transition_handles_local_single_peer_multi_peer_and_underflow() {
    let snapshot = crate::test_support::genesis_snapshot();
    let limits = Limits::new(&config(), snapshot.consensus()).unwrap();
    let pool = store();
    let (p1, p2) = (PeerIndex::from(1), PeerIndex::from(2));
    let e_local = entry(&pool, output_tx(9_600), Source::Local);
    let e_p1 = entry(&pool, output_tx(9_601), remote(1, 100));
    let e_p2 = entry(&pool, output_tx(9_602), remote(2, 100));
    let e_p3 = entry(&pool, output_tx(9_603), remote(3, 100));
    let e_p1_small = entry(&pool, tx(9_604), remote(1, 100));
    let e_p1_eq = entry(&pool, output_tx(9_605), remote(1, 100));
    assert_eq!(e_p1_eq.charge(), e_p1.charge());

    let mut usage = AccountUsage::default();
    let apply = |u: &mut AccountUsage, edits: &[OwnerEdit]| {
        u.apply_transition(u.plan_edits(edits, &limits).unwrap())
    };

    // 1. Local insert; 2. Single-peer insert; 3. Equal-charge same-peer swap (no capacity returned).
    assert!(!apply(
        &mut usage,
        &[OwnerEdit::insert(
            e_local.hash_bytes(),
            Arc::clone(&e_local)
        )]
    ));
    assert_eq!(usage.pipeline, e_local.charge());
    assert!(usage.peers.is_empty());
    assert!(!apply(
        &mut usage,
        &[OwnerEdit::insert(e_p1.hash_bytes(), Arc::clone(&e_p1))]
    ));
    assert_eq!(usage.get(Account::Peer(p1)), e_p1.charge());
    assert!(!apply(
        &mut usage,
        &[
            OwnerEdit::remove(e_p1.hash_bytes(), Arc::clone(&e_p1)),
            OwnerEdit::insert(e_p1_eq.hash_bytes(), Arc::clone(&e_p1_eq)),
        ]
    ));

    // 4. Cross-peer swap (p1 -> p2) returns capacity on p1.
    assert!(apply(
        &mut usage,
        &[
            OwnerEdit::remove(e_p1_eq.hash_bytes(), Arc::clone(&e_p1_eq)),
            OwnerEdit::insert(e_p2.hash_bytes(), Arc::clone(&e_p2)),
        ]
    ));
    assert!(!usage.peers.contains_key(&p1) && usage.get(Account::Peer(p2)) == e_p2.charge());

    // 5. Multi-peer batch (3 peers) + shrinking replacement on p1.
    assert!(!apply(
        &mut usage,
        &[
            OwnerEdit::insert(e_p1.hash_bytes(), Arc::clone(&e_p1)),
            OwnerEdit::insert(e_p3.hash_bytes(), Arc::clone(&e_p3)),
        ]
    ));
    assert_eq!(usage.peers.len(), 3);
    assert!(apply(
        &mut usage,
        &[
            OwnerEdit::remove(e_p1.hash_bytes(), Arc::clone(&e_p1)),
            OwnerEdit::insert(e_p1_small.hash_bytes(), Arc::clone(&e_p1_small)),
        ]
    ));
    assert_eq!(usage.get(Account::Peer(p1)), e_p1_small.charge());

    // 6. Strict raw-deduction underflow check even when old == new.
    let underflow = AccountUsage::default().plan_edits(
        &[OwnerEdit::replace(
            e_local.hash_bytes(),
            Arc::clone(&e_local),
            e_local.with_phase(Phase::Resolve),
        )
        .unwrap()],
        &limits,
    );
    assert!(matches!(underflow, Err(Error::Fault("quota counter"))));
}
