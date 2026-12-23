use super::common::{policy::*, store::*, txs::*};
use crate::{
    core::{
        entry::{Error, FullReason, Phase, Premises, RecoveryTriggers, Source, Status, hash_key},
        outbox::{Class, Effect},
        queue::{WorkSelection, WorkStage},
        store::Store,
    },
    error::Reject,
    policy::{
        chain::{self, ClearScope},
        ingress, membership,
    },
    runtime::{compute::ComputePermit, jobs},
    service::TxVerificationResult,
};
use ckb_types::{packed::OutPoint, prelude::*};
use std::sync::Arc;

fn malformed() -> Reject {
    Reject::Malformed("remote declared cycles".into(), "test".into())
}

fn ban_peer(store: &Store, peer: usize) {
    let source = ingress::remote_source(peer.into(), 1).unwrap();
    let hash = tx(90_000 + peer as u32).hash();
    ingress::commit_rejection(
        store,
        store.snapshot().0,
        &Premises::default(),
        ingress::RejectTarget::Incoming {
            hash: &hash,
            source,
        },
        malformed(),
    )
    .unwrap();
}

#[test]
fn refusal_and_preview_rejection_preserve_incumbents_and_outbox_bounds() {
    // 1. Ingress capacity refusal preserves existing ownership and records no rejection/ban.
    for present in [false, true] {
        let store = store();
        let owner = entry(&store, tx(91_004), remote(93, 1));
        if present {
            insert(&store, Arc::clone(&owner));
        }
        let batch = ingress::commit_capacity_refusal(
            &store,
            &owner.hash(),
            owner.source,
            FullReason::Pipeline,
        )
        .unwrap()
        .unwrap();
        assert_eq!(batch.effects().len(), 1);
        assert!(batch.effects()[0].callback().is_none());
        assert!(matches!(
            batch.effects()[0].relay_result(),
            Some(TxVerificationResult::Reject { tx_hash }) if *tx_hash == owner.hash()
        ));
        assert_eq!(store.owner_of(&owner.hash()).is_some(), present);
        if present {
            assert!(Arc::ptr_eq(&store.must_owner(&owner.hash()), &owner));
        }
        assert!(
            store.outbox.pending_reject(&owner.hash()).is_none() && !store.peer_banned(93.into())
        );
    }

    // 2. Rejected admission preserves incumbents and records only candidate rejection.
    let store = store();
    let shared = OutPoint::new(tx(91_000).hash(), 0);
    let victim = accept(
        &store,
        spend(91_001, std::slice::from_ref(&shared), &[]),
        10_000,
        100,
        Status::Pending,
    );
    let old = store.must_owner(&victim);
    let candidate = entry(
        &store,
        spend(91_002, std::slice::from_ref(&shared), &[]),
        Source::Local,
    );
    let view = store.snapshot().0;
    let rbf_cfg = ckb_app_config::TxPoolConfig {
        min_rbf_rate: ckb_types::core::FeeRate::from_u64(1_000),
        ..config()
    };
    let (batch, reject) =
        commit_admission(&store, &candidate, 100, 100, Status::Pending, &rbf_cfg).unwrap();
    assert!(matches!(reject, Some(Reject::RBFRejected(_))));
    let batch = batch.unwrap();
    assert!(batch.effects().len() == 1 && batch.effects()[0].callback().is_none());
    assert!(store.outbox.pending_reject(&candidate.hash()).is_some());
    assert!(
        Arc::ptr_eq(&old, &store.must_owner(&victim))
            && store.owner_of(&candidate.hash()).is_none()
    );
    assert!(store.outbox.pending_reject(&victim).is_none() && store.snapshot().0 == view);

    // 3. Rejected preview ignores outbox saturation, keeps owner, and still rejects stale premises.
    let store = super::common::store::store();
    let shared = OutPoint::new(tx(91_003).hash(), 0);
    accept(
        &store,
        spend(91_004, std::slice::from_ref(&shared), &[]),
        10_000,
        100,
        Status::Pending,
    );
    let owner = entry(&store, spend(91_005, &[shared], &[]), remote(92, 1));
    insert(&store, Arc::clone(&owner));
    let held: Vec<_> = (0..crate::constants::EFFECT_JOURNAL_REMOTE_MAX_BATCHES)
        .map(|_| {
            store
                .outbox
                .commit(vec![Effect::reset()], Class::Remote)
                .unwrap()
                .unwrap()
        })
        .collect();
    assert!(matches!(
        store.outbox.commit(vec![Effect::reset()], Class::Remote),
        Err(Error::Full(FullReason::NoticeOutbox))
    ));
    let reject = preview_admission(&store, &owner, 100, 100, Status::Pending, &rbf_cfg).unwrap();
    assert!(matches!(reject, Some(Reject::RBFRejected(_))));
    assert!(Arc::ptr_eq(&owner, &store.must_owner(&owner.hash())));
    assert!(store.outbox.pending_reject(&owner.hash()).is_none());
    let verified = verification_fixture(&store, &owner, 100, 100, Status::Pending);
    replace(&store, Arc::clone(&owner), Phase::Resolve);
    assert!(matches!(
        commit_verified(
            &store,
            &owner,
            Some(Arc::clone(&owner)),
            &verified,
            &config(),
            Admission::Preview
        ),
        Err(Error::Stale)
    ));
    drop(held);
}

#[test]
fn malformed_peer_ban_revokes_atomically_respects_promotion_and_survives_clears() {
    // 1. Atomic revocation drops culprit's peer pipeline owners while keeping other peers and accepted txs.
    let store = store();
    let source = ingress::remote_source(81.into(), 1).unwrap();
    let culprit = entry(&store, tx(8100), source);
    let sibling = entry(&store, tx(8101), source);
    let other = entry(
        &store,
        tx(8102),
        ingress::remote_source(82.into(), 1).unwrap(),
    );
    for o in [&culprit, &sibling, &other] {
        insert(&store, Arc::clone(o));
    }
    let accepted = store.accept_pending(output_tx(8103));
    let accepted_remote = entry(&store, output_tx(8104), source);
    assert!(
        commit_admission(&store, &accepted_remote, 1, 1, Status::Pending, &config())
            .unwrap()
            .1
            .is_none()
    );
    let batch = ingress::commit_rejection(
        &store,
        store.snapshot().0,
        &Premises::default(),
        ingress::RejectTarget::Current(&culprit),
        malformed(),
    )
    .unwrap()
    .unwrap();
    let released: std::collections::BTreeSet<_> = batch
        .effects()
        .iter()
        .filter_map(|e| e.relay_result())
        .map(|r| match r {
            TxVerificationResult::Reject { tx_hash } => tx_hash.clone(),
            _ => panic!("peer revocation must preserve unrelated announcements"),
        })
        .collect();
    assert_eq!(
        released,
        [culprit.hash(), sibling.hash()].into_iter().collect()
    );
    assert!(store.peer_banned(81.into()) && !store.peer_banned(82.into()));
    assert!(store.owner_of(&culprit.hash()).is_none() && store.owner_of(&sibling.hash()).is_none());
    assert!(store.owner_of(&other.hash()).is_some() && store.is_accepted(&accepted));
    let accepted_remote = store.must_owner(&accepted_remote.hash());
    assert!(accepted_remote.accepted().is_some() && accepted_remote.source == source);

    // 2. Old worker cannot ban a peer after its culprit has been promoted.
    let store = super::common::store::store();
    let source = ingress::remote_source(83.into(), 1).unwrap();
    let culprit = entry(&store, tx(8104), source);
    insert(&store, Arc::clone(&culprit));
    let view = store.snapshot().0;
    commit_pairs(
        &store,
        vec![(
            Some(Arc::clone(&culprit)),
            Some(culprit.with_source(Source::Recovery)),
        )],
    )
    .unwrap();
    assert!(matches!(
        ingress::commit_rejection(
            &store,
            view,
            &Premises::default(),
            ingress::RejectTarget::Current(&culprit),
            malformed()
        ),
        Err(Error::Stale)
    ));
    assert!(!store.peer_banned(83.into()) && store.owner_of(&culprit.hash()).is_some());

    // 3. Active peer ban survives both full and pipeline clear.
    for scope in [ClearScope::All, ClearScope::Unaccepted] {
        let store = super::common::store::store();
        ban_peer(&store, 92);
        chain::commit_clear(&store, scope).unwrap();
        assert!(store.peer_banned(92.into()));
        let t = funded_tx(OutPoint::new(tx(8192).hash(), 0), 20_000_000_000);
        let batch = ingress::commit_ingress(
            &store,
            Arc::new(t.clone()),
            ingress::remote_source(92.into(), 1).unwrap(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(batch.effects().len(), 1);
        assert!(store.owner_of(&t.hash()).is_none());
    }
}

#[test]
fn ingress_duplicates_and_pre_retention_gates_preserve_ownership_and_peer_acks() {
    // 1. Remote duplicate keeps existing payload/source/phase; declared-cycle & non-contextual gates reject before retention.
    let store = store();
    let t = funded_tx(OutPoint::new(tx(8197).hash(), 0), 20_000_000_000);
    let source = ingress::remote_source(87.into(), 1).unwrap();
    ingress::commit_ingress(&store, Arc::new(t.clone()), source).unwrap();
    let before = store.must_owner(&t.hash());
    let changed = t
        .as_advanced_builder()
        .witness(ckb_types::bytes::Bytes::from_static(b"different").pack())
        .build();
    ingress::commit_ingress(
        &store,
        Arc::new(changed),
        ingress::remote_source(88.into(), 999).unwrap(),
    )
    .unwrap();
    let after = store.must_owner(&before.hash());
    assert!(
        Arc::ptr_eq(&before, &after)
            && matches!(after.phase, Phase::Resolve)
            && after.source == source
    );

    let over_cycle = funded_tx(OutPoint::new(tx(8196).hash(), 0), 20_000_000_000);
    let bad_source = ingress::remote_source(
        89.into(),
        store.snapshot().1.consensus().max_block_cycles() + 1,
    )
    .unwrap();
    let batch = ingress::commit_ingress(&store, Arc::new(over_cycle.clone()), bad_source)
        .unwrap()
        .unwrap();
    assert!(batch.effects().iter().any(|e| matches!(e.relay_result(), Some(TxVerificationResult::Reject { tx_hash }) if *tx_hash == over_cycle.hash())));
    assert!(store.owner_of(&over_cycle.hash()).is_none() && store.peer_banned(89.into()));
    for src in [
        Source::Local,
        Source::Recovery,
        Source::Proposal { remote: None },
        ingress::remote_source(90.into(), 1).unwrap(),
    ] {
        let invalid = tx(8195);
        let batch = ingress::commit_ingress(&store, Arc::new(invalid.clone()), src)
            .unwrap()
            .unwrap();
        assert!(!batch.effects().is_empty() && store.owner_of(&invalid.hash()).is_none());
    }

    // 2. Repeated proposal/recovery witness variants keep owner; accepted remote duplicate acks peer.
    for src in [Source::Recovery, Source::Proposal { remote: None }] {
        let store = super::common::store::store();
        let t = funded_tx(OutPoint::new(tx(8194).hash(), 0), 20_000_000_000);
        ingress::commit_ingress(&store, Arc::new(t.clone()), src).unwrap();
        let before = store.must_owner(&t.hash());
        let alt = if src == Source::Recovery {
            t.as_advanced_builder()
                .witness(ckb_types::bytes::Bytes::from_static(b"alternate").pack())
                .build()
        } else {
            t
        };
        assert!(
            ingress::commit_ingress(&store, Arc::new(alt), Source::Proposal { remote: None })
                .unwrap()
                .is_none()
        );
        assert!(Arc::ptr_eq(&store.must_owner(&before.hash()), &before));
    }

    let store = super::common::store::store();
    let t = funded_tx(OutPoint::new(tx(8193).hash(), 0), 20_000_000_000);
    let hash = accept(&store, t.clone(), 1000, 17, Status::Pending);
    let before = store.must_owner(&hash);
    let batch = ingress::commit_ingress(
        &store,
        Arc::new(t),
        ingress::remote_source(91.into(), 17).unwrap(),
    )
    .unwrap()
    .unwrap();
    assert!(matches!(
        batch.effects()[0].relay_result(),
        Some(TxVerificationResult::Ok { original_peer: Some(peer), tx_hash }) if *peer == 91.into() && tx_hash == &hash
    ));
    assert!(Arc::ptr_eq(&store.must_owner(&hash), &before) && !store.peer_banned(91.into()));
    assert!(!store.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proposal_promotion_reuses_valid_resolution_rechecks_producers_and_guards_witness_and_view()
{
    use ckb_script::ChunkCommand;
    use ckb_verification::cache::init_cache;
    use tokio::sync::{RwLock, watch};

    // 1. Same-payload promotion reuses resolution Arc, preserves residency/deadline, clears remote compute/cycles, and rechecks producers.
    for remove_producer in [false, true] {
        let store = Store::new(chain_snapshot(), &config()).unwrap();
        let parent = funded_parent(8250, 20_000_000_000);
        let parent_hash = store.accept_pending(parent.clone());
        let t = funded_tx(OutPoint::new(parent.hash(), 0), 19_999_999_000);
        let source = ingress::remote_source(92.into(), 1).unwrap();
        ingress::commit_ingress(&store, Arc::new(t.clone()), source).unwrap();
        let before = store.must_owner(&t.hash());
        let (_, crate::core::entry::Resolution::Ready(resolved)) =
            jobs::resolve(&store, &before, &config(), None).unwrap()
        else {
            panic!("funded transaction resolves");
        };
        let verifying = replace(&store, before, Phase::Verify(Arc::clone(&resolved)));
        let active = store
            .pop(WorkStage::Verify, WorkSelection::Any)
            .unwrap()
            .unwrap();
        assert!(active.current());
        let obsolete_view = store.snapshot().0;
        if remove_producer {
            delete(&store, store.must_owner(&parent_hash)).unwrap();
        }
        ingress::commit_ingress(&store, Arc::new(t), Source::Proposal { remote: None }).unwrap();
        let promoted = store.must_owner(&verifying.hash());
        let Phase::Verify(reused) = &promoted.phase else {
            panic!("same-payload promotion keeps resolved value");
        };
        assert!(Arc::ptr_eq(reused, &resolved) && promoted.arrival == verifying.arrival);
        assert_eq!(promoted.source.residency_peer(), source.residency_peer());
        assert_eq!(promoted.source.deadline(), source.deadline());
        assert_eq!(
            (
                promoted.source.compute_peer(),
                promoted.source.declared_cycles()
            ),
            (None, None)
        );
        assert!(!active.current());
        drop(active);
        assert!(matches!(
            ingress::commit_rejection(
                &store,
                obsolete_view,
                &Premises::default(),
                ingress::RejectTarget::Current(&verifying),
                malformed()
            ),
            Err(Error::Stale)
        ));
        assert!(!store.peer_banned(92.into()));
        let mut next = store
            .pop(WorkStage::Verify, WorkSelection::Any)
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&next.entry, &promoted));
        let (_tx, mut commands) = watch::channel(ChunkCommand::Resume);
        let result = jobs::tests::verify(
            &store,
            &promoted,
            Arc::clone(reused),
            &config(),
            &RwLock::new(init_cache()),
            &mut commands,
            &ComputePermit::for_test(),
        )
        .await;
        if remove_producer {
            assert!(matches!(result, Err(Error::Stale)));
        } else {
            assert!(result.unwrap().cycles() > 1);
        }
        next.mark_handled();
        drop(next);
        assert!(!store.is_faulted());
    }

    // 2. Witness-variant promotion keeps queued witness; stale-view queued resolution resets to Resolve.
    for change_witness in [false, true] {
        let store = Store::new(chain_snapshot(), &config()).unwrap();
        let parent = funded_parent(8251, 20_000_000_000);
        store.accept_pending(parent.clone());
        let t = funded_tx(OutPoint::new(parent.hash(), 0), 19_999_999_000);
        let before = entry(
            &store,
            t.clone(),
            ingress::remote_source(93.into(), 1).unwrap(),
        );
        let (_, crate::core::entry::Resolution::Ready(mut resolved)) =
            jobs::resolve(&store, &before, &config(), None).unwrap()
        else {
            panic!("funded transaction resolves");
        };
        let t = if change_witness {
            t.as_advanced_builder()
                .witness(ckb_types::bytes::Bytes::from_static(b"new witness").pack())
                .build()
        } else {
            Arc::make_mut(&mut resolved).view += 1;
            t
        };
        let verifying = before.with_phase(Phase::Verify(resolved));
        insert(&store, Arc::clone(&verifying));
        ingress::commit_ingress(
            &store,
            Arc::new(t.clone()),
            Source::Proposal { remote: None },
        )
        .unwrap();
        let promoted = store.must_owner(&verifying.hash());
        if change_witness {
            assert!(
                Arc::ptr_eq(&promoted, &verifying)
                    && promoted.transaction.witness_hash() != t.witness_hash()
            );
        } else {
            assert!(
                matches!(promoted.phase, Phase::Resolve)
                    && promoted.transaction.witness_hash() == t.witness_hash()
                    && !Arc::ptr_eq(&promoted, &verifying)
            );
        }
        assert!(!store.is_faulted());
    }
}

#[test]
fn capacity_history_accepts_fresh_submissions_but_blocked_history_waits() {
    for source in [
        Source::Proposal { remote: None },
        ingress::remote_source(94.into(), 1).unwrap(),
    ] {
        for blocked in [true, false] {
            let store = Store::new(chain_snapshot(), &config()).unwrap();
            let input = OutPoint::new(funded_parent(8261, 20_000_000_000).hash(), 0);
            let t = funded_tx(input.clone(), 19_999_999_000);
            let triggers = if blocked {
                RecoveryTriggers::BlockedDependencies(op_keys([input]))
            } else {
                RecoveryTriggers::RetryInputs(op_keys([input]))
            };
            let history =
                entry(&store, t.clone(), Source::Recovery).with_phase(Phase::Replaced(triggers));
            insert(&store, Arc::clone(&history));
            let id = history.proposal();
            assert_eq!(
                store.filter_fresh_proposals(vec![id.clone()]),
                if blocked { vec![] } else { vec![id] }
            );
            ingress::commit_ingress(&store, Arc::new(t), source).unwrap();
            let current = store.must_owner(&history.hash());
            if blocked {
                assert!(Arc::ptr_eq(&history, &current));
            } else {
                assert!(current.source == source && matches!(current.phase, Phase::Resolve));
                assert!(
                    store.state_read().usage.history.items == 0
                        && store.state_read().waiters.is_empty()
                );
            }
        }
    }
}

#[test]
fn rejected_duplicate_remote_requests_never_emit_relay_reject_for_accepted_owner() {
    let store = store();
    let accepted_tx = tx(91_800);
    let hash = accept(&store, accepted_tx.clone(), 10_000, 100, Status::Pending);
    let hash_bytes = hash_key(&hash);

    ban_peer(&store, 95);
    assert!(
        ingress::commit_ingress(&store, Arc::new(accepted_tx.clone()), remote(95, 1))
            .unwrap()
            .is_none()
    );
    assert!(store.is_accepted(&hash));

    store.record_budget_cooldown(hash_bytes, hash_key(&accepted_tx.witness_hash()));
    assert!(
        ingress::commit_ingress(&store, Arc::new(accepted_tx), remote(96, 1))
            .unwrap()
            .is_none()
    );

    let cap = ingress::commit_capacity_refusal(&store, &hash, remote(97, 1), FullReason::Pipeline)
        .unwrap()
        .unwrap();
    assert!(cap.effects().iter().all(|e| e.relay_result().is_none()));

    let dup_rej = ingress::commit_rejection(
        &store,
        store.snapshot().0,
        &Premises::default(),
        ingress::RejectTarget::Incoming {
            hash: &hash,
            source: remote(98, 1),
        },
        Reject::LowFeeRate(ckb_types::core::FeeRate::from_u64(1_000), 100, 10),
    )
    .unwrap()
    .unwrap();
    assert!(dup_rej.effects().iter().all(|e| e.relay_result().is_none()));

    let unknown = tx(91_801);
    let batch = ingress::commit_ingress(&store, Arc::new(unknown.clone()), remote(95, 1))
        .unwrap()
        .unwrap();
    assert!(matches!(
        batch.effects()[0].relay_result(),
        Some(TxVerificationResult::Reject { tx_hash }) if *tx_hash == unknown.hash()
    ));
}

#[test]
fn manual_removal_emits_withdraw_announcements_without_reject_effects_for_root_and_descendants() {
    let store = store();
    let parent_hash = accept(&store, output_tx(91_810), 10_000, 100, Status::Pending);
    let child_hash = accept(
        &store,
        spend(91_811, &[OutPoint::new(parent_hash.clone(), 0)], &[]),
        10_000,
        100,
        Status::Pending,
    );
    let leaf_hash = accept(&store, output_tx(91_812), 10_000, 100, Status::Pending);

    let leaf_batch =
        membership::commit_removal(&store, &store.must_owner(&leaf_hash), &config(), None)
            .unwrap()
            .unwrap();
    assert!(leaf_batch.effects().len() == 1 && leaf_batch.effects()[0].callback().is_none());
    assert!(matches!(
        leaf_batch.effects()[0].relay_result(),
        Some(TxVerificationResult::Withdraw { tx_hash }) if *tx_hash == leaf_hash
    ));

    let parent_batch =
        membership::commit_removal(&store, &store.must_owner(&parent_hash), &config(), None)
            .unwrap()
            .unwrap();
    let withdrawn: Vec<_> = parent_batch
        .effects()
        .iter()
        .map(|e| {
            assert!(e.callback().is_none());
            match e.relay_result() {
                Some(TxVerificationResult::Withdraw { tx_hash }) => tx_hash.clone(),
                other => panic!("expected Withdraw, got {other:?}"),
            }
        })
        .collect();
    assert_eq!(withdrawn, vec![child_hash, parent_hash]);
    assert!(store.state_read().owners.is_empty());
}
