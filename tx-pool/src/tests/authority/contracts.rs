use super::super::{
    chain::{self, ClearScope},
    ingress,
    model::{
        Accepted, Error, FullReason, Phase, Premises, RecoveryTriggers, Resolved, Source, Status,
        VerifiedScripts, hash_key,
    },
    queue::{WorkSelection, WorkStage},
    store::Store,
};
use super::common::*;
use ckb_types::{
    bytes::Bytes,
    core::{
        Capacity,
        cell::{CellMeta, ResolvedTransaction},
    },
    packed::Byte32,
    prelude::Entity,
};
use std::{collections::BTreeSet, sync::Arc};

#[test]
fn proposal_short_id_handoff_and_collision_preserve_incumbent() {
    let synthetic = |prefix, suffix| {
        let mut bytes = [prefix; 32];
        bytes[31] = suffix;
        Byte32::new(bytes)
    };
    // 1. Atomic handoff in either hash order rejects duplicate insert and swaps cleanly.
    for (old_suffix, new_suffix) in [(1, 2), (2, 1)] {
        let store = store();
        let old = entry(
            &store,
            tx(6001).fake_hash(synthetic(7, old_suffix)),
            Source::Local,
        );
        let new = entry(
            &store,
            tx(6002).fake_hash(synthetic(7, new_suffix)),
            Source::Local,
        );
        let proposal = old.proposal();
        assert_eq!(proposal, new.proposal());
        assert!(matches!(
            commit_pairs(
                &store,
                vec![
                    (None, Some(Arc::clone(&old))),
                    (None, Some(Arc::clone(&new)))
                ]
            ),
            Err(Error::Full(FullReason::Other(
                "proposal short-ID collision"
            )))
        ));
        assert!(store.owner_of(&old.hash()).is_none() && store.owner_of(&new.hash()).is_none());
        assert!(
            store
                .compact_lookup(std::slice::from_ref(&proposal))
                .live
                .is_empty()
        );

        insert(&store, Arc::clone(&old));
        assert!(matches!(
            commit_pairs(&store, vec![(None, Some(Arc::clone(&new)))]),
            Err(Error::Full(FullReason::Other(
                "proposal short-ID collision"
            )))
        ));
        assert!(store.owner_of(&new.hash()).is_none());

        commit_pairs(
            &store,
            vec![
                (Some(Arc::clone(&old)), None),
                (None, Some(Arc::clone(&new))),
            ],
        )
        .unwrap();
        let lookup = store.compact_lookup(std::slice::from_ref(&proposal));
        assert!(
            lookup.committed.is_empty()
                && lookup.live.len() == 1
                && Arc::ptr_eq(&lookup.live[0].1, &new)
        );
        assert!(
            store.owner_of(&old.hash()).is_none()
                && Arc::ptr_eq(&store.must_owner(&new.hash()), &new)
        );
        delete(&store, new).unwrap();
        assert!(store.compact_lookup(&[proposal]).live.is_empty());
    }

    // 2. Colliding multi-insert alongside incumbent removal rolls back completely.
    let store = store();
    let first = entry(&store, tx(6003).fake_hash(synthetic(8, 1)), Source::Local);
    let middle = entry(&store, tx(6004).fake_hash(synthetic(8, 2)), Source::Local);
    let last = entry(&store, tx(6005).fake_hash(synthetic(8, 3)), Source::Local);
    let proposal = middle.proposal();
    assert_eq!(
        (first.proposal(), last.proposal()),
        (proposal.clone(), proposal.clone())
    );
    insert(&store, Arc::clone(&middle));
    assert!(matches!(
        commit_pairs(
            &store,
            vec![
                (Some(Arc::clone(&middle)), None),
                (None, Some(Arc::clone(&first))),
                (None, Some(Arc::clone(&last))),
            ],
        ),
        Err(Error::Full(FullReason::Other(
            "proposal short-ID collision"
        )))
    ));
    assert!(store.owner_of(&first.hash()).is_none() && store.owner_of(&last.hash()).is_none());
    assert!(Arc::ptr_eq(&store.must_owner(&middle.hash()), &middle));
    let lookup = store.compact_lookup(&[proposal]);
    assert!(
        lookup.committed.is_empty()
            && lookup.live.len() == 1
            && Arc::ptr_eq(&lookup.live[0].1, &middle)
    );
    assert!(!store.is_faulted());
}

#[test]
fn owner_and_spender_premises_enforce_exact_observations_and_staleness() {
    // 1. Original owner identity rejects stale removal after same-hash re-entry.
    let store = store();
    let original = entry(&store, tx(1), Source::Local);
    insert(&store, Arc::clone(&original));
    delete(&store, Arc::clone(&original)).unwrap();
    let replacement = entry(&store, tx(1), Source::Recovery);
    insert(&store, Arc::clone(&replacement));
    assert!(matches!(
        commit_pairs(&store, vec![(Some(Arc::clone(&original)), None)]),
        Err(Error::Stale)
    ));
    assert!(Arc::ptr_eq(
        &store.must_owner(&original.hash()),
        &replacement
    ));

    // 2. Owner premise observation matrix, immutability, non-mutating check_owner, and retired identity.
    let store = super::common::store();
    let old = entry(&store, tx(7823), Source::Local);
    let successor = entry(&store, tx(7823), Source::Recovery);
    let hash = old.hash();
    for (name, recorded, earlier, stale) in [
        ("unobserved absence", None, None, false),
        ("unobserved owner", None, Some(&old), false),
        ("same absence", Some(None), None, false),
        ("earlier presence", Some(None), Some(&old), true),
        ("earlier absence", Some(Some(&old)), None, true),
        ("same identity", Some(Some(&old)), Some(&old), false),
        (
            "different identity",
            Some(Some(&successor)),
            Some(&old),
            true,
        ),
    ] {
        let mut premises = Premises::default();
        if let Some(owner) = recorded {
            premises.observe_owner(&hash, owner).unwrap();
        }
        assert_eq!(
            matches!(premises.check_owner(&hash, earlier), Err(Error::Stale)),
            stale,
            "{name}"
        );
    }

    // check_owner neither adds nor replaces premises; store.get rejects replacement of original observation.
    let view = store.snapshot().0;
    let empty = Premises::default();
    empty.check_owner(&hash, Some(&old)).unwrap();
    store.check_premises(view, &empty).unwrap();
    empty.check_owner(&hash, None).unwrap();
    insert(&store, Arc::clone(&old));
    store.check_premises(view, &empty).unwrap();

    let mut premises = Premises::default();
    store.get(&hash, &mut premises).unwrap();
    assert!(matches!(
        premises.check_owner(&hash, Some(&successor)),
        Err(Error::Stale)
    ));
    assert!(matches!(
        premises.check_owner(&hash, None),
        Err(Error::Stale)
    ));
    store.check_premises(view, &premises).unwrap();
    let next = replace(&store, Arc::clone(&old), Phase::Resolve);
    assert!(matches!(
        premises.observe_owner(&hash, Some(&next)),
        Err(Error::Stale)
    ));
    assert!(matches!(store.get(&hash, &mut premises), Err(Error::Stale)));
    assert!(matches!(
        store.check_premises(view, &premises),
        Err(Error::Stale)
    ));

    // Retired owner keeps its distinct identity after drop.
    let weak = Arc::downgrade(&old);
    drop(old);
    assert!(weak.upgrade().is_none());
    for earlier in [None, Some(&successor)] {
        assert!(matches!(
            premises.check_owner(&hash, earlier),
            Err(Error::Stale)
        ));
    }

    // 3. Absence is a current fact; missing-spender premises stay consistent across spend/delete.
    let store = super::common::store();
    let absent = entry(&store, tx(3), Source::Local);
    let mut absent_p = Premises::default();
    assert!(store.get(&absent.hash(), &mut absent_p).unwrap().is_none());
    insert(&store, Arc::clone(&absent));
    delete(&store, absent).unwrap();
    store.check_premises(store.snapshot().0, &absent_p).unwrap();

    let point = out(&tx(7802).hash());
    let mut sp_p = Premises::default();
    assert!(store.spender(&point, &mut sp_p).unwrap().is_none());
    let spender = store.accept_pending(spend(7803, std::slice::from_ref(&point), &[]));
    let mut fresh = Premises::default();
    assert_eq!(
        store.spender(&point, &mut fresh).unwrap(),
        Some(spender.clone())
    );
    assert!(matches!(
        store.spender(&point, &mut sp_p),
        Err(Error::Stale)
    ));
    assert!(matches!(
        store.check_premises(store.snapshot().0, &sp_p),
        Err(Error::Stale)
    ));
    delete(&store, store.must_owner(&spender)).unwrap();
    assert!(store.spender(&point, &mut sp_p).unwrap().is_none());
    store.check_premises(store.snapshot().0, &sp_p).unwrap();
}

#[test]
fn premises_release_retired_payloads_invalidate_on_clear_and_keep_edits_atomic() {
    // 1. Producer premises do not pin retired transaction backing buffers.
    let store = store();
    let source: Arc<[u8]> = vec![7; 128 * 1024].into();
    let backing = Arc::downgrade(&source);
    let hash = Byte32::new_unchecked(Bytes::from_owner(source).slice(1024..1056));
    let owner = entry(&store, tx(4).fake_hash(hash), Source::Local);
    let weak = Arc::downgrade(&owner);
    insert(&store, Arc::clone(&owner));
    let mut premises = Premises::default();
    store.get(&owner.hash(), &mut premises).unwrap();
    assert_eq!(backing.strong_count(), 1);
    delete(&store, owner).unwrap();
    assert!(weak.upgrade().is_none() && backing.strong_count() == 0);
    assert!(matches!(
        store.check_premises(store.snapshot().0, &premises),
        Err(Error::Stale)
    ));
    insert(
        &store,
        entry(
            &store,
            tx(4).fake_hash(Byte32::new([7; 32])),
            Source::Recovery,
        ),
    );
    assert!(matches!(
        store.check_premises(store.snapshot().0, &premises),
        Err(Error::Stale)
    ));

    // 2. Generation clear invalidates old premises even with identical snapshot.
    let (view, snapshot) = store.snapshot();
    chain::commit_clear(&store, ClearScope::ResetTo(Arc::clone(&snapshot))).unwrap();
    assert_eq!(store.snapshot().1.tip_hash(), snapshot.tip_hash());
    assert!(matches!(
        store.check_premises(view, &Premises::default()),
        Err(Error::Stale)
    ));

    // 3. Rejected multi-owner edit leaves zero visible prefix or accounting change.
    let a = entry(&store, tx(9), Source::Local);
    let b = entry(&store, tx(10), Source::Local);
    insert(&store, Arc::clone(&a));
    insert(&store, Arc::clone(&b));
    let newest = replace(&store, Arc::clone(&b), Phase::Resolve);
    assert!(matches!(
        commit_pairs(&store, vec![(Some(Arc::clone(&a)), None), (Some(b), None)]),
        Err(Error::Stale)
    ));
    assert!(Arc::ptr_eq(&store.must_owner(&a.hash()), &a));
    assert!(Arc::ptr_eq(&store.must_owner(&newest.hash()), &newest));
    assert!(
        store.capture_all().owners.len() == 2 && !store.budget.faulted() && !store.is_faulted()
    );
}

#[test]
fn phase_edge_charges_match_owner_dependencies() {
    let store = store();
    let (input, dep, group) = (fake_out(1), fake_out(2), fake_out(3));
    let transaction = spend(
        7800,
        std::slice::from_ref(&input),
        &[dep.clone(), group.clone()],
    )
    .as_advanced_builder()
    .header_dep(Byte32::new([4; 32]))
    .build();
    let owner = entry(&store, transaction.clone(), Source::Local);
    let cell = |out_point| CellMeta {
        out_point,
        ..CellMeta::default()
    };
    let resolved = Arc::new(ResolvedTransaction {
        transaction,
        resolved_inputs: vec![cell(input.clone())],
        resolved_cell_deps: vec![cell(dep.clone()), cell(input.clone()), cell(dep.clone())],
        resolved_dep_groups: vec![cell(group)],
    });
    let missing = BTreeSet::from([dep]);
    let phases = [
        (Phase::Resolve, 4),
        (
            Phase::Verify(Arc::new(Resolved {
                transaction: Arc::clone(&resolved),
                fee: Capacity::shannons(1),
                view: store.snapshot().0,
                premises: Premises::default(),
                pool_cells: BTreeSet::new(),
                charge: crate::authority::budget::compute_resolved_amount(
                    &owner.transaction,
                    &resolved,
                )
                .unwrap(),
                _live_guard: None,
            })),
            4,
        ),
        (
            Phase::Accepted(Accepted {
                resolution: crate::authority::residency::AcceptedResolution::from_resolved(
                    &resolved,
                ),
                scripts: VerifiedScripts::Fixture(1),
                fee: Capacity::shannons(1),
                size: owner.transaction.data().serialized_size_in_block(),
                timestamp: 0,
                parents: BTreeSet::from([hash_key(&input.tx_hash())]),
                context_sensitive: false,
                forced_status: Some(Status::Pending),
            }),
            5,
        ),
        (Phase::Waiting(op_keys(missing.clone())), 4),
        (
            Phase::Replaced(RecoveryTriggers::RetryInputs(op_keys(missing))),
            4,
        ),
    ];
    for (phase, edges) in phases {
        assert_eq!(owner.with_phase(phase).charge().edges, edges);
    }
}

#[test]
fn job_selection_identity_promotion_and_drop_fault_contracts() {
    // 1. Stale job drop is clean; uncompleted current job drop faults the store.
    let store = store();
    insert(&store, entry(&store, tx(13), Source::Local));
    let job = store
        .pop(WorkStage::Resolve, WorkSelection::Any)
        .unwrap()
        .unwrap();
    chain::commit_clear(&store, ClearScope::All).unwrap();
    drop(job);
    assert!(!store.is_faulted());
    insert(&store, entry(&store, tx(14), Source::Local));
    drop(
        store
            .pop(WorkStage::Resolve, WorkSelection::Any)
            .unwrap()
            .unwrap(),
    );
    assert!(store.is_faulted());

    // 2. Promoted owner invalidates prior job and exposes successor once.
    let store = super::common::store();
    let owner = entry(&store, tx(15), remote(1, 1));
    insert(&store, Arc::clone(&owner));
    let selected = store
        .pop(WorkStage::Resolve, WorkSelection::Any)
        .unwrap()
        .unwrap();
    let promoted = owner.with_source(Source::Recovery);
    commit_pairs(&store, vec![(Some(owner), Some(Arc::clone(&promoted)))]).unwrap();
    assert!(!selected.current());
    let successor = store
        .pop(WorkStage::Resolve, WorkSelection::Any)
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(&successor.entry, &promoted));
    assert!(
        store
            .pop(WorkStage::Resolve, WorkSelection::Any)
            .unwrap()
            .is_none()
    );
    delete(&store, promoted).unwrap();
    drop((selected, successor));
    assert!(!store.is_faulted());

    // 3. Identical owner edits preserve single queued job and reject stale observation.
    let owner = entry(&store, tx(902), Source::Local);
    insert(&store, Arc::clone(&owner));
    commit_pairs(
        &store,
        vec![(Some(Arc::clone(&owner)), Some(Arc::clone(&owner)))],
    )
    .unwrap();
    let job = store
        .pop(WorkStage::Resolve, WorkSelection::Any)
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(&job.entry, &owner));
    assert!(
        store
            .pop(WorkStage::Resolve, WorkSelection::Any)
            .unwrap()
            .is_none()
    );
    commit_pairs(
        &store,
        vec![(Some(Arc::clone(&owner)), Some(Arc::clone(&owner)))],
    )
    .unwrap();
    assert!(
        store
            .pop(WorkStage::Resolve, WorkSelection::Any)
            .unwrap()
            .is_none()
    );
    delete(&store, owner).unwrap();
    drop(job);

    let stale = entry(&store, tx(903), Source::Local);
    insert(&store, Arc::clone(&stale));
    let next = replace(&store, Arc::clone(&stale), Phase::Resolve);
    assert!(matches!(
        commit_pairs(&store, vec![(Some(Arc::clone(&stale)), Some(stale))]),
        Err(Error::Stale)
    ));
    let selected = store
        .pop(WorkStage::Resolve, WorkSelection::Any)
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(&selected.entry, &next));
    delete(&store, next).unwrap();
    drop(selected);
    assert!(!store.is_faulted() && !store.budget.faulted());
}

#[test]
fn peer_quota_enforces_limit_and_failed_reservation_exposes_no_owner() {
    let configuration = config();
    let store = store_with_pipeline_limit(chain_snapshot(), &configuration, 1_000_000);
    let source = remote(199, 1);
    let make = |nonce| Arc::new(funded_tx(out(&tx(nonce).hash()), 20_000_000_000));
    let (mut last, mut full) = (None, false);
    for nonce in 7000..8000 {
        let transaction = make(nonce);
        match ingress::commit_ingress(&store, Arc::clone(&transaction), source) {
            Ok(_) => last = store.owner_of(&transaction.hash()),
            Err(Error::Full(FullReason::Other("peer pipeline"))) => {
                full = true;
                break;
            }
            Err(error) => panic!("unexpected quota error: {error:?}"),
        }
    }
    assert!(full, "fixture reaches the configured peer bound");
    delete(&store, last.unwrap()).unwrap();
    let (first, second) = (make(8000), make(8001));
    ingress::commit_ingress(&store, Arc::clone(&first), source).unwrap();
    assert!(matches!(
        ingress::commit_ingress(&store, Arc::clone(&second), source),
        Err(Error::Full(FullReason::Other("peer pipeline")))
    ));
    assert!(store.owner_of(&second.hash()).is_none());
    delete(&store, store.must_owner(&first.hash())).unwrap();
    ingress::commit_ingress(&store, Arc::clone(&second), source).unwrap();
    assert!(store.owner_of(&second.hash()).is_some() && !store.is_faulted());
}

#[test]
fn worker_and_maintenance_notification_contracts() {
    use std::{
        future::Future,
        task::{Context, Waker},
    };

    // 1. Notifications fire only for queued work, returned capacity, or maintenance-relevant edits.
    let store = store();
    let mut capacity = NotifiedProbe::new(&store.budget.active_changed);
    let mut work = NotifiedProbe::new(&store.work);
    let mut maintenance = NotifiedProbe::new(&store.changed);

    commit_pairs(&store, vec![]).unwrap();
    assert!(!capacity.is_ready() && !work.is_ready() && !maintenance.is_ready());

    insert(&store, entry(&store, tx(901), Source::Local));
    assert!(work.is_ready() && !capacity.is_ready() && !maintenance.is_ready());

    let verified = queued(&store, 904, remote(1, 1), 1);
    let unresolved = verified.with_phase(Phase::Resolve);
    insert(&store, Arc::clone(&unresolved));
    replace(&store, unresolved, verified.phase.clone());
    assert!(!maintenance.is_ready());

    let mut work = NotifiedProbe::new(&store.work);
    let mut job = store
        .pop(WorkStage::Resolve, WorkSelection::Any)
        .unwrap()
        .unwrap();
    assert!(!work.is_ready() && !capacity.is_ready() && !maintenance.is_ready());

    delete(&store, Arc::clone(&job.entry)).unwrap();
    assert!(!capacity.is_ready() && !work.is_ready() && maintenance.is_ready());
    job.mark_handled();
    drop(job);
    assert!(capacity.is_ready());

    let mut maintenance = NotifiedProbe::new(&store.changed);
    chain::commit_clear(&store, ClearScope::ResetTo(store.snapshot().1)).unwrap();
    assert!(work.is_ready() && maintenance.is_ready());

    // 2. Unpolled work notifications observe broadcasts emitted before first poll.
    let changes: [fn(&Store); 4] = [
        |s| insert(s, entry(s, tx(902), Source::Local)),
        |s| {
            chain::commit_clear(s, ClearScope::ResetTo(s.snapshot().1)).unwrap();
        },
        Store::stop,
        Store::fault,
    ];
    for change in changes {
        let store = super::common::store();
        let mut work = std::pin::pin!(store.work.notified());
        change(&store);
        assert!(
            work.as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_ready()
        );
    }
}

#[test]
fn preflight_edits_faults_on_before_mismatch_and_duplicate_hash() {
    use super::super::{notice::Class, state::OwnerEdit};

    let s = store();
    let existing = entry(&s, tx(9101), Source::Local);
    insert(&s, Arc::clone(&existing));
    let other = entry(&s, tx(9102), Source::Local);

    // 1. Inserting over an existing owner without matching `before` faults before mutation.
    let result = s.commit_with(|tx| {
        tx.commit_edits(
            vec![OwnerEdit::insert(Arc::clone(&existing))],
            Vec::new(),
            Vec::new(),
            Class::Trusted,
        )
    });
    assert!(matches!(
        result,
        Err(Error::Fault("edit before-owner mismatch"))
    ));
    assert!(s.is_faulted());

    // 2. Duplicate hash within one batch faults before mutation.
    let s = store();
    let result = s.commit_with(|tx| {
        tx.commit_edits(
            vec![
                OwnerEdit::insert(Arc::clone(&other)),
                OwnerEdit::insert(Arc::clone(&other)),
            ],
            Vec::new(),
            Vec::new(),
            Class::Trusted,
        )
    });
    assert!(matches!(result, Err(Error::Fault("duplicate edit hash"))));
    assert!(s.is_faulted() && s.owner_of(&other.hash()).is_none());
}

#[test]
fn store_fault_priority_and_commit_fault_under_lock() {
    use super::super::notice::{Class, Effect};
    use std::task::{Context, Waker};

    // 1. Fault always takes precedence over stop across both check_open_with
    //    and should_continue, including when allow_stopped = true.
    let s = store();
    s.stop();
    assert!(matches!(s.check_open(false), Err(Error::Closed)));
    assert!(s.check_open(true).is_ok());
    assert!(!s.should_continue("ctx").unwrap());
    s.fault();
    assert!(matches!(s.check_open(false), Err(Error::Fault(_))));
    assert!(matches!(s.check_open(true), Err(Error::Fault(_))));
    assert!(matches!(s.should_continue("ctx"), Err(Error::Fault("ctx"))));

    // 2. When a commit reserves an outbox batch and then faults inside the
    //    write lock, `faulted` is published before releasing `state.write()`,
    //    blocking readers from seeing partial state and waking outbox waiters.
    let s = store();
    let mut failed = std::pin::pin!(s.outbox.failed.notified());
    assert!(
        failed
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    let result: Result<((), _), Error> = s.commit_with(|tx| {
        tx.commit_effects(vec![Effect::reset()], Class::Critical)?;
        Err(Error::Fault("injected post-reserve fault"))
    });
    assert!(matches!(
        result,
        Err(Error::Fault("injected post-reserve fault"))
    ));
    assert!(s.is_faulted());
    assert!(matches!(s.open_state_read(), Err(Error::Fault(_))));
    assert!(
        failed
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_ready()
    );
}
