use super::super::{
    budget::AccountUsage,
    model::{Error, FullReason, Source, Status},
    store::Store,
};
use super::common::*;
use std::{
    future::Future,
    sync::Arc,
    task::{Context, Waker},
};

#[test]
fn inline_account_usage_tracks_admission_and_exact_owner_release() {
    let store = store();
    let candidate = entry(&store, tx(12), Source::Local);
    let mut active_changed = std::pin::pin!(store.budget.active_changed.notified());
    let mut context = Context::from_waker(Waker::noop());
    assert!(active_changed.as_mut().poll(&mut context).is_pending());
    let (_, reject) =
        commit_admission(&store, &candidate, 1, 1, Status::Pending, &config()).unwrap();
    assert!(reject.is_none());
    let accepted = store.point(&candidate.hash()).1.unwrap();
    let charge = accepted.charge();
    assert_eq!(store.accepted_usage(), charge);
    delete(&store, accepted).unwrap();
    assert_eq!(store.accepted_usage().items, 0);
    assert!(active_changed.as_mut().poll(&mut context).is_pending());
}

#[test]
fn invalid_owner_release_returns_fault_and_store_fault_wakes_active_waiters() {
    let store = store();
    let candidate = entry(&store, tx(13), Source::Local);
    let mut changed = std::pin::pin!(store.budget.active_changed.notified());
    let mut context = Context::from_waker(Waker::noop());
    assert!(changed.as_mut().poll(&mut context).is_pending());

    // Releasing an owner that was never charged fails with a structural fault.
    let usage = AccountUsage::default();
    let edit = crate::authority::state::OwnerEdit::remove(candidate.hash_bytes(), candidate);
    assert!(matches!(
        usage.plan_edits(&[edit], &store.budget.limits),
        Err(Error::Fault("quota counter"))
    ));
    store.fault();
    assert!(changed.as_mut().poll(&mut context).is_ready());
    assert!(store.budget.faulted());
    assert!(matches!(
        store.budget.active(Source::Local),
        Err(Error::Fault("quota counter"))
    ));
}

#[test]
fn resource_coordinates_match_wide_arithmetic_at_every_machine_boundary() {
    use super::super::budget::Amount;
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
            for coordinate in 0..5 {
                let make = |value: u64| {
                    let mut amount = Amount::default();
                    match coordinate {
                        0 => amount.items = value as usize,
                        1 => amount.bytes = value as usize,
                        2 => amount.edges = value as usize,
                        3 => amount.serialized = value as usize,
                        _ => amount.cycles = value,
                    }
                    amount
                };
                let maximum = if coordinate == 4 {
                    u64::MAX as u128
                } else {
                    usize::MAX as u128
                };
                let (a, b) = (a.min(maximum as u64), b.min(maximum as u64));
                let sum = a as u128 + b as u128;
                assert_eq!(
                    make(a).checked_add(make(b)),
                    (sum <= maximum).then(|| make(sum as u64))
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
        let mut configuration = config();
        configuration.max_tx_verify_workers = workers;
        let total_bytes =
            crate::constants::ResidencyLimits::from_pool_size(configuration.max_tx_pool_size)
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
                Store::with_runtime_workers(Arc::clone(&snapshot), &configuration, runtime_workers)
                    .unwrap();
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
                .map(|index| store.budget.active(remote(index % 4, 1)).unwrap())
                .collect();
            assert!(matches!(
                store.budget.active(remote(5, 1)),
                Err(Error::Full(FullReason::Other("remote active work")))
            ));
            let trusted_extra = expected_active - (workers + 1);
            let trusted: Vec<_> = (0..trusted_extra)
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
fn serialized_capacity_keeps_its_units_and_small_pools_keep_execution_room() {
    let snapshot = crate::test_support::genesis_snapshot();
    for serialized in [0, 2_000, 180_000_000, 360_000_000] {
        let configuration = ckb_app_config::TxPoolConfig {
            max_tx_pool_size: serialized,
            max_tx_verify_workers: 2,
            ..Default::default()
        };
        let limits = super::super::budget::Limits::new(&configuration, snapshot.consensus())
            .expect("old serialized pool sizes remain usable");
        let scale = if serialized > 180_000_000 { 2 } else { 1 };
        assert_eq!(limits.accepted.serialized, serialized);
        assert_eq!(limits.accepted.bytes, 1_000_000_000 * scale);
        assert_eq!(limits.per_job.bytes, 32_000_000 * scale);
        assert_eq!(
            limits.pipeline.bytes + limits.per_job.bytes * 4,
            384_000_000 * scale
        );
        let high_limits = super::super::budget::Limits::with_runtime_workers(
            &configuration,
            snapshot.consensus(),
            Some(8),
        )
        .expect("high-concurrency runtime reserves second local headroom slot");
        assert_eq!(high_limits.concurrency.active_jobs, 5);
        assert_eq!(high_limits.per_job.bytes, 32_000_000 * scale);
        assert_eq!(
            high_limits.pipeline.bytes + high_limits.per_job.bytes * 5,
            384_000_000 * scale
        );
    }
}

#[test]
fn unusable_time_pipeline_and_per_job_policies_are_rejected_before_ownership() {
    let configs = [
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
    ];
    let snapshot = crate::test_support::genesis_snapshot();
    for cfg in configs {
        assert!(Store::new(Arc::clone(&snapshot), &cfg).is_err());
    }
    assert!(
        super::super::budget::Limits::with_residency(
            &config(),
            snapshot.consensus(),
            crate::constants::ResidencyLimits {
                accepted: 32_000_000,
                pipeline: 1,
            },
        )
        .is_err()
    );
}

#[test]
fn plan_edits_and_apply_transition_handles_local_single_peer_multi_peer_and_underflow() {
    use super::super::{
        budget::{Account, AccountUsage, Limits},
        model::{Error, Phase, RemoteOrigin, Source},
        state::OwnerEdit,
    };
    use ckb_network::PeerIndex;
    use std::time::Instant;

    let remote = |peer: PeerIndex| Source::Remote {
        origin: RemoteOrigin {
            peer,
            deadline: Instant::now(),
        },
        cycles: Some(100),
    };
    let snapshot = crate::test_support::genesis_snapshot();
    let cfg = config();
    let limits = Limits::new(&cfg, snapshot.consensus()).unwrap();
    let pool = store();

    let p1 = PeerIndex::from(1);
    let p2 = PeerIndex::from(2);
    let p3 = PeerIndex::from(3);

    let e_local = entry(&pool, output_tx(9_600), Source::Local);
    let e_p1 = entry(&pool, output_tx(9_601), remote(p1));
    let e_p2 = entry(&pool, output_tx(9_602), remote(p2));
    let e_p3 = entry(&pool, output_tx(9_603), remote(p3));
    let e_p1_small = entry(&pool, tx(9_604), remote(p1));

    let mut usage = AccountUsage::default();

    // 1. Local insert (0 peers): no capacity returned.
    let t = usage
        .plan_edits(
            &[OwnerEdit::insert(
                e_local.hash_bytes(),
                Arc::clone(&e_local),
            )],
            &limits,
        )
        .unwrap();
    assert!(!usage.apply_transition(t));
    assert_eq!(usage.pipeline, e_local.charge());
    assert!(usage.peers.is_empty());

    // 2. Single-peer remote insert (PeerTransitions::One): zero extra peers.
    let t = usage
        .plan_edits(
            &[OwnerEdit::insert(e_p1.hash_bytes(), Arc::clone(&e_p1))],
            &limits,
        )
        .unwrap();
    assert!(!usage.apply_transition(t));
    assert_eq!(usage.get(Account::Peer(p1)), e_p1.charge());

    // 3. Equal-charge replacement on same peer: returned_capacity == false.
    let e_p1_eq = entry(&pool, output_tx(9_605), remote(p1));
    assert_eq!(e_p1_eq.charge(), e_p1.charge());
    let t = usage
        .plan_edits(
            &[
                OwnerEdit::remove(e_p1.hash_bytes(), Arc::clone(&e_p1)),
                OwnerEdit::insert(e_p1_eq.hash_bytes(), Arc::clone(&e_p1_eq)),
            ],
            &limits,
        )
        .unwrap();
    assert!(!usage.apply_transition(t));
    assert_eq!(usage.get(Account::Peer(p1)), e_p1_eq.charge());

    // 4. Cross-peer swap (p1 -> p2) of identical charge returns capacity on p1.
    let t = usage
        .plan_edits(
            &[
                OwnerEdit::remove(e_p1_eq.hash_bytes(), Arc::clone(&e_p1_eq)),
                OwnerEdit::insert(e_p2.hash_bytes(), Arc::clone(&e_p2)),
            ],
            &limits,
        )
        .unwrap();
    assert!(usage.apply_transition(t));
    assert!(!usage.peers.contains_key(&p1));
    assert_eq!(usage.get(Account::Peer(p2)), e_p2.charge());

    // 5. Multi-peer batch (3 peers: PeerTransitions::Many) + shrinking replacement.
    let t = usage
        .plan_edits(
            &[
                OwnerEdit::insert(e_p1.hash_bytes(), Arc::clone(&e_p1)),
                OwnerEdit::insert(e_p3.hash_bytes(), Arc::clone(&e_p3)),
            ],
            &limits,
        )
        .unwrap();
    assert!(!usage.apply_transition(t));
    assert_eq!(usage.peers.len(), 3);

    // Shrink p1 while keeping p2/p3: returns capacity.
    let t = usage
        .plan_edits(
            &[
                OwnerEdit::remove(e_p1.hash_bytes(), Arc::clone(&e_p1)),
                OwnerEdit::insert(e_p1_small.hash_bytes(), Arc::clone(&e_p1_small)),
            ],
            &limits,
        )
        .unwrap();
    assert!(usage.apply_transition(t));
    assert_eq!(usage.get(Account::Peer(p1)), e_p1_small.charge());

    // 6. Strict raw-deduction underflow check: even when old == new, deducting an
    //    unaccounted entry from an empty usage must report Fault("quota counter").
    let empty = AccountUsage::default();
    let underflow = empty.plan_edits(
        &[OwnerEdit::new(
            e_local.hash_bytes(),
            Some(Arc::clone(&e_local)),
            Some(e_local.with_phase(Phase::Resolve)),
        )],
        &limits,
    );
    assert!(matches!(underflow, Err(Error::Fault("quota counter"))));
}
