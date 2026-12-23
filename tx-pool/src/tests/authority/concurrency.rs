use super::*;

impl WakePageSnapshot {
    pub(in crate::authority) fn key(&self) -> OutPointKey {
        self.key
    }

    pub(in crate::authority) fn pass(&self) -> u64 {
        self.pass
    }

    pub(in crate::authority) fn hashes(&self) -> Vec<[u8; 32]> {
        self.entries
            .iter()
            .map(|entry| entry.hash_bytes())
            .collect()
    }
}

impl Store {
    pub(in crate::authority) fn new(
        snapshot: Arc<Snapshot>,
        config: &TxPoolConfig,
    ) -> Result<Arc<Self>, Error> {
        Self::with_runtime_workers(snapshot, config, None)
    }

    pub(in crate::authority) fn reorg_pending(&self) -> bool {
        self.reorg.pending.load(Ordering::SeqCst) > 0
    }

    pub(in crate::authority) fn reorg_parked(&self) -> usize {
        self.reorg.parked.load(Ordering::SeqCst)
    }

    pub(in crate::authority) fn state_write(
        &self,
    ) -> ckb_util::parking_lot::RwLockWriteGuard<'_, AuthorityState> {
        self.state.write()
    }

    pub(in crate::authority) fn record_budget_cooldown(
        &self,
        tx_hash: [u8; 32],
        witness_hash: [u8; 32],
    ) {
        if let Some(deadline) = Instant::now().checked_add(BUDGET_COOLDOWN_TTL) {
            self.budget_cooldown
                .record((tx_hash, witness_hash), deadline);
        }
    }

    pub(in crate::authority) fn is_budget_cooled_down(
        &self,
        tx_hash: [u8; 32],
        witness_hash: [u8; 32],
        now: Instant,
    ) -> bool {
        self.budget_cooldown
            .is_active(&(tx_hash, witness_hash), now)
    }

    pub(in crate::authority) fn point(&self, hash: &Byte32) -> (Arc<Snapshot>, Option<Arc<Entry>>) {
        let state = self.state.read();
        (
            Arc::clone(&state.snapshot),
            state.owners.get(&hash_key(hash)).cloned(),
        )
    }

    pub(in crate::authority) fn owner_usage(&self) -> super::super::budget::OwnerUsage {
        self.state.read().usage.to_owner_usage()
    }

    pub(in crate::authority) fn accepted_usage(&self) -> super::super::budget::Amount {
        self.state.read().usage.accepted
    }

    pub(in crate::authority) fn peer_banned(&self, peer: PeerIndex) -> bool {
        self.state.read().is_peer_banned(peer, Instant::now())
    }

    pub(in crate::authority) fn spender(
        &self,
        point: &OutPoint,
        premises: &mut Premises,
    ) -> Result<Option<Byte32>, Error> {
        let key = OutPointKey::from_out_point(point);
        let spender = self.state.read().spenders.get(&key).copied();
        premises.observe_spender_key(key, spender)?;
        Ok(spender.map(Byte32::new))
    }
}

use crate::{
    authority::{
        chain::{self, ClearScope},
        ingress,
        model::{Phase, Premises, RemoteOrigin, Source, Status, hash_key},
        notice::{Class, Effect},
        pool::Pool,
        ranks::RankedPriorities,
        state::OwnerEdit,
        tests::common::*,
        waiting,
    },
    callback::Callbacks,
};
use ckb_async_runtime::Handle;
use ckb_fee_estimator::FeeEstimator;
use ckb_types::{
    core::{TransactionBuilder, TransactionView},
    packed::{CellDep, CellOutput, ProposalShortId},
    prelude::*,
};
use ckb_verification::cache::init_cache;
use std::{collections::BTreeSet, time::Duration};
use tokio::sync::{RwLock as AsyncRwLock, mpsc};

fn start_wake(store: &Store, key: OutPointKey) {
    store
        .commit_with(|tx| {
            tx.state_mut().start_wake(&key)?;
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_missing_child_in_a_coherent_descendant_capture_is_a_fault() {
    let s = store();
    let parent = s.accept_pending(output_tx(9812));
    let child = s.accept_pending(spend_in(9813, &[&parent]));
    assert_eq!(
        s.state_read()
            .descendants_unbounded(&hash_key(&parent), None)
            .unwrap()
            .len(),
        2
    );
    s.state_write().owners.remove(&hash_key(&child));
    assert!(matches!(
        s.state_read()
            .descendants_unbounded(&hash_key(&parent), None),
        Err(Error::Fault("accepted descendant projection"))
    ));
}

#[test]
fn batch_and_proposal_lookups_preserve_key_order_duplicates_and_boundaries() {
    // 1. Batch lookups preserve key order and duplicates.
    let s = store();
    let mut hashes: Vec<_> = (0_u32..256)
        .rev()
        .map(|n| {
            let mut b = [0; 32];
            b[..4].copy_from_slice(&n.to_be_bytes());
            Byte32::new(b)
        })
        .collect();
    let present: BTreeSet<_> = hashes.iter().step_by(2).cloned().collect();
    commit_pairs(
        &s,
        present
            .iter()
            .map(|h| {
                (
                    None,
                    Some(entry(&s, tx(7749).fake_hash(h.clone()), Source::Recovery)),
                )
            })
            .collect(),
    )
    .unwrap();
    hashes.extend(hashes.iter().take(4).cloned().collect::<Vec<_>>());
    let expected: Vec<_> = hashes
        .iter()
        .filter(|h| present.contains(*h))
        .cloned()
        .collect();
    assert_eq!(
        hashes
            .iter()
            .filter_map(|h| s.owner_of(h))
            .map(|o| o.hash())
            .collect::<Vec<_>>(),
        expected
    );
    let ids: Vec<_> = hashes.iter().map(ProposalShortId::from_tx_hash).collect();
    let lookup = s.compact_lookup(&ids);
    assert!(
        lookup.committed.is_empty()
            && lookup
                .live
                .iter()
                .map(|(_, o)| o.hash())
                .collect::<Vec<_>>()
                == expected
    );
    assert_eq!(
        s.filter_fresh_proposals(ids),
        hashes
            .iter()
            .filter(|h| !present.contains(*h))
            .map(ProposalShortId::from_tx_hash)
            .collect::<Vec<_>>()
    );

    // 2. Proposal lookups at 0x00 / 0xff suffix boundaries and between neighbors.
    for suffix in [0, u8::MAX] {
        let s = store();
        let mut low = [suffix; 32];
        low[..ProposalShortId::TOTAL_SIZE].fill(0);
        let (mut mid, mut high) = ([suffix; 32], [suffix; 32]);
        mid[..4].copy_from_slice(&1_u32.to_be_bytes());
        high[..4].copy_from_slice(&2_u32.to_be_bytes());
        let missing = ProposalShortId::from_tx_hash(&Byte32::new(mid));
        let owners: Vec<_> = [
            Byte32::new(low),
            Byte32::new(high),
            Byte32::new([u8::MAX; 32]),
        ]
        .into_iter()
        .map(|h| {
            let o = entry(&s, tx(7748).fake_hash(h), Source::Recovery);
            insert(&s, Arc::clone(&o));
            o
        })
        .collect();
        let ids = vec![
            missing.clone(),
            owners[1].proposal(),
            owners[2].proposal(),
            owners[0].proposal(),
            missing.clone(),
            owners[2].proposal(),
        ];
        let lookup = s.compact_lookup(&ids);
        assert!(
            lookup.committed.is_empty()
                && lookup
                    .live
                    .iter()
                    .map(|(_, o)| o.hash())
                    .collect::<Vec<_>>()
                    == [1, 2, 0, 2].map(|i| owners[i].hash())
        );
        assert_eq!(
            s.filter_fresh_proposals(ids),
            vec![missing.clone(), missing]
        );
        for o in owners {
            let id = o.proposal();
            delete(&s, o).unwrap();
            assert!(
                s.compact_lookup(std::slice::from_ref(&id)).live.is_empty()
                    && s.filter_fresh_proposals(vec![id.clone()]) == vec![id]
            );
        }
    }
}

#[test]
fn coupled_spender_transfer_preserves_indexes_in_both_hash_orders() {
    let setup = |old_id: u8, new_id: u8| {
        let s = store();
        let pt = out(&tx(7710).hash());
        let t = spend(7711, std::slice::from_ref(&pt), &[pt.clone(), pt.clone()])
            .fake_hash(Byte32::new([old_id; 32]));
        let old_h = s.accept_pending(t);
        let old = s.must_owner(&old_h);
        let new = entry(
            &s,
            old.transaction
                .as_ref()
                .clone()
                .fake_hash(Byte32::new([new_id; 32])),
            Source::Local,
        )
        .with_phase(Phase::Accepted(old.accepted().unwrap().clone()));
        let queued = entry(&s, tx(7712), ingress::remote_source(94.into(), 1).unwrap());
        (s, pt, old_h, old, new, queued)
    };
    for (old_id, new_id) in [(1, 2), (2, 1)] {
        let (s, pt, old_h, _, new, queued) = setup(old_id, new_id);
        let budget = s.accepted_usage();
        assert!(matches!(
            commit_pairs(
                &s,
                vec![
                    (None, Some(Arc::clone(&queued))),
                    (None, Some(Arc::clone(&new)))
                ]
            ),
            Err(Error::Fault("multiple accepted spenders"))
        ));
        assert!(
            s.is_faulted()
                && s.accepted_usage() == budget
                && s.owner_of(&queued.hash()).is_none()
                && s.owner_of(&new.hash()).is_none()
        );
        assert!(
            !s.state_read().peer_members.contains_key(&94.into())
                && s.spender(&pt, &mut Premises::default()).unwrap() == Some(old_h)
        );

        let (s, pt, old_h, old, new, queued) = setup(old_id, new_id);
        let pt_key = OutPointKey::from_out_point(&pt);
        commit_pairs(
            &s,
            vec![
                (Some(old), None),
                (None, Some(Arc::clone(&new))),
                (None, Some(Arc::clone(&queued))),
            ],
        )
        .unwrap();
        assert!(
            s.owner_of(&old_h).is_none()
                && Arc::ptr_eq(&s.must_owner(&new.hash()), &new)
                && s.spender(&pt, &mut Premises::default()).unwrap() == Some(new.hash())
        );
        {
            let st = s.state_read();
            assert_eq!(
                st.cell_deps
                    .get(&pt_key)
                    .unwrap()
                    .iter()
                    .copied()
                    .collect::<Vec<_>>(),
                vec![new.hash_bytes()]
            );
            assert_eq!(
                st.peer_members
                    .get(&94.into())
                    .unwrap()
                    .iter()
                    .copied()
                    .collect::<Vec<_>>(),
                vec![queued.hash_bytes()]
            );
        }
        commit_pairs(&s, vec![(Some(new), None), (Some(queued), None)]).unwrap();
        let st = s.state_read();
        assert!(
            !st.spenders.contains_key(&pt_key)
                && !st.cell_deps.contains_key(&pt_key)
                && !st.peer_members.contains_key(&94.into())
                && !s.is_faulted()
        );
    }
}

#[test]
fn spender_relation_dirty_keys_and_wake_pass_lifecycle_retire_cleanly() {
    // 1. Spender-only relation survives reader & wake retirement; clear releases dirty keys.
    let s = store();
    let pt = out(&tx(7713).hash());
    let key = OutPointKey::from_out_point(&pt);
    let spender = s.accept_pending(
        spend(7714, std::slice::from_ref(&pt), &[]).fake_hash(Byte32::new([2; 32])),
    );
    assert!(!s.state_read().cell_deps.contains_key(&key));
    let readers = [1, 3].map(|id| {
        s.accept_pending(
            spend(7715, &[], std::slice::from_ref(&pt)).fake_hash(Byte32::new([id; 32])),
        )
    });
    let mut dep_r: Vec<_> = s
        .state_read()
        .cell_deps
        .get(&key)
        .unwrap()
        .iter()
        .map(|h| Byte32::new(*h))
        .collect();
    dep_r.sort();
    assert_eq!(dep_r, readers.to_vec());
    commit_pairs(&s, readers.iter().map(|r| (s.owner_of(r), None)).collect()).unwrap();
    assert!(!s.state_read().cell_deps.contains_key(&key));

    let waiter =
        entry(&s, tx(7716), Source::Local).with_phase(Phase::Waiting(op_keys([pt.clone()])));
    insert(&s, Arc::clone(&waiter));
    start_wake(&s, key);
    delete(&s, waiter).unwrap();
    assert!(
        s.wake_page(&mut None).is_none()
            && s.state_read().dirty_wakes.is_empty()
            && !s.state_read().waiters.contains_key(&key)
    );
    assert_eq!(
        s.spender(&pt, &mut Premises::default()).unwrap(),
        Some(spender.clone())
    );
    delete(&s, s.must_owner(&spender)).unwrap();
    assert!(!s.state_read().spenders.contains_key(&key));

    insert(
        &s,
        entry(&s, tx(30_303), remote(1, 1)).with_phase(Phase::Waiting(op_keys([pt.clone()]))),
    );
    start_wake(&s, key);
    chain::commit_clear(&s, ClearScope::All).unwrap();
    assert!(s.state_read().dirty_wakes.is_empty() && s.state_read().waiters.is_empty());
    insert(
        &s,
        entry(&s, tx(30_304), remote(1, 1)).with_phase(Phase::Waiting(op_keys([pt]))),
    );
    start_wake(&s, key);
    assert!(s.state_read().dirty_wakes.len() == 1 && s.wake_page(&mut None).unwrap().key() == key);

    // 2. Dirty keys retire with last owner without maintenance.
    let s = store();
    for nonce in 30_000..30_064 {
        let parent = output_tx(nonce);
        let k = out(&parent.hash());
        let w = entry(&s, tx(nonce + 100), Source::Recovery)
            .with_phase(Phase::Waiting(op_keys([k.clone()])));
        insert(&s, Arc::clone(&w));
        let prod = s.accept_pending(parent);
        assert_eq!(s.state_read().dirty_wakes.len(), 1);
        delete(&s, w).unwrap();
        assert!(
            s.state_read().dirty_wakes.is_empty()
                && !s
                    .state_read()
                    .waiters
                    .contains_key(&OutPointKey::from_out_point(&k))
        );
        delete(&s, s.must_owner(&prod)).unwrap();
        assert!(s.capture_all().owners.is_empty());
    }
    assert!(s.state_read().waiters.is_empty());

    // 3. Wake completion retires row; old pass cannot erase reinserted work; repeated start_wake advances pass.
    let s = store();
    let parent = output_tx(30_200);
    let k = out(&parent.hash());
    let w = entry(&s, tx(30_201), remote(1, 1)).with_phase(Phase::Waiting(op_keys([k.clone()])));
    insert(&s, Arc::clone(&w));
    let prod = s.accept_pending(parent.clone());
    let old_page = s.wake_page(&mut None).unwrap();
    assert!(waiting::commit_wake(&s, &mut None).unwrap());
    assert!(
        s.state_read().dirty_wakes.is_empty()
            && !s
                .state_read()
                .waiters
                .contains_key(&OutPointKey::from_out_point(&k))
    );
    assert!(matches!(s.must_owner(&w.hash()).phase, Phase::Resolve));
    delete(&s, s.must_owner(&prod)).unwrap();
    replace(
        &s,
        s.must_owner(&w.hash()),
        Phase::Waiting(op_keys([k.clone()])),
    );
    s.accept_pending(parent);
    s.commit_with(|tx| {
        tx.advance_wake(
            &old_page.key(),
            old_page.pass(),
            old_page.hashes().last().copied(),
        );
        Ok(())
    })
    .unwrap();
    assert!(
        s.state_read().dirty_wakes.len() == 1
            && waiting::commit_wake(&s, &mut None).unwrap()
            && s.state_read().dirty_wakes.is_empty()
    );

    let key_op = OutPointKey::from_out_point(&k);
    insert(
        &s,
        entry(&s, tx(30_401), remote(1, 1)).with_phase(Phase::Waiting(op_keys([k]))),
    );
    start_wake(&s, key_op);
    let first = s.wake_page(&mut None).unwrap();
    for _ in 0..64 {
        start_wake(&s, key_op);
    }
    assert!(
        s.state_read().dirty_wakes.len() == 1
            && s.wake_page(&mut None).unwrap().pass() > first.pass()
    );
    s.commit_with(|tx| {
        tx.advance_wake(&first.key(), first.pass(), first.hashes().last().copied());
        Ok(())
    })
    .unwrap();
    assert!(s.state_read().dirty_wakes.len() == 1 && !s.is_faulted());
}

fn code(nonce: u32) -> TransactionView {
    TransactionBuilder::default()
        .version(nonce)
        .output(CellOutput::default())
        .output_data(ckb_test_chain_utils::always_success_cell().1.pack())
        .build()
}

fn candidate(store: &Store, nonce: u32, code: &TransactionView) -> TransactionView {
    let parent = funded_parent(nonce, 20_000_000_000);
    accept_live(store, parent.clone(), 1, 1, Status::Pending);
    funded_tx(out(&parent.hash()), 19_999_999_000)
        .as_advanced_builder()
        .set_cell_deps(vec![
            CellDep::new_builder().out_point(out(&code.hash())).build(),
        ])
        .build()
}

async fn concurrent_remote_pipeline(shared_code: bool) {
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let cache = Arc::new(AsyncRwLock::new(init_cache()));
    let (pool, sink, _) = Pool::new(
        config(),
        chain_snapshot(),
        &handle,
        Arc::clone(&cache),
        None,
        None,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let store = Arc::clone(&pool.store);
    let a_code = code(6100);
    let b_code = if shared_code {
        a_code.clone()
    } else {
        code(6101)
    };
    accept_live(&store, a_code.clone(), 1, 1, Status::Pending);
    if !shared_code {
        accept_live(&store, b_code.clone(), 1, 1, Status::Pending);
    }
    let (a, b) = (
        candidate(&store, 6200, &a_code),
        candidate(&store, 6300, &b_code),
    );
    let (pair, hashes) = ([a.clone(), b.clone()], [a.hash(), b.hash()]);
    let mut cycles = Vec::new();
    for t in &pair {
        cycles.push(
            pool.test_accept(bounded(t.clone()))
                .await
                .unwrap()
                .unwrap()
                .cycles,
        );
    }
    *cache.write().await = init_cache();
    let rendezvous = ObserverRendezvous::install(&store.verify_observer, hashes.clone());
    let (pub_tx, mut pubs) = mpsc::unbounded_channel();
    let target = hashes.clone();
    let mut callbacks = Callbacks::new();
    callbacks.register_pending(Box::new(move |e| {
        if target.contains(&e.transaction.hash()) {
            pub_tx.send(e.transaction.hash()).unwrap();
        }
    }));
    let (tasks, publisher, _chain) = start_bg(&pool, &handle, sink, callbacks);
    for (i, t) in pair.into_iter().enumerate() {
        pool.submit_remote(bounded(t), cycles[i], (i + 70).into())
            .await
            .unwrap();
    }
    let overlapping: BTreeSet<_> = blocking(move || {
        let seen = rendezvous.wait_count(2);
        rendezvous.release();
        seen
    })
    .await
    .into_iter()
    .collect();
    assert_eq!(overlapping, hashes.clone().into());
    *store.verify_observer.lock() = None;
    let mut completed = BTreeSet::new();
    within(async {
        while completed.len() != 2 {
            completed.insert(pubs.recv().await.unwrap());
        }
    })
    .await;
    assert_eq!(completed, hashes.into());
    shutdown_pool(&pool, tasks, publisher).await;
    assert!(!store.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn independent_remote_jobs_verify_and_publish_concurrently() {
    concurrent_remote_pipeline(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn remote_jobs_sharing_read_only_cell_dep_verify_and_publish_concurrently() {
    concurrent_remote_pipeline(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn local_submissions_sharing_read_only_cell_dep_verify_concurrently() {
    let (pool, sink, _, handle) = pool_fixture();
    let store = Arc::clone(&pool.store);
    let shared_code = code(6150);
    accept_live(&store, shared_code.clone(), 1, 1, Status::Pending);
    let (a, b) = (
        candidate(&store, 6250, &shared_code),
        candidate(&store, 6350, &shared_code),
    );
    let hashes = [a.hash(), b.hash()];
    let rendezvous = ObserverRendezvous::install(&store.verify_observer, hashes.clone());
    let (tasks, publisher, _chain) = start_bg(&pool, &handle, sink, Callbacks::new());
    let ta = tokio::spawn({
        let p = Arc::clone(&pool);
        async move { p.submit_local(bounded(a)).await }
    });
    let tb = tokio::spawn({
        let p = Arc::clone(&pool);
        async move { p.submit_local(bounded(b)).await }
    });
    let overlapping: BTreeSet<_> = blocking(move || {
        let seen = rendezvous.wait_count(2);
        rendezvous.release();
        seen
    })
    .await
    .into_iter()
    .collect();
    assert_eq!(overlapping, hashes.into());
    *store.verify_observer.lock() = None;
    within(ta).await.unwrap().unwrap().unwrap();
    within(tb).await.unwrap().unwrap().unwrap();
    shutdown_pool(&pool, tasks, publisher).await;
    assert!(!store.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn test_accept_tx_uses_read_lock_and_runs_concurrently_without_blocking_readers() {
    let (pool, _, _, _) = pool_fixture();
    let store = Arc::clone(&pool.store);
    let shared_code = code(6450);
    accept_live(&store, shared_code.clone(), 1, 1, Status::Pending);
    let (a, b) = (
        candidate(&store, 6550, &shared_code),
        candidate(&store, 6650, &shared_code),
    );
    let hashes = [a.hash(), b.hash()];

    let ((entered_tx, entered_rx), (rel_tx, rel_rx)) =
        (std::sync::mpsc::channel(), std::sync::mpsc::channel());
    let reader = std::thread::spawn({
        let s = Arc::clone(&store);
        move || {
            let _g = s.state_read();
            entered_tx.send(()).unwrap();
            rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(pool.preview_ok(a.clone()).await.cycles > 0);
    rel_tx.send(()).unwrap();
    reader.join().unwrap();

    let rendezvous = ObserverRendezvous::install(&store.preview_observer, hashes.clone());
    let ta = tokio::spawn({
        let p = Arc::clone(&pool);
        async move { p.test_accept(bounded(a)).await }
    });
    let tb = tokio::spawn({
        let p = Arc::clone(&pool);
        async move { p.test_accept(bounded(b)).await }
    });
    let (overlapping, rendezvous) = blocking(move || {
        (
            rendezvous
                .wait_count(2)
                .into_iter()
                .collect::<BTreeSet<_>>(),
            rendezvous,
        )
    })
    .await;
    assert_eq!(overlapping, hashes.into());
    drop(store.state_read());
    rendezvous.release();
    *store.preview_observer.lock() = None;
    within(ta).await.unwrap().unwrap().unwrap();
    within(tb).await.unwrap().unwrap().unwrap();
    assert!(!store.is_faulted());
}

#[test]
fn ban_deadlines_never_shorten_and_saturation_discards_only_the_oldest_marker() {
    let s = store();
    let now = Instant::now();
    let ban = |peer: usize, secs: u64| {
        s.commit_with(|tx| {
            tx.apply_ban(peer.into(), now + Duration::from_secs(secs));
            Ok(())
        })
        .unwrap()
    };
    ban(1, 10_000);
    ban(1, 1);
    assert_eq!(
        s.state_read().bans.get(&1.into()),
        Some(&(now + Duration::from_secs(10_000)))
    );
    for i in 2..=crate::constants::PEER_BAN_FENCE_CAPACITY + 1 {
        ban(i, i as u64);
    }
    assert!(
        s.state_read().bans.len() == crate::constants::PEER_BAN_FENCE_CAPACITY
            && s.peer_banned(1.into())
            && !s.peer_banned(2.into())
            && s.peer_banned(3.into())
    );
    let delayed = funded_tx(out(&tx(6999).hash()), 20_000_000_000);
    ingress::commit_ingress(
        &s,
        Arc::new(delayed.clone()),
        ingress::remote_source(2.into(), 1).unwrap(),
    )
    .unwrap();
    assert!(s.owner_of(&delayed.hash()).is_some());
}

#[test]
fn remaining_counter_exhaustion_and_concurrent_arrival_preserve_invariants() {
    for counter in [
        "view counter",
        "accepted revision",
        "accepted removal revision",
        "wake pass",
    ] {
        let s = store();
        let hash = accept(&s, output_tx(6400), 1000, 7, Status::Pending);
        let owner = s.must_owner(&hash);
        let key = out(&tx(6401).hash());
        insert(
            &s,
            entry(&s, tx(6402), Source::Recovery)
                .with_phase(Phase::Waiting(op_keys([key.clone()]))),
        );
        let key_op = OutPointKey::from_out_point(&key);
        {
            let mut st = s.state_write();
            match counter {
                "view counter" => st.view = u64::MAX,
                "accepted revision" => st.accepted_revision = u64::MAX,
                "accepted removal revision" => st.accepted_detach_revision = u64::MAX,
                _ => st.waiters.get_mut(&key_op).unwrap().next_pass = u64::MAX,
            }
        }
        let mut probes = [
            NotifiedProbe::new(&s.work),
            NotifiedProbe::new(&s.changed),
            NotifiedProbe::new(&s.template_changed),
            NotifiedProbe::new(&s.outbox.failed),
        ];
        assert!(probes.iter_mut().all(|p| !p.is_ready()));
        let (before, charge) = (s.capture_all(), s.accepted_usage());
        let res = if counter == "view counter" {
            chain::commit_clear(&s, ClearScope::ResetTo(Arc::clone(&before.snapshot)))
        } else {
            s.commit_with(|tx| {
                let edits = vec![OwnerEdit::replace(
                    Arc::clone(&owner),
                    owner.with_phase(Phase::Resolve),
                )?];
                let eff = Effect::removed_preaccepted(
                    &owner.with_phase(Phase::Resolve),
                    crate::error::Reject::Malformed("counter fixture".into(), String::new()),
                )?;
                tx.commit(
                    edits,
                    vec![key_op],
                    super::CommitNotice::Effects(vec![eff], Class::Trusted),
                )
            })
            .map(|(_, b)| b)
        };
        assert!(matches!(res, Err(Error::Fault(r)) if r == counter) && s.is_faulted());
        assert!(probes.iter_mut().all(|p| p.is_ready()));
        assert!(
            s.snapshot().0 == before.view
                && Arc::ptr_eq(&s.must_owner(&hash), &owner)
                && s.accepted_usage() == charge
        );
        assert!(
            s.outbox.pending_reject(&hash).is_none()
                && s.capture_all().owners.len() == before.owners.len()
        );
    }

    let s = store();
    s.arrival.store(u64::MAX - 1, Ordering::SeqCst);
    assert_eq!(s.next_arrival().unwrap(), u64::MAX - 1);
    assert!(matches!(
        s.next_arrival(),
        Err(Error::Fault("arrival counter"))
    ));
    assert!(
        s.arrival.load(Ordering::SeqCst) == u64::MAX
            && s.is_faulted()
            && s.capture_all().owners.is_empty()
    );

    let s = store();
    let mut vals: Vec<_> = std::thread::scope(|sc| {
        (0..8)
            .map(|_| {
                sc.spawn(|| {
                    (0..256)
                        .map(|_| s.next_arrival().unwrap())
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect()
    });
    vals.sort_unstable();
    assert!(vals == (0..2048).collect::<Vec<_>>() && s.next_arrival().unwrap() == 2048);
}

#[test]
fn full_query_waits_for_an_atomic_commit_and_conflicting_inputs_admit_one_winner() {
    type ReadUsage = fn(&Store) -> (usize, usize, u64);
    fn captured_usage(c: Captured) -> (usize, usize, u64) {
        let tot = c
            .owners
            .iter()
            .filter(|e| e.accepted().is_some())
            .fold(crate::authority::budget::Amount::default(), |t, e| {
                t.checked_add(e.charge()).unwrap()
            });
        (tot.items, tot.serialized, tot.cycles)
    }
    let readers: [ReadUsage; 3] = [
        |s| {
            let sm = crate::authority::query::summary(s, &config()).unwrap();
            (sm.pending_size, sm.total_tx_size, sm.total_tx_cycles)
        },
        |s| captured_usage(s.capture_accepted()),
        |s| captured_usage(s.capture_all()),
    ];
    for read in readers {
        let s = store();
        let (a, b) = (
            accept(&s, tx(6406), 1000, 7, Status::Pending),
            accept(&s, tx(6407), 2000, 11, Status::Pending),
        );
        let edits: Vec<_> = [&a, &b]
            .into_iter()
            .map(|h| {
                let before = s.must_owner(h);
                OwnerEdit::replace(Arc::clone(&before), before.with_phase(Phase::Resolve)).unwrap()
            })
            .collect();
        let ((entered, ready), (release, wait)) =
            (std::sync::mpsc::channel(), std::sync::mpsc::channel());
        let wait = Mutex::new(wait);
        std::thread::scope(|sc| {
            let writer = sc.spawn(|| {
                s.commit_with(|tx| {
                    entered.send(()).unwrap();
                    wait.lock().recv_timeout(Duration::from_secs(5)).unwrap();
                    tx.commit(edits, Vec::new(), super::CommitNotice::None)
                })
            });
            ready.recv_timeout(Duration::from_secs(5)).unwrap();
            let ((started, beginning), (res_tx, res_rx)) =
                (std::sync::mpsc::channel(), std::sync::mpsc::channel());
            let s_ref = &s;
            let reader = sc.spawn(move || {
                started.send(()).unwrap();
                res_tx.send(read(s_ref)).unwrap();
            });
            beginning.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(res_rx.try_recv().is_err());
            release.send(()).unwrap();
            writer.join().unwrap().unwrap();
            assert_eq!(
                res_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
                (0, 0, 0)
            );
            reader.join().unwrap();
        });
        assert!(
            [a, b]
                .iter()
                .all(|h| matches!(s.must_owner(h).phase, Phase::Resolve))
        );
    }

    let s = store();
    let input = out(&tx(6700).hash());
    let (a, b) = (
        entry(
            &s,
            spend(6701, std::slice::from_ref(&input), &[]),
            Source::Local,
        ),
        entry(&s, spend(6702, &[input], &[]), Source::Local),
    );
    let (va, vb, cfg) = (
        verification_fixture(&s, &a, 1000, 1, Status::Pending),
        verification_fixture(&s, &b, 1000, 1, Status::Pending),
        config(),
    );
    assert!(
        commit_verified(&s, &a, None, &va, &cfg, Admission::Commit)
            .unwrap()
            .1
            .is_none()
    );
    assert!(matches!(
        commit_verified(&s, &b, None, &vb, &cfg, Admission::Commit),
        Err(Error::Stale)
    ));
    assert!(s.is_accepted(&a.hash()) && s.owner_of(&b.hash()).is_none() && !s.is_faulted());
}

#[test]
fn expiry_tracks_phase_source_metadata_and_bounded_captures() {
    // 1. Preaccepted phase/source updates keep proposal & exact expiry.
    for accept_final in [false, true] {
        let s = store();
        let (due, later) = (
            Instant::now() + Duration::from_secs(60),
            Instant::now() + Duration::from_secs(120),
        );
        let rem = |d| Source::Remote {
            origin: RemoteOrigin {
                peer: 96.into(),
                deadline: d,
            },
            cycles: Some(1),
        };
        let owner = entry(&s, tx(7720), rem(due));
        let proposal = owner.proposal();
        insert(&s, Arc::clone(&owner));
        let ver = replace(
            &s,
            owner,
            Phase::Verify(Arc::clone(
                verification_fixture(&s, &entry(&s, tx(7720), rem(due)), 1, 1, Status::Pending)
                    .resolved(),
            )),
        );
        let lookup = |exp: &Arc<Entry>| {
            let r = s.compact_lookup(std::slice::from_ref(&proposal));
            assert!(r.committed.is_empty() && r.live.len() == 1 && Arc::ptr_eq(&r.live[0].1, exp));
        };
        lookup(&ver);
        assert!(
            s.expired(
                due - Duration::from_nanos(1),
                0,
                10,
                &mut ExpiryCursors::default()
            )
            .is_empty()
        );
        assert!(Arc::ptr_eq(
            &s.expired(due, 0, 10, &mut ExpiryCursors::default())[0],
            &ver
        ));
        let ext = ver.with_source(rem(later));
        commit_pairs(&s, vec![(Some(Arc::clone(&ver)), Some(Arc::clone(&ext)))]).unwrap();
        lookup(&ext);
        assert!(
            s.expired(due, 0, 10, &mut ExpiryCursors::default())
                .is_empty()
                && Arc::ptr_eq(
                    &s.expired(later, 0, 10, &mut ExpiryCursors::default())[0],
                    &ext
                )
        );
        assert!(matches!(
            commit_pairs(&s, vec![(Some(ver), None)]),
            Err(Error::Stale)
        ));
        let fin = if accept_final {
            assert!(
                commit_admission(&s, &ext, 1, 1, Status::Pending, &config())
                    .unwrap()
                    .1
                    .is_none()
            );
            s.must_owner(&ext.hash())
        } else {
            let loc = ext.with_source(Source::Local);
            commit_pairs(&s, vec![(Some(ext), Some(Arc::clone(&loc)))]).unwrap();
            loc
        };
        lookup(&fin);
        assert!(
            s.expired(later, 0, 10, &mut ExpiryCursors::default())
                .is_empty()
        );
        chain::commit_clear(&s, ClearScope::All).unwrap();
        assert!(
            s.compact_lookup(&[proposal]).live.is_empty()
                && s.expired(later, 0, 10, &mut ExpiryCursors::default())
                    .is_empty()
                && !s.is_faulted()
        );
    }

    // 2. Accepted expiry tracks metadata & phase transitions.
    let s = store();
    let parent = s.accept_pending(output_tx(6890));
    let hash = s.accept_pending(spend_in(6891, &[&parent]));
    let check_exp = |before, exp: Option<&Arc<Entry>>| {
        let found: Vec<_> = s
            .expired(Instant::now(), before, 10, &mut ExpiryCursors::default())
            .into_iter()
            .filter(|e| e.hash() == hash)
            .collect();
        match exp {
            Some(e) => assert!(found.len() == 1 && Arc::ptr_eq(&found[0], e)),
            None => assert!(found.is_empty()),
        }
    };
    let owner = s.must_owner(&hash);
    check_exp(0, None);
    check_exp(1, Some(&owner));
    let mut acc = owner.accepted().unwrap().clone();
    acc.parents.clear();
    let prev = Arc::clone(&owner);
    commit_edits(
        &s,
        vec![
            OwnerEdit::remove(s.must_owner(&parent)),
            OwnerEdit::update_accepted_parents(owner, BTreeSet::new()).unwrap(),
        ],
        Vec::new(),
    )
    .unwrap();
    let owner = s.must_owner(&hash);
    assert!(!Arc::ptr_eq(&owner, &prev));
    check_exp(1, Some(&owner));
    let view = s.snapshot().0;
    let mut premises = Premises::default();
    assert!(Arc::ptr_eq(
        &s.get(&hash, &mut premises).unwrap().unwrap(),
        &owner
    ));
    acc.forced_status = Some(Status::Gap);
    let owner = replace(&s, owner, Phase::Accepted(acc.clone()));
    check_exp(1, Some(&owner));
    assert!(matches!(
        s.check_premises(view, &premises),
        Err(Error::Stale)
    ));
    acc.timestamp = 10;
    let owner = replace(&s, owner, Phase::Accepted(acc.clone()));
    check_exp(10, None);
    check_exp(11, Some(&owner));
    let owner = replace(&s, owner, Phase::Resolve);
    check_exp(u64::MAX, None);
    let owner = replace(&s, owner, Phase::Accepted(acc));
    check_exp(10, None);
    check_exp(11, Some(&owner));
    delete(&s, Arc::clone(&owner)).unwrap();
    check_exp(u64::MAX, None);
    let mut acc = owner.accepted().unwrap().clone();
    acc.timestamp = 20;
    let succ = owner.with_phase(Phase::Accepted(acc));
    insert(&s, Arc::clone(&succ));
    check_exp(20, None);
    check_exp(21, Some(&succ));

    // 3. Bounded read-only expiry capture & metrics.
    let s = store();
    let now = Instant::now();
    let mut due = BTreeSet::new();
    for n in 0..70 {
        let src = Source::Remote {
            origin: RemoteOrigin {
                peer: (n as usize).into(),
                deadline: now - Duration::from_secs(1),
            },
            cycles: Some(1),
        };
        let o = entry(&s, tx(6800 + n), src);
        due.insert(o.hash());
        insert(&s, o);
    }
    let future = entry(
        &s,
        tx(6900),
        Source::Remote {
            origin: RemoteOrigin {
                peer: 71.into(),
                deadline: now + Duration::from_secs(60),
            },
            cycles: Some(1),
        },
    );
    insert(&s, Arc::clone(&future));
    s.accept_pending(output_tx(6901));
    let (before, charge) = (s.capture_all().owners, s.accepted_usage());
    assert!(
        s.expired(now, 0, 0, &mut ExpiryCursors::default())
            .is_empty()
    );
    let first = s.expired(now, 0, 32, &mut ExpiryCursors::default());
    assert!(first.len() == 32 && first.iter().all(|e| due.contains(&e.hash())));
    s.publish_metrics();
    s.outbox.publish_metrics();
    assert!(
        s.accepted_usage() == charge
            && before
                .iter()
                .all(|o| Arc::ptr_eq(o, &s.must_owner(&o.hash())))
    );
    let first_h: BTreeSet<_> = first.iter().map(|e| e.hash()).collect();
    for o in first {
        delete(&s, o).unwrap();
    }
    let rem_h: BTreeSet<_> = s
        .expired(now, 0, 100, &mut ExpiryCursors::default())
        .iter()
        .map(|e| e.hash())
        .collect();
    assert!(
        rem_h == due.difference(&first_h).cloned().collect()
            && s.owner_of(&future.hash()).is_some()
    );
}

#[test]
fn transient_wake_views_release_payload_and_ranks_cannot_cross_clear() {
    use ckb_types::{bytes::Bytes, packed::Transaction};

    // 1. Dirty wake keys & unpublished batch do not retain retired payload backing.
    let s = store();
    let input = out(&tx(30_070).hash());
    let raw = spend(30_071, std::slice::from_ref(&input), &[])
        .data()
        .as_bytes();
    let mut buf = vec![0; 128 * 1024];
    buf[1_024..1_024 + raw.len()].copy_from_slice(&raw);
    let source: Arc<[u8]> = buf.into();
    let addr = source.as_ptr() as usize;
    let backing = Arc::downgrade(&source);
    let t = Transaction::new_unchecked(Bytes::from_owner(source).slice(1_024..1_024 + raw.len()))
        .into_view();
    assert!(
        (addr..addr + 128 * 1024)
            .contains(&(t.input_pts_iter().next().unwrap().as_slice().as_ptr() as usize))
    );
    let cand = entry(&s, t, Source::Local);
    let hash = cand.hash();
    let ver = verification_fixture(&s, &cand, 1, 1, Status::Pending);
    assert!(
        commit_verified(&s, &cand, None, &ver, &config(), Admission::Plug)
            .unwrap()
            .1
            .is_none()
    );
    drop((cand, ver));
    assert_eq!(backing.strong_count(), 1);
    let waiter = entry(&s, tx(30_072), Source::Recovery)
        .with_phase(Phase::Waiting(op_keys([input.clone()])));
    insert(&s, Arc::clone(&waiter));
    let accepted = s.must_owner(&hash);
    let batch = s
        .commit_with(|tx| {
            tx.commit(
                OwnerEdit::remove(Arc::clone(&accepted)),
                Vec::new(),
                super::CommitNotice::Effects(vec![Effect::reset()], Class::Trusted),
            )
        })
        .unwrap()
        .1
        .unwrap();
    drop(accepted);
    let key = OutPointKey::from_out_point(&input);
    assert!(s.state_read().dirty_wakes.contains(&key) && s.state_read().waiters.contains_key(&key));
    assert!(
        poll_now(&mut Box::pin(batch.wait(&s.outbox))).is_pending() && backing.upgrade().is_none()
    );
    delete(&s, waiter).unwrap();
    assert!(s.state_read().dirty_wakes.is_empty() && !s.is_faulted());

    // 2. Pending ranks cannot cross a clear that reuses accepted_revision.
    let pool = store();
    let t = tx(10639);
    let hash = pool.accept_pending(t.clone());
    let (view, rev) = {
        let st = pool.state_read();
        (st.view, st.accepted_revision)
    };
    pool.ranked_detail(&hash, 25).unwrap();
    chain::commit_clear(&pool, ClearScope::All).unwrap();
    assert_eq!(pool.state_read().accepted_revision, 0);
    pool.accept_fee(t, 10_000, Status::Pending);
    assert_eq!(pool.state_read().accepted_revision, rev);
    pool.install_unproposed_ranks(view, rev, RankedPriorities::default());
    let comp = pool.accept_fee(tx(10640), 10, Status::Pending);
    assert_eq!(pool.ranked_detail(&comp, 25).unwrap().rank_in_pending, 2);
}
