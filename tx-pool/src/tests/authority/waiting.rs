use super::super::{
    ingress,
    model::{Error, OutPointKey, Phase, Premises, RecoveryTriggers, Source, Status},
    store::Store,
    waiting,
};
use super::common::*;
use crate::core::entry::Resolution;
use ckb_types::packed::OutPoint;
use std::{collections::BTreeSet, sync::Arc};

fn drain_wakes(store: &Store) -> usize {
    let mut cursor = None;
    for count in 0..100 {
        if !waiting::commit_wake(store, &mut cursor).unwrap() {
            return count;
        }
    }
    panic!("wake passes failed to terminate");
}

fn sorted_parents(a: u32, b: u32) -> [(OutPoint, ckb_types::core::TransactionView); 2] {
    let mut parents = [output_tx(a), output_tx(b)].map(|t| (out(&t.hash()), t));
    parents.sort_by(|x, y| x.0.cmp(&y.0));
    parents
}

fn insert_waiter(
    store: &Store,
    nonce: u32,
    source: Source,
    phase: Phase,
) -> Arc<super::super::model::Entry> {
    let owner = entry(store, tx(nonce), source).with_phase(phase);
    insert(store, Arc::clone(&owner));
    owner
}

#[test]
fn registering_missing_after_availability_rejects_the_old_absence() {
    let store = store();
    let parent = output_tx(16);
    let point = out(&parent.hash());
    let owner = entry(
        &store,
        spend(17, std::slice::from_ref(&point), &[]),
        remote(1, 1),
    );
    insert(&store, Arc::clone(&owner));
    let view = store.snapshot().0;
    let mut premises = Premises::default();
    store.get(&parent.hash(), &mut premises).unwrap();
    store.accept_pending(parent);
    assert!(matches!(
        ingress::ResolutionChange::prepare(
            &owner,
            Resolution::Waiting(op_keys([point]), premises),
        )
        .unwrap()
        .commit_for_test(&store, &owner, view),
        Err(Error::Stale)
    ));
    assert!(matches!(
        store.must_owner(&owner.hash()).phase,
        Phase::Resolve
    ));
}

#[test]
fn availability_commits_wake_only_matching_waiters() {
    use ckb_types::{bytes::Bytes, core::TransactionBuilder, packed::CellOutput, prelude::*};

    // 1. Unrelated accepts leave maintenance asleep while advancing template notifications.
    let store = store();
    let unrelated = insert_waiter(
        &store,
        30_502,
        remote(1, 1),
        Phase::Waiting(op_keys([out(&tx(30_503).hash())])),
    );
    let mut changed = NotifiedProbe::new(&store.changed);
    let mut template = NotifiedProbe::new(&store.template_changed);
    let mut work = NotifiedProbe::new(&store.work);
    let parent = store.accept_pending(output_tx(30_500));
    assert!(!changed.is_ready() && template.is_ready() && !work.is_ready());

    let mut template = NotifiedProbe::new(&store.template_changed);
    store.accept_pending(spend(30_501, &[OutPoint::new(parent, 0)], &[]));
    assert!(!changed.is_ready() && template.is_ready() && !work.is_ready());
    assert!(!waiting::commit_wake(&store, &mut None).unwrap());
    assert!(Arc::ptr_eq(
        &store.must_owner(&unrelated.hash()),
        &unrelated
    ));

    // 2. One availability commit schedules every runnable output waiter.
    let store = super::common::store();
    let multi = TransactionBuilder::default()
        .version(30_510_u32)
        .outputs((0..4).map(|_| CellOutput::default()))
        .outputs_data((0..4).map(|_| Bytes::new().pack()))
        .build();
    let waiters = [1, 2].map(|idx| {
        insert_waiter(
            &store,
            30_510 + idx,
            remote(1, 1),
            Phase::Waiting(op_keys([OutPoint::new(multi.hash(), idx)])),
        )
    });
    let mut changed = NotifiedProbe::new(&store.changed);
    assert!(!changed.is_ready());
    store.accept_pending(multi);
    assert!(changed.is_ready());
    assert_eq!(drain_wakes(&store), 2);
    for waiter in waiters {
        assert!(matches!(
            store.must_owner(&waiter.hash()).phase,
            Phase::Resolve
        ));
    }
    assert!(!store.is_faulted());
}

#[test]
fn wake_selection_rotates_after_a_cursor_advance_before_retrying_its_key() {
    let store = store();
    let [(first_key, first), (second_key, second)] = sorted_parents(6120, 6121);
    let first_waiter = insert_waiter(
        &store,
        6122,
        remote(1, 1),
        Phase::Waiting(op_keys([first_key.clone()])),
    );
    let second_waiter = insert_waiter(
        &store,
        6123,
        remote(2, 1),
        Phase::Waiting(op_keys([second_key.clone()])),
    );
    store.accept_pending(first);
    store.accept_pending(second);

    let (first_op, second_op) = (
        OutPointKey::from_out_point(&first_key),
        OutPointKey::from_out_point(&second_key),
    );
    let mut cursor = None;
    let page = store.wake_page(&mut cursor).unwrap();
    assert_eq!((page.key, cursor), (first_op, Some(first_op)));

    assert!(waiting::commit_wake(&store, &mut cursor).unwrap());
    assert_eq!(cursor, Some(second_op));
    assert!(matches!(
        store.must_owner(&second_waiter.hash()).phase,
        Phase::Resolve
    ));
    assert!(matches!(
        store.must_owner(&first_waiter.hash()).phase,
        Phase::Waiting(_)
    ));

    assert!(waiting::commit_wake(&store, &mut cursor).unwrap());
    assert_eq!(cursor, Some(first_op));
    assert!(matches!(
        store.must_owner(&first_waiter.hash()).phase,
        Phase::Resolve
    ));
    assert!(!store.is_faulted());
}

#[test]
fn trusted_waiter_retires_when_any_known_producer_terminalizes() {
    for source in [Source::Recovery, Source::Local] {
        let store = store();
        let parent = entry(&store, output_tx(9010), source);
        let point = out(&parent.hash());
        insert(&store, Arc::clone(&parent));
        let child = entry(
            &store,
            spend(9011, std::slice::from_ref(&point), &[]),
            source,
        )
        .with_phase(Phase::Waiting(op_keys([point])));
        insert(&store, Arc::clone(&child));
        assert_eq!(drain_wakes(&store), 0);
        delete(&store, parent).unwrap();
        assert!(drain_wakes(&store) > 0 && store.owner_of(&child.hash()).is_none());
        assert!(!store.is_faulted());
    }

    // Later missing producer still terminalizes even while earlier producer remains pending.
    let store = store();
    let [(first_key, first_tx), (last_key, last_tx)] = sorted_parents(7700, 7701);
    let first = entry(&store, first_tx, Source::Recovery);
    let last = entry(&store, last_tx, Source::Recovery);
    insert(&store, Arc::clone(&first));
    insert(&store, Arc::clone(&last));
    let waiter = insert_waiter(
        &store,
        7702,
        Source::Recovery,
        Phase::Waiting(op_keys([first_key, last_key])),
    );
    delete(&store, last).unwrap();
    assert!(store.owner_of(&first.hash()).is_some());
    assert!(drain_wakes(&store) > 0 && store.owner_of(&waiter.hash()).is_none());
    assert!(!store.is_faulted());
}

#[test]
fn replacement_history_skips_its_blocked_creation_event_and_observes_the_next_change() {
    for (old_nonce, new_nonce) in [(6401, 6402), (6402, 6401)] {
        for existing_waiter in [false, true] {
            let store = store();
            let configuration = ckb_app_config::TxPoolConfig {
                min_rbf_rate: ckb_types::core::FeeRate::from_u64(1_000),
                ..config()
            };
            let parent = store.accept_pending(output_tx(6400));
            let point = OutPoint::new(parent, 0);
            let old = store.accept_fee(
                spend(old_nonce, std::slice::from_ref(&point), &[]),
                1_000,
                Status::Pending,
            );
            let waiter = entry(&store, tx(6403), remote(1, 1))
                .with_phase(Phase::Waiting(op_keys([point.clone()])));
            if existing_waiter {
                insert(&store, Arc::clone(&waiter));
            }
            let replacement = entry(
                &store,
                spend(new_nonce, std::slice::from_ref(&point), &[]),
                Source::Local,
            );
            let mut changed = NotifiedProbe::new(&store.changed);
            let (_, reject) = commit_admission(
                &store,
                &replacement,
                10_000,
                1,
                Status::Pending,
                &configuration,
            )
            .unwrap();
            assert!(reject.is_none() && changed.is_ready() == existing_waiter);
            let history = store.must_owner(&old);
            assert!(matches!(
                history.phase,
                Phase::Replaced(RecoveryTriggers::BlockedDependencies(_))
            ));
            let mut cursor = None;
            if existing_waiter {
                let page = store.wake_page(&mut cursor).unwrap();
                assert_eq!(page.key, OutPointKey::from_out_point(&point));
                assert_eq!(
                    page.entries.iter().map(|e| e.hash()).collect::<Vec<_>>(),
                    vec![waiter.hash()]
                );
                assert_eq!(drain_wakes(&store), 1);
            } else {
                assert!(store.wake_page(&mut cursor).is_none());
            }
            assert!(Arc::ptr_eq(&store.must_owner(&old), &history));

            let current = store.must_owner(&replacement.hash());
            let mut changed = NotifiedProbe::new(&store.changed);
            delete(&store, current).unwrap();
            assert!(changed.is_ready() && drain_wakes(&store) == 1);
            let recovered = store.must_owner(&old);
            assert!(
                recovered.source == Source::Recovery && matches!(recovered.phase, Phase::Resolve)
            );
            if existing_waiter {
                assert!(matches!(
                    store.must_owner(&waiter.hash()).phase,
                    Phase::Resolve
                ));
            }
            assert!(!store.is_faulted());
        }
    }
}

#[test]
fn replacement_history_creation_without_a_spender_preserves_all_and_policy_only_rules() {
    for all in [false, true] {
        let store = store();
        let parent = store.accept_pending(output_tx(6410));
        let point = OutPoint::new(parent, 0);
        let old = store.accept_pending(spend(6411, std::slice::from_ref(&point), &[]));
        let keys = op_keys([point.clone()]);
        let triggers = if all {
            RecoveryTriggers::BlockedDependencies(keys)
        } else {
            RecoveryTriggers::RetryInputs(keys)
        };
        replace(&store, store.must_owner(&old), Phase::Replaced(triggers));
        assert_eq!(drain_wakes(&store), usize::from(all));
        assert_eq!(matches!(store.must_owner(&old).phase, Phase::Resolve), all);
        if !all {
            let next = store.accept_pending(spend(6412, &[point], &[]));
            drain_wakes(&store);
            delete(&store, store.must_owner(&next)).unwrap();
            assert_eq!(drain_wakes(&store), 1);
            assert!(matches!(store.must_owner(&old).phase, Phase::Resolve));
        }
        assert!(!store.is_faulted());
    }
}

#[test]
fn wake_cursor_excludes_a_removed_boundary_and_waiters_added_during_its_pass() {
    let store = store();
    let (first, second) = (output_tx(6450), output_tx(6451));
    let keys = op_keys([out(&first.hash()), out(&second.hash())]);
    let mut expected: Vec<_> = (6500..6570)
        .map(|n| insert_waiter(&store, n, remote(1, 1), Phase::Waiting(keys.clone())).hash())
        .collect();
    expected.sort();

    let mut changed = NotifiedProbe::new(&store.changed);
    assert!(!changed.is_ready());
    store.accept_pending(first);
    assert!(changed.is_ready());
    let first_hashes: Vec<_> = store
        .wake_page(&mut None)
        .unwrap()
        .entries
        .iter()
        .map(|e| e.hash())
        .collect();
    assert_eq!(first_hashes, expected[..32]);
    let boundary = first_hashes.last().unwrap().clone();
    let mut cursor = None;
    assert!(waiting::commit_wake(&store, &mut cursor).unwrap());

    delete(&store, store.must_owner(&boundary)).unwrap();
    let late = (6600..7600)
        .map(|n| entry(&store, tx(n), remote(2, 1)))
        .find(|o| o.hash() > boundary)
        .unwrap()
        .with_phase(Phase::Waiting(keys));
    insert(&store, Arc::clone(&late));
    for hashes in expected[32..].chunks(32) {
        let page_hashes: Vec<_> = store
            .wake_page(&mut None)
            .unwrap()
            .entries
            .iter()
            .map(|e| e.hash())
            .collect();
        assert_eq!(page_hashes, hashes);
        assert!(waiting::commit_wake(&store, &mut cursor).unwrap());
    }
    assert!(
        store.wake_page(&mut None).is_none() && !waiting::commit_wake(&store, &mut None).unwrap()
    );
    assert!(matches!(
        store.must_owner(&late.hash()).phase,
        Phase::Waiting(_)
    ));

    let mut changed = NotifiedProbe::new(&store.changed);
    store.accept_pending(second);
    assert!(changed.is_ready() && drain_wakes(&store) >= 3);
    assert!(
        !waiting::commit_wake(&store, &mut None).unwrap() && store.owner_of(&boundary).is_none()
    );
    assert!(matches!(
        store.must_owner(&late.hash()).phase,
        Phase::Resolve
    ));
    assert_eq!(
        store
            .capture_all()
            .owners
            .iter()
            .filter(|e| matches!(e.phase, Phase::Resolve))
            .count(),
        70
    );
    assert!(!store.is_faulted());
}

#[test]
fn wake_evaluates_live_spender_and_producer_state_atomically() {
    for change_spender in [false, true] {
        let store = store();
        let parent = output_tx(7800);
        let point = out(&parent.hash());
        let waiters = [7801, 7802].map(|n| {
            insert_waiter(
                &store,
                n,
                remote(1, 1),
                Phase::Waiting(op_keys([point.clone()])),
            )
        });
        let parent = store.accept_pending(parent);
        if change_spender {
            store.accept_pending(spend(7803, &[point], &[]));
        } else {
            let before = store.must_owner(&parent);
            let successor = replace(&store, Arc::clone(&before), before.phase.clone());
            assert!(!Arc::ptr_eq(&before, &successor));
        }
        assert!(drain_wakes(&store) > 0);
        for waiter in &waiters {
            let phase = &store.must_owner(&waiter.hash()).phase;
            assert_eq!(matches!(phase, Phase::Waiting(_)), change_spender);
            assert_eq!(matches!(phase, Phase::Resolve), !change_spender);
        }
        assert!(!store.is_faulted());
    }
}

#[test]
fn blocked_waiters_require_all_dependencies_while_retry_wakes_on_any() {
    for replaced in [false, true] {
        let store = store();
        let [(first_key, first), (trigger_key, trigger)] = sorted_parents(7810, 7811);
        let keys = op_keys([first_key, trigger_key]);
        let waiters = [7812, 7813].map(|n| {
            let phase = if replaced {
                Phase::Replaced(RecoveryTriggers::BlockedDependencies(keys.clone()))
            } else {
                Phase::Waiting(keys.clone())
            };
            insert_waiter(&store, n, remote(1, 1), phase)
        });
        store.accept_pending(trigger);
        assert!(drain_wakes(&store) > 0);
        for w in &waiters {
            assert!(Arc::ptr_eq(&store.must_owner(&w.hash()), w));
        }
        store.accept_pending(first);
        assert!(drain_wakes(&store) > 0);
        for w in &waiters {
            let cur = store.must_owner(&w.hash());
            assert!(matches!(cur.phase, Phase::Resolve));
            if replaced {
                assert_eq!(cur.source, Source::Recovery);
            }
        }
        assert!(!store.is_faulted());
    }

    for preaccept_first in [false, true] {
        let store = store();
        let [(first_key, first), (trigger_key, trigger)] = sorted_parents(7820, 7821);
        if preaccept_first {
            store.accept_pending(first);
        }
        let keys = op_keys([first_key, trigger_key]);
        let histories = [7822, 7823].map(|n| {
            insert_waiter(
                &store,
                n,
                remote(1, 1),
                Phase::Replaced(RecoveryTriggers::RetryInputs(keys.clone())),
            )
        });
        store.accept_pending(trigger);
        assert!(drain_wakes(&store) > 0);
        for h in &histories {
            let rec = store.must_owner(&h.hash());
            assert!(matches!(rec.phase, Phase::Resolve) && rec.source == Source::Recovery);
        }
        assert!(!store.is_faulted());
    }
}

#[test]
fn wake_probes_decisive_keys_skips_reregistered_owners_and_bounds_page_edges() {
    // 1. Probes only decisive keys and skips owners replaced during page commit.
    let store = store();
    let parent = output_tx(7830);
    let trigger = out(&parent.hash());
    let missing = [7831, 7832].map(|n| out(&tx(n).hash()));
    let blocked = insert_waiter(
        &store,
        7833,
        remote(1, 1),
        Phase::Waiting(op_keys([
            trigger.clone(),
            missing[0].clone(),
            missing[1].clone(),
        ])),
    );
    let ready = insert_waiter(
        &store,
        7834,
        remote(1, 1),
        Phase::Waiting(op_keys([trigger.clone()])),
    );
    let changed = insert_waiter(
        &store,
        7835,
        remote(1, 1),
        Phase::Waiting(op_keys([trigger])),
    );
    store.accept_pending(parent);
    let page = store.wake_page(&mut None).unwrap();
    let mut probes = Vec::new();
    waiting::commit_page(&store, page, |_, point| {
        probes.push(point.clone());
        replace(&store, Arc::clone(&changed), changed.phase.clone());
        false
    })
    .unwrap();
    assert_eq!(probes, [missing.into_iter().min().unwrap()]);
    assert!(matches!(
        store.must_owner(&ready.hash()).phase,
        Phase::Resolve
    ));
    assert!(matches!(
        store.must_owner(&changed.hash()).phase,
        Phase::Waiting(_)
    ));
    assert!(Arc::ptr_eq(&store.must_owner(&blocked.hash()), &blocked));
    assert!(store.wake_page(&mut None).is_none());

    // 2. Wake page bounds total edges even with few owners.
    let store = super::common::store();
    let parent = output_tx(7850);
    let trigger = out(&parent.hash());
    let count = store.budget.limits.per_job.edges / 2 + 1;
    let keys: BTreeSet<_> = (0..count)
        .map(|i| op_key(&OutPoint::new(trigger.tx_hash(), i as u32)))
        .collect();
    for n in [7851, 7852] {
        insert_waiter(&store, n, Source::Recovery, Phase::Waiting(keys.clone()));
    }
    store.accept_pending(parent);
    assert_eq!(store.wake_page(&mut None).unwrap().entries.len(), 1);
    assert_eq!(drain_wakes(&store), 2);
}

#[test]
fn waiter_wake_handles_competing_pool_spenders_for_cell_deps_and_recovery() {
    // 1. Pure cell_dep waiter wakes symmetrically while remote input-conflict waiter stays Waiting.
    let store = store();
    let parent = output_tx(7860);
    let point = out(&parent.hash());
    let dep_waiter = entry(
        &store,
        spend(7861, &[], std::slice::from_ref(&point)),
        remote(1, 1),
    )
    .with_phase(Phase::Waiting(op_keys([point.clone()])));
    let input_waiter = entry(
        &store,
        spend(7862, std::slice::from_ref(&point), &[]),
        remote(1, 1),
    )
    .with_phase(Phase::Waiting(op_keys([point.clone()])));
    insert(&store, Arc::clone(&dep_waiter));
    insert(&store, Arc::clone(&input_waiter));
    store.accept_pending(parent);
    store.accept_pending(spend(7863, std::slice::from_ref(&point), &[]));
    assert!(drain_wakes(&store) > 0);
    assert!(matches!(
        store.must_owner(&dep_waiter.hash()).phase,
        Phase::Resolve
    ));
    assert!(matches!(
        store.must_owner(&input_waiter.hash()).phase,
        Phase::Waiting(_)
    ));
    assert!(!store.is_faulted());

    // 2. Recovery child wakes to Resolve (for RBF/Dead) rather than dropping as false Unknown.
    let store = super::common::store();
    let parent = output_tx(7870);
    let point = out(&parent.hash());
    let recovery_child = entry(
        &store,
        spend(7871, std::slice::from_ref(&point), &[]),
        Source::Recovery,
    )
    .with_phase(Phase::Waiting(op_keys([point.clone()])));
    insert(&store, Arc::clone(&recovery_child));
    store.accept_fee(parent, 10, Status::Pending);
    store.accept_pending(spend(7872, std::slice::from_ref(&point), &[]));
    assert!(drain_wakes(&store) > 0);
    let current = store
        .owner_of(&recovery_child.hash())
        .expect("recovery child retained");
    assert!(matches!(current.phase, Phase::Resolve));
    assert!(
        store
            .outbox
            .pending_reject(&recovery_child.hash())
            .is_none()
    );
    assert!(!store.is_faulted());
}
