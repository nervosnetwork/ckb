use super::*;
use crate::authority::chain::ClearScope;
use crate::authority::{
    chain, jobs, membership,
    model::{FullReason, Phase, Resolved, Source, Status},
    service::ComputePermit,
    tests::common::*,
};
use ckb_chain_spec::consensus::ConsensusBuilder;
use ckb_types::packed::Byte32;
use ckb_verification::cache::init_cache;
use std::{sync::Arc, task::Poll, time::Duration};

impl Driver {
    pub(in crate::authority) fn set_build_response_hook(
        &self,
        hook: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        *self.build_response_hook.lock() = hook;
    }

    pub(in crate::authority) fn current(
        &self,
        deadline: tokio::time::Instant,
    ) -> Result<Option<JsonBlockTemplate>, Error> {
        let Some(current) = self.current_validated(deadline)? else {
            return Ok(None);
        };
        self.materialize_response(&current, deadline).map(Some)
    }
}

fn fixture_with_miner(miner: ckb_app_config::BlockAssemblerConfig) -> Arc<Driver> {
    let snapshot = template_snapshot_with_child(None);
    let store = Store::new(Arc::clone(&snapshot), &config()).unwrap();
    let assembler = BlockAssembler::new(miner, snapshot).unwrap();
    Driver::new(
        store,
        assembler,
        Arc::new(RwLock::new(init_cache())),
        config().max_ancestors_count,
    )
}

fn fixture() -> Arc<Driver> {
    fixture_with_miner(template_config(60_000))
}

fn canonical_fixture() -> Arc<Driver> {
    let snapshot = chain_snapshot();
    Driver::new(
        Store::new(Arc::clone(&snapshot), &config()).unwrap(),
        BlockAssembler::new(template_config(60_000), snapshot).unwrap(),
        Arc::new(RwLock::new(init_cache())),
        config().max_ancestors_count,
    )
}

fn deadline() -> tokio::time::Instant {
    tokio::time::Instant::now() + crate::constants::BLOCK_TEMPLATE_TIMEOUT
}

fn selected(driver: &Driver) -> Arc<CurrentTemplate> {
    driver
        .assembler
        .current
        .read()
        .clone()
        .expect("template published")
}

fn template_bytes(current: &CurrentTemplate) -> usize {
    let block: ckb_types::packed::Block = current.json.clone().into();
    block.serialized_size_without_uncle_proposals()
}

async fn accept_canonical_child(
    driver: &Driver,
    nonce: u32,
) -> (Arc<Resolved>, ScriptVerificationProof) {
    let parent = funded_parent(nonce, 20_000_000_000);
    driver.store.accept_proposed(parent.clone());
    let cand = entry(
        &driver.store,
        funded_tx(out(&parent.hash()), 19_999_999_000),
        Source::Local,
    );
    let (_, jobs::Resolution::Ready(resolved)) =
        jobs::resolve(&driver.store, &cand, &config(), None).unwrap()
    else {
        panic!()
    };
    let (_tx, mut commands) = tokio::sync::watch::channel(ckb_script::ChunkCommand::Resume);
    let verified = jobs::tests::verify(
        &driver.store,
        &cand,
        Arc::clone(&resolved),
        &config(),
        &driver.cache,
        &mut commands,
        &ComputePermit::for_test(),
    )
    .await
    .unwrap();
    assert!(
        commit_verified(
            &driver.store,
            &cand,
            None,
            &verified,
            &config(),
            membership::Admission::Commit
        )
        .unwrap()
        .1
        .is_none()
    );
    let owner = driver.store.must_owner(&cand.hash());
    let mut acc = owner.accepted().unwrap().clone();
    let proof = acc.scripts.proof().unwrap();
    assert_eq!(proof, verified.scripts().proof().unwrap());
    acc.forced_status = Some(Status::Proposed);
    replace(&driver.store, owner, Phase::Accepted(acc));
    (resolved, proof)
}

#[tokio::test]
async fn only_configured_miner_notifications_start_a_delivery_task() {
    for (http, script, interval) in [
        (false, false, 60_000),
        (true, false, 60_000),
        (false, true, 60_000),
        (true, true, 60_000),
        (true, true, 0),
    ] {
        let mut miner = template_config(interval);
        if http {
            miner.notify.push("http://127.0.0.1/".parse().unwrap());
        }
        if script {
            miner.notify_scripts.push("example-notifier".to_owned());
        }
        let driver = fixture_with_miner(miner);
        let mut tasks = JoinSet::new();
        driver.start(&mut tasks);
        assert_eq!(
            tasks.len(),
            if interval != 0 && (http || script) {
                2
            } else {
                1
            }
        );
        driver.store.stop();
        while let Some(res) = tasks.join_next().await {
            res.unwrap().unwrap();
        }
    }
}

#[tokio::test]
async fn selected_proof_survives_cache_loss_and_contention_without_bypassing_identity() {
    let driver = canonical_fixture();
    let (resolved, proof) = accept_canonical_child(&driver, 7190).await;
    assert!(proof.cycles() > 0);
    *driver.cache.write().await = init_cache();
    assert!(driver.cache.read().await.lookup(&proof.key()).is_none());
    let mut packing = Cache::default();
    driver.rebuild(&mut packing).unwrap();
    assert!(
        selected(&driver)
            .json
            .transactions
            .iter()
            .any(|t| t.hash == resolved.transaction.transaction.hash().into())
    );
    assert_eq!(driver.cache.read().await.lookup(&proof.key()), Some(proof));

    let prev_work: u64 = selected(&driver).json.work_id.into();
    let mut guard = driver.cache.write().await;
    *guard = init_cache();
    driver.rebuild(&mut packing).unwrap();
    assert!(
        u64::from(selected(&driver).json.work_id) > prev_work
            && guard.lookup(&proof.key()).is_none()
    );
    drop(guard);
    driver.rebuild(&mut packing).unwrap();
    assert_eq!(driver.cache.read().await.lookup(&proof.key()), Some(proof));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn initial_reader_waits_and_published_template_tracks_selected_owner_lifecycle() {
    // 1. Initial reader waits for first publication.
    let driver = fixture();
    let t = tx(7184);
    driver.store.accept_pending(t.clone());
    assert!(driver.assembler.get_current().is_none());
    let mut reader = Box::pin(driver.read(deadline()));
    assert!(futures_util::poll!(reader.as_mut()).is_pending());
    let task = tokio::spawn(Arc::clone(&driver).run());
    assert_eq!(
        within(reader).await.unwrap().proposals,
        vec![t.proposal_short_id().into()]
    );
    driver.store.stop();
    within(task).await.unwrap().unwrap();

    // 2. Published template retains miner content without holding resolved metadata; removal invalidates source.
    let driver = fixture();
    let t = tx(7183);
    let h = accept(&driver.store, t.clone(), 1, 37, Status::Proposed);
    let owner = driver.store.must_owner(&h);
    let resolved = Arc::downgrade(&owner.accepted().unwrap().resolution);
    driver.rebuild(&mut Cache::default()).unwrap();
    let cur = selected(&driver);
    let exp = cur.json.clone();
    assert!(
        exp.transactions.len() == 1
            && exp.transactions[0].data == t.data().into()
            && exp.transactions[0].cycles == Some(37.into())
    );
    delete(&driver.store, owner).unwrap();
    assert!(
        resolved.upgrade().is_none()
            && matches!(
                driver.store.read_template_at(&cur.source, None, || ()),
                Err(Error::Stale)
            )
            && cur.json == exp
    );

    // 3. Unrelated acceptance does not invalidate; removing selected proposal requires fresh publication;
    //    re-entering same tx hash cannot rebind an old template source.
    let driver = fixture();
    let mut cache = Cache::default();
    let t1 = tx(7104);
    let h1 = driver.store.accept_pending(t1.clone());
    driver.rebuild(&mut cache).unwrap();
    let orig = within(driver.read(deadline())).await.unwrap();
    driver.store.accept_pending(tx(7103));
    let unchanged = within(driver.read(deadline())).await.unwrap();
    assert!(unchanged.work_id == orig.work_id && unchanged.proposals == orig.proposals);
    let prepared = driver.prepare(&mut cache).unwrap().current;
    membership::commit_removal(
        &driver.store,
        &driver.store.must_owner(&h1),
        &config(),
        None,
    )
    .unwrap();
    driver.store.accept_pending(t1.clone());
    assert!(matches!(
        driver.store.read_template_at(&prepared.source, None, || ()),
        Err(Error::Stale)
    ));
    let replacement = driver.prepare(&mut cache).unwrap().current;
    driver
        .store
        .read_template_at(&replacement.source, None, || ())
        .unwrap();
    assert_eq!(
        replacement.json.proposals,
        vec![
            tx(7103).proposal_short_id().into(),
            t1.proposal_short_id().into()
        ]
    );

    driver.rebuild(&mut cache).unwrap();
    let old = selected(&driver);
    membership::commit_removal(
        &driver.store,
        &driver.store.must_owner(&h1),
        &config(),
        None,
    )
    .unwrap();
    assert!(matches!(
        driver.store.read_template_at(&old.source, None, || ()),
        Err(Error::Stale)
    ));
    let task = tokio::spawn(Arc::clone(&driver).run());
    assert_eq!(
        within(driver.read(deadline()))
            .await
            .unwrap()
            .proposals
            .len(),
        1
    );
    driver.store.stop();
    within(task).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_parent_clear_and_failed_build_preserve_template_safety() {
    // 1. Missing parent in coherent capture faults & wakes readers.
    let driver = fixture();
    let child = tx(7199);
    driver.store.accept_proposed(child.clone());
    let owner = driver.store.must_owner(&child.hash());
    let mut acc = owner.accepted().unwrap().clone();
    acc.parents.insert(hash_key(&tx(7198).hash()));
    replace(&driver.store, owner, Phase::Accepted(acc));
    let mut reader = Box::pin(driver.read(deadline()));
    assert!(futures_util::poll!(reader.as_mut()).is_pending());
    assert!(
        matches!(
            within(Arc::clone(&driver).run()).await,
            Err(Error::Fault(_))
        ) && driver.store.is_faulted()
    );
    assert!(
        matches!(within(reader).await, Err(Error::Fault(_)))
            && driver.assembler.get_current().is_none()
    );

    // 2. Identical-tip clear invalidates old source and joins both run & notify tasks.
    let driver = fixture();
    driver.store.accept_pending(tx(7106));
    driver.rebuild(&mut Cache::default()).unwrap();
    let old = selected(&driver);
    chain::commit_clear(&driver.store, ClearScope::All).unwrap();
    assert!(matches!(
        driver.store.read_template_at(&old.source, None, || ()),
        Err(Error::Stale)
    ));
    let (task, notify) = (
        tokio::spawn(Arc::clone(&driver).run()),
        tokio::spawn(Arc::clone(&driver).notify()),
    );
    assert!(
        within(driver.read(deadline()))
            .await
            .unwrap()
            .proposals
            .is_empty()
    );
    driver.store.stop();
    within(task).await.unwrap().unwrap();
    within(notify).await.unwrap().unwrap();
    assert!(matches!(driver.read(deadline()).await, Err(Error::Closed)));

    // 3. Failed new-source build does not return previous tip template or fault store.
    let driver = fixture();
    driver.rebuild(&mut Cache::default()).unwrap();
    let old = selected(&driver);
    chain::commit_clear(
        &driver.store,
        ClearScope::ResetTo(crate::test_support::genesis_snapshot()),
    )
    .unwrap();
    let task = tokio::spawn(Arc::clone(&driver).run());
    assert!(matches!(
        within(driver.read(deadline())).await,
        Err(Error::Full(FullReason::Other("template build")))
    ));
    assert!(Arc::ptr_eq(&selected(&driver), &old) && !driver.store.is_faulted());
    driver.store.stop();
    within(task).await.unwrap().unwrap();
}

#[test]
fn uncle_retry_mandatory_limits_gap_reproposal_and_view_payload_reuse() {
    use ckb_types::{
        core::{BlockBuilder, EpochNumberWithFraction},
        prelude::Entity,
    };

    // 1. Uncle arriving after prepare retries Stale without publishing or faulting.
    let driver = fixture();
    driver.store.accept_pending(tx(7198));
    let mut cache = Cache::default();
    driver.rebuild(&mut cache).unwrap();
    let prev = selected(&driver);
    let prepared = driver.prepare(&mut cache).unwrap();
    let uncle = BlockBuilder::default()
        .number(1)
        .epoch(EpochNumberWithFraction::new(0, 1, 10))
        .build()
        .as_uncle();
    driver
        .uncle(crate::block_assembler::BoundedCandidateUncle::try_new(uncle, usize::MAX).unwrap());
    driver
        .store
        .read_template_at(&prepared.current.source, None, || ())
        .unwrap();
    assert!(
        matches!(driver.publish(prepared), Err(Error::Stale))
            && Arc::ptr_eq(&selected(&driver), &prev)
    );
    assert!(driver.assembler.candidate_uncles.lock().len() == 1 && !driver.store.is_faulted());
    driver.rebuild(&mut cache).unwrap();
    assert!(!Arc::ptr_eq(&selected(&driver), &prev) && !driver.store.is_faulted());

    // 2. Exact mandatory byte limit succeeds; one byte less overflows.
    let initial = fixture();
    initial.rebuild(&mut Cache::default()).unwrap();
    let req = template_bytes(&selected(&initial));
    assert!(req > 0);
    let snap_lim = |limit| {
        template_snapshot_with_consensus(
            None,
            Arc::new(ConsensusBuilder::default().max_block_bytes(limit).build()),
        )
    };
    let exact_snap = snap_lim(req as u64);
    let exact = Driver::new(
        Store::new(Arc::clone(&exact_snap), &config()).unwrap(),
        BlockAssembler::new(template_config(60_000), exact_snap).unwrap(),
        Arc::new(RwLock::new(init_cache())),
        config().max_ancestors_count,
    );
    exact.rebuild(&mut Cache::default()).unwrap();
    let cur = selected(&exact);
    assert_eq!(
        (
            u64::from(cur.json.work_id),
            template_bytes(&cur),
            u64::from(cur.json.bytes_limit)
        ),
        (1, req, req as u64)
    );
    assert!(
        cur.json.transactions.is_empty()
            && cur.json.proposals.is_empty()
            && cur.json.uncles.is_empty()
    );
    let err = BlockAssembler::new(template_config(60_000), snap_lim((req - 1) as u64))
        .err()
        .unwrap();
    assert!(matches!(
        err.downcast_ref::<BlockAssemblerError>(),
        Some(BlockAssemblerError::Overflow)
    ));

    // 3. Recovered gap reproposes then packs after proposal.
    let driver = fixture();
    let mut cache = Cache::default();
    let (pending, gap) = (tx(7100), tx(7101));
    driver.store.accept_pending(pending.clone());
    driver.store.accept_status(gap.clone(), Status::Gap);
    driver.rebuild(&mut cache).unwrap();
    assert_eq!(
        selected(&driver).json.proposals,
        vec![pending.proposal_short_id().into()]
    );
    let set_status = |hash: &Byte32, status| {
        let o = driver.store.must_owner(hash);
        let mut v = o.accepted().unwrap().clone();
        v.forced_status = Some(status);
        replace(&driver.store, o, Phase::Accepted(v));
    };
    set_status(&gap.hash(), Status::Pending);
    driver.rebuild(&mut cache).unwrap();
    assert_eq!(selected(&driver).json.proposals.len(), 2);
    set_status(&gap.hash(), Status::Proposed);
    driver.rebuild(&mut cache).unwrap();
    let out = selected(&driver);
    assert!(
        out.json.proposals == vec![pending.proposal_short_id().into()]
            && out.json.transactions.len() == 1
            && out.json.transactions[0].hash == gap.hash().into()
    );
    assert!(template_bytes(&out) as u64 <= u64::from(out.json.bytes_limit));

    // 4. Same view reuses mandatory cellbase & checks work_id exhaustion; new view rebuilds cellbase & byte limit.
    let driver = fixture();
    driver.rebuild(&mut Cache::default()).unwrap();
    let old = selected(&driver);
    let (prev_refs, pt) = (
        Arc::strong_count(&old),
        old.cellbase.data().as_slice().as_ptr(),
    );
    driver.store.accept_pending(tx(7190));
    let prep = driver.prepare(&mut Cache::default()).unwrap().current;
    assert!(
        prep.source.view == old.source.view
            && prep.cellbase.data().as_slice().as_ptr() == pt
            && prep.extension == old.extension
    );
    assert!(
        u64::from(prep.json.work_id) == u64::from(old.json.work_id) + 1
            && prep.json.proposals.len() == 1
            && Arc::strong_count(&old) == prev_refs
    );
    driver.assembler.work_id.store(u64::MAX, Ordering::SeqCst);
    assert!(
        matches!(driver.prepare(&mut Cache::default()), Err(BuildError::Assembly(e)) if matches!(e.downcast_ref::<BlockAssemblerError>(), Some(BlockAssemblerError::CounterExhausted("work id"))))
    );

    let driver = fixture();
    driver.rebuild(&mut Cache::default()).unwrap();
    let old = selected(&driver);
    let pt = old.cellbase.data().as_slice().as_ptr();
    chain::commit_clear(&driver.store, ClearScope::All).unwrap();
    let prep = driver.prepare(&mut Cache::default()).unwrap().current;
    assert!(
        prep.source.view != old.source.view
            && prep.json.parent_hash == old.json.parent_hash
            && prep.cellbase.data().as_slice().as_ptr() != pt
            && prep.cellbase == old.cellbase
    );
    chain::commit_clear(
        &driver.store,
        ClearScope::ResetTo(snap_lim((template_bytes(&old) - 1) as u64)),
    )
    .unwrap();
    assert!(
        matches!(driver.prepare(&mut Cache::default()), Err(BuildError::Assembly(e)) if matches!(e.downcast_ref::<BlockAssemblerError>(), Some(BlockAssemblerError::Overflow)))
    );
}

#[tokio::test(start_paused = true)]
async fn coalescing_interrupts_bypass_and_terminal_stop_preserve_deadlines() {
    // 1. One coalescing deadline across membership + unrelated wakes; consumed after build.
    let driver = fixture();
    let mut run = Box::pin(Arc::clone(&driver).run());
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    let orig = selected(&driver);
    driver.store.accept_pending(tx(7192));
    assert!(
        futures_util::poll!(run.as_mut()).is_pending() && Arc::ptr_eq(&selected(&driver), &orig)
    );
    tokio::time::advance(Duration::from_millis(40)).await;
    driver.store.accept_pending(tx(7193));
    driver.store.template_changed.notify_waiters();
    assert!(
        futures_util::poll!(run.as_mut()).is_pending() && Arc::ptr_eq(&selected(&driver), &orig)
    );
    tokio::time::advance(Duration::from_millis(59)).await;
    assert!(
        futures_util::poll!(run.as_mut()).is_pending() && Arc::ptr_eq(&selected(&driver), &orig)
    );
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    let cur = selected(&driver);
    assert!(
        u64::from(cur.json.work_id) == u64::from(orig.json.work_id) + 1
            && cur.json.proposals.len() == 2
    );
    tokio::time::advance(Duration::from_millis(100)).await;
    assert!(
        futures_util::poll!(run.as_mut()).is_pending() && Arc::ptr_eq(&selected(&driver), &cur)
    );
    driver.store.stop();
    assert!(matches!(
        futures_util::poll!(run.as_mut()),
        Poll::Ready(Ok(()))
    ));

    // 2. Lifecycle clear interrupts coalescing immediately without reader request.
    let driver = fixture();
    let mut run = Box::pin(Arc::clone(&driver).run());
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    let orig = selected(&driver);
    driver.store.accept_pending(tx(7194));
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    tokio::time::advance(Duration::from_millis(40)).await;
    chain::commit_clear(&driver.store, ClearScope::All).unwrap();
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    let cur = selected(&driver);
    assert!(
        cur.source.view == driver.store.snapshot().0
            && u64::from(cur.json.work_id) == u64::from(orig.json.work_id) + 1
            && cur.json.proposals.is_empty()
    );
    driver.store.stop();
    assert!(matches!(
        futures_util::poll!(run.as_mut()),
        Poll::Ready(Ok(()))
    ));

    // 3. Stop / fault during coalescing exits without another build.
    for fault in [false, true] {
        let driver = fixture();
        let mut run = Box::pin(Arc::clone(&driver).run());
        assert!(futures_util::poll!(run.as_mut()).is_pending());
        let orig = selected(&driver);
        driver.store.accept_pending(tx(7195));
        assert!(futures_util::poll!(run.as_mut()).is_pending());
        if fault {
            driver.store.fault();
            assert!(matches!(
                futures_util::poll!(run.as_mut()),
                Poll::Ready(Err(Error::Fault("template generation")))
            ));
        } else {
            driver.store.stop();
            assert!(matches!(
                futures_util::poll!(run.as_mut()),
                Poll::Ready(Ok(()))
            ));
        }
        assert!(
            Arc::ptr_eq(&selected(&driver), &orig)
                && driver.assembler.work_id.load(Ordering::SeqCst)
                    == u64::from(orig.json.work_id) + 1
        );
    }

    // 4. Explicit request while idle, same-view stale reader request, and pre-startup request.
    let driver = fixture();
    driver.requested.notify_one();
    let next_work = driver.assembler.work_id.load(Ordering::SeqCst);
    let mut run = Box::pin(Arc::clone(&driver).run());
    assert!(
        futures_util::poll!(run.as_mut()).is_pending()
            && u64::from(selected(&driver).json.work_id) == next_work
    );
    let now = tokio::time::Instant::now();
    driver.requested.notify_one();
    assert!(
        futures_util::poll!(run.as_mut()).is_pending()
            && tokio::time::Instant::now() == now
            && u64::from(selected(&driver).json.work_id) == next_work + 1
    );
    driver.store.stop();
    assert!(matches!(
        futures_util::poll!(run.as_mut()),
        Poll::Ready(Ok(()))
    ));

    let driver = fixture();
    let h = driver.store.accept_pending(tx(7197));
    let mut run = Box::pin(Arc::clone(&driver).run());
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    let orig = selected(&driver);
    membership::commit_removal(&driver.store, &driver.store.must_owner(&h), &config(), None)
        .unwrap();
    assert!(driver.current(deadline()).unwrap().is_none());
    let now = tokio::time::Instant::now();
    let mut reader = Box::pin(driver.read(deadline()));
    assert!(
        futures_util::poll!(reader.as_mut()).is_pending()
            && futures_util::poll!(run.as_mut()).is_pending()
    );
    assert!(
        matches!(futures_util::poll!(reader.as_mut()), Poll::Ready(Ok(out)) if out.proposals.is_empty())
    );
    assert!(
        tokio::time::Instant::now() == now
            && u64::from(selected(&driver).json.work_id) == u64::from(orig.json.work_id) + 1
    );
    driver.store.stop();
    assert!(matches!(
        futures_util::poll!(run.as_mut()),
        Poll::Ready(Ok(()))
    ));
}

#[tokio::test(start_paused = true)]
async fn changes_during_publication_batching_timeouts_and_delivery_intervals() {
    use std::{
        future::Future,
        sync::Weak,
        task::{Context, Wake, Waker},
    };

    struct PublicationChange {
        driver: Weak<Driver>,
        membership: bool,
        fired: AtomicBool,
    }
    impl Wake for PublicationChange {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            if !self.fired.swap(true, Ordering::SeqCst) {
                let d = self.driver.upgrade().unwrap();
                if self.membership {
                    d.store.accept_pending(tx(7198));
                } else {
                    d.requested.notify_one();
                }
            }
        }
    }
    for membership in [false, true] {
        let mut miner = template_config(60_000);
        miner.notify.push("http://127.0.0.1/".parse().unwrap());
        let driver = fixture_with_miner(miner);
        let change = Arc::new(PublicationChange {
            driver: Arc::downgrade(&driver),
            membership,
            fired: AtomicBool::new(false),
        });
        let waker = Waker::from(Arc::clone(&change));
        let mut note = Box::pin(driver.notification.notified());
        assert!(
            note.as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        let next_work = driver.assembler.work_id.load(Ordering::SeqCst);
        let mut run = Box::pin(Arc::clone(&driver).run());
        assert!(
            futures_util::poll!(run.as_mut()).is_pending() && change.fired.load(Ordering::SeqCst)
        );
        if membership {
            assert!(
                u64::from(selected(&driver).json.work_id) == next_work
                    && selected(&driver).json.proposals.is_empty()
            );
            tokio::time::advance(Duration::from_millis(100)).await;
            assert!(futures_util::poll!(run.as_mut()).is_pending());
        }
        let cur = selected(&driver);
        assert!(
            u64::from(cur.json.work_id) == next_work + 1
                && cur.json.proposals.len() == usize::from(membership)
        );
        driver.store.stop();
        assert!(matches!(
            futures_util::poll!(run.as_mut()),
            Poll::Ready(Ok(()))
        ));
    }

    // Expired dispatch deadline, single refresh deadline, and stop/fault waiters without driver.
    let driver = fixture();
    let dl = deadline();
    tokio::time::advance(crate::constants::BLOCK_TEMPLATE_TIMEOUT).await;
    assert!(matches!(
        driver.read(dl).await,
        Err(Error::Full(FullReason::Other("template refresh timeout")))
    ));
    assert!(futures_util::poll!(std::pin::pin!(driver.requested.notified())).is_pending());

    let driver = fixture();
    driver.rebuild(&mut Cache::default()).unwrap();
    let old = selected(&driver);
    chain::commit_clear(&driver.store, ClearScope::All).unwrap();
    let retained = Arc::strong_count(&old);
    let mut read = Box::pin(driver.read(deadline()));
    assert!(futures_util::poll!(read.as_mut()).is_pending() && Arc::strong_count(&old) == retained);
    tokio::time::advance(crate::constants::BLOCK_TEMPLATE_TIMEOUT / 2).await;
    driver.store.template_updated.notify_waiters();
    assert!(futures_util::poll!(read.as_mut()).is_pending());
    tokio::time::advance(crate::constants::BLOCK_TEMPLATE_TIMEOUT / 2).await;
    driver.store.template_updated.notify_waiters();
    assert!(
        matches!(
            read.await,
            Err(Error::Full(FullReason::Other("template refresh timeout")))
        ) && Arc::ptr_eq(&selected(&driver), &old)
    );
    driver.rebuild(&mut Cache::default()).unwrap();
    assert!(driver.read(deadline()).await.unwrap().proposals.is_empty());
    driver.store.stop();
    assert!(matches!(driver.read(deadline()).await, Err(Error::Closed)));

    for fault in [false, true] {
        let driver = fixture();
        let mut req = Box::pin(driver.read(deadline()));
        assert!(futures_util::poll!(req.as_mut()).is_pending());
        if fault {
            driver.store.fault();
            assert!(matches!(
                futures_util::poll!(req.as_mut()),
                Poll::Ready(Err(Error::Fault("template generation")))
            ));
        } else {
            driver.store.stop();
            assert!(matches!(
                futures_util::poll!(req.as_mut()),
                Poll::Ready(Err(Error::Closed))
            ));
        }
    }

    // Background batching short intervals & miner delivery full interval.
    for (configured, delay) in [(0, 100), (25, 25), (800, 100)] {
        let driver = fixture_with_miner(template_config(configured));
        let mut run = Box::pin(Arc::clone(&driver).run());
        assert!(futures_util::poll!(run.as_mut()).is_pending());
        let initial: u64 = selected(&driver).json.work_id.into();
        for n in 7200..7216 {
            driver.store.accept_pending(tx(n));
            assert!(futures_util::poll!(run.as_mut()).is_pending());
        }
        tokio::time::advance(Duration::from_millis(delay - 1)).await;
        assert!(
            futures_util::poll!(run.as_mut()).is_pending()
                && u64::from(selected(&driver).json.work_id) == initial
        );
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(futures_util::poll!(run.as_mut()).is_pending());
        let batch = selected(&driver);
        assert!(u64::from(batch.json.work_id) == initial + 1 && batch.json.proposals.len() == 16);
        driver.store.accept_pending(tx(7216));
        assert!(futures_util::poll!(run.as_mut()).is_pending());
        tokio::time::advance(Duration::from_millis(delay / 2)).await;
        driver.requested.notify_one();
        assert!(futures_util::poll!(run.as_mut()).is_pending());
        assert!(
            u64::from(selected(&driver).json.work_id) == initial + 2
                && selected(&driver).json.proposals.len() == 17
        );
        driver.store.stop();
        assert!(run.await.is_ok());
    }

    let driver = fixture_with_miner(template_config(800));
    let mut delivery = Box::pin(Arc::clone(&driver).notify());
    driver.notification.notify_one();
    assert!(futures_util::poll!(delivery.as_mut()).is_pending());
    driver.notification.notify_one();
    driver.store.changed.notify_waiters();
    tokio::time::advance(Duration::from_millis(799)).await;
    assert!(
        futures_util::poll!(delivery.as_mut()).is_pending()
            && futures_util::poll!(std::pin::pin!(driver.notification.notified())).is_ready()
    );
    driver.notification.notify_one();
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(
        futures_util::poll!(delivery.as_mut()).is_pending()
            && futures_util::poll!(std::pin::pin!(driver.notification.notified())).is_pending()
    );
    driver.store.stop();
    assert!(matches!(
        futures_util::poll!(delivery.as_mut()),
        Poll::Ready(Ok(()))
    ));
}

#[tokio::test]
async fn template_source_from_selected_subsequence_merge_and_boundaries() {
    use crate::authority::model::{Phase, Source};

    let driver = canonical_fixture();
    let prop_hash = accept(&driver.store, output_tx(7_500), 1_000, 10, Status::Pending);
    let prop_owner = driver.store.must_owner(&prop_hash);
    let (mut owners, mut expected_proofs) = (Vec::new(), Vec::new());
    for i in 0..5u32 {
        let (resolved, proof) = accept_canonical_child(&driver, 7_510 + i).await;
        let owner = driver
            .store
            .must_owner(&resolved.transaction.transaction.hash());
        owners.push(owner);
        expected_proofs.push(proof);
    }
    let (view, removal_rev) = {
        let st = driver.store.state_read();
        (st.view, st.accepted_detach_revision)
    };

    let (all_src, all_proofs) =
        TemplateSource::from_selected(view, removal_rev, [&prop_owner], &owners);
    assert!(all_proofs.len() == owners.len() && all_src.selected_owners.len() == 1 + owners.len());

    let cases: &[(&[usize], &[usize])] = &[
        (&[], &[]),
        (&[0], &[0, 1, 2, 3, 4]),
        (&[0], &[1, 2, 3, 4]),
        (&[0], &[0, 1, 3, 4]),
        (&[0], &[0, 4]),
        (&[0], &[0, 1, 2, 3]),
        (&[0], &[]),
    ];
    for &(prop_sel, kept) in cases {
        let props: Vec<&Arc<Entry>> = prop_sel.iter().map(|_| &prop_owner).collect();
        let selected: Vec<Arc<Entry>> = kept.iter().map(|&idx| Arc::clone(&owners[idx])).collect();
        let (src, proofs) =
            TemplateSource::from_selected(view, removal_rev, props.iter().copied(), &selected);
        assert!(
            proofs.len() == kept.len() && src.selected_owners.len() == prop_sel.len() + kept.len()
        );
        for (p, &idx) in proofs.iter().zip(kept) {
            assert_eq!(
                (p.key(), p.cycles()),
                (expected_proofs[idx].key(), expected_proofs[idx].cycles())
            );
        }
        assert!(driver.store.read_template_at(&src, None, || ()).is_ok());
    }

    let unaccepted =
        Entry::try_new(Arc::new(output_tx(7_599)), 1, Source::Local, Phase::Resolve).unwrap();
    let (_, snapshot) = driver.store.snapshot();
    let epoch = snapshot
        .consensus()
        .next_epoch_ext(snapshot.tip_header(), &snapshot.borrow_as_data_loader())
        .unwrap()
        .epoch();
    let cellbase = BlockAssembler::build_cellbase(&driver.assembler.config, &snapshot).unwrap();
    assert!(
        BlockAssembler::calc_dao(
            &snapshot,
            &epoch,
            cellbase,
            &[unaccepted],
            &driver.assembler.cell_liveness_memo,
        )
        .is_err()
    );

    let (filtered_src, _) = TemplateSource::from_selected(
        view,
        removal_rev,
        [&prop_owner],
        &[Arc::clone(&owners[0]), Arc::clone(&owners[4])],
    );
    let (prop_only_src, _) =
        TemplateSource::from_selected(view, removal_rev, [&prop_owner], &[Arc::clone(&owners[0])]);
    delete(&driver.store, Arc::clone(&owners[2])).unwrap();
    assert!(
        driver
            .store
            .read_template_at(&filtered_src, None, || ())
            .is_ok()
    );
    delete(&driver.store, Arc::clone(&owners[4])).unwrap();
    assert!(matches!(
        driver.store.read_template_at(&filtered_src, None, || ()),
        Err(Error::Stale)
    ));
    delete(&driver.store, prop_owner).unwrap();
    assert!(matches!(
        driver.store.read_template_at(&prop_only_src, None, || ()),
        Err(Error::Stale)
    ));
}

#[tokio::test]
async fn template_reuses_validated_dao_across_pending_churn_and_recomputes_on_proposed_change() {
    use ckb_types::{packed::ProposalShortId, prelude::Unpack};

    let driver = canonical_fixture();
    let mut cache = Cache::default();
    let (resolved, _) = accept_canonical_child(&driver, 7_600).await;
    let proposed_h = resolved.transaction.transaction.hash();
    let first = driver.prepare(&mut cache).unwrap().current;
    assert!(
        first.json.transactions.len() == 2
            && first.json.transactions[1].hash == proposed_h.unpack()
    );

    let pending_h = accept(&driver.store, output_tx(7_601), 1_000, 10, Status::Pending);
    let (warm, cold) = (
        driver.prepare(&mut cache).unwrap().current,
        driver.prepare(&mut Cache::default()).unwrap().current,
    );
    assert!(
        warm.json.dao == first.json.dao
            && warm.json.dao == cold.json.dao
            && warm.json.transactions.len() == cold.json.transactions.len()
            && warm.json.proposals == cold.json.proposals
    );
    assert!(
        warm.json
            .proposals
            .contains(&ProposalShortId::from_tx_hash(&pending_h).into())
            && u64::from(warm.json.work_id) > u64::from(first.json.work_id)
    );

    delete(&driver.store, driver.store.must_owner(&proposed_h)).unwrap();
    let (after, fresh) = (
        driver.prepare(&mut cache).unwrap().current,
        driver.prepare(&mut Cache::default()).unwrap().current,
    );
    assert!(after.json.transactions.len() == 1 && after.json.dao == fresh.json.dao);
}

#[tokio::test]
async fn notify_task_reports_fault_even_when_stopped() {
    let driver = canonical_fixture();
    driver.store.fault();
    driver.store.stop();
    let err = Arc::clone(&driver).notify().await.unwrap_err();
    assert!(matches!(err, Error::Fault("miner notification generation")));
}
