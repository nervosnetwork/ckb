//! Store-backed accounting, `ActiveBudget` reservation, and `OwnerUsage`
//! transition tests (Layer 1 `core::store` + `core::state` + `core::queue`).

use crate::{
    core::{
        entry::{Amount, Error, FullReason, Phase, Source, Status},
        limits::{Account, Limits},
        queue::ActiveBudget,
        state::{AccountUsage, OwnerEdit},
        store::Store,
    },
    tests::common::{store::*, txs::*},
};
use ckb_network::PeerIndex;
use std::{collections::BTreeMap, sync::Arc};

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct OwnerUsage {
    pub(crate) accepted: Amount,
    pub(crate) pipeline: Amount,
    pub(crate) remote: Amount,
    pub(crate) history: Amount,
    pub(crate) peers: BTreeMap<PeerIndex, Amount>,
}

impl AccountUsage {
    pub(crate) fn to_owner_usage(&self) -> OwnerUsage {
        OwnerUsage {
            accepted: self.accepted,
            pipeline: self.pipeline,
            remote: self.remote,
            history: self.history,
            peers: self.peers.iter().map(|(k, v)| (*k, *v)).collect(),
        }
    }
}

impl ActiveBudget {
    pub(crate) fn active_is_empty_for_test(&self) -> bool {
        let active = self.active.lock();
        active.total == 0 && active.remote == 0 && active.peers.is_empty()
    }
}

#[test]
fn inline_account_usage_and_fault_signaling_track_exact_owner_release() {
    let store = store();
    let mut active_changed = NotifiedProbe::new(&store.budget.active_changed);
    assert!(!active_changed.is_ready());
    let id = insert_accepted_leaf(&store, tx(12), 1, 1, Status::Pending);
    let accepted = store.must_owner(&id);
    assert_eq!(store.accepted_usage(), accepted.charge());
    delete(&store, accepted).unwrap();
    assert_eq!(store.accepted_usage().items, 0);
    assert!(!active_changed.is_ready());

    // Releasing an uncharged owner fails with a structural fault; store.fault() wakes active waiters.
    let uncharged = entry(&store, tx(13), Source::Local);
    let edit = OwnerEdit::remove(uncharged);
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
        &[OwnerEdit::insert(Arc::clone(&e_local))]
    ));
    assert_eq!(usage.pipeline, e_local.charge());
    assert!(usage.peers.is_empty());
    assert!(!apply(&mut usage, &[OwnerEdit::insert(Arc::clone(&e_p1))]));
    assert_eq!(usage.get(Account::Peer(p1)), e_p1.charge());
    assert!(!apply(
        &mut usage,
        &[
            OwnerEdit::remove(Arc::clone(&e_p1)),
            OwnerEdit::insert(Arc::clone(&e_p1_eq)),
        ]
    ));

    // 4. Cross-peer swap (p1 -> p2) returns capacity on p1.
    assert!(apply(
        &mut usage,
        &[
            OwnerEdit::remove(Arc::clone(&e_p1_eq)),
            OwnerEdit::insert(Arc::clone(&e_p2)),
        ]
    ));
    assert!(!usage.peers.contains_key(&p1) && usage.get(Account::Peer(p2)) == e_p2.charge());

    // 5. Multi-peer batch (3 peers) + shrinking replacement on p1.
    assert!(!apply(
        &mut usage,
        &[
            OwnerEdit::insert(Arc::clone(&e_p1)),
            OwnerEdit::insert(Arc::clone(&e_p3)),
        ]
    ));
    assert_eq!(usage.peers.len(), 3);
    assert!(apply(
        &mut usage,
        &[
            OwnerEdit::remove(Arc::clone(&e_p1)),
            OwnerEdit::insert(Arc::clone(&e_p1_small)),
        ]
    ));
    assert_eq!(usage.get(Account::Peer(p1)), e_p1_small.charge());

    // 6. Strict raw-deduction underflow check even when old == new.
    let underflow = AccountUsage::default().plan_edits(
        &[OwnerEdit::replace(Arc::clone(&e_local), e_local.with_phase(Phase::Resolve)).unwrap()],
        &limits,
    );
    assert!(matches!(underflow, Err(Error::Fault("quota counter"))));
}

#[test]
fn store_constructors_propagate_invalid_config_errors() {
    let snapshot = crate::test_support::genesis_snapshot();
    for cfg in [
        ckb_app_config::TxPoolConfig {
            max_tx_verify_time_ms: 0,
            ..config()
        },
        ckb_app_config::TxPoolConfig {
            max_ancestors_count: 0,
            ..config()
        },
        ckb_app_config::TxPoolConfig {
            max_tx_pool_size: usize::MAX,
            ..config()
        },
    ] {
        assert!(Store::new(Arc::clone(&snapshot), &cfg).is_err());
        assert!(Store::with_runtime_workers(Arc::clone(&snapshot), &cfg, Some(4)).is_err());
    }
}
