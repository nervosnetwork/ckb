use super::{Entry, Lane, Queues, RetiredQueues, WorkSelection, WorkStage};
use std::sync::Weak;

impl RetiredQueues {
    fn count(lane: &Lane) -> usize {
        lane.owners
            .values()
            .map(|owner| owner.small.len().saturating_add(owner.large.len()))
            .sum()
    }

    pub(in crate::authority) fn queued_len(&self) -> usize {
        Self::count(&self._resolve).saturating_add(Self::count(&self._verify))
    }

    pub(in crate::authority) fn lane_len(&self, stage: WorkStage) -> usize {
        match stage {
            WorkStage::Resolve => Self::count(&self._resolve),
            WorkStage::Verify => Self::count(&self._verify),
        }
    }
}

impl Queues {
    /// Preserve stale Weak entries in the observation so tests can detect them.
    pub(in crate::authority) fn queued_owners(&self) -> [Vec<Weak<Entry>>; 2] {
        [&self.resolve, &self.verify].map(|lane| {
            let lane = lane.lock();
            assert!(
                lane.owners
                    .values()
                    .all(|owner| !owner.small.is_empty() || !owner.large.is_empty())
            );
            lane.owners
                .values()
                .flat_map(|owner| owner.small.values().chain(owner.large.values()))
                .cloned()
                .collect()
        })
    }
}
use crate::authority::{
    model::{RemoteOrigin, Source},
    tests::common::{config, entry, queued, remote, store, store_with_pipeline_limit, tx},
};
use ckb_app_config::VerifyOrdering;
use std::{sync::Arc, time::Duration};

fn stage_entry(
    store: &crate::authority::store::Store,
    nonce: u32,
    source: Source,
    stage: WorkStage,
) -> Arc<crate::authority::model::Entry> {
    if stage == WorkStage::Verify {
        queued(store, nonce, source, 1)
    } else {
        entry(store, tx(nonce), source)
    }
}

#[test]
fn each_queue_progresses_while_the_other_lane_is_held() {
    for stage in [WorkStage::Resolve, WorkStage::Verify] {
        let store = store();
        let queues = Queues::new(VerifyOrdering::ArrivalTime, 100);
        let queued = stage_entry(&store, 200, Source::Local, stage);
        std::thread::scope(|scope| {
            let held = if stage == WorkStage::Verify {
                queues.resolve.lock()
            } else {
                queues.verify.lock()
            };
            let (finished, received) = std::sync::mpsc::sync_channel(1);
            let queues = &queues;
            let store = &store;
            let task = scope.spawn(move || {
                queues.insert(&queued);
                let (selected, memory) = queues
                    .pop(stage, WorkSelection::Any, &store.budget)
                    .unwrap()
                    .unwrap();
                assert!(Arc::ptr_eq(&selected, &queued));
                drop(memory);
                queues.insert(&queued);
                queues.remove(&queued);
                assert!(
                    queues
                        .pop(stage, WorkSelection::Any, &store.budget)
                        .unwrap()
                        .is_none()
                );
                finished.send(()).unwrap();
            });
            // Completion while the other lane is still held establishes the
            // ordering; the timeout only bounds a regression's failure.
            let progress = received.recv_timeout(Duration::from_secs(5));
            drop(held);
            task.join().unwrap();
            progress.unwrap();
        });
        assert!(!store.budget.faulted());
    }
}

#[test]
fn clearing_detaches_both_queues_and_allows_fresh_work() {
    let store = store();
    let queues = Queues::new(VerifyOrdering::FeeRate, 100);
    let resolving = entry(&store, tx(201), Source::Local);
    let verifying = queued(&store, 202, Source::Local, 1);
    queues.insert(&resolving);
    queues.insert(&verifying);
    assert_eq!(queues.queued_len(), 2);
    let retired = queues.take();
    assert_eq!(queues.queued_len(), 0);
    assert_eq!(retired.queued_len(), 2);
    for stage in [WorkStage::Resolve, WorkStage::Verify] {
        assert!(
            queues
                .pop(stage, WorkSelection::Any, &store.budget)
                .unwrap()
                .is_none()
        );
        assert_eq!(retired.lane_len(stage), 1);
    }
    drop(retired);
    queues.insert(&resolving);
    assert_eq!(queues.queued_len(), 1);
    let (fresh, _) = queues
        .pop(WorkStage::Resolve, WorkSelection::Any, &store.budget)
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(&fresh, &resolving));
    assert_eq!(queues.queued_len(), 0);
    assert!(!store.budget.faulted());
}

#[test]
fn both_phases_use_the_same_declared_cycle_boundary() {
    let snapshot = crate::test_support::genesis_snapshot();
    let configuration = config();
    let remote = |cycles| Source::Remote {
        origin: RemoteOrigin {
            peer: 1.into(),
            deadline: std::time::Instant::now() + Duration::from_secs(60),
        },
        cycles,
    };
    for order in [VerifyOrdering::ArrivalTime, VerifyOrdering::FeeRate] {
        for (source, large) in [
            (remote(Some(99)), false),
            (remote(Some(100)), false),
            (remote(Some(101)), true),
            (Source::Local, false),
            (Source::Recovery, false),
            (Source::Proposal { remote: None }, false),
            (remote(None), false),
        ] {
            for stage in [WorkStage::Resolve, WorkStage::Verify] {
                let store =
                    store_with_pipeline_limit(Arc::clone(&snapshot), &configuration, 64_000_000);
                let queues = Queues::new(order, 100);
                let queued = stage_entry(&store, 203, source, stage);
                queues.insert(&queued);
                let small = queues
                    .pop(stage, WorkSelection::SmallOnly, &store.budget)
                    .unwrap();
                assert_eq!(small.is_none(), large);
                if large {
                    let (selected, _) = queues
                        .pop(stage, WorkSelection::Any, &store.budget)
                        .unwrap()
                        .unwrap();
                    assert!(Arc::ptr_eq(&selected, &queued));
                } else {
                    assert!(Arc::ptr_eq(&small.unwrap().0, &queued));
                }
            }
        }
    }
}

#[test]
fn verification_queue_preserves_configured_arrival_and_fee_ordering() {
    for (order, expected) in [
        (VerifyOrdering::ArrivalTime, 30),
        (VerifyOrdering::FeeRate, 31),
    ] {
        let store = store();
        let queues = Queues::new(order, 100);
        let first = queued(&store, 30, Source::Local, 1);
        let second = queued(&store, 31, Source::Local, 100);
        queues.insert(&first);
        queues.insert(&second);
        let (selected, _) = queues
            .pop(WorkStage::Verify, WorkSelection::Any, &store.budget)
            .unwrap()
            .unwrap();
        assert_eq!(selected.hash(), tx(expected).hash());
    }
}

#[test]
fn one_peer_compares_size_classes_by_key_and_restricts_small_selection() {
    for order in [VerifyOrdering::ArrivalTime, VerifyOrdering::FeeRate] {
        let store = store();
        let queues = Queues::new(order, 100);
        let large = queued(&store, 35, remote(1, 200), 1);
        let small = queued(&store, 36, remote(1, 1), 100);
        queues.insert(&large);
        queues.insert(&small);
        let (selected, memory) = queues
            .pop(WorkStage::Verify, WorkSelection::Any, &store.budget)
            .unwrap()
            .unwrap();
        let expected = match order {
            VerifyOrdering::ArrivalTime => &large,
            VerifyOrdering::FeeRate => &small,
        };
        assert!(Arc::ptr_eq(&selected, expected));
        drop(memory);
        queues.insert(&selected);
        let (selected, memory) = queues
            .pop(WorkStage::Verify, WorkSelection::SmallOnly, &store.budget)
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&selected, &small));
        assert_eq!(queues.queued_len(), 1);
        drop(memory);
        let (selected, _) = queues
            .pop(WorkStage::Verify, WorkSelection::Any, &store.budget)
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&selected, &large));
        assert_eq!(queues.queued_len(), 0);
    }
}

#[test]
fn fair_peer_selection_skips_an_ineligible_peer_and_preserves_the_small_lane() {
    let store = store();
    let queues = Queues::new(VerifyOrdering::ArrivalTime, 100);
    let blocked = queued(&store, 32, remote(1, 1), 1);
    let small = queued(&store, 33, remote(2, 1), 1);
    let large = queued(&store, 34, remote(3, 200), 1);
    queues.insert(&blocked);
    queues.insert(&small);
    queues.insert(&large);
    assert_eq!(queues.queued_len(), 3);
    let _occupied = store.budget.active(remote(1, 1)).unwrap();
    let (selected, memory) = queues
        .pop(WorkStage::Verify, WorkSelection::SmallOnly, &store.budget)
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(&selected, &small));
    assert_eq!(queues.queued_len(), 2);
    drop(memory);
    assert!(
        queues
            .pop(WorkStage::Verify, WorkSelection::SmallOnly, &store.budget)
            .unwrap()
            .is_none()
    );
    assert_eq!(queues.queued_len(), 2);
    let (selected, _) = queues
        .pop(WorkStage::Verify, WorkSelection::Any, &store.budget)
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(&selected, &large));
    assert_eq!(queues.queued_len(), 1);
}

#[test]
fn queue_count_follows_exact_replacement_removal_and_stale_collection() {
    for stage in [WorkStage::Resolve, WorkStage::Verify] {
        let store = store();
        let queues = Queues::new(VerifyOrdering::ArrivalTime, 100);
        let original = stage_entry(&store, 8100, Source::Local, stage);
        queues.insert(&original);
        queues.insert(&original);
        assert_eq!(queues.queued_len(), 1);
        let successor = original.with_phase(original.phase.clone());
        queues.insert(&successor);
        assert_eq!(queues.queued_len(), 1);
        queues.remove(&original);
        assert_eq!(queues.queued_len(), 1);
        let (selected, memory) = queues
            .pop(stage, WorkSelection::Any, &store.budget)
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&selected, &successor));
        assert_eq!(queues.queued_len(), 0);
        drop(memory);
        queues.remove(&successor);
        assert_eq!(queues.queued_len(), 0);
        queues.insert(&successor);
        queues.remove(&successor);
        assert_eq!(queues.queued_len(), 0);

        let stale = stage_entry(&store, 8101, Source::Local, stage);
        queues.insert(&stale);
        drop(stale);
        assert_eq!(queues.queued_len(), 1);
        assert!(
            queues
                .pop(stage, WorkSelection::Any, &store.budget)
                .unwrap()
                .is_none()
        );
        assert_eq!(queues.queued_len(), 0);
        assert!(!store.budget.faulted());
    }
}

#[tokio::test]
async fn global_active_refusal_preserves_both_queues_and_observes_an_early_release() {
    use crate::authority::model::{Error, FullReason};
    for order in [VerifyOrdering::ArrivalTime, VerifyOrdering::FeeRate] {
        let store = store();
        let queues = Queues::new(order, 100);
        let owners: Vec<_> = (0..128)
            .flat_map(|peer| {
                let source = remote(peer, 1);
                let nonce = u32::try_from(peer).unwrap();
                let resolving = entry(&store, tx(9000 + nonce), source);
                let verifying = queued(&store, 9200 + nonce, source, 1);
                [resolving, verifying]
            })
            .collect();
        for owner in &owners {
            queues.insert(owner);
        }
        // Establish nonempty fairness cursors before filling shared capacity.
        for stage in [WorkStage::Resolve, WorkStage::Verify] {
            let (selected, permit) = queues
                .pop(stage, WorkSelection::Any, &store.budget)
                .unwrap()
                .unwrap();
            queues.insert(&selected);
            drop(permit);
        }
        let cursors = (queues.resolve.lock().cursor, queues.verify.lock().cursor);
        let mut occupied: Vec<_> = (0..16)
            .map_while(|_| store.budget.active(Source::Local).ok())
            .collect();
        assert!(occupied.len() < 16);
        assert!(matches!(
            store.budget.active(Source::Local),
            Err(Error::Full(FullReason::Active))
        ));
        let changed = store.budget.active_changed.notified();
        for stage in [WorkStage::Resolve, WorkStage::Verify] {
            assert!(matches!(
                queues.pop(stage, WorkSelection::Any, &store.budget),
                Err(Error::Full(FullReason::Active))
            ));
        }
        assert_eq!(queues.queued_len(), owners.len());
        assert_eq!(
            (queues.resolve.lock().cursor, queues.verify.lock().cursor),
            cursors
        );
        // Register-before-check must retain a release before the first poll.
        drop(occupied.pop().unwrap());
        tokio::time::timeout(Duration::from_secs(1), changed)
            .await
            .unwrap();
        for stage in [WorkStage::Resolve, WorkStage::Verify] {
            let (selected, permit) = queues
                .pop(stage, WorkSelection::Any, &store.budget)
                .unwrap()
                .unwrap();
            assert!(owners.iter().any(|owner| Arc::ptr_eq(owner, &selected)));
            drop(permit);
        }
        assert_eq!(queues.queued_len(), owners.len() - 2);
        drop(occupied);
        assert!(!store.budget.faulted());
    }
}

#[test]
fn peer_pacing_prefers_unpaced_peers_while_remaining_work_conserving() {
    use ckb_network::PeerIndex;

    let store = store();
    let queues = Queues::new(VerifyOrdering::FeeRate, 10_000);
    let slow_peer: PeerIndex = 1.into();

    let slow_1 = entry(&store, tx(9101), remote(1, 500));
    let slow_2 = entry(&store, tx(9102), remote(1, 500));
    let fast_1 = entry(&store, tx(9103), remote(2, 500));
    let fast_2 = entry(&store, tx(9104), remote(2, 500));
    let trusted = entry(&store, tx(9105), Source::Proposal { remote: None });

    for item in [&slow_1, &slow_2, &fast_1, &fast_2, &trusted] {
        queues.insert(item);
    }
    queues.pace_peer(slow_peer, Duration::from_secs(5));

    // Unpaced work (trusted + honest peer) must all drain ahead of the paced peer.
    let mut first_three = Vec::new();
    for _ in 0..3 {
        let (selected, permit) = queues
            .pop(WorkStage::Resolve, WorkSelection::Any, &store.budget)
            .unwrap()
            .expect("unpaced work available");
        first_three.push(selected.hash());
        drop(permit);
    }
    assert!(first_three.contains(&trusted.hash()));
    assert!(first_three.contains(&fast_1.hash()));
    assert!(first_three.contains(&fast_2.hash()));
    assert!(!first_three.contains(&slow_1.hash()));
    assert!(!first_three.contains(&slow_2.hash()));

    // Work-conserving fallback: once only the paced peer remains, it runs immediately.
    let (fallback_1, permit) = queues
        .pop(WorkStage::Resolve, WorkSelection::Any, &store.budget)
        .unwrap()
        .expect("paced peer must still run when no unpaced work exists");
    assert!(fallback_1.hash() == slow_1.hash() || fallback_1.hash() == slow_2.hash());
    drop(permit);
    let (fallback_2, permit) = queues
        .pop(WorkStage::Resolve, WorkSelection::Any, &store.budget)
        .unwrap()
        .expect("remaining paced work must drain");
    assert_ne!(fallback_1.hash(), fallback_2.hash());
    drop(permit);
    assert_eq!(queues.queued_len(), 0);
}

#[test]
fn concurrent_insert_pop_transition_and_remove_preserve_queue_len() {
    let store = store();
    let queues = Arc::new(Queues::new(VerifyOrdering::ArrivalTime, 100));
    let entries: Vec<_> = (0..64u32)
        .map(|i| entry(&store, tx(9500 + i), Source::Local))
        .collect();
    std::thread::scope(|scope| {
        let q_prod = Arc::clone(&queues);
        let prod_entries = &entries;
        let producer = scope.spawn(move || {
            for round in 0..40usize {
                if round % 5 == 0 {
                    q_prod.insert_resolve_batch(prod_entries);
                } else {
                    for entry in prod_entries {
                        q_prod.insert(entry);
                        if round % 3 == 0 {
                            let replaced = entry.with_phase(entry.phase.clone());
                            q_prod.transition(Some(entry), Some(&replaced));
                            q_prod.remove(&replaced);
                        }
                    }
                }
            }
        });
        let consumers: Vec<_> = (0..2)
            .map(|_| {
                let q = Arc::clone(&queues);
                let budget = Arc::clone(&store.budget);
                scope.spawn(move || {
                    for _ in 0..4_000 {
                        let len = q.queued_len();
                        assert!(
                            len <= 128,
                            "queue length underflowed/wrapped under concurrent pop: {len}"
                        );
                        if let Ok(Some((_, permit))) =
                            q.pop(WorkStage::Resolve, WorkSelection::Any, &budget)
                        {
                            drop(permit);
                        }
                    }
                })
            })
            .collect();
        producer.join().unwrap();
        for c in consumers {
            c.join().unwrap();
        }
    });
    let actual = queues.queued_owners()[0].len() + queues.queued_owners()[1].len();
    assert_eq!(queues.queued_len(), actual);
    let retired = queues.take();
    assert_eq!(retired.queued_len(), actual);
    assert_eq!(queues.queued_len(), 0);
}
