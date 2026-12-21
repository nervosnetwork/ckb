use super::*;
use crate::authority::chain::ClearScope;
use crate::authority::model::RemoteOrigin;
use crate::persisted::PersistenceSnapshot;
use crate::{
    authority::{model::Status, state::OwnerEdit, tests::common::*},
    callback::Callbacks,
    network::DummyTxPoolNetwork,
    service::TxVerificationResult,
};
use ckb_types::{core::tx_pool::TxStatus, packed::OutPoint};
use ckb_util::Mutex;
use ckb_verification::cache::init_cache;
use futures_util::FutureExt;
use std::collections::BTreeSet;
use std::future::Future;

impl Pool {
    pub(crate) fn assert_state_invariants_for_test(&self) {
        use super::super::eviction::EvictionKey;
        let state = self.store.state_read();
        assert_eq!(
            state.owners.len(),
            state.proposals.len(),
            "owners and proposals index cardinality must match"
        );
        let accepted_entries: Vec<&Arc<Entry>> = state
            .owners
            .values()
            .filter(|entry| entry.accepted().is_some())
            .collect();
        assert_eq!(
            state.usage.accepted.items,
            accepted_entries.len(),
            "accepted usage item count must match accepted owners"
        );
        assert_eq!(
            state.eviction_bounds.len(),
            accepted_entries.len(),
            "eviction_bounds must track every accepted owner"
        );
        let mut expected_gap = 0usize;
        let mut expected_proposed = 0usize;
        for entry in &accepted_entries {
            let accepted = entry.accepted().unwrap();
            let bound = EvictionKey::new(accepted, entry.arrival, entry.hash_bytes());
            assert!(
                state.eviction_bounds.contains(&bound),
                "eviction_bounds missing accepted owner"
            );
            let status = accepted.status(&state.snapshot);
            expected_gap += usize::from(status == Status::Gap);
            expected_proposed += usize::from(status == Status::Proposed);
        }
        assert_eq!(state.gap_count, expected_gap, "gap_count mismatch");
        assert_eq!(
            state.proposed_count, expected_proposed,
            "proposed_count mismatch"
        );
        let expected_spent_deps = state
            .cell_deps
            .keys()
            .filter(|key| state.spenders.contains_key(*key))
            .count();
        assert_eq!(
            state.spent_deps_count, expected_spent_deps,
            "spent_deps_count mismatch"
        );
        let recomputed = membership::aggregates(
            accepted_entries.into_iter(),
            self.config.max_ancestors_count,
        )
        .expect("accepted graph must be acyclic and within ancestor limit");
        for (hash, totals) in &recomputed {
            let live = state
                .descendant_aggregate(hash)
                .expect("live descendant aggregate exists");
            assert_eq!(
                live, totals.descendants,
                "incremental descendant aggregate diverged from exact recomputation"
            );
            assert_eq!(
                state.descendants.contains_key(hash),
                totals.descendants.count > 1,
                "leaves must be omitted from descendants map"
            );
        }
        assert_eq!(
            state.descendants.len(),
            recomputed
                .values()
                .filter(|t| t.descendants.count > 1)
                .count(),
            "descendants map must contain no stale entries"
        );
    }
}

#[path = "stability.rs"]
mod stability;

impl ComputePermit {
    /// Canonical-verifier unit fixtures have no Pool, but still own CPU capacity.
    pub(in crate::authority) fn for_test() -> Self {
        Self {
            permit: Some(Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap()),
            signal: None,
        }
    }
}

fn fixture() -> (Arc<Pool>, RelaySink, RelayDrain, Handle) {
    fixture_with_config(config())
}

fn fixture_with_config(config: TxPoolConfig) -> (Arc<Pool>, RelaySink, RelayDrain, Handle) {
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let store = store_with_pipeline_limit(chain_snapshot(), &config, 64_000_000);
    let (pool, sink, drain) = Pool::with_store(
        config,
        store,
        Arc::new(RwLock::new(init_cache())),
        None,
        None,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    (pool, sink, drain, handle)
}

fn bounded(tx: TransactionView) -> BoundedTransaction {
    BoundedTransaction::try_new(tx).unwrap()
}

fn fund(pool: &Pool, nonce: u32) -> TransactionView {
    let parent = funded_parent(nonce, 20_000_000_000);
    accept(&pool.store, parent.clone(), 1, 1, Status::Pending);
    let owner = pool.store.point(&parent.hash()).1.unwrap();
    let mut value = owner.accepted().unwrap().clone();
    value.timestamp = ckb_systemtime::unix_time_as_millis();
    replace(&pool.store, owner, Phase::Accepted(value));
    funded_tx(OutPoint::new(parent.hash(), 0), 19_999_999_000)
}

fn endpoints(sink: RelaySink, callbacks: Callbacks) -> Endpoints {
    Endpoints::new(
        Arc::new(DummyTxPoolNetwork),
        sink,
        Arc::new(callbacks),
        None,
        FeeEstimator::new_dummy(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn maintenance_exports_accepted_statuses_and_observes_clear() {
    use crate::authority::tests::entry_metrics::exported_entries;

    async fn wait_entries(expected: [i64; 3]) {
        within(async {
            let mut poll = tokio::time::interval(Duration::from_millis(10));
            loop {
                poll.tick().await;
                if exported_entries() == expected {
                    return;
                }
            }
        })
        .await;
    }

    ckb_metrics::METRICS_SERVICE_ENABLED.set(true).unwrap();
    let (pool, _, _, _) = fixture();
    for (index, status) in [Status::Pending, Status::Gap, Status::Proposed]
        .into_iter()
        .enumerate()
    {
        let hash = accept(&pool.store, output_tx(31_200 + index as u32), 1, 1, status);
        let owner = pool.store.point(&hash).1.unwrap();
        let mut accepted = owner.accepted().unwrap().clone();
        // Synthetic admission defaults to timestamp zero; keep these owners
        // live while exercising the production expiry/metrics maintenance task.
        accepted.timestamp = ckb_systemtime::unix_time_as_millis();
        replace(&pool.store, owner, Phase::Accepted(accepted));
    }
    let maintenance = tokio::spawn(Arc::clone(&pool).maintain());
    wait_entries([1, 1, 1]).await;
    chain::commit_clear(&pool.store, ClearScope::All).unwrap();
    wait_entries([0, 0, 0]).await;
    pool.stop();
    within(maintenance).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn leaf_transaction_query_retains_read_capacity_without_a_runtime_handoff() {
    let (pool, _, _, _) = fixture_with_config(TxPoolConfig {
        min_rbf_rate: ckb_types::core::FeeRate::from_u64(1000),
        ..config()
    });
    let hash = accept(&pool.store, output_tx(9900), 1, 17, Status::Pending);
    let held = pool.reads.acquire_many(2).await.unwrap();
    assert!(pool.transaction(&hash).now_or_never().is_none());
    drop(held);
    // A blocking handoff is forbidden within LocalSet. The leaf projection is
    // bounded and in memory, while larger descendant queries keep that boundary.
    let found = tokio::task::LocalSet::new()
        .run_until(pool.transaction(&hash))
        .await
        .unwrap();
    assert_eq!(found.transaction.unwrap().hash(), hash);
    assert_eq!(found.cycles, Some(17));
    assert!(found.min_replace_fee.is_some());
    assert_eq!(pool.reads.available_permits(), 2);
    pool.stop();
    assert!(pool.transaction(&hash).await.is_err());
    assert_eq!(pool.reads.available_permits(), 2);
}

async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), future)
        .await
        .expect("bounded event completion")
}

async fn observe(pool: &Pool, hash: &Byte32, check: impl Fn(&Entry) -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let changed = pool.store.changed.notified();
            // Accepted edits announce template changes even while publication
            // still holds their active reservation. Other worker transitions
            // release Job capacity; changed covers faults and lifecycle cuts.
            let accepted = pool.store.template_changed.notified();
            let completed = pool.store.budget.active_changed.notified();
            tokio::pin!(changed, accepted, completed);
            changed.as_mut().enable();
            accepted.as_mut().enable();
            if pool.store.point(hash).1.as_deref().is_some_and(&check) {
                break;
            }
            assert!(!pool.is_faulted());
            tokio::select! { _ = changed => {}, _ = accepted => {}, _ = completed => {} }
        }
    })
    .await
    .unwrap_or_else(|_| {
        let owner = pool.store.point(hash).1.map(|entry| {
            let phase = match entry.phase {
                Phase::Resolve => "resolve",
                Phase::Verify(_) => "verify",
                Phase::Waiting(_) => "waiting",
                Phase::Accepted(_) => "accepted",
                Phase::Replaced(_) => "replaced",
            };
            (entry.source, phase)
        });
        panic!(
            "timed out observing {hash:x}: owner={owner:?}, queued={}, active_empty={}, faulted={}",
            pool.store.has_queued_work(),
            pool.store.budget.active_is_empty_for_test(),
            pool.is_faulted(),
        );
    });
}

async fn shutdown(
    pool: &Pool,
    mut tasks: JoinSet<Result<(), Error>>,
    publisher: JoinHandle<Result<(), Error>>,
) {
    pool.stop();
    within(async {
        while let Some(result) = tasks.join_next().await {
            result.unwrap().unwrap();
        }
    })
    .await;
    pool.close_outbox();
    within(publisher).await.unwrap().unwrap();
    assert!(pool.persistence_eligible());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_workers_leave_remote_work_queued_while_direct_submission_completes() {
    let configuration = TxPoolConfig {
        max_tx_verify_workers: 0,
        ..config()
    };
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let store = store_with_pipeline_limit(chain_snapshot(), &configuration, 64_000_000);
    let (pool, sink, _drain) = Pool::with_store(
        configuration,
        store,
        Arc::new(RwLock::new(init_cache())),
        None,
        None,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let remote = fund(&pool, 9040);
    let local = fund(&pool, 9041);
    let cycles = within(pool.test_accept(bounded(remote.clone())))
        .await
        .unwrap()
        .unwrap()
        .cycles;
    let (_chain, chain) = mpsc::channel(2);
    let BackgroundHandles {
        workers: tasks,
        publisher,
        ..
    } = pool.start_background(
        &handle,
        endpoints(sink, Callbacks::new()),
        chain,
        &CancellationToken::new(),
    );
    within(pool.submit_remote(bounded(remote.clone()), cycles, 95.into()))
        .await
        .unwrap();
    within(pool.submit_local(bounded(local.clone())))
        .await
        .unwrap()
        .unwrap();
    assert!(
        pool.store
            .point(&local.hash())
            .1
            .unwrap()
            .accepted()
            .is_some()
    );
    assert_eq!(pool.pool_info().await.unwrap().verify_queue_size, 1);

    // Joining the real background tasks closes the observation interval without
    // a sleep: no verifier can advance the retained network owner afterward.
    shutdown(&pool, tasks, publisher).await;
    assert!(matches!(
        pool.store.point(&remote.hash()).1.unwrap().phase,
        Phase::Resolve
    ));
    assert_eq!(pool.store.capture_summary().queued, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commit_observes_notice_refund_before_its_first_wait_poll() {
    let (pool, sink, drain, _) = fixture();
    let hash = tx(4110).hash();
    let effect = || {
        Effect::relay(TxVerificationResult::Reject {
            tx_hash: hash.clone(),
        })
    };
    let mut reservations: Vec<_> = (0..crate::constants::EFFECT_JOURNAL_REMOTE_MAX_BATCHES)
        .map(|_| {
            pool.store
                .outbox
                .reserve(vec![effect()], Class::Remote)
                .unwrap()
                .unwrap()
        })
        .collect();
    let mut attempts = 0;
    let batch = within(pool.commit_attempt(|| {
        attempts += 1;
        if attempts == 1 {
            let refused = pool
                .store
                .outbox
                .reserve(vec![effect()], Class::Remote)
                .err()
                .expect("remote notice capacity is occupied");
            assert!(matches!(refused, Error::Full(FullReason::NoticeOutbox)));
            // The real refund broadcasts after refusal but before commit can
            // poll its wait future. No later event is needed to resume it.
            drop(reservations.pop().unwrap());
            return Err(refused);
        }
        let (_, batch) = pool
            .store
            .commit_with(|tx| tx.commit_effects(vec![effect()], Class::Remote))?;
        Ok(batch)
    }))
    .await
    .unwrap()
    .unwrap();
    assert_eq!(attempts, 2);
    drop(reservations);
    pool.close_outbox();
    within(
        Arc::clone(&pool.store.outbox)
            .run(endpoints(sink, Callbacks::new()), CancellationToken::new()),
    )
    .await
    .unwrap();
    within(batch.wait(&pool.store.outbox)).await.unwrap();
    assert!(
        matches!(drain.try_recv(), Some(TxVerificationResult::Reject { tx_hash }) if tx_hash == hash)
    );
    assert!(drain.try_recv().is_none());
    pool.stop();
    assert!(pool.persistence_eligible());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn empty_workers_observe_store_faults_while_compute_capacity_is_full() {
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        task::{Context, Wake, Waker},
    };

    struct Woken(AtomicBool);
    impl Wake for Woken {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let (pool, _, _, _) = fixture();
    let _capacity = Arc::clone(&pool.cpu)
        .try_acquire_many_owned(pool.cpu.available_permits() as u32)
        .unwrap();
    let woken = Arc::new(Woken(AtomicBool::new(false)));
    let waker = Waker::from(Arc::clone(&woken));
    let mut context = Context::from_waker(&waker);
    let mut worker = Box::pin(Arc::clone(&pool).worker(WorkStage::Resolve, 0));
    assert!(worker.as_mut().poll(&mut context).is_pending());

    // Ordinary active refunds wake the empty worker without putting it in the
    // CPU queue. The next store/budget fault must still reach the same waiter.
    drop(pool.store.budget.active(Source::Local).unwrap());
    assert!(woken.0.swap(false, Ordering::SeqCst));
    assert!(worker.as_mut().poll(&mut context).is_pending());
    pool.store.fault();
    assert!(woken.0.load(Ordering::SeqCst));
    assert!(matches!(
        worker.as_mut().poll(&mut context),
        std::task::Poll::Ready(Err(Error::Fault("worker generation")))
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_work_still_observes_peer_capacity_refunds() {
    let (pool, sink, _drain, _) = fixture();
    let transaction = fund(&pool, 4111);
    let source = ingress::remote_source(71.into(), 1).unwrap();
    let mut held = Vec::new();
    loop {
        match pool.store.budget.active(source) {
            Ok(permit) => held.push(permit),
            Err(Error::Full(FullReason::Other("peer active work"))) => break,
            Err(error) => panic!("expected the peer limit, got {error:?}"),
        }
    }
    insert(&pool.store, entry(&pool.store, transaction.clone(), source));
    let capacity = pool.cpu.available_permits();
    let mut worker = Box::pin(Arc::clone(&pool).worker(WorkStage::Resolve, 0));
    assert!(futures_util::poll!(worker.as_mut()).is_pending());
    assert!(pool.store.has_queued_work());
    assert_eq!(pool.cpu.available_permits(), capacity);

    // No new work is enqueued. Only the actual peer reservation is returned.
    drop(held.pop().unwrap());
    let worker = tokio::spawn(worker);
    observe(&pool, &transaction.hash(), |entry| {
        matches!(entry.phase, Phase::Verify(_))
    })
    .await;
    pool.stop();
    within(worker).await.unwrap().unwrap();
    drop(held);
    assert_eq!(pool.cpu.available_permits(), capacity);
    assert!(pool.store.budget.active_is_empty_for_test());
    pool.close_outbox();
    within(
        Arc::clone(&pool.store.outbox)
            .run(endpoints(sink, Callbacks::new()), CancellationToken::new()),
    )
    .await
    .unwrap();
    assert!(pool.persistence_eligible());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn active_pipeline_resolver_progresses_while_eight_remote_jobs_hold_their_memory() {
    let mut configuration = config();
    configuration.max_tx_verify_workers = 8;
    let store = store_with_pipeline_limit(chain_snapshot(), &configuration, 64_000_000);
    let (pool, sink, _drain) = Pool::with_store(
        configuration,
        store,
        Arc::new(RwLock::new(init_cache())),
        None,
        None,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let transaction = fund(&pool, 4112);
    pool.submit_remote(bounded(transaction.clone()), 1, 1.into())
        .await
        .unwrap();
    let held_jobs: Vec<_> = [1, 1, 2, 2, 3, 3, 4, 4]
        .into_iter()
        .map(|peer| {
            pool.store
                .budget
                .active(ingress::remote_source(peer.into(), 1).unwrap())
                .unwrap()
        })
        .collect();
    let resolver = tokio::spawn(Arc::clone(&pool).worker(WorkStage::Resolve, 0));
    // The production resolver must publish Verify before any of the eight
    // active memory reservations are returned. No verification worker runs.
    observe(&pool, &transaction.hash(), |entry| {
        matches!(entry.phase, Phase::Verify(_))
    })
    .await;
    pool.stop();
    within(resolver).await.unwrap().unwrap();
    drop(held_jobs);
    pool.close_outbox();
    within(
        Arc::clone(&pool.store.outbox)
            .run(endpoints(sink, Callbacks::new()), CancellationToken::new()),
    )
    .await
    .unwrap();
    assert!(pool.persistence_eligible());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_receive_resolve_verify_commit_publish_and_join() {
    let (pool, sink, drain, handle) = fixture();
    let tx = fund(&pool, 4001);
    let cycles = pool
        .test_accept(bounded(tx.clone()))
        .await
        .unwrap()
        .unwrap()
        .cycles;
    assert!(pool.store.point(&tx.hash()).1.is_none());
    let (sent, mut received) = mpsc::unbounded_channel();
    let expected = tx.hash();
    let mut callbacks = Callbacks::new();
    let current = Arc::clone(&pool);
    callbacks.register_pending(Box::new(move |entry| {
        if entry.transaction.hash() == expected {
            // This point read would deadlock if publication retained its owner write guard.
            assert!(
                current
                    .store
                    .point(&expected)
                    .1
                    .unwrap()
                    .accepted()
                    .is_some()
            );
            assert!(crate::callback::in_callback());
            sent.send(entry.transaction.hash()).unwrap();
        }
    }));
    let (_chain, chain) = mpsc::channel(2);
    let BackgroundHandles {
        workers: tasks,
        publisher,
        ..
    } = pool.start_background(
        &handle,
        endpoints(sink, callbacks),
        chain,
        &CancellationToken::new(),
    );
    pool.submit_remote(bounded(tx.clone()), cycles, PeerIndex::from(41))
        .await
        .unwrap();
    assert_eq!(within(received.recv()).await.unwrap(), tx.hash());
    observe(&pool, &tx.hash(), |entry| entry.accepted().is_some()).await;
    shutdown(&pool, tasks, publisher).await;
    let mut success = false;
    while let Some(result) = drain.try_recv() {
        if let TxVerificationResult::Ok {
            original_peer: Some(peer),
            tx_hash,
        } = result
        {
            assert_eq!(peer, PeerIndex::from(41));
            assert_eq!(tx_hash, tx.hash());
            success = true;
        }
    }
    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn suspended_workers_keep_verification_queued_and_dry_run_declines_without_waiting() {
    let (pool, sink, _, handle) = fixture();
    let tx = fund(&pool, 4002);
    let cycles = pool
        .test_accept(bounded(tx.clone()))
        .await
        .unwrap()
        .unwrap()
        .cycles;
    pool.verification.suspend().unwrap();
    let (chain_sender, chain) = mpsc::channel(2);
    let BackgroundHandles {
        workers: tasks,
        publisher,
        ..
    } = pool.start_background(
        &handle,
        endpoints(sink, Callbacks::new()),
        chain,
        &CancellationToken::new(),
    );
    pool.submit_remote(bounded(tx.clone()), cycles, PeerIndex::from(42))
        .await
        .unwrap();
    assert!(matches!(
        pool.store.point(&tx.hash()).1.unwrap().phase,
        Phase::Resolve
    ));
    assert!(matches!(
        within(pool.test_accept(bounded(tx.clone()))).await.unwrap(),
        Err(Reject::Full(_))
    ));
    // The block consumer waits for this lane. Suspending computation must not
    // suspend reconciliation or the publication required to acknowledge it.
    let (view, snapshot) = pool.store.snapshot();
    let (responder, response) = ckb_channel::oneshot::channel();
    chain_sender
        .send(ChainControl::Reconcile(Request {
            responder,
            arguments: ChainReorgArgs::for_test(Default::default(), Default::default(), snapshot),
        }))
        .await
        .unwrap();
    within(tokio::task::spawn_blocking(move || {
        response.recv_timeout(Duration::from_secs(5))
    }))
    .await
    .unwrap()
    .unwrap();
    assert!(pool.store.snapshot().0 > view);
    assert_eq!(within(pool.pool_info()).await.unwrap().verify_queue_size, 1);
    pool.verification.resume().unwrap();
    observe(&pool, &tx.hash(), |entry| entry.accepted().is_some()).await;
    shutdown(&pool, tasks, publisher).await;
    assert!(pool.verification.resume().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pause_during_compute_capacity_wait_refunds_permit_and_stop_wakes_waiters() {
    let (pool, _, _, _) = fixture();
    let capacity = pool.cpu.available_permits();
    let occupied = Arc::clone(&pool.cpu)
        .try_acquire_many_owned(capacity as u32)
        .unwrap();
    let mut compute = Box::pin(pool.compute_background());
    assert!(futures_util::poll!(compute.as_mut()).is_pending());
    let epoch = pool.compute.capacity_epoch();
    pool.verification.suspend().unwrap();
    drop(occupied);
    assert!(futures_util::poll!(compute.as_mut()).is_pending());
    assert_eq!(pool.cpu.available_permits(), capacity);
    assert!(matches!(
        pool.try_direct_capacity(),
        Err(Error::Full(FullReason::Other("verification is suspended")))
    ));
    assert_eq!(pool.cpu.available_permits(), capacity);

    // Both the suspended compute and the failed preview returned a CPU slot.
    assert_eq!(pool.compute.capacity_epoch(), epoch.wrapping_add(2));

    // Resume is already published before the suspended future is polled again.
    pool.verification.resume().unwrap();
    let admitted = within(compute).await.unwrap();
    assert!(pool.cpu.available_permits() < capacity);
    drop(admitted);
    assert_eq!(pool.cpu.available_permits(), capacity);
    pool.verification.suspend().unwrap();
    let mut compute = Box::pin(pool.compute_background());
    assert!(futures_util::poll!(compute.as_mut()).is_pending());
    pool.stop();
    assert!(matches!(within(compute).await, Err(Error::Closed)));
    assert!(pool.verification.resume().is_err());
    assert_eq!(pool.cpu.available_permits(), capacity);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn suspended_transaction_handlers_leave_chain_completion_independent() {
    use crate::service::{ORDINARY_REQUEST_CAPACITY, TxPoolServiceBuilder};

    let directory = tempfile::tempdir().unwrap();
    let configuration = TxPoolConfig {
        max_tx_verify_workers: 1,
        persisted_data: directory.path().join("pool"),
        recent_reject: Default::default(),
        ..config()
    };
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let (builder, controller, _relay) = TxPoolServiceBuilder::new(
        configuration,
        chain_snapshot(),
        None,
        Arc::new(RwLock::new(init_cache())),
        &handle,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let pool = builder.pool_for_test();
    controller.suspend_chunk_process().unwrap();
    let count = 4usize;
    let mut submissions = Vec::new();
    for index in 0..count {
        let client = controller.clone();
        let tx = fund(&pool, 91_100 + index as u32);
        submissions.push(tokio::spawn(async move {
            client.submit_local_tx_async(tx).await
        }));
    }
    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    within(async {
        while !controller.service_started()
            || controller.gate.ordinary_available() != ORDINARY_REQUEST_CAPACITY - count
        {
            tokio::task::yield_now().await;
        }
    })
    .await;
    // Every submitted request is admitted through the gate and suspended at computation.
    assert_eq!(*pool.commands.borrow(), ChunkCommand::Suspend);
    for response in &submissions {
        assert!(!response.is_finished());
    }
    let client = controller.clone();
    let snapshot = pool.store.snapshot().1;
    let (reconciled, reconciliation) = tokio::sync::oneshot::channel();
    let mut completion = tokio::task::spawn_blocking(move || {
        client
            .update_tx_pool_for_reorg(Default::default(), Default::default(), snapshot)
            .unwrap();
        reconciled.send(()).unwrap();
        client.update_ibd_state(false)
    });
    within(reconciliation).await.unwrap();
    let completed = tokio::time::timeout(Duration::from_secs(2), &mut completion).await;
    assert_eq!(*pool.commands.borrow(), ChunkCommand::Suspend);
    controller.continue_chunk_process().unwrap();
    let independent = completed.is_ok();
    match completed {
        Ok(result) => result.unwrap().unwrap(),
        Err(_) => within(completion).await.unwrap().unwrap(),
    }
    for response in submissions {
        within(response).await.unwrap().unwrap().unwrap();
    }
    controller.stop();
    within(generation).await.unwrap();
    assert!(!pool.is_faulted());
    assert!(
        independent,
        "IBD completion must not require resuming suspended transaction handlers"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suspended_computation_leaves_resolver_verifier_and_local_submission_unstarted() {
    let (pool, _, _, _) = fixture();
    let queued = entry(&pool.store, tx(4007), Source::Local);
    insert(&pool.store, Arc::clone(&queued));
    let local = fund(&pool, 4008);
    pool.verification.suspend().unwrap();
    let capacity = pool.cpu.available_permits();
    let mut resolver = Box::pin(Arc::clone(&pool).worker(WorkStage::Resolve, 0));
    let mut verifier = Box::pin(Arc::clone(&pool).worker(WorkStage::Verify, 0));
    let mut submission = Box::pin(pool.submit_local(bounded(local.clone())));
    // Poll the production futures through their first wait, with available CPU
    // capacity and queued work. Suspension, rather than scheduler timing, is
    // the only reason these computations cannot select or resolve a job.
    assert!(futures_util::poll!(resolver.as_mut()).is_pending());
    assert!(futures_util::poll!(verifier.as_mut()).is_pending());
    assert!(futures_util::poll!(submission.as_mut()).is_pending());
    assert_eq!(pool.cpu.available_permits(), capacity);
    assert!(Arc::ptr_eq(
        &pool.store.point(&queued.hash()).1.unwrap(),
        &queued
    ));
    assert!(pool.store.point(&local.hash()).1.is_none());
    assert_eq!(pool.pool_info().await.unwrap().verify_queue_size, 1);
    pool.stop();
    within(resolver).await.unwrap();
    within(verifier).await.unwrap();
    assert!(matches!(within(submission).await, Err(Error::Closed)));
    assert!(!pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dry_run_under_active_pressure_returns_without_owner_or_publication_changes() {
    let (pool, _, _, _) = fixture();
    let tx = fund(&pool, 4003);
    let (cpu, memory) = pool.direct_capacity().await.unwrap();
    let all_cpu = Arc::clone(&pool.cpu)
        .try_acquire_many_owned(pool.cpu.available_permits() as u32)
        .unwrap();
    let before = pool.store.capture_all().owners.len();
    assert!(matches!(
        within(pool.test_accept(bounded(tx))).await.unwrap(),
        Err(Reject::Full(_))
    ));
    assert_eq!(pool.store.capture_all().owners.len(), before);
    assert!(!pool.is_faulted());
    drop((cpu, all_cpu, memory));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_reset_rebuilds_current_missing_levels_and_ignores_retired_owners() {
    let (pool, sink, drain, _) = fixture();
    let peer = PeerIndex::from(43);
    let missing = OutPoint::new(tx(4444).hash(), 0);
    let first = entry(
        &pool.store,
        tx(4004),
        ingress::remote_source(peer, 0).unwrap(),
    );
    insert(&pool.store, Arc::clone(&first));
    let first = replace(&pool.store, first, Phase::Waiting([missing.clone()].into()));
    let second = entry(
        &pool.store,
        tx(4005),
        ingress::remote_source(peer, 0).unwrap(),
    );
    insert(&pool.store, Arc::clone(&second));
    replace(
        &pool.store,
        second,
        Phase::Waiting([missing.clone()].into()),
    );
    sink.publish(TxVerificationResult::GenerationReset);
    assert!(matches!(
        drain.try_recv(),
        Some(TxVerificationResult::GenerationReset)
    ));
    delete(&pool.store, first).unwrap();
    let mut levels = Vec::new();
    for _ in 0..128 {
        if let Some(result) = drain.try_recv() {
            levels.push(result);
        }
    }
    assert_eq!(levels.len(), 1);
    assert!(
        matches!(&levels[0], TxVerificationResult::UnknownParents { peer: origin, parents } if *origin == peer && parents.len() == 1 && parents.contains(&missing.tx_hash()))
    );
    assert!(!pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_cell_query_rejects_a_faulted_or_closed_generation() {
    let point = OutPoint::new(tx(4006).hash(), 0);
    let (pool, _, _, _) = fixture();
    assert!(pool.live_cell(&point, false).is_ok());
    pool.fault();
    assert!(matches!(
        pool.live_cell(&point, false)
            .unwrap_err()
            .downcast_ref::<Error>(),
        Some(Error::Fault(_))
    ));

    let (pool, _, _, _) = fixture();
    pool.stop();
    assert!(matches!(
        pool.live_cell(&point, false)
            .unwrap_err()
            .downcast_ref::<Error>(),
        Some(Error::Closed)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_joins_a_suspended_verification_queue_and_preserves_accepted_state() {
    let (pool, sink, _, handle) = fixture();
    let tx = fund(&pool, 4006);
    let cycles = pool
        .test_accept(bounded(tx.clone()))
        .await
        .unwrap()
        .unwrap()
        .cycles;
    pool.verification.suspend().unwrap();
    let (_chain, chain) = mpsc::channel(2);
    let BackgroundHandles {
        workers: tasks,
        publisher,
        ..
    } = pool.start_background(
        &handle,
        endpoints(sink, Callbacks::new()),
        chain,
        &CancellationToken::new(),
    );
    pool.submit_remote(bounded(tx.clone()), cycles, PeerIndex::from(46))
        .await
        .unwrap();
    assert!(matches!(
        pool.store.point(&tx.hash()).1.unwrap().phase,
        Phase::Resolve
    ));
    shutdown(&pool, tasks, publisher).await;
    assert_eq!(pool.store.capture_accepted().owners.len(), 1);
    assert!(pool.store.point(&tx.hash()).1.is_some());
}

#[cfg(feature = "internal")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn public_callback_queries_dry_runs_and_rejects_reentrant_mutation_then_service_joins() {
    let directory = tempfile::tempdir().unwrap();
    let mut configuration = config();
    configuration.persisted_data = directory.path().join("pool");
    configuration.recent_reject = Default::default();
    // Only direct submissions are under test. Keep nonwaiting callback previews
    // independent of idle workers briefly acquiring computation permits.
    configuration.max_tx_verify_workers = 0;
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let (mut builder, controller, _relay) = crate::service::TxPoolServiceBuilder::new(
        configuration.clone(),
        chain_snapshot(),
        None,
        Arc::new(RwLock::new(init_cache())),
        &handle,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let pool = builder.pool_for_test();
    let transaction = fund(&pool, 4010);
    let dry = fund(&pool, 4011);
    let expected = transaction.hash();
    let read_controller = controller.clone();
    let (sent, mut received) = mpsc::unbounded_channel();
    builder.register_pending(Box::new(move |entry| {
        if entry.transaction.hash() == expected {
            assert!(read_controller.get_tx_pool_info().unwrap().pending_size >= 3);
            assert!(read_controller.test_accept_tx(dry.clone()).unwrap().is_ok());
            assert!(read_controller.remove_local_tx(expected.clone()).is_err());
            assert!(read_controller.update_ibd_state(true).is_err());
            assert!(read_controller.package_txs(None).is_ok());
            sent.send(()).unwrap();
        }
    }));
    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    within(async {
        while !controller.service_started() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let submit = controller.clone();
    within(tokio::task::spawn_blocking(move || {
        submit.submit_local_tx(transaction)
    }))
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    within(received.recv()).await.unwrap();
    controller.stop();
    within(generation).await.unwrap();
    assert!(pool.persistence_eligible());
    assert!(!controller.service_started());
    let saved = crate::persisted::load_persistence_snapshot(&configuration).unwrap();
    assert_eq!(saved.accepted.len(), 3);
    assert!(saved.recovery.is_empty());
}

async fn public_requests_commit_while_publication_is_held(workers: usize, requests: usize) {
    use crate::service::TxPoolServiceBuilder;

    let directory = tempfile::tempdir().unwrap();
    let configuration = TxPoolConfig {
        max_tx_verify_workers: workers,
        persisted_data: directory.path().join("pool"),
        recent_reject: Default::default(),
        ..config()
    };
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let (mut builder, controller, _relay) = TxPoolServiceBuilder::new(
        configuration.clone(),
        chain_snapshot(),
        None,
        Arc::new(RwLock::new(init_cache())),
        &handle,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let pool = builder.pool_for_test();
    let transactions: Vec<_> = (0..requests)
        .map(|index| fund(&pool, 4_030 + index as u32))
        .collect();
    let target = transactions[0].hash();
    let (entered, mut callback) = mpsc::unbounded_channel();
    let (release, held) = std::sync::mpsc::channel();
    let held = Mutex::new(held);
    builder.register_pending(Box::new(move |entry| {
        if entry.transaction.hash() == target {
            entered.send(()).unwrap();
            // Dropping release during a failed assertion also frees the callback.
            assert!(!matches!(
                held.lock().recv_timeout(Duration::from_secs(10)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ));
        }
    }));
    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    within(async {
        while !controller.service_started() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let mut responses = Vec::new();
    for (index, transaction) in transactions.iter().enumerate() {
        let client = controller.clone();
        let tx = transaction.clone();
        responses.push(tokio::spawn(async move {
            client.submit_local_tx_async(tx).await
        }));
        if index == 0 {
            within(callback.recv()).await.unwrap();
        }
    }
    // Each entered request keeps its ordinary permit until publication. These
    // owner events prove all requested operations progressed through real VM
    // verification and commit while the first response remained blocked.
    for transaction in &transactions {
        observe(&pool, &transaction.hash(), |entry| {
            entry.accepted().is_some()
        })
        .await;
    }
    for response in &responses {
        assert!(!response.is_finished());
    }
    let client = controller.clone();
    let info = within(tokio::task::spawn_blocking(move || {
        let info = client.get_tx_pool_info().unwrap();
        client.update_ibd_state(false).unwrap();
        info
    }))
    .await
    .unwrap();
    assert_eq!(info.pending_size, requests * 2);
    controller.stop();
    within(async {
        while controller.service_started() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(
        !generation.is_finished(),
        "stop must join the entered callback"
    );
    release.send(()).unwrap();
    for response in responses {
        within(response).await.unwrap().unwrap().unwrap();
    }
    within(generation).await.unwrap();
    assert!(pool.persistence_eligible());
    let saved = crate::persisted::load_persistence_snapshot(&configuration).unwrap();
    assert_eq!(saved.accepted.len(), requests * 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn four_runtime_workers_keep_four_public_requests_live_until_publication() {
    public_requests_commit_while_publication_is_held(3, 4).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn one_runtime_worker_keeps_two_public_requests_live_without_background_workers() {
    public_requests_commit_while_publication_is_held(0, 2).await;
}

#[cfg(feature = "internal")]
#[test]
fn runtime_shutdown_joins_an_entered_public_request_callback() {
    check_callback_lifetime(false);
}

#[cfg(feature = "internal")]
#[test]
fn aborting_the_generation_keeps_the_only_blocking_slot_available_until_runtime_shutdown() {
    check_callback_lifetime(true);
}

#[cfg(feature = "internal")]
fn check_callback_lifetime(abort_generation: bool) {
    let timeout = Duration::from_secs(10);
    let (entered, callback_entered) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let (ready, controller) = std::sync::mpsc::channel();
    let (finished, completion) = std::sync::mpsc::channel();
    let (endpoint, endpoint_released) = std::sync::mpsc::channel::<()>();
    let owner = std::thread::spawn(move || {
        let directory = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(if abort_generation { 1 } else { 2 })
            .enable_all()
            .build()
            .unwrap();
        let (controller, pool, submission, generation) = runtime.block_on(async {
            let configuration = TxPoolConfig {
                persisted_data: directory.path().join("pool"),
                recent_reject: Default::default(),
                max_tx_verify_workers: 0,
                ..config()
            };
            let handle = Handle::new(tokio::runtime::Handle::current(), None);
            let (mut builder, controller, _relay) = crate::service::TxPoolServiceBuilder::new(
                configuration,
                chain_snapshot(),
                None,
                Arc::new(RwLock::new(init_cache())),
                &handle,
                FeeEstimator::new_dummy(),
            )
            .unwrap();
            let pool = builder.pool_for_test();
            let transaction = fund(&pool, 4_021);
            let target = transaction.hash();
            let query = controller.clone();
            let held = Mutex::new(held);
            builder.register_pending(Box::new(move |entry| {
                let _ = &endpoint;
                if entry.transaction.hash() == target {
                    assert_eq!(query.get_tx_pool_info().unwrap().pending_size, 2);
                    entered.send(()).unwrap();
                    held.lock().recv_timeout(timeout).unwrap();
                }
            }));
            let generation = builder.start_with_handle(DummyTxPoolNetwork);
            within(async {
                while !controller.service_started() {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            let submit = controller.clone();
            let submission = std::thread::spawn(move || submit.submit_local_tx(transaction));
            (controller, Arc::downgrade(&pool), submission, generation)
        });
        // The callback must have entered before runtime cancellation begins.
        callback_entered.recv_timeout(timeout).unwrap();
        if abort_generation {
            generation.abort();
            runtime.block_on(async {
                assert!(within(generation).await.unwrap_err().is_cancelled());
                // Another blocking job must finish while this callback is held.
                within(tokio::task::spawn_blocking(|| ())).await.unwrap();
            });
            assert!(matches!(
                endpoint_released.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));
        }
        ready.send(controller).unwrap();
        drop(runtime);
        assert!(matches!(
            endpoint_released.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
        finished.send(()).unwrap();

        // The external submitter can still own the pool while receiving its reply.
        let _response = submission.join().unwrap();
        assert!(pool.upgrade().is_none());
    });
    let controller = controller.recv_timeout(timeout).unwrap();
    let deadline = Instant::now() + timeout;
    while !controller.gate.is_closed() {
        assert!(Instant::now() < deadline, "shutdown closes request intake");
        std::thread::yield_now();
    }
    // Closed intake establishes that shutdown has reached the workers. It
    // cannot report completion while this already entered callback is held.
    assert!(matches!(
        completion.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    release.send(()).unwrap();
    completion.recv_timeout(timeout).unwrap();
    owner.join().unwrap();
}

#[cfg(feature = "internal")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fatal_generation_keeps_previous_persistence_file_unchanged_on_shutdown() {
    let directory = tempfile::tempdir().unwrap();
    let mut configuration = config();
    configuration.persisted_data = directory.path().join("pool");
    configuration.recent_reject = Default::default();
    crate::persisted::write_snapshot(
        &configuration.persisted_data,
        PersistenceSnapshot::default(),
    )
    .unwrap();
    let persisted = configuration.persisted_data.with_extension("v2");
    let before = std::fs::read(&persisted).unwrap();
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let (builder, controller, _relay) = crate::service::TxPoolServiceBuilder::new(
        configuration,
        chain_snapshot(),
        None,
        Arc::new(RwLock::new(init_cache())),
        &handle,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let pool = builder.pool_for_test();
    fund(&pool, 4012);
    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    within(async {
        while !controller.service_started() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    pool.fault();
    within(generation).await.unwrap();
    assert!(!pool.persistence_eligible());
    assert_eq!(std::fs::read(persisted).unwrap(), before);
}

#[cfg(feature = "internal")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn internal_insertion_preserves_supplied_metadata_and_duplicates_without_effects() {
    let (pool, _, _, _) = fixture();
    let mut entry =
        crate::TxEntry::dummy_resolve(tx(4200), 7, ckb_types::core::Capacity::shannons(100), 1234);
    entry.timestamp = 123;
    pool.plug(vec![entry.clone()], crate::PlugTarget::Proposed)
        .await
        .unwrap();
    let owner = pool.store.point(&entry.transaction().hash()).1.unwrap();
    let value = owner.accepted().unwrap();
    assert_eq!(value.timestamp, 123);
    assert_eq!(value.size, 1234);
    assert_eq!(value.scripts.cycles(), 7);
    assert_eq!(value.status(&pool.store.snapshot().1), Status::Proposed);
    entry.fee = ckb_types::core::Capacity::shannons(200);
    pool.plug(vec![entry], crate::PlugTarget::Pending)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(
        &pool.store.point(&owner.hash()).1.unwrap(),
        &owner
    ));
    pool.close_outbox();
    assert!(pool.store.outbox.drained());
}

#[cfg(feature = "internal")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn internal_insertion_cannot_replace_or_evict_an_existing_owner() {
    for replacement in [false, true] {
        let configuration = TxPoolConfig {
            min_rbf_rate: ckb_types::core::FeeRate::from_u64(1),
            max_tx_pool_size: 1000,
            ..config()
        };
        let store = store_with_pipeline_limit(chain_snapshot(), &configuration, 64_000_000);
        let (pool, _, _) = Pool::with_store(
            configuration,
            store,
            Arc::new(RwLock::new(init_cache())),
            None,
            None,
            FeeEstimator::new_dummy(),
        )
        .unwrap();
        let transaction = |nonce| {
            if replacement {
                spend(nonce, &[OutPoint::default()], &[])
            } else {
                tx(nonce)
            }
        };
        let size = if replacement { 100 } else { 750 };
        let first = crate::TxEntry::dummy_resolve(
            transaction(4201),
            1,
            ckb_types::core::Capacity::shannons(100),
            size,
        );
        let second = crate::TxEntry::dummy_resolve(
            transaction(4202),
            1,
            ckb_types::core::Capacity::shannons(1_000_000),
            size,
        );
        pool.plug(vec![first.clone()], crate::PlugTarget::Pending)
            .await
            .unwrap();
        let owner = pool.store.point(&first.transaction().hash()).1.unwrap();
        assert!(
            pool.plug(vec![second], crate::PlugTarget::Pending)
                .await
                .is_err()
        );
        assert!(Arc::ptr_eq(
            &pool.store.point(&owner.hash()).1.unwrap(),
            &owner
        ));
        assert_eq!(pool.store.capture_all().owners.len(), 1);
        pool.close_outbox();
        assert!(pool.store.outbox.drained());
        assert!(!pool.is_faulted());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_waiting_transaction_accepts_after_its_parent_completes_normal_verification() {
    let (pool, sink, _, handle) = fixture();
    let parent = fund(&pool, 9013);
    let child = funded_tx(OutPoint::new(parent.hash(), 0), 19_999_998_000);
    let cycles = pool
        .test_accept(bounded(parent.clone()))
        .await
        .unwrap()
        .unwrap()
        .cycles;
    // Preview does not wait for computation capacity. Check missing-dependency
    // validation before background workers can compete for that capacity.
    let preview = within(pool.test_accept(bounded(child.clone())))
        .await
        .unwrap();
    assert!(
        matches!(
            &preview,
            Err(Reject::Resolve(OutPointError::Unknown(point))) if point == &OutPoint::new(parent.hash(), 0)
        ),
        "missing parent must fail preview resolution: {preview:?}"
    );
    assert!(pool.store.point(&child.hash()).1.is_none());
    let (_chain, chain) = mpsc::channel(2);
    let BackgroundHandles {
        workers: tasks,
        publisher,
        ..
    } = pool.start_background(
        &handle,
        endpoints(sink, Callbacks::new()),
        chain,
        &CancellationToken::new(),
    );
    let submitted = within(pool.submit_local(bounded(child.clone())))
        .await
        .unwrap();
    assert!(
        matches!(
            &submitted,
            Err(Reject::Resolve(OutPointError::Unknown(point))) if point == &OutPoint::new(parent.hash(), 0)
        ),
        "missing parent must fail submission resolution: {submitted:?}"
    );
    assert!(pool.store.point(&child.hash()).1.is_none());
    assert!(matches!(
        within(pool.enqueue_local_test(bounded(child.clone()))).await.unwrap(),
        Err(Reject::Resolve(OutPointError::Unknown(point))) if point == OutPoint::new(parent.hash(), 0)
    ));
    pool.submit_remote(bounded(child.clone()), cycles, 93.into())
        .await
        .unwrap();
    observe(&pool, &child.hash(), |entry| {
        matches!(entry.phase, Phase::Waiting(_))
    })
    .await;
    let info = pool.pool_info().await.unwrap();
    assert_eq!(
        (info.pending_size, info.proposed_size, info.orphan_size),
        (1, 0, 1)
    );
    assert_eq!(
        pool.transaction(&child.hash()).await.unwrap().tx_status,
        TxStatus::Unknown
    );
    assert_eq!(
        pool.detail(&child.hash()).await.unwrap().entry_status,
        "unknown"
    );
    let waiting = pool.store.point(&child.hash()).1.unwrap();
    assert!(matches!(
        within(pool.submit_local(bounded(child.clone())))
            .await
            .unwrap(),
        Err(Reject::Resolve(OutPointError::Unknown(_)))
    ));
    assert!(Arc::ptr_eq(
        &waiting,
        &pool.store.point(&child.hash()).1.unwrap()
    ));
    pool.submit_remote(bounded(parent.clone()), cycles, 94.into())
        .await
        .unwrap();
    observe(&pool, &parent.hash(), |entry| entry.accepted().is_some()).await;
    observe(&pool, &child.hash(), |entry| entry.accepted().is_some()).await;
    let info = pool.pool_info().await.unwrap();
    assert_eq!(
        (info.pending_size, info.proposed_size, info.orphan_size),
        (3, 0, 0)
    );
    assert_eq!(
        pool.detail(&child.hash()).await.unwrap().entry_status,
        "pending"
    );
    assert!(
        pool.store
            .point(&child.hash())
            .1
            .unwrap()
            .accepted()
            .unwrap()
            .parents
            .contains(&parent.hash())
    );
    shutdown(&pool, tasks, publisher).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_test_duplicate_precedes_preparation_rejection() {
    let (pool, _, _, _) = fixture();
    let missing = funded_tx(OutPoint::new(tx(9016).hash(), 0), 20_000_000_000);
    let invalid = missing.as_advanced_builder().version(1u32).build();
    assert!(matches!(
        within(pool.test_accept(bounded(missing.clone())))
            .await
            .unwrap(),
        Err(Reject::Resolve(OutPointError::Unknown(_)))
    ));
    assert!(matches!(
        within(pool.test_accept(bounded(invalid.clone())))
            .await
            .unwrap(),
        Err(Reject::Verification(_))
    ));
    for transaction in [missing, invalid] {
        let original = entry(&pool.store, transaction.clone(), Source::Local);
        insert(&pool.store, Arc::clone(&original));
        assert!(matches!(
            within(pool.enqueue_local_test(bounded(transaction.clone()))).await.unwrap(),
            Err(Reject::Duplicated(hash)) if hash == transaction.hash()
        ));
        assert!(Arc::ptr_eq(
            &original,
            &pool.store.point(&transaction.hash()).1.unwrap()
        ));
    }
    pool.stop();
    pool.close_outbox();
    assert!(pool.persistence_eligible());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_rejections_retry_original_owner_changes_before_publication() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    for terminal in ["non_contextual", "missing", "waiting", "verification"] {
        for present in [false, true] {
            for preview in [false, true] {
                let (pool, sink, _, _) = fixture();
                let transaction = match terminal {
                    "non_contextual" => fund(&pool, 9020)
                        .as_advanced_builder()
                        .version(1u32)
                        .build(),
                    "missing" => funded_tx(OutPoint::new(tx(9021).hash(), 0), 20_000_000_000),
                    "waiting" => {
                        let parent = funded_parent(9022, 20_000_000_000);
                        insert(
                            &pool.store,
                            entry(&pool.store, parent.clone(), Source::Local),
                        );
                        funded_tx(OutPoint::new(parent.hash(), 0), 19_999_999_000)
                    }
                    "verification" => fund(&pool, 9023)
                        .as_advanced_builder()
                        .set_cell_deps(vec![])
                        .build(),
                    _ => unreachable!(),
                };
                let hash = transaction.hash();
                let candidate = entry(&pool.store, transaction.clone(), Source::Local);
                // Establish the actual terminal boundary, independently of the
                // later rejection Plan and its original-owner observation.
                let resolution_premises = if terminal == "non_contextual" {
                    assert!(
                        non_contextual_verify(pool.store.snapshot().1.consensus(), &transaction)
                            .is_err()
                    );
                    None
                } else {
                    non_contextual_verify(pool.store.snapshot().1.consensus(), &transaction)
                        .unwrap();
                    Some(
                        match jobs::resolve(&pool.store, &candidate, &pool.config).unwrap() {
                            Resolution::Ready(resolved) if terminal == "verification" => {
                                resolved.premises.clone()
                            }
                            Resolution::Waiting(keys, premises) if terminal == "waiting" => {
                                assert!(
                                    keys.contains(&transaction.input_pts_iter().next().unwrap())
                                );
                                premises
                            }
                            Resolution::Rejected(
                                Reject::Resolve(OutPointError::Unknown(_)),
                                premises,
                            ) if terminal == "missing" => premises,
                            _ => panic!("unexpected terminal boundary: {terminal}"),
                        },
                    )
                };
                let before = present.then(|| {
                    insert(&pool.store, Arc::clone(&candidate));
                    Arc::clone(&candidate)
                });
                let successor = entry(&pool.store, transaction.clone(), Source::Recovery);
                let directory = tempfile::tempdir().unwrap();
                let recent = Arc::new(RecentReject::new(directory.path(), 100, 3600).unwrap());
                let publisher = tokio::spawn(Arc::clone(&pool.store.outbox).run(
                    Endpoints::new(
                        Arc::new(DummyTxPoolNetwork),
                        sink,
                        Arc::new(Callbacks::new()),
                        Some(Arc::clone(&recent)),
                        FeeEstimator::new_dummy(),
                    ),
                    CancellationToken::new(),
                ));
                let attempts = Arc::new(AtomicUsize::new(0));
                let observed = Arc::clone(&attempts);
                let applying = Arc::downgrade(&pool);
                let target = hash.clone();
                let next = Arc::clone(&successor);
                let records = Arc::clone(&recent);
                *pool.store.before_commit.lock() = Some(Arc::new(move || {
                    let pool = applying.upgrade().unwrap();
                    let attempt = observed.fetch_add(1, Ordering::SeqCst);
                    assert!(attempt < 2, "one original-owner race must need one retry");
                    assert!(records.get(&target).unwrap().is_none());
                    if attempt == 0 {
                        let current = pool.store.point(&target).1;
                        assert!(match (before.as_ref(), current.as_ref()) {
                            (None, None) => true,
                            (Some(expected), Some(current)) => Arc::ptr_eq(expected, current),
                            _ => false,
                        });
                        let view = pool.store.snapshot().0;
                        commit_edits(
                            &pool.store,
                            vec![OwnerEdit::new(
                                next.hash_bytes(),
                                current,
                                Some(Arc::clone(&next)),
                            )],
                            Vec::new(),
                        )
                        .unwrap();
                        if let Some(premises) = &resolution_premises {
                            pool.store.check_premises(view, premises).unwrap();
                        }
                    } else {
                        assert!(Arc::ptr_eq(&next, &pool.store.point(&target).1.unwrap()));
                    }
                }));

                let reject = within(async {
                    if preview {
                        pool.test_accept(bounded(transaction.clone())).await
                    } else {
                        pool.submit_local(bounded(transaction.clone())).await
                    }
                })
                .await
                .unwrap()
                .unwrap_err();
                *pool.store.before_commit.lock() = None;
                match terminal {
                    "non_contextual" | "verification" => {
                        assert!(matches!(reject, Reject::Verification(_)));
                    }
                    "missing" | "waiting" => {
                        assert!(
                            matches!(reject, Reject::Resolve(OutPointError::Unknown(point))
                            if point == transaction.input_pts_iter().next().unwrap())
                        );
                    }
                    _ => unreachable!(),
                }
                assert_eq!(
                    attempts.load(Ordering::SeqCst),
                    2,
                    "terminal={terminal}, present={present}, preview={preview}"
                );
                assert!(Arc::ptr_eq(&successor, &pool.store.point(&hash).1.unwrap()));
                assert!(pool.store.budget.active_is_empty_for_test());
                shutdown(&pool, JoinSet::new(), publisher).await;
                // A stale rejection never published. Only the second, valid
                // commit records a rejection; a preview records neither one.
                assert_eq!(recent.get(&hash).unwrap().is_some(), !preview);
                assert_eq!(recent.get_estimate_total_keys_num(), u64::from(!preview));
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suspended_direct_replan_releases_active_work_before_resume() {
    let (pool, sink, _, _) = fixture_with_config(TxPoolConfig {
        min_rbf_rate: ckb_types::core::FeeRate::from_u64(1000),
        ..config()
    });
    let transaction = fund(&pool, 9031);
    let _victim = accept(&pool.store, transaction.clone(), 1000, 1, Status::Pending);
    let replacement = funded_tx(transaction.input_pts_iter().next().unwrap(), 19_999_990_000);
    let applying = Arc::downgrade(&pool);
    *pool.store.before_commit.lock() = Some(Arc::new(move || {
        let pool = applying.upgrade().unwrap();
        pool.store.before_commit.lock().take();
        // Force a view change so admission returns Stale and re-enters direct_capacity().
        let (_, snapshot) = pool.store.snapshot();
        install_snapshot(&pool.store, snapshot, Vec::new()).unwrap();
        pool.verification.suspend().unwrap();
    }));
    let publisher = tokio::spawn(
        Arc::clone(&pool.store.outbox)
            .run(endpoints(sink, Callbacks::new()), CancellationToken::new()),
    );
    let submitting = Arc::clone(&pool);
    let hash = replacement.hash();
    let task = tokio::spawn(async move { submitting.submit_local(bounded(replacement)).await });
    within(async {
        loop {
            let changed = pool.store.budget.active_changed.notified();
            if *pool.commands.borrow() == ChunkCommand::Suspend
                && pool.store.budget.active_is_empty_for_test()
            {
                break;
            }
            changed.await;
        }
    })
    .await;
    assert!(pool.store.point(&hash).1.is_none());
    pool.verification.resume().unwrap();
    within(task).await.unwrap().unwrap().unwrap();
    assert!(pool.store.point(&hash).1.unwrap().accepted().is_some());
    shutdown(&pool, JoinSet::new(), publisher).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_admission_discards_verification_when_original_facts_change() {
    #[derive(Clone, Copy)]
    enum Change {
        Predecessor,
        Producer,
        View,
    }
    for change in [Change::Predecessor, Change::Producer, Change::View] {
        let (pool, sink, _, _) = fixture();
        let transaction = fund(&pool, 9030);
        let hash = transaction.hash();
        let input = transaction.input_pts_iter().next().unwrap();
        let successor = entry(&pool.store, transaction.clone(), Source::Recovery);
        let next = Arc::clone(&successor);
        let producer = input.tx_hash();
        let applying = Arc::downgrade(&pool);
        *pool.store.before_commit.lock() = Some(Arc::new(move || {
            let pool = applying.upgrade().unwrap();
            pool.store.before_commit.lock().take();
            match change {
                Change::Predecessor => insert(&pool.store, Arc::clone(&next)),
                Change::Producer => {
                    let owner = pool.store.point(&producer).1.unwrap();
                    membership::commit_removal(&pool.store, &owner, &pool.config, None).unwrap();
                }
                Change::View => {
                    let (_, snapshot) = pool.store.snapshot();
                    install_snapshot(&pool.store, snapshot, Vec::new()).unwrap();
                }
            }
        }));
        let publisher = tokio::spawn(
            Arc::clone(&pool.store.outbox)
                .run(endpoints(sink, Callbacks::new()), CancellationToken::new()),
        );
        let before = pool.store.snapshot().0;
        let result = within(pool.submit_local(bounded(transaction)))
            .await
            .unwrap();
        assert!(pool.store.before_commit.lock().is_none());
        if matches!(change, Change::Producer) {
            assert!(
                matches!(result, Err(Reject::Resolve(OutPointError::Unknown(point))) if point == input)
            );
            assert!(pool.store.point(&hash).1.is_none());
        } else {
            result.unwrap();
            let owner = pool.store.point(&hash).1.unwrap();
            assert!(owner.accepted().is_some());
            if matches!(change, Change::Predecessor) {
                assert_eq!(owner.arrival, successor.arrival);
            } else {
                assert_eq!(pool.store.snapshot().0, before + 1);
            }
        }
        assert!(pool.store.budget.active_is_empty_for_test());
        shutdown(&pool, JoinSet::new(), publisher).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_test_queue_retries_original_absence_before_duplicate() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let (pool, sink, _, _) = fixture();
    let transaction = fund(&pool, 9024);
    let hash = transaction.hash();
    let successor = entry(&pool.store, transaction.clone(), Source::Recovery);
    let inserted = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&inserted);
    let applying = Arc::downgrade(&pool);
    let target = hash.clone();
    let next = Arc::clone(&successor);
    *pool.store.before_commit.lock() = Some(Arc::new(move || {
        assert!(!observed.swap(true, Ordering::SeqCst));
        let pool = applying.upgrade().unwrap();
        pool.store.before_commit.lock().take();
        assert!(pool.store.point(&target).1.is_none());
        insert(&pool.store, Arc::clone(&next));
    }));
    let publisher = tokio::spawn(
        Arc::clone(&pool.store.outbox)
            .run(endpoints(sink, Callbacks::new()), CancellationToken::new()),
    );
    assert!(matches!(
        within(pool.enqueue_local_test(bounded(transaction))).await.unwrap(),
        Err(Reject::Duplicated(duplicate)) if duplicate == hash
    ));
    *pool.store.before_commit.lock() = None;
    assert!(inserted.load(Ordering::SeqCst));
    assert!(Arc::ptr_eq(&successor, &pool.store.point(&hash).1.unwrap()));
    assert!(matches!(successor.phase, Phase::Resolve));
    assert!(pool.store.budget.active_is_empty_for_test());
    shutdown(&pool, JoinSet::new(), publisher).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_test_submission_acknowledges_queue_before_background_validation() {
    let directory = tempfile::tempdir().unwrap();
    let recent = Arc::new(RecentReject::new(directory.path(), 100, 3600).unwrap());
    let (mut pool, sink, _, _) = fixture();
    Arc::get_mut(&mut pool).unwrap().recent = Some(Arc::clone(&recent));
    let valid = fund(&pool, 9014);
    let invalid = fund(&pool, 9015)
        .as_advanced_builder()
        .set_cell_deps(vec![])
        .build();
    let publisher = tokio::spawn(Arc::clone(&pool.store.outbox).run(
        Endpoints::new(
            Arc::new(DummyTxPoolNetwork),
            sink,
            Arc::new(Callbacks::new()),
            Some(recent),
            FeeEstimator::new_dummy(),
        ),
        CancellationToken::new(),
    ));
    // Start no verifier until both acknowledgements and queue observations are
    // complete. Resolution succeeds even though one script cannot be located.
    for transaction in [&valid, &invalid] {
        within(pool.enqueue_local_test(bounded(transaction.clone())))
            .await
            .unwrap()
            .unwrap();
        let queued = pool.store.point(&transaction.hash()).1.unwrap();
        assert!(matches!(queued.phase, Phase::Verify(_)));
        assert!(matches!(
            within(pool.enqueue_local_test(bounded(transaction.clone()))).await.unwrap(),
            Err(Reject::Duplicated(hash)) if hash == transaction.hash()
        ));
        assert!(Arc::ptr_eq(
            &queued,
            &pool.store.point(&transaction.hash()).1.unwrap()
        ));
    }
    assert_eq!(pool.pool_info().await.unwrap().verify_queue_size, 2);
    assert!(matches!(
        within(pool.test_accept(bounded(invalid.clone())))
            .await
            .unwrap(),
        Err(Reject::Verification(_))
    ));

    let mut tasks = JoinSet::new();
    tasks.spawn(Arc::clone(&pool).worker(WorkStage::Verify, 0));
    observe(&pool, &valid.hash(), |entry| entry.accepted().is_some()).await;
    within(async {
        loop {
            let changed = pool.store.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if pool.store.point(&invalid.hash()).1.is_none() {
                break;
            }
            assert!(!pool.is_faulted());
            changed.await;
        }
    })
    .await;
    let rejected = pool.transaction(&invalid.hash()).await.unwrap();
    assert!(
        matches!(rejected.tx_status, TxStatus::Rejected(reason) if reason.contains("ScriptNotFound"))
    );
    shutdown(&pool, tasks, publisher).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dependency_readers_follow_admission_order_including_prepared_reads() {
    use ckb_types::{
        core::{DepType, FeeRate},
        packed::{CellDep, OutPointVec},
        prelude::*,
    };

    let configuration = TxPoolConfig {
        min_rbf_rate: FeeRate::from_u64(1000),
        ..config()
    };
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let store = Store::new(chain_snapshot(), &configuration).unwrap();
    let (pool, sink, _) = Pool::with_store(
        configuration,
        store,
        Arc::new(RwLock::new(init_cache())),
        None,
        None,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let publisher = handle.spawn(
        Arc::clone(&pool.store.outbox)
            .run(endpoints(sink, Callbacks::new()), CancellationToken::new()),
    );

    // A direct dep, an expanded member and the group container must all be live.
    for (index, (dep_type, spend_group)) in [
        (DepType::Code, false),
        (DepType::DepGroup, false),
        (DepType::DepGroup, true),
    ]
    .into_iter()
    .enumerate()
    {
        let nonce = 91_000 + index as u32 * 10;
        let producer = funded_parent(nonce, 20_000_000_000);
        accept(&pool.store, producer.clone(), 1, 1, Status::Pending);
        let member = OutPoint::new(producer.hash(), 0);
        let group = funded_parent(nonce + 1, 20_000_000_000)
            .as_advanced_builder()
            .set_outputs_data(vec![
                OutPointVec::new_builder()
                    .push(member.clone())
                    .build()
                    .as_bytes()
                    .pack(),
            ])
            .build();
        accept(&pool.store, group.clone(), 1, 1, Status::Pending);
        let group_point = OutPoint::new(group.hash(), 0);
        let dependency = match dep_type {
            DepType::Code => member.clone(),
            DepType::DepGroup => group_point.clone(),
        };
        let spent = if spend_group { group_point } else { member };
        let candidate = fund(&pool, nonce + 2)
            .as_advanced_builder()
            .cell_dep(
                CellDep::new_builder()
                    .out_point(dependency)
                    .dep_type(dep_type)
                    .build(),
            )
            .build();
        // Establish validity before the spender commits; no worker timing is assumed.
        within(pool.test_accept(bounded(candidate.clone())))
            .await
            .unwrap()
            .unwrap();
        let earlier = fund(&pool, nonce + 3)
            .as_advanced_builder()
            .set_cell_deps(candidate.cell_deps_iter().collect())
            .build();
        within(pool.submit_local(bounded(earlier.clone())))
            .await
            .unwrap()
            .unwrap();
        // Finish verification and prepare admission before the spender wins.
        // Applying that old plan afterwards must not bypass its spent-cell check.
        let delayed = entry(&pool.store, candidate.clone(), Source::Local);
        let jobs::Resolution::Ready(resolved) =
            jobs::resolve(&pool.store, &delayed, &pool.config).unwrap()
        else {
            panic!("the unspent fixture resolves");
        };
        let verified = jobs::verify(
            &pool.store,
            &delayed,
            resolved,
            &pool.config,
            &pool.cache,
            &mut pool.commands.clone(),
            &pool.compute_background().await.unwrap(),
        )
        .await
        .unwrap();
        let spender = funded_tx(spent.clone(), 19_999_999_000);
        within(pool.submit_local(bounded(spender.clone())))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            membership::commit_admission(
                &pool.store,
                &delayed,
                None,
                &verified,
                &pool.config,
                membership::Admission::Commit,
            ),
            Err(Error::Stale)
        ));
        assert!(
            pool.store
                .point(&earlier.hash())
                .1
                .unwrap()
                .accepted()
                .is_some()
        );
        // Symmetric read-before-spend admission: a non-ancestor `cell_dep` reader arriving AFTER
        // a pool spender is valid (it can execute before the spender in a block,
        // or be retired if the spender confirms first).
        within(pool.test_accept(bounded(candidate.clone())))
            .await
            .unwrap()
            .unwrap();
        within(pool.submit_local(bounded(candidate.clone())))
            .await
            .unwrap()
            .unwrap();
        assert!(
            pool.store
                .point(&candidate.hash())
                .1
                .unwrap()
                .accepted()
                .is_some()
        );
        assert!(
            pool.store
                .point(&spender.hash())
                .1
                .unwrap()
                .accepted()
                .is_some()
        );

        // Strict-ancestor conflict: a descendant of `spender` (`spender ->_dep bad`)
        // reading `spent` via cell_dep/dep_group is always consensus-invalid and MUST
        // be rejected with `OutPointError::Dead(spent)`.
        let bad_descendant = funded_tx(OutPoint::new(spender.hash(), 0), 19_999_998_000)
            .as_advanced_builder()
            .set_cell_deps(candidate.cell_deps_iter().collect())
            .build();
        let before = pool.pool_info().await.unwrap();
        for dry_run in [true, false] {
            let result = within(async {
                if dry_run {
                    pool.test_accept(bounded(bad_descendant.clone())).await
                } else {
                    pool.submit_local(bounded(bad_descendant.clone())).await
                }
            })
            .await
            .unwrap();
            assert!(
                matches!(result, Err(Reject::Resolve(OutPointError::Dead(point))) if point == spent)
            );
            assert!(pool.store.point(&bad_descendant.hash()).1.is_none());
            let after = pool.pool_info().await.unwrap();
            assert_eq!(after.pending_size, before.pending_size);
            assert_eq!(after.orphan_size, 0);
            assert!(
                pool.store
                    .point(&spender.hash())
                    .1
                    .unwrap()
                    .accepted()
                    .is_some()
            );
        }
    }
    shutdown(&pool, JoinSet::new(), publisher).await;
}

#[cfg(feature = "internal")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn persistence_replay_serves_a_callback_query_before_startup_can_complete() {
    let directory = tempfile::tempdir().unwrap();
    let configuration = TxPoolConfig {
        persisted_data: directory.path().join("pool"),
        recent_reject: Default::default(),
        ..config()
    };
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let (mut builder, controller, _relay) = crate::service::TxPoolServiceBuilder::new(
        configuration.clone(),
        chain_snapshot(),
        None,
        Arc::new(RwLock::new(init_cache())),
        &handle,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let pool = builder.pool_for_test();
    let transaction = fund(&pool, 9014);
    crate::persisted::write_snapshot(
        &configuration.persisted_data,
        PersistenceSnapshot {
            accepted: vec![transaction.clone()],
            recovery: Vec::new(),
        },
    )
    .unwrap();
    let target = transaction.hash();
    let query = controller.clone();
    let (sent, mut received) = mpsc::unbounded_channel();
    builder.register_pending(Box::new(move |entry| {
        if entry.transaction.hash() == target {
            assert!(!query.service_started());
            assert_eq!(query.get_tx_pool_info().unwrap().pending_size, 2);
            sent.send(()).unwrap();
        }
    }));
    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    within(received.recv()).await.unwrap();
    within(async {
        while !controller.service_started() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    controller.stop();
    within(generation).await.unwrap();
    assert!(pool.persistence_eligible());
}

#[cfg(feature = "internal")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replay_query_unwind_is_counted_before_startup_and_faults_the_generation() {
    ckb_metrics::METRICS_SERVICE_ENABLED.set(true).unwrap();
    let failures = &ckb_metrics::handle().unwrap().ckb_tx_pool_pipeline_failures;
    let before = failures.handler_unwind.get();
    let directory = tempfile::tempdir().unwrap();
    let configuration = TxPoolConfig {
        persisted_data: directory.path().join("pool"),
        recent_reject: Default::default(),
        ..config()
    };
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let (mut builder, controller, _relay) = crate::service::TxPoolServiceBuilder::new(
        configuration.clone(),
        chain_snapshot(),
        None,
        Arc::new(RwLock::new(init_cache())),
        &handle,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let pool = builder.pool_for_test();
    let replayed = fund(&pool, 9_015);
    let preview = fund(&pool, 9_016);
    crate::persisted::write_snapshot(
        &configuration.persisted_data,
        PersistenceSnapshot {
            accepted: vec![replayed.clone()],
            recovery: Vec::new(),
        },
    )
    .unwrap();
    let path = configuration.persisted_data.with_extension("v2");
    let persisted = std::fs::read(&path).unwrap();
    let target = replayed.hash();
    let query = controller.clone();
    let hook_pool = Arc::clone(&pool);
    let (sent, mut received) = mpsc::unbounded_channel();
    let (release, held) = std::sync::mpsc::sync_channel(1);
    let held = Mutex::new(held);
    builder.register_pending(Box::new(move |entry| {
        if entry.transaction.hash() == target {
            assert!(!query.service_started());
            *hook_pool.store.before_commit.lock() = Some(Arc::new(|| {
                // Only the public preview handler unwinds. No Job or authority
                // guard is owned here, so the supervisor is the fault producer.
                panic!("injected replay query unwind");
            }));
            let result = query.test_accept_tx(preview.clone());
            *hook_pool.store.before_commit.lock() = None;
            sent.send(result).unwrap();
            // Replay cannot finish before its callback returns. Hold this
            // event until the test observes the replay supervisor's fault.
            held.lock().recv_timeout(Duration::from_secs(10)).unwrap();
        }
    }));
    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    assert!(within(received.recv()).await.unwrap().is_err());
    within(async {
        while !pool.is_faulted() {
            assert!(!controller.service_started());
            tokio::task::yield_now().await;
        }
    })
    .await;
    release.send(()).unwrap();
    within(generation).await.unwrap();

    assert_eq!(failures.handler_unwind.get(), before + 1);
    assert!(pool.is_stopped());
    assert!(!controller.service_started());
    assert!(controller.gate.is_closed());
    assert!(!pool.persistence_eligible());
    assert_eq!(std::fs::read(path).unwrap(), persisted);
}

#[tokio::test]
async fn pool_configuration_rejects_a_current_thread_runtime_before_spawning() {
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    assert!(matches!(
        Pool::new(
            config(),
            chain_snapshot(),
            &handle,
            Arc::new(RwLock::new(init_cache())),
            None,
            None,
            FeeEstimator::new_dummy()
        ),
        Err(Error::Full(FullReason::Other(
            "multi-thread runtime required"
        )))
    ));
}

#[test]
fn unusable_time_pipeline_and_per_job_policies_are_rejected_before_ownership() {
    let configs = [
        TxPoolConfig {
            max_tx_verify_time_ms: 0,
            ..config()
        },
        TxPoolConfig {
            max_tx_pool_size: usize::MAX,
            ..config()
        },
        TxPoolConfig {
            max_tx_verify_workers: usize::MAX,
            ..config()
        },
        TxPoolConfig {
            max_ancestors_count: 0,
            ..config()
        },
    ];
    let snapshot = chain_snapshot();
    for config in configs {
        assert!(Store::new(Arc::clone(&snapshot), &config).is_err());
    }
    assert!(
        crate::authority::budget::Limits::with_residency(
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claimed_worker_retains_rejection_under_remote_notice_pressure_while_trusted_work_progresses_and_shutdown_joins()
 {
    let (pool, sink, drain, handle) = fixture();
    let trusted = fund(&pool, 4090);
    let remote = funded_tx(OutPoint::new(tx(4091).hash(), 0), 20_000_000_000);
    let source = ingress::remote_source(94.into(), 1).unwrap();
    ingress::commit_ingress(&pool.store, Arc::new(remote.clone()), source).unwrap();
    let mut job = pool
        .store
        .pop(WorkStage::Resolve, WorkSelection::Any)
        .unwrap()
        .unwrap();
    let owner = Arc::clone(&job.entry);
    let mut reservations = Vec::new();
    for _ in 0..crate::constants::EFFECT_JOURNAL_REMOTE_MAX_BATCHES {
        reservations.push(
            pool.store
                .outbox
                .reserve(
                    vec![Effect::relay(TxVerificationResult::Reject {
                        tx_hash: tx(4092).hash(),
                    })],
                    Class::Remote,
                )
                .unwrap()
                .unwrap(),
        );
    }
    let settling = Arc::clone(&pool);
    let mut settlement = Box::pin(async move {
        settling
            .reject_job(
                &job,
                Reject::Full("retained result".into()),
                Premises::default(),
            )
            .await?;
        job.mark_handled();
        Ok::<(), Error>(())
    });
    assert!(
        settlement
            .as_mut()
            .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
            .is_pending()
    );
    assert!(Arc::ptr_eq(
        &pool.store.point(&remote.hash()).1.unwrap(),
        &owner
    ));
    assert!(matches!(
        pool.store.budget.active(source),
        Err(Error::Full(FullReason::Other("peer active work")))
    ));
    let settlement = tokio::spawn(settlement);
    let (_chain, chain) = mpsc::channel(2);
    let BackgroundHandles {
        workers: tasks,
        publisher,
        ..
    } = pool.start_background(
        &handle,
        endpoints(sink, Callbacks::new()),
        chain,
        &CancellationToken::new(),
    );
    assert!(
        within(pool.submit_local(bounded(trusted.clone())))
            .await
            .unwrap()
            .is_ok()
    );
    assert!(
        pool.store
            .point(&trusted.hash())
            .1
            .unwrap()
            .accepted()
            .is_some()
    );
    assert!(!settlement.is_finished());
    pool.stop();
    assert!(!settlement.is_finished());
    assert!(Arc::ptr_eq(
        &pool.store.point(&remote.hash()).1.unwrap(),
        &owner
    ));
    drop(reservations);
    within(settlement).await.unwrap().unwrap();
    assert!(pool.store.point(&remote.hash()).1.is_none());
    assert!(pool.store.budget.active(source).is_ok());
    shutdown(&pool, tasks, publisher).await;
    let mut released = false;
    while let Some(result) = drain.try_recv() {
        if matches!(result, TxVerificationResult::Reject { tx_hash } if tx_hash == remote.hash()) {
            released = true;
        }
    }
    assert!(released);
    assert!(!pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn one_runtime_worker_preserves_direct_verification_query_and_shutdown_progress() {
    let (pool, sink, _, handle) = fixture();
    let transaction = fund(&pool, 4093);
    let (_chain, chain) = mpsc::channel(2);
    let BackgroundHandles {
        workers: tasks,
        publisher,
        ..
    } = pool.start_background(
        &handle,
        endpoints(sink, Callbacks::new()),
        chain,
        &CancellationToken::new(),
    );
    assert!(
        within(pool.submit_local(bounded(transaction.clone())))
            .await
            .unwrap()
            .is_ok()
    );
    assert!(
        within(pool.pool_ids())
            .await
            .unwrap()
            .pending
            .contains(&transaction.hash())
    );
    shutdown(&pool, tasks, publisher).await;
}

async fn control_progress_while_sync_computation_is_at_capacity(workers: usize, capacity: usize) {
    let (pool, _, _, _) = fixture_with_config(TxPoolConfig {
        max_tx_verify_workers: workers,
        ..config()
    });
    assert_eq!(pool.cpu.available_permits(), capacity);
    let (entered, mut received) = mpsc::unbounded_channel();
    let mut releases = Vec::new();
    let mut tasks = JoinSet::new();
    for _ in 0..capacity {
        let pool = Arc::clone(&pool);
        let entered = entered.clone();
        let (release, wait) = std::sync::mpsc::sync_channel(1);
        releases.push(release);
        tasks.spawn(async move {
            let permit = pool.compute_background().await.unwrap();
            permit.run(|| {
                entered.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(10)).unwrap();
            });
        });
    }
    for _ in 0..capacity {
        within(received.recv()).await.unwrap();
    }
    assert_eq!(pool.cpu.available_permits(), 0);
    assert!(matches!(
        pool.try_direct_capacity(),
        Err(Error::Full(FullReason::Other("active computation")))
    ));
    let mut waiter = Box::pin(pool.compute_background());
    assert!(futures_util::poll!(waiter.as_mut()).is_pending());
    let control = Arc::clone(&pool);
    // Spawn onto a runtime worker: the test's own block_on thread is not the
    // spare executor whose progress this regression must establish.
    within(tokio::spawn(async move {
        control.pool_ids().await.unwrap();
        tokio::time::sleep(Duration::from_millis(1)).await;
        control.stop();
    }))
    .await
    .unwrap();
    assert!(pool.is_stopped());
    assert!(matches!(within(waiter).await, Err(Error::Closed)));
    for release in releases {
        release.send(()).unwrap();
    }
    while let Some(result) = within(tasks.join_next()).await {
        result.unwrap();
    }
    assert_eq!(pool.cpu.available_permits(), capacity);
    assert!(!pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_sync_compute_capacity_leaves_a_runtime_worker_for_query_and_stop() {
    control_progress_while_sync_computation_is_at_capacity(3, 4).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn configured_compute_capacity_still_preserves_runtime_progress() {
    control_progress_while_sync_computation_is_at_capacity(2, 3).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn zero_background_workers_preserve_direct_compute_capacity() {
    control_progress_while_sync_computation_is_at_capacity(0, 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_workers_preserve_runtime_progress_at_full_compute_capacity() {
    control_progress_while_sync_computation_is_at_capacity(2, 2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn one_worker_sync_compute_hands_off_for_query_and_stop() {
    control_progress_while_sync_computation_is_at_capacity(2, 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 18)]
async fn local_headroom_compute_uses_existing_active_slot_and_preserves_background_cap() {
    use super::super::budget::ConcurrencyPlan;

    let plan_13_19 = ConcurrencyPlan::derive(13, Some(19)).unwrap();
    assert_eq!(plan_13_19.bg_compute, 14);
    assert_eq!(plan_13_19.local_headroom, 2);
    assert_eq!(plan_13_19.active_jobs, 16);

    let plan_12_18 = ConcurrencyPlan::derive(12, Some(18)).unwrap();
    assert_eq!(plan_12_18.bg_compute, 13);
    assert_eq!(plan_12_18.local_headroom, 2);
    assert_eq!(plan_12_18.active_jobs, 15);

    let plan_13_18 = ConcurrencyPlan::derive(13, Some(18)).unwrap();
    assert_eq!(plan_13_18.bg_compute, 14);
    assert_eq!(plan_13_18.local_headroom, 1);
    assert_eq!(plan_13_18.active_jobs, 15);

    let plan_13_17 = ConcurrencyPlan::derive(13, Some(17)).unwrap();
    assert_eq!(plan_13_17.bg_compute, 14);
    assert_eq!(plan_13_17.local_headroom, 0);
    assert_eq!(plan_13_17.active_jobs, 15);

    let plan_3_4 = ConcurrencyPlan::derive(3, Some(4)).unwrap();
    assert_eq!(plan_3_4.bg_compute, 4);
    assert_eq!(plan_3_4.local_headroom, 0);
    assert_eq!(plan_3_4.active_jobs, 5);

    let plan_0_18 = ConcurrencyPlan::derive(0, Some(18)).unwrap();
    assert_eq!(plan_0_18.bg_compute, 1);
    assert_eq!(plan_0_18.local_headroom, 0);
    assert_eq!(plan_0_18.active_jobs, 2);

    let plan_0_2 = ConcurrencyPlan::derive(0, Some(2)).unwrap();
    assert_eq!(plan_0_2.bg_compute, 1);
    assert_eq!(plan_0_2.local_headroom, 0);
    assert_eq!(plan_0_2.active_jobs, 2);

    let snap = chain_snapshot();
    let handle = Handle::new(tokio::runtime::Handle::current(), None);

    // 1. With 18 runtime workers and W=13, keeping 3 non-compute cores grants
    //    1 local headroom permit inside the baseline W+2 active-job envelope.
    let (pool_13, _sink, _drain) = Pool::new(
        TxPoolConfig {
            max_tx_verify_workers: 13,
            ..config()
        },
        Arc::clone(&snap),
        &handle,
        Arc::new(RwLock::new(init_cache())),
        None,
        None,
        ckb_fee_estimator::FeeEstimator::new_dummy(),
    )
    .unwrap();
    assert_eq!(pool_13.cpu.available_permits(), 14);
    assert_eq!(
        pool_13
            .local_headroom_cpu
            .as_ref()
            .map(|sem| sem.available_permits()),
        Some(1)
    );
    assert_eq!(pool_13.store.budget.limits.concurrency.active_jobs, 15);

    // 2. With 18 runtime workers and W=12 (N >= bg + 5), the runtime grants
    //    both trusted local headroom permits and reserves the W+3 active slot.
    let (pool, _sink, _drain) = Pool::new(
        TxPoolConfig {
            max_tx_verify_workers: 12,
            ..config()
        },
        snap,
        &handle,
        Arc::new(RwLock::new(init_cache())),
        None,
        None,
        ckb_fee_estimator::FeeEstimator::new_dummy(),
    )
    .unwrap();
    assert_eq!(pool.cpu.available_permits(), 13);
    assert_eq!(
        pool.local_headroom_cpu
            .as_ref()
            .map(|sem| sem.available_permits()),
        Some(2)
    );
    assert_eq!(pool.store.budget.limits.concurrency.active_jobs, 15);

    // Background callers stay strictly bounded to `pool.cpu` (13 permits) and
    // cannot consume the 2 trusted local headroom permits.
    let mut bg = Vec::new();
    let mut bg_mem = Vec::new();
    for i in 0..13 {
        bg.push(pool.compute_background().await.unwrap());
        bg_mem.push(pool.store.budget.active(remote(i % 4, 1)).unwrap());
    }
    assert_eq!(pool.cpu.available_permits(), 0);
    let mut extra_bg = Box::pin(pool.compute_background());
    assert!(futures_util::poll!(extra_bg.as_mut()).is_pending());
    drop(extra_bg);

    // Local fast path can claim both reserved trusted headroom slots inside
    // `budget.limits.concurrency.active_jobs == W + 3` (15), and contends once occupied.
    let (local1_cpu, local1_mem) = pool
        .try_fast_direct_capacity()
        .ok()
        .expect("first trusted headroom slot");
    let (local2_cpu, local2_mem) = pool
        .try_fast_direct_capacity()
        .ok()
        .expect("second trusted headroom slot");
    assert!(matches!(
        pool.try_fast_direct_capacity(),
        Err(FastCapacityError::Contended)
    ));

    // Work that finished computation (dropped `cpu`) while still waiting to
    // settle continues holding its active-memory permit until actually dropped,
    // so new callers cannot exceed `active_jobs` even though a CPU slot freed.
    drop(local1_cpu);
    let epoch = pool.compute.capacity_epoch();
    assert!(matches!(
        pool.try_fast_direct_capacity(),
        Err(FastCapacityError::Contended)
    ));
    assert_eq!(pool.compute.capacity_epoch(), epoch);
    drop(local1_mem);
    assert_eq!(pool.compute.capacity_epoch(), epoch.wrapping_add(1));
    let local_reclaimed = pool
        .try_fast_direct_capacity()
        .ok()
        .expect("slot becomes available only after settling memory permit drops");
    drop((local2_cpu, local2_mem, local_reclaimed));

    // Suspending verification blocks local headroom as well as shared permits.
    pool.verification.suspend().unwrap();
    assert!(matches!(
        pool.try_fast_direct_capacity(),
        Err(FastCapacityError::Suspended)
    ));
    pool.verification.resume().unwrap();
    drop((bg, bg_mem));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_worker_low_concurrency_preserves_proposal_queue_capacity_under_64kib_pipeline() {
    let cfg = TxPoolConfig {
        max_tx_verify_workers: 0,
        ..config()
    };
    let snap = chain_snapshot();
    let handle = Handle::new(tokio::runtime::Handle::current(), None);

    // 1. Default 384 MB pipeline with W=0 and 2 runtime workers retains the
    //    baseline W+2 active budget (192 MB queued residency, not 96 MB).
    let (default_pool, _sink, _drain) = Pool::new(
        cfg.clone(),
        Arc::clone(&snap),
        &handle,
        Arc::new(RwLock::new(init_cache())),
        None,
        None,
        ckb_fee_estimator::FeeEstimator::new_dummy(),
    )
    .unwrap();
    assert_eq!(default_pool.store.budget.limits.concurrency.active_jobs, 2);
    assert_eq!(default_pool.store.budget.limits.pipeline.bytes, 192_000_000);
    assert!(default_pool.local_headroom_cpu.is_none());

    // 2. Same service proposal ingress under a 64 KiB pipeline with W=0 and
    //    2 Tokio workers retains at least 8 of 48 valid proposals.
    let limits = super::super::budget::Limits::with_residency_for_runtime(
        &cfg,
        snap.consensus(),
        crate::constants::ResidencyLimits {
            accepted: 32_000_000,
            pipeline: 64 * 1024,
        },
        Some(2),
    )
    .unwrap();
    assert_eq!(limits.concurrency.active_jobs, 2);
    assert_eq!(limits.pipeline.bytes, 32 * 1024);
    let store = Store::with_limits(Arc::clone(&snap), &cfg, limits).unwrap();
    let (pool, sink, _drain) = Pool::with_store(
        cfg,
        store,
        Arc::new(RwLock::new(init_cache())),
        None,
        None,
        ckb_fee_estimator::FeeEstimator::new_dummy(),
    )
    .unwrap();
    let signal = CancellationToken::new();
    let (_chain_tx, chain_rx) = mpsc::channel(4);
    let BackgroundHandles {
        workers: mut tasks,
        publisher,
        ..
    } = pool.start_background(
        &handle,
        endpoints(sink, Callbacks::new()),
        chain_rx,
        &signal,
    );

    let mut proposals = Vec::with_capacity(48);
    for nonce in 0..48u32 {
        let transaction = funded_tx(OutPoint::new(tx(80_000 + nonce).hash(), 0), 20_000_000_000);
        proposals.push(bounded(transaction));
    }
    pool.submit_proposal_batch(proposals).await.unwrap();
    let retained = pool.owner_hashes().len();
    assert!(
        retained >= 8,
        "expected at least 8 retained proposals under 64 KiB pipeline with W=0, got {retained}"
    );

    pool.stop();
    while let Some(joined) = tasks.join_next().await {
        joined.unwrap().unwrap();
    }
    pool.close_outbox();
    publisher.await.unwrap().unwrap();
    assert!(!pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selected_resolution_requeues_once_when_only_the_view_changes() {
    let (pool, _, _, _) = fixture();
    let original = entry(&pool.store, tx(4094), Source::Local);
    insert(&pool.store, Arc::clone(&original));
    let mut selected = pool
        .store
        .pop(WorkStage::Resolve, WorkSelection::Any)
        .unwrap()
        .unwrap();
    install_snapshot(&pool.store, pool.store.snapshot().1, Vec::new()).unwrap();
    assert!(selected.current());
    assert!(
        pool.store
            .pop(WorkStage::Resolve, WorkSelection::Any)
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        pool.store
            .check_premises(selected.view, &Premises::default()),
        Err(Error::Stale)
    ));
    within(pool.requeue(&selected)).await.unwrap();
    selected.mark_handled();
    let successor = pool
        .store
        .pop(WorkStage::Resolve, WorkSelection::Any)
        .unwrap()
        .unwrap();
    assert!(!Arc::ptr_eq(&successor.entry, &original));
    assert_eq!(successor.view, pool.store.snapshot().0);
    assert!(
        pool.store
            .pop(WorkStage::Resolve, WorkSelection::Any)
            .unwrap()
            .is_none()
    );
    chain::commit_clear(&pool.store, ClearScope::All).unwrap();
    drop((selected, successor));
    assert!(!pool.is_faulted());
    assert!(!pool.store.budget.faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requeue_completes_across_concurrent_chain_changes_even_during_stop() {
    for stop in [false, true] {
        let (pool, _, _, _) = fixture();
        let original = entry(&pool.store, tx(4095), remote(1, 1));
        insert(&pool.store, Arc::clone(&original));
        let mut selected = pool
            .store
            .pop(WorkStage::Resolve, WorkSelection::Any)
            .unwrap()
            .unwrap();
        let applying = Arc::downgrade(&pool);
        let fired = std::sync::atomic::AtomicBool::new(false);
        *pool.store.before_commit.lock() = Some(Arc::new(move || {
            if !fired.swap(true, std::sync::atomic::Ordering::SeqCst) {
                let pool = applying.upgrade().unwrap();
                for _ in 0..3 {
                    let command = ChainReorgArgs::for_test(
                        Default::default(),
                        Default::default(),
                        pool.store.snapshot().1,
                    );
                    chain::commit_reconcile(&pool.store, &command, &pool.config).unwrap();
                }
                if stop {
                    pool.stop();
                }
            }
        }));

        within(pool.requeue(&selected)).await.unwrap();
        *pool.store.before_commit.lock() = None;
        assert!(!selected.current());
        assert_eq!(pool.store.snapshot().0, selected.view + 3);
        let successor = pool.store.point(&original.hash()).1.unwrap();
        assert!(matches!(successor.phase, Phase::Resolve));
        assert_eq!(successor.source, original.source);
        assert_eq!(successor.arrival, original.arrival);
        assert_eq!(pool.store.capture_summary().queued, 1);
        assert!(!pool.store.budget.active_is_empty_for_test());
        selected.mark_handled();
        drop(selected);
        assert!(pool.store.budget.active_is_empty_for_test());
        assert!(!pool.is_faulted());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requeue_preserves_a_concurrent_successor_or_removal() {
    for remove in [false, true] {
        let (pool, _, _, _) = fixture();
        let original = entry(&pool.store, tx(4096), remote(1, 1));
        insert(&pool.store, Arc::clone(&original));
        let mut selected = pool
            .store
            .pop(WorkStage::Resolve, WorkSelection::Any)
            .unwrap()
            .unwrap();
        let successor = if remove {
            None
        } else {
            Some(original.with_source(Source::Recovery))
        };
        let applying = Arc::downgrade(&pool);
        let next = successor.clone();
        *pool.store.before_commit.lock() = Some(Arc::new(move || {
            let pool = applying.upgrade().unwrap();
            *pool.store.before_commit.lock() = None;
            commit_edits(
                &pool.store,
                vec![OwnerEdit::new(
                    original.hash_bytes(),
                    Some(Arc::clone(&original)),
                    next.clone(),
                )],
                Vec::new(),
            )
            .unwrap();
        }));

        within(pool.requeue(&selected)).await.unwrap();
        assert!(!selected.current());
        if let Some(successor) = successor {
            let current = pool.store.point(&successor.hash()).1.unwrap();
            assert!(Arc::ptr_eq(&current, &successor));
            assert_eq!(pool.store.capture_summary().queued, 1);
        } else {
            assert!(pool.store.point(&selected.entry.hash()).1.is_none());
            assert_eq!(pool.store.capture_summary().queued, 0);
        }
        selected.mark_handled();
        drop(selected);
        assert!(pool.store.budget.active_is_empty_for_test());
        assert!(!pool.is_faulted());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn legal_ingress_pressure_releases_remote_filter_without_ban_or_generation_loss() {
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let configuration = config();
    let store = store_with_pipeline_limit(chain_snapshot(), &configuration, 1_000_000);
    let (pool, sink, drain) = Pool::with_store(
        configuration,
        store,
        Arc::new(RwLock::new(init_cache())),
        None,
        None,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let transaction = funded_tx(OutPoint::new(tx(4200).hash(), 0), 20_000_000_000)
        .as_advanced_builder()
        .set_inputs(
            (0..128)
                .map(|n| {
                    ckb_types::packed::CellInput::new(OutPoint::new(tx(4201 + n).hash(), 0), 0)
                })
                .collect(),
        )
        .build();
    let (_chain, chain) = mpsc::channel(2);
    let BackgroundHandles {
        workers: tasks,
        publisher,
        ..
    } = pool.start_background(
        &handle,
        endpoints(sink, Callbacks::new()),
        chain,
        &CancellationToken::new(),
    );
    within(pool.submit_remote(bounded(transaction.clone()), 1, 97.into()))
        .await
        .unwrap();
    assert!(pool.store.point(&transaction.hash()).1.is_none());
    assert!(!pool.store.peer_banned(97.into()));
    assert!(
        matches!(drain.try_recv(), Some(TxVerificationResult::Reject { tx_hash }) if tx_hash == transaction.hash())
    );
    assert!(!pool.is_faulted());
    shutdown(&pool, tasks, publisher).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peer_pressure_refuses_rbf_without_losing_victim_and_same_peer_retry_succeeds() {
    let records = capture_rejections();
    let configuration = TxPoolConfig {
        min_rbf_rate: ckb_types::core::FeeRate::from_u64(1000),
        ..config()
    };
    let store = store_with_pipeline_limit(chain_snapshot(), &configuration, 1_000_000);
    let (pool, sink, drain) = Pool::with_store(
        configuration,
        store,
        Arc::new(RwLock::new(init_cache())),
        None,
        None,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let victim = fund(&pool, 4300);
    let replacement = funded_tx(victim.input_pts_iter().next().unwrap(), 19_999_990_000);
    let publisher = tokio::spawn(
        Arc::clone(&pool.store.outbox)
            .run(endpoints(sink, Callbacks::new()), CancellationToken::new()),
    );
    let cycles = within(pool.submit_local(bounded(victim.clone())))
        .await
        .unwrap()
        .unwrap()
        .cycles;
    let victim_owner = pool.store.point(&victim.hash()).1.unwrap();
    let mut expected_ok = BTreeSet::from([
        (victim.input_pts_iter().next().unwrap().tx_hash(), None),
        (victim.hash(), None),
    ]);
    let peer = PeerIndex::from(97);
    let mut queued = Vec::new();
    let mut first_refused = None;
    // No computation workers exist yet. The real same-peer raw queue reaches
    // its fixed quota deterministically; only the publisher can make progress.
    for nonce in 4301..4429 {
        let transaction = fund(&pool, nonce);
        expected_ok.insert((transaction.input_pts_iter().next().unwrap().tx_hash(), None));
        within(pool.submit_remote(bounded(transaction.clone()), cycles, peer))
            .await
            .unwrap();
        if pool.store.point(&transaction.hash()).1.is_none() {
            first_refused = Some(transaction.hash());
            break;
        }
        queued.push(transaction);
    }
    let first_refused = first_refused.expect("bounded same-peer queue reaches its quota");
    assert!(!queued.is_empty());
    let before = pool.store.owner_usage();
    within(pool.submit_remote(bounded(replacement.clone()), cycles, peer))
        .await
        .unwrap();
    assert!(pool.store.point(&replacement.hash()).1.is_none());
    assert!(Arc::ptr_eq(
        &pool.store.point(&victim.hash()).1.unwrap(),
        &victim_owner
    ));
    assert_eq!(pool.store.owner_usage(), before);
    assert!(!pool.store.peer_banned(peer));
    {
        let records = records.lock();
        assert_eq!(records.len(), 2);
        let refusal = records
            .iter()
            .find(|record| record["hash"] == diagnostic_hash(&replacement.hash()))
            .unwrap();
        assert_eq!(refusal["event"], "committed_rejection");
        assert_eq!(refusal["reason"], "Full(\"peer pipeline\")");
        assert_eq!(refusal["stage"], "ingress");
        assert_eq!(refusal["peer"], peer.value());
        let account = refusal["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|account| account["account"] == "peer")
            .unwrap();
        assert_eq!(account["usage"]["items"], queued.len());
        assert!(account["usage"]["bytes"].as_u64().unwrap() > 0);
        assert!(
            account["usage"]["bytes"].as_u64().unwrap()
                <= account["limit"]["bytes"].as_u64().unwrap()
        );
    }

    let mut tasks = JoinSet::new();
    tasks.spawn(Arc::clone(&pool).worker(WorkStage::Resolve, 0));
    tasks.spawn(Arc::clone(&pool).worker(WorkStage::Verify, 0));
    let mut expected_rejects = BTreeSet::from([first_refused, replacement.hash()]);
    for transaction in queued {
        // Resolution can itself exceed the still-full peer quota. Settle all
        // actual terminals before retrying; raw ingress is not acceptance.
        within(async {
            loop {
                let changed = pool.store.changed.notified();
                if pool
                    .store
                    .point(&transaction.hash())
                    .1
                    .as_deref()
                    .is_none_or(|entry| entry.accepted().is_some())
                {
                    break;
                }
                changed.await;
            }
        })
        .await;
        if pool.store.point(&transaction.hash()).1.is_some() {
            expected_ok.insert((transaction.hash(), Some(peer)));
        } else {
            expected_rejects.insert(transaction.hash());
        }
    }
    within(pool.submit_remote(bounded(replacement.clone()), cycles, peer))
        .await
        .unwrap();
    observe(&pool, &replacement.hash(), |entry| {
        entry.accepted().is_some()
    })
    .await;
    within(async {
        loop {
            let room = pool.store.outbox.room.notified();
            if pool.store.outbox.idle_for_test() {
                break;
            }
            room.await;
        }
    })
    .await;
    expected_ok.insert((replacement.hash(), Some(peer)));
    {
        let records = records.lock();
        let mut diagnosed = BTreeSet::new();
        for record in records.iter() {
            assert_eq!(record["reason"], "Full(\"peer pipeline\")");
            assert_eq!(record["peer"], peer.value());
            assert!(diagnosed.insert(record["hash"].as_str().unwrap().to_owned()));
        }
        assert_eq!(
            diagnosed,
            expected_rejects.iter().map(diagnostic_hash).collect()
        );
    }
    // The successful replacement now evicts the accepted victim. That normal
    // callback/relay event must not be logged as a refused replacement.
    expected_rejects.insert(victim.hash());
    let mut ok = BTreeSet::new();
    let mut rejected = BTreeSet::new();
    while let Some(result) = drain.try_recv() {
        match result {
            TxVerificationResult::Ok {
                tx_hash,
                original_peer,
            } => assert!(ok.insert((tx_hash, original_peer))),
            TxVerificationResult::Reject { tx_hash } => assert!(rejected.insert(tx_hash)),
            other => panic!("unexpected terminal: {other:?}"),
        }
    }
    assert_eq!(ok, expected_ok);
    assert_eq!(rejected, expected_rejects);
    assert!(!pool.store.peer_banned(peer));
    drop(victim_owner);
    within(pool.clear(ClearScope::All)).await.unwrap();
    shutdown(&pool, tasks, publisher).await;
    pool.store.assert_empty_for_test();
    assert!(pool.store.budget.active_is_empty_for_test());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn committed_chain_reconciliation_publishes_detached_uncle_candidates() {
    use ckb_types::core::BlockBuilder;
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let snapshot = template_snapshot_with_child(Some(200));
    let assembler = BlockAssembler::new(template_config(800), Arc::clone(&snapshot)).unwrap();
    let store = store_with_pipeline_limit(Arc::clone(&snapshot), &config(), 64_000_000);
    let (pool, sink, _drain) = Pool::with_store(
        config(),
        store,
        Arc::new(RwLock::new(init_cache())),
        Some(assembler),
        None,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let (_chain, chain) = mpsc::channel(2);
    let BackgroundHandles {
        workers: tasks,
        publisher,
        ..
    } = pool.start_background(
        &handle,
        endpoints(sink, Callbacks::new()),
        chain,
        &CancellationToken::new(),
    );
    let detached = BlockBuilder::default()
        .number(1)
        .parent_hash(snapshot.consensus().genesis_block().hash())
        .timestamp(201)
        .compact_target(snapshot.tip_header().compact_target())
        .epoch(snapshot.epoch_ext().number_with_fraction(1))
        .build();
    let command = ChainReorgArgs::for_test([detached.clone()].into(), Default::default(), snapshot);
    pool.reconcile(&command).await.unwrap();
    let template = pool.template.as_ref().unwrap();
    within(async {
        loop {
            let output = template
                .read(tokio::time::Instant::now() + crate::constants::BLOCK_TEMPLATE_TIMEOUT)
                .await
                .unwrap();
            if output
                .uncles
                .iter()
                .any(|uncle| uncle.hash == detached.hash().into())
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(!pool.is_faulted());
    shutdown(&pool, tasks, publisher).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_templates_use_current_work_or_return_to_their_ordinary_slot() {
    use crate::service::{RequestGate, TxPoolServiceBuilder};

    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let (builder, mut client, _relay) = TxPoolServiceBuilder::new(
        config(),
        template_snapshot_with_child(None),
        Some(template_config(60_000)),
        Arc::new(RwLock::new(init_cache())),
        &handle,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let pool = builder.pool_for_test();
    client.gate = RequestGate::new(2, 2);
    let request = || {
        let client = client.clone();
        tokio::task::spawn_blocking(move || client.get_block_template(None, None, None))
    };

    // Before startup completes, a public template request acquires an ordinary
    // permit and waits for `gate.open()` instead of reading pre-replay state.
    let _held_one = client.gate.try_reserve_ordinary().unwrap();
    let startup = request();
    within(async {
        while client.gate.ordinary_available() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(
        client
            .get_block_template(None, None, None)
            .unwrap_err()
            .to_string()
            .contains("no available capacity")
    );
    let driver = Arc::clone(pool.template.as_ref().unwrap()).run();
    tokio::pin!(driver);
    assert!(futures_util::poll!(driver.as_mut()).is_pending());
    client.gate.open();
    let first = within(startup).await.unwrap().unwrap().unwrap().work_id;
    drop(_held_one);
    assert_eq!(client.gate.ordinary_available(), 2);

    // Once a current template is published, public callers still obey ordinary
    // admission capacity and drain tracking, while nested callbacks keep their
    // isolated callback-read capability even when external lanes are saturated.
    let _full_ordinary_1 = client.gate.try_reserve_ordinary().unwrap();
    let full_ordinary_2 = client.gate.try_reserve_ordinary().unwrap();
    let _full_read_1 = client.gate.try_reserve_read().unwrap();
    let _full_read_2 = client.gate.try_reserve_read().unwrap();
    assert!(
        within(request())
            .await
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("no available capacity")
    );
    let cb_client = client.clone();
    let cb_template = within(tokio::task::spawn_blocking(move || {
        crate::callback::with_callback_context(|| cb_client.get_block_template(None, None, None))
    }))
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    assert_eq!(cb_template.work_id, first);

    // Releasing one ordinary slot admits the hot template hit even while
    // external read slots remain saturated.
    drop(full_ordinary_2);
    let template = within(request()).await.unwrap().unwrap().unwrap();
    assert_eq!(template.work_id, first);
    assert_eq!(client.gate.ordinary_available(), 1);
    pool.stop();
    within(driver).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_parent_wait_and_request_commit_together_after_notice_pressure() {
    let (pool, sink, drain, _) = fixture();
    let missing = OutPoint::new(tx(4100).hash(), 0);
    let transaction = funded_tx(missing.clone(), 20_000_000_000);
    let source = ingress::remote_source(196.into(), 1).unwrap();
    ingress::commit_ingress(&pool.store, Arc::new(transaction.clone()), source).unwrap();
    let mut job = pool
        .store
        .pop(WorkStage::Resolve, WorkSelection::Any)
        .unwrap()
        .unwrap();
    let working = Arc::clone(&job.entry);
    let reservations: Vec<_> = (0..crate::constants::EFFECT_JOURNAL_REMOTE_MAX_BATCHES)
        .map(|_| {
            pool.store
                .outbox
                .reserve(
                    vec![Effect::relay(TxVerificationResult::Reject {
                        tx_hash: tx(4101).hash(),
                    })],
                    Class::Remote,
                )
                .unwrap()
                .unwrap()
        })
        .collect();
    let cpu = pool.compute_background().await.unwrap();
    let mut settle = Box::pin(pool.resolve_job(&job, cpu));
    assert!(
        settle
            .as_mut()
            .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
            .is_pending()
    );
    assert!(Arc::ptr_eq(
        &working,
        &pool.store.point(&transaction.hash()).1.unwrap()
    ));
    assert!(drain.try_recv().is_none());
    assert!(matches!(
        pool.store.budget.active(source),
        Err(Error::Full(FullReason::Other("peer active work")))
    ));
    drop(reservations);
    within(settle).await.unwrap();
    job.mark_handled();
    let waiting = pool.store.point(&transaction.hash()).1.unwrap();
    assert!(
        matches!(&waiting.phase, Phase::Waiting(keys) if keys == &std::collections::BTreeSet::from([missing.clone()]))
    );
    drop(job); // The worker releases its active frame after the terminal returns.
    assert!(pool.store.budget.active(source).is_ok());
    pool.close_outbox();
    within(
        Arc::clone(&pool.store.outbox)
            .run(endpoints(sink, Callbacks::new()), CancellationToken::new()),
    )
    .await
    .unwrap();
    assert!(
        matches!(drain.try_recv(), Some(TxVerificationResult::UnknownParents { peer, parents }) if peer == 196.into() && parents == std::collections::HashSet::from([missing.tx_hash()]))
    );
    assert!(drain.try_recv().is_none());
    pool.stop();
    assert!(!pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_non_contextual_rejection_preserves_empty_membership_for_send_and_dry_run() {
    let (pool, sink, _, _) = fixture();
    let publisher = tokio::spawn(
        Arc::clone(&pool.store.outbox)
            .run(endpoints(sink, Callbacks::new()), CancellationToken::new()),
    );
    let invalid = funded_tx(OutPoint::new(tx(4102).hash(), 0), 20_000_000_000)
        .as_advanced_builder()
        .version(1u32)
        .build();
    // Resource refusal can precede validation in a nonwaiting dry-run. Hold
    // every compute slot so that this premise is independent of runtime size.
    let mut occupied = Vec::new();
    for _ in 0..pool.cpu.available_permits() {
        occupied.push(pool.compute_background().await.unwrap());
    }
    let refused = within(pool.test_accept(bounded(invalid.clone())))
        .await
        .unwrap();
    assert!(matches!(refused, Err(Reject::Full(ref reason)) if reason == "active computation"));
    assert!(pool.store.capture_all().owners.is_empty());
    drop(occupied);
    for dry_run in [true, false] {
        let result = within(async {
            if dry_run {
                pool.test_accept(bounded(invalid.clone())).await
            } else {
                pool.submit_local(bounded(invalid.clone())).await
            }
        })
        .await
        .unwrap();
        assert!(
            matches!(result, Err(Reject::Verification(_))),
            "dry_run={dry_run}, actual={result:?}"
        );
        assert!(pool.store.capture_all().owners.is_empty());
        assert!(pool.store.budget.active(Source::Local).is_ok());
    }
    assert!(matches!(
        within(pool.enqueue_local_test(bounded(invalid)))
            .await
            .unwrap(),
        Err(Reject::Verification(_))
    ));
    assert!(pool.store.capture_all().owners.is_empty());
    pool.stop();
    pool.close_outbox();
    within(publisher).await.unwrap().unwrap();
    assert!(pool.persistence_eligible());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_limit_diagnostics_do_not_wait_for_capacity_events() {
    let (pool, _, _, _) = fixture();
    for reason in [
        "notice outbox",
        "chain transition",
        "pipeline",
        "replacement history",
    ] {
        let mut attempts = 0;
        let result = within(pool.commit_attempt::<()>(|| {
            attempts += 1;
            Err(Error::Full(reason.into()))
        }))
        .await;
        assert!(matches!(result, Err(Error::Full(FullReason::Other(value))) if value == reason));
        assert_eq!(attempts, 1);
    }
    pool.stop();
    pool.close_outbox();
    assert!(pool.persistence_eligible());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_replacement_history_reenters_through_verified_recovery() {
    let directory = tempfile::tempdir().unwrap();
    let configuration = TxPoolConfig {
        persisted_data: directory.path().join("pool"),
        min_rbf_rate: ckb_types::core::FeeRate::from_u64(1000),
        ..config()
    };
    let store = store_with_pipeline_limit(chain_snapshot(), &configuration, 64_000_000);
    let (pool, sink, _) = Pool::with_store(
        configuration.clone(),
        store,
        Arc::new(RwLock::new(init_cache())),
        None,
        None,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let transaction = fund(&pool, 6403);
    let replacement = funded_tx(transaction.input_pts_iter().next().unwrap(), 19_999_990_000);
    let publisher = tokio::spawn(
        Arc::clone(&pool.store.outbox)
            .run(endpoints(sink, Callbacks::new()), CancellationToken::new()),
    );
    within(pool.submit_local(bounded(transaction.clone())))
        .await
        .unwrap()
        .unwrap();
    within(pool.submit_local(bounded(replacement.clone())))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        pool.store.point(&transaction.hash()).1.unwrap().phase,
        Phase::Replaced(_)
    ));
    within(pool.save()).await.unwrap();
    let saved = crate::persisted::load_persistence_snapshot(&configuration).unwrap();
    assert!(
        saved
            .accepted
            .iter()
            .any(|tx| tx.hash() == replacement.hash())
    );
    assert!(
        !saved
            .accepted
            .iter()
            .any(|tx| tx.hash() == transaction.hash())
    );
    assert_eq!(saved.recovery.len(), 1);
    assert_eq!(saved.recovery[0].hash(), transaction.hash());
    pool.stop();
    pool.close_outbox();
    within(publisher).await.unwrap().unwrap();
    assert!(pool.persistence_eligible());

    let (restored, sink, _, _) = fixture();
    // Restore the fixture funding output, then check both outcomes for the
    // saved recovery body. No historical acceptance is installed.
    fund(&restored, 6403);
    let publisher = tokio::spawn(
        Arc::clone(&restored.store.outbox)
            .run(endpoints(sink, Callbacks::new()), CancellationToken::new()),
    );
    let blocked = within(
        restored.replay(
            PersistenceSnapshot {
                accepted: vec![replacement.clone()],
                recovery: saved.recovery.clone(),
            }
            .prepare_replay()
            .unwrap(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(blocked, (1, 1));
    assert!(restored.store.point(&transaction.hash()).1.is_none());
    assert!(
        within(restored.remove_local(&replacement.hash()))
            .await
            .unwrap()
            .unwrap()
    );
    let result = within(
        restored.replay(
            PersistenceSnapshot {
                accepted: Vec::new(),
                recovery: saved.recovery,
            }
            .prepare_replay()
            .unwrap(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(result, (1, 0));
    let accepted = restored.store.point(&transaction.hash()).1.unwrap();
    assert!(accepted.accepted().unwrap().scripts.cycles() > 0);
    restored.stop();
    restored.close_outbox();
    within(publisher).await.unwrap().unwrap();
    assert!(restored.persistence_eligible());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn save_omits_chain_spent_history_without_losing_live_recovery() {
    use crate::authority::model::RecoveryTriggers;
    use ckb_store::ChainStore;
    use ckb_test_chain_utils::{always_success_consensus, create_always_success_out_point};
    use ckb_types::{core::DepType, packed::CellDep, prelude::*};

    let directory = tempfile::tempdir().unwrap();
    let configuration = TxPoolConfig {
        persisted_data: directory.path().join("pool"),
        ..config()
    };
    let (pool, _, _, _) = fixture_with_config(configuration.clone());
    let (chain, live) = chain_store(Arc::new(always_success_consensus()));
    let point = create_always_success_out_point();
    assert!(live.have_cell(&point));
    assert!(live.transaction_exists(&point.tx_hash()));
    install_snapshot(&pool.store, Arc::clone(&live), vec![]).unwrap();

    let history = |nonce, input: OutPoint| {
        let tx = spend(nonce, std::slice::from_ref(&input), &[]);
        let owner = entry(&pool.store, tx, Source::Recovery);
        insert(&pool.store, Arc::clone(&owner));
        let triggers = RecoveryTriggers::BlockedDependencies([input].into());
        replace(&pool.store, owner, Phase::Replaced(triggers))
    };
    let old = history(6404, point.clone());
    let child = history(6405, OutPoint::new(old.hash(), 0));
    // The raw body names the group. Only the recovery trigger names the member.
    let group_reader = |nonce, member| {
        let group = CellDep::new_builder()
            .out_point(OutPoint::new(tx(nonce).hash(), 0))
            .dep_type(DepType::DepGroup)
            .build();
        let body = output_tx(nonce)
            .as_advanced_builder()
            .cell_dep(group)
            .build();
        let reader = entry(&pool.store, body, Source::Recovery);
        insert(&pool.store, Arc::clone(&reader));
        replace(
            &pool.store,
            reader,
            Phase::Replaced(RecoveryTriggers::BlockedDependencies([member].into())),
        )
    };
    let reader = group_reader(6407, point.clone());
    let indirect = group_reader(6408, OutPoint::new(child.hash(), 0));
    let active = entry(
        &pool.store,
        spend(6406, std::slice::from_ref(&point), &[]),
        Source::Recovery,
    );
    insert(&pool.store, Arc::clone(&active));

    within(pool.save()).await.unwrap();
    let saved = crate::persisted::load_persistence_snapshot(&configuration).unwrap();
    assert_eq!(saved.recovery.len(), 5);

    let write = chain.store().begin_transaction();
    write.delete_cells(std::iter::once(point.clone())).unwrap();
    write.commit().unwrap();
    let spent = Arc::new(Snapshot::new(
        live.tip_header().clone(),
        live.total_difficulty().clone(),
        live.epoch_ext().clone(),
        chain.store().get_snapshot(),
        Default::default(),
        live.cloned_consensus(),
    ));
    assert!(!spent.have_cell(&point));
    assert!(spent.transaction_exists(&point.tx_hash()));
    install_snapshot(&pool.store, spent, vec![]).unwrap();
    let expected = vec![active.transaction.as_ref().clone()];
    // Store iteration can put a reader before its transitive producer.
    let mut captured = pool.store.capture_all();
    captured
        .owners
        .sort_by_key(|entry| !Arc::ptr_eq(entry, &indirect));
    let saved =
        persistence::persistence_snapshot(captured, configuration.max_ancestors_count).unwrap();
    assert_eq!(saved.recovery, expected);

    within(pool.save()).await.unwrap();
    let saved = crate::persisted::load_persistence_snapshot(&configuration).unwrap();
    assert_eq!(saved.recovery, expected);
    // The captured cut only governs the file. A detach can still revive history.
    for owner in [old, child, reader, indirect] {
        assert!(Arc::ptr_eq(
            &owner,
            &pool.store.point(&owner.hash()).1.unwrap()
        ));
    }
    install_snapshot(&pool.store, live, vec![]).unwrap();
    within(pool.save()).await.unwrap();
    let saved = crate::persisted::load_persistence_snapshot(&configuration).unwrap();
    assert_eq!(saved.recovery.len(), 5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_save_reports_a_disk_write_failure() {
    let directory = tempfile::tempdir().unwrap();
    let configuration = TxPoolConfig {
        persisted_data: directory.path().join("pool"),
        ..config()
    };
    std::fs::create_dir(configuration.persisted_data.with_extension("v2")).unwrap();
    let store = store_with_pipeline_limit(chain_snapshot(), &configuration, 64_000_000);
    let (pool, _, _) = Pool::with_store(
        configuration,
        store,
        Arc::new(RwLock::new(init_cache())),
        None,
        None,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let error = pool.save().await.unwrap_err();
    assert!(error.to_string().contains("Failed to rename temp file"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persistence_save_and_replay_recovers_dep_group_member_across_all_orders() {
    use ckb_types::{
        core::DepType,
        packed::{CellDep, OutPointVec},
        prelude::*,
    };

    let directory = tempfile::tempdir().unwrap();
    let configuration = TxPoolConfig {
        persisted_data: directory.path().join("pool_dep_group"),
        ..config()
    };
    let store = store_with_pipeline_limit(chain_snapshot(), &configuration, 64_000_000);
    let (pool, _, _) = Pool::with_store(
        configuration.clone(),
        store,
        Arc::new(RwLock::new(init_cache())),
        None,
        None,
        FeeEstimator::new_dummy(),
    )
    .unwrap();

    // Three independent funding roots, accepted so they save in the accepted partition.
    let member_m = fund(&pool, 6901);
    let group_seed = fund(&pool, 6902);
    let reader_seed = fund(&pool, 6903);

    let group_data = OutPointVec::new_builder()
        .push(OutPoint::new(member_m.hash(), 0))
        .build()
        .as_bytes();
    let group_g = group_seed
        .as_advanced_builder()
        .set_outputs_data(vec![group_data.pack()])
        .build();
    let reader_r = reader_seed
        .as_advanced_builder()
        .cell_dep(
            CellDep::new_builder()
                .out_point(OutPoint::new(group_g.hash(), 0))
                .dep_type(DepType::DepGroup)
                .build(),
        )
        .build();

    // Place M, G, R in Source::Recovery (preaccepted Resolve) so Pool::save writes
    // them into the v2 recovery partition regardless of map iteration order.
    for tx in [&member_m, &group_g, &reader_r] {
        insert(
            &pool.store,
            entry(&pool.store, tx.clone(), Source::Recovery),
        );
    }
    within(pool.save()).await.unwrap();
    let saved = crate::persisted::load_persistence_snapshot(&configuration).unwrap();
    assert_eq!(saved.recovery.len(), 3);

    // Replay all 6 permutations of (G, R, M) plus the saved snapshot through a fresh Pool.
    let perms = [
        vec![group_g.clone(), reader_r.clone(), member_m.clone()],
        vec![reader_r.clone(), group_g.clone(), member_m.clone()],
        vec![group_g.clone(), member_m.clone(), reader_r.clone()],
        vec![member_m.clone(), group_g.clone(), reader_r.clone()],
        vec![member_m.clone(), reader_r.clone(), group_g.clone()],
        vec![reader_r.clone(), member_m.clone(), group_g.clone()],
        saved.recovery,
    ];
    for recovery in perms {
        let (restored, sink, _, _) = fixture();
        // Install the three funding parent outputs as accepted before replaying recovery.
        let _ = fund(&restored, 6901);
        let _ = fund(&restored, 6902);
        let _ = fund(&restored, 6903);
        let publisher = tokio::spawn(
            Arc::clone(&restored.store.outbox)
                .run(endpoints(sink, Callbacks::new()), CancellationToken::new()),
        );
        let snapshot = restored.current_snapshot();
        let prepared = crate::persisted::PersistenceSnapshot {
            accepted: Vec::new(),
            recovery,
        }
        .prepare_replay_with_snapshot(&snapshot)
        .unwrap();
        let (loaded, rejected) = within(restored.replay(prepared)).await.unwrap();
        assert_eq!((loaded, rejected), (3, 0));
        for tx in [&member_m, &group_g, &reader_r] {
            assert!(
                restored
                    .store
                    .point(&tx.hash())
                    .1
                    .and_then(|o| o.accepted().cloned())
                    .is_some(),
                "expected {} to be accepted after dep-group recovery replay",
                tx.hash()
            );
        }
        restored.stop();
        restored.close_outbox();
        within(publisher).await.unwrap().unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn optional_history_pressure_preserves_local_and_owned_job_admission() {
    for (local, stop) in [(false, false), (true, false), (false, true), (true, true)] {
        let configuration = TxPoolConfig {
            max_tx_verify_workers: 1,
            min_rbf_rate: ckb_types::core::FeeRate::from_u64(1_000),
            ..config()
        };
        let store = store_with_pipeline_limit(
            chain_snapshot(),
            &configuration,
            if local { 64_000 } else { 96_000 },
        );
        let (pool, sink, _drain) = Pool::with_store(
            configuration,
            store,
            Arc::new(RwLock::new(init_cache())),
            None,
            None,
            FeeEstimator::new_dummy(),
        )
        .unwrap();
        let transaction = fund(&pool, 7300);
        let incumbent = accept(&pool.store, transaction.clone(), 1_000, 1, Status::Pending);
        let replacement = funded_tx(transaction.input_pts_iter().next().unwrap(), 19_999_990_000);
        let source = if local {
            Source::Local
        } else {
            Source::Remote {
                origin: RemoteOrigin {
                    peer: 7300.into(),
                    deadline: Instant::now() + Duration::from_secs(60),
                },
                cycles: Some(1),
            }
        };
        let candidate = entry(&pool.store, replacement.clone(), source);
        let verified = verification_fixture(&pool.store, &candidate, 10_000, 1, Status::Pending);
        // Under single-writer admission, optional history pressure is checked
        // inline in a single commit attempt with zero retry when history does
        // not fit the configured history quota.
        let planned_before = pool
            .store
            .admission_attempts
            .load(std::sync::atomic::Ordering::SeqCst);
        let events = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&events);
        let victim = incumbent.clone();
        let mut callbacks = Callbacks::new();
        callbacks.register_reject(Box::new(move |entry, _| {
            if entry.transaction.hash() == victim {
                recorded.lock().push("rejected");
            }
        }));
        let recorded = Arc::clone(&events);
        let admitted = candidate.hash();
        callbacks.register_pending(Box::new(move |entry| {
            if entry.transaction.hash() == admitted {
                recorded.lock().push("accepted");
            }
        }));
        let publisher = tokio::spawn(
            Arc::clone(&pool.store.outbox)
                .run(endpoints(sink, callbacks), CancellationToken::new()),
        );
        let arm_stop = || {
            let applying = Arc::downgrade(&pool);
            *pool.store.before_commit.lock() = Some(Arc::new(move || {
                let pool = applying.upgrade().unwrap();
                pool.store.before_commit.lock().take();
                if stop {
                    pool.stop();
                }
            }));
        };
        if local {
            arm_stop();
            let result = within(pool.submit_local(bounded(replacement))).await;
            if stop {
                // Single-writer admission checks open() before entering commit;
                // stopping inside before_commit either finishes atomically or
                // closes cleanly without faulting.
                assert!(result.is_ok() || matches!(result, Err(Error::Closed)));
            } else {
                result.unwrap().unwrap();
            }
        } else {
            let queued = candidate.with_phase(Phase::Verify(Arc::clone(verified.resolved())));
            insert(&pool.store, Arc::clone(&queued));
            let mut job = pool
                .store
                .pop(WorkStage::Verify, WorkSelection::Any)
                .unwrap()
                .unwrap();
            assert!(Arc::ptr_eq(&job.entry, &queued));
            arm_stop();
            within(pool.accept_job(&job, &verified)).await.unwrap();
            job.mark_handled();
        }
        assert_eq!(
            pool.store
                .admission_attempts
                .load(std::sync::atomic::Ordering::SeqCst)
                - planned_before,
            1,
            "local={local}: single-writer admission omits overflowing history in one attempt"
        );
        if !stop {
            assert!(
                pool.store
                    .point(&candidate.hash())
                    .1
                    .unwrap()
                    .accepted()
                    .is_some()
            );
            assert!(pool.store.point(&incumbent).1.is_none());
        }
        assert!(!pool.is_faulted());
        pool.stop();
        pool.close_outbox();
        within(publisher).await.unwrap().unwrap();
        if !stop {
            assert_eq!(*events.lock(), vec!["rejected", "accepted"]);
        }
        assert!(pool.persistence_eligible());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_queries_expose_acceptance_and_count_remaining_verification_work() {
    let (pool, sink, _, _) = fixture();
    let candidate = entry(&pool.store, tx(7350), Source::Local);
    insert(&pool.store, Arc::clone(&candidate));
    assert_eq!(
        pool.transaction_status(&candidate.hash()).unwrap(),
        (TxStatus::Unknown, None)
    );
    let unresolved = pool.transaction(&candidate.hash()).await.unwrap();
    assert_eq!(unresolved.tx_status, TxStatus::Unknown);
    assert!(
        unresolved.transaction.is_none() && unresolved.cycles.is_none() && unresolved.fee.is_none()
    );
    assert_eq!(pool.pool_info().await.unwrap().verify_queue_size, 1);

    let missing = OutPoint::new(tx(7351).hash(), 0);
    let waiting = replace(&pool.store, candidate, Phase::Waiting([missing].into()));
    assert_eq!(
        pool.transaction_status(&waiting.hash()).unwrap(),
        (TxStatus::Unknown, None)
    );
    assert!(
        pool.transaction(&waiting.hash())
            .await
            .unwrap()
            .transaction
            .is_none()
    );
    let summary = pool.pool_info().await.unwrap();
    assert_eq!(summary.orphan_size, 1);
    assert_eq!(summary.verify_queue_size, 0);
    let candidate = replace(&pool.store, waiting, Phase::Resolve);

    let verified = verification_fixture(&pool.store, &candidate, 1, 7, Status::Pending);
    let queued = replace(
        &pool.store,
        candidate,
        Phase::Verify(Arc::clone(verified.resolved())),
    );
    assert_eq!(pool.pool_info().await.unwrap().verify_queue_size, 1);
    let mut job = pool
        .store
        .pop(WorkStage::Verify, WorkSelection::Any)
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(&job.entry, &queued));
    assert_eq!(pool.pool_info().await.unwrap().verify_queue_size, 0);
    assert_eq!(
        pool.transaction_status(&queued.hash()).unwrap(),
        (TxStatus::Unknown, None)
    );
    assert!(
        pool.transaction(&queued.hash())
            .await
            .unwrap()
            .transaction
            .is_none()
    );
    pool.accept_job(&job, &verified).await.unwrap();
    job.mark_handled();
    drop(job);
    assert_eq!(
        pool.transaction_status(&queued.hash()).unwrap(),
        (TxStatus::Pending, Some(7))
    );
    let accepted = pool.transaction(&queued.hash()).await.unwrap();
    assert_eq!(accepted.transaction.unwrap().hash(), queued.hash());
    assert_eq!(accepted.cycles, Some(7));
    assert_eq!(accepted.fee, Some(ckb_types::core::Capacity::shannons(1)));
    let summary = pool.pool_info().await.unwrap();
    assert_eq!(summary.pending_size, 1);
    assert_eq!(summary.verify_queue_size, 0);
    pool.stop();
    pool.close_outbox();
    within(
        Arc::clone(&pool.store.outbox)
            .run(endpoints(sink, Callbacks::new()), CancellationToken::new()),
    )
    .await
    .unwrap();
    assert!(pool.persistence_eligible());
}

#[test]
fn maintenance_retries_a_refused_notice_page_on_the_actual_refund() {
    for publish_refund in [false, true] {
        let fixture_runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (pool, sink, drain, _) = fixture_runtime.block_on(async { fixture() });
        let clock_runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        clock_runtime.block_on(async {
            let parent = entry(&pool.store, output_tx(6127), Source::Local);
            let point = OutPoint::new(parent.hash(), 0);
            let child = entry(
                &pool.store,
                spend(6128, std::slice::from_ref(&point), &[]),
                Source::Recovery,
            )
            .with_phase(Phase::Waiting([point].into()));
            insert(&pool.store, Arc::clone(&parent));
            insert(&pool.store, Arc::clone(&child));
            delete(&pool.store, parent).unwrap();

            let filler = tx(6129).hash();
            let mut reservations: Vec<_> = (0..crate::constants::EFFECT_JOURNAL_REMOTE_MAX_BATCHES
                + crate::constants::EFFECT_TRUSTED_HEADROOM_BATCHES)
                .map(|_| {
                    pool.store
                        .outbox
                        .reserve(
                            vec![Effect::relay(TxVerificationResult::Reject {
                                tx_hash: filler.clone(),
                            })],
                            Class::Trusted,
                        )
                        .unwrap()
                        .unwrap()
                })
                .collect();
            if publish_refund {
                let batch = reservations.pop().unwrap().append();
                batch.activate(&pool.store.outbox);
            }
            // The actual terminal page needs trusted notice capacity. A remote
            // quota refusal alone would not establish this maintenance gate.
            assert!(matches!(
                waiting::commit_wake(&pool.store, &mut None),
                Err(Error::Full(FullReason::NoticeOutbox))
            ));
            let publisher = Arc::clone(&pool.store.outbox)
                .run(endpoints(sink, Callbacks::new()), CancellationToken::new());
            let maintenance = Arc::clone(&pool).maintain();
            tokio::pin!(publisher, maintenance);
            // Consume the initial expiry tick and its yield, then leave the
            // same maintenance future waiting on the refused page.
            assert!(futures_util::poll!(maintenance.as_mut()).is_pending());
            assert!(futures_util::poll!(maintenance.as_mut()).is_pending());
            assert!(Arc::ptr_eq(
                &pool.store.point(&child.hash()).1.unwrap(),
                &child
            ));
            assert!(pool.store.wake_page(&mut None).is_some());
            let before = tokio::time::Instant::now();
            let changed = pool.store.changed.notified();
            let room = pool.store.outbox.room.notified();
            tokio::pin!(changed, room);
            changed.as_mut().enable();
            room.as_mut().enable();
            if publish_refund {
                assert!(futures_util::poll!(publisher.as_mut()).is_pending());
            } else {
                drop(reservations.pop().unwrap());
            }
            assert!(futures_util::poll!(room.as_mut()).is_ready());
            assert!(futures_util::poll!(changed.as_mut()).is_pending());
            assert!(futures_util::poll!(maintenance.as_mut()).is_pending());
            assert_eq!(tokio::time::Instant::now(), before);
            assert!(pool.store.point(&child.hash()).1.is_none());
            assert!(pool.store.wake_page(&mut None).is_none());

            pool.stop();
            within(maintenance).await.unwrap();
            drop(reservations);
            pool.close_outbox();
            within(publisher).await.unwrap();
            if publish_refund {
                assert!(matches!(
                    drain.try_recv(),
                    Some(TxVerificationResult::Reject { tx_hash }) if tx_hash == filler
                ));
            }
            // This unaccepted trusted owner has no remote relay obligation.
            assert!(drain.try_recv().is_none());
            assert!(pool.persistence_eligible());
        });
    }
}

#[test]
fn maintenance_ignores_notice_refunds_while_idle_or_chain_blocked() {
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        task::{Context, Wake, Waker},
    };

    struct Woken(AtomicBool);
    impl Wake for Woken {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let fixture_runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (pool, sink, _, _) = fixture_runtime.block_on(async { fixture() });
    let clock_runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    clock_runtime.block_on(async {
        let woken = Arc::new(Woken(AtomicBool::new(false)));
        let waker = Waker::from(Arc::clone(&woken));
        let mut context = Context::from_waker(&waker);
        let maintenance = Arc::clone(&pool).maintain();
        tokio::pin!(maintenance);
        assert!(maintenance.as_mut().poll(&mut context).is_pending());
        assert!(maintenance.as_mut().poll(&mut context).is_pending());
        woken.0.store(false, Ordering::SeqCst);
        drop(
            pool.store
                .outbox
                .reserve(
                    vec![Effect::relay(TxVerificationResult::Reject {
                        tx_hash: tx(6130).hash(),
                    })],
                    Class::Trusted,
                )
                .unwrap(),
        );
        assert!(!woken.0.load(Ordering::SeqCst), "idle maintenance");
        pool.stop();
        within(maintenance).await.unwrap();
        pool.close_outbox();
        within(
            Arc::clone(&pool.store.outbox)
                .run(endpoints(sink, Callbacks::new()), CancellationToken::new()),
        )
        .await
        .unwrap();
        assert!(pool.persistence_eligible());
    });
}

#[test]
fn maintenance_expires_accepted_work_while_wake_pages_remain() {
    let fixture_runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (pool, sink, _, _) = fixture_runtime.block_on(async { fixture() });
    // Construct through the supported production runtime, then drive only this
    // maintenance future with a controlled clock. No worker/VM task is started.
    let clock_runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    clock_runtime.block_on(async {
        let parent = output_tx(6124);
        let ready = OutPoint::new(parent.hash(), 0);
        let missing = OutPoint::new(output_tx(6125).hash(), 0);
        for nonce in 6200..6360 {
            let owner = entry(
                &pool.store,
                tx(nonce),
                Source::Remote {
                    origin: RemoteOrigin {
                        peer: 1.into(),
                        deadline: Instant::now() + Duration::from_secs(60),
                    },
                    cycles: Some(1),
                },
            )
            .with_phase(Phase::Waiting(BTreeSet::from([
                ready.clone(),
                missing.clone(),
            ])));
            insert(&pool.store, owner);
        }
        accept(&pool.store, parent.clone(), 1, 1, Status::Pending);
        let owner = pool.store.point(&parent.hash()).1.unwrap();
        let mut value = owner.accepted().unwrap().clone();
        value.timestamp = ckb_systemtime::unix_time_as_millis();
        replace(&pool.store, owner, Phase::Accepted(value));
        let expired = accept(&pool.store, tx(6126), 1, 1, Status::Pending);

        let maintenance = Arc::clone(&pool).maintain();
        tokio::pin!(maintenance);
        // Register the timer, make its deadline ready, then resume the same future.
        // Five pages leave unvisited work after these two cooperative polls.
        assert!(futures_util::poll!(maintenance.as_mut()).is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(futures_util::poll!(maintenance.as_mut()).is_pending());
        assert!(pool.store.point(&expired).1.is_none());
        assert!(pool.store.point(&parent.hash()).1.is_some());
        assert!(
            !pool
                .store
                .wake_page(&mut None)
                .expect("wake work still pending at the expiry turn")
                .hashes()
                .is_empty()
        );
        pool.stop();
        within(maintenance).await.unwrap();
        pool.close_outbox();
        within(
            Arc::clone(&pool.store.outbox)
                .run(endpoints(sink, Callbacks::new()), CancellationToken::new()),
        )
        .await
        .unwrap();
        assert!(pool.persistence_eligible());
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_removal_completes_the_accepted_closure_beyond_an_expiry_page() {
    let (pool, sink, _, _) = fixture();
    let root_hash = accept(&pool.store, output_tx(7400), 1, 1, Status::Pending);
    let _root = pool.store.point(&root_hash).1.unwrap();
    let dependency = OutPoint::new(root_hash.clone(), 0);
    // 98 children + 1 late child + root = 100 (MAX_POOL_MUTATION_CANDIDATES),
    // still spanning multiple expiry pages (page = 32) so local removal exercises
    // complete accepted-closure cleanup.
    for nonce in 0..(crate::constants::MAX_POOL_MUTATION_CANDIDATES - 2) {
        accept(
            &pool.store,
            spend(
                7401 + u32::try_from(nonce).unwrap(),
                &[],
                std::slice::from_ref(&dependency),
            ),
            1,
            1,
            Status::Pending,
        );
    }
    let unrelated = accept(&pool.store, output_tx(7600), 1, 1, Status::Pending);
    let late = accept(
        &pool.store,
        spend(7601, &[], &[dependency]),
        1,
        1,
        Status::Pending,
    );
    assert!(pool.store.point(&root_hash).1.is_some());
    assert!(pool.store.point(&late).1.is_some());

    let publisher = tokio::spawn(
        Arc::clone(&pool.store.outbox)
            .run(endpoints(sink, Callbacks::new()), CancellationToken::new()),
    );
    assert!(
        within(pool.remove_local(&root_hash))
            .await
            .unwrap()
            .unwrap()
    );
    assert!(
        !within(pool.remove_local(&root_hash))
            .await
            .unwrap()
            .unwrap()
    );
    let remaining = pool.store.capture_accepted().owners;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].hash(), unrelated);
    pool.stop();
    pool.close_outbox();
    within(publisher).await.unwrap().unwrap();
    assert!(pool.persistence_eligible());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn background_rejection_releases_work_before_a_blocked_callback_and_preserves_join() {
    for cancel_publisher in [false, true] {
        let (pool, sink, drain, _) = fixture();
        let victim = accept(&pool.store, output_tx(8120), 1, 1, Status::Pending);
        let independent = fund(&pool, 8121);
        let local = fund(&pool, 8122);
        let (entered, mut events) = mpsc::unbounded_channel();
        let (release, waiting) = std::sync::mpsc::channel();
        let waiting = std::sync::Mutex::new(waiting);
        let blocked = victim.clone();
        let mut callbacks = Callbacks::new();
        callbacks.register_reject(Box::new(move |entry, _| {
            if entry.transaction.hash() == blocked {
                entered.send(()).unwrap();
                waiting
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(20))
                    .unwrap();
            }
        }));
        // Preaccepted rejection does not itself have an accepted-entry
        // callback. An earlier real expiry callback blocks its FIFO publisher.
        let head = membership::commit_removal(
            &pool.store,
            &pool.store.point(&victim).1.unwrap(),
            &pool.config,
            Some(Reject::Expiry(0)),
        )
        .unwrap()
        .unwrap();
        let publisher = tokio::spawn(
            Arc::clone(&pool.store.outbox)
                .run(endpoints(sink, callbacks), CancellationToken::new()),
        );
        within(events.recv()).await.unwrap();
        assert!(!publisher.is_finished());
        let mut published = Box::pin(head.wait(&pool.store.outbox));
        assert!(futures_util::poll!(published.as_mut()).is_pending());
        drop(published);

        let source = ingress::remote_source(8120.into(), 1).unwrap();
        let rejected = entry(
            &pool.store,
            funded_tx(OutPoint::new(tx(8123).hash(), 0), 20_000_000_000)
                .as_advanced_builder()
                .header_dep(tx(8124).hash())
                .build(),
            source,
        );
        assert!(matches!(
            jobs::resolve(&pool.store, &rejected, &pool.config),
            Ok(Resolution::Rejected(Reject::Resolve(_), _))
        ));
        insert(&pool.store, Arc::clone(&rejected));
        // Only one worker runs, so subsequent Resolve progress must come from
        // the worker that rejected this transaction, not another verifier.
        let worker = tokio::spawn(Arc::clone(&pool).worker(WorkStage::Resolve, 0));
        within(async {
            loop {
                let changed = pool.store.budget.active_changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if pool.store.point(&rejected.hash()).1.is_none()
                    && let Ok(memory) = pool.store.budget.active(source)
                {
                    drop(memory);
                    break;
                }
                assert!(!pool.is_faulted());
                changed.await;
            }
        })
        .await;
        assert!(pool.store.outbox.pending_reject(&rejected.hash()).is_some());
        assert!(!publisher.is_finished());
        pool.submit_remote(bounded(independent.clone()), 1, 8120.into())
            .await
            .unwrap();
        observe(&pool, &independent.hash(), |entry| {
            matches!(entry.phase, Phase::Verify(_))
        })
        .await;

        let local = if cancel_publisher {
            None
        } else {
            let submitting = Arc::clone(&pool);
            let expected = local.hash();
            let response =
                tokio::spawn(async move { submitting.submit_local(bounded(local)).await });
            observe(&pool, &expected, |entry| entry.accepted().is_some()).await;
            // A committed direct local request still waits for its effects.
            assert!(!response.is_finished());
            Some(response)
        };
        pool.stop();
        within(worker).await.unwrap().unwrap();
        assert!(pool.verification.resume().is_err());
        assert!(!publisher.is_finished());
        assert!(!pool.persistence_eligible());
        if let Some(response) = &local {
            assert!(!response.is_finished());
        }
        if cancel_publisher {
            publisher.abort();
            assert!(!publisher.is_finished());
        } else {
            pool.close_outbox();
        }
        // Stop joined the background worker while the callback was blocked;
        // publication still owns its batch and cannot join until release.
        release.send(()).unwrap();
        let result = within(publisher).await;
        if cancel_publisher {
            assert!(result.unwrap_err().is_cancelled());
            assert!(pool.is_faulted());
            assert!(matches!(pool.open(), Err(Error::Fault(_))));
            pool.close_outbox();
            assert!(!pool.persistence_eligible());
        } else {
            result.unwrap().unwrap();
            assert!(within(local.unwrap()).await.unwrap().unwrap().is_ok());
            assert!(pool.persistence_eligible());
            assert!(!pool.is_faulted());
        }
        within(head.wait(&pool.store.outbox)).await.unwrap();
        assert!(pool.store.budget.active_is_empty_for_test());
        if !cancel_publisher {
            assert!(pool.store.budget.active(source).is_ok());
        }
        let mut saw_rejection = false;
        while let Some(result) = drain.try_recv() {
            if matches!(result, TxVerificationResult::Reject { tx_hash } if tx_hash == rejected.hash())
            {
                saw_rejection = true;
            }
        }
        assert!(saw_rejection);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn admitted_ingress_batch_returns_a_poll_boundary_and_preserves_the_stopped_prefix() {
    for proposal in [false, true] {
        let (pool, _, _, _) = fixture();
        let transactions: Vec<_> = (8200..8712)
            .map(|nonce| funded_tx(OutPoint::new(tx(nonce).hash(), 0), 20_000_000_000))
            .collect();
        let hashes: Vec<_> = transactions.iter().map(TransactionView::hash).collect();
        let offered = transactions.len();
        let (observed, first_poll) = tokio::sync::oneshot::channel();
        let (resume, resumed) = tokio::sync::oneshot::channel();
        let running = Arc::clone(&pool);
        // A real spawned Tokio handler has a cooperative budget. No pool
        // workers or publisher can create unrelated awaits for these fresh,
        // valid first installations; the public message bounds remain intact.
        let handler = tokio::spawn(async move {
            if proposal {
                let batch = crate::service::NotifyTxBatch::try_new(transactions).unwrap();
                let mut processing =
                    Box::pin(running.submit_proposal_batch(batch.into_transactions()));
                let first = futures_util::poll!(processing.as_mut());
                let installed = running.store.capture_all().owners.len();
                observed.send((first.is_pending(), installed)).unwrap();
                let result = match first {
                    std::task::Poll::Ready(result) => result,
                    std::task::Poll::Pending => {
                        resumed.await.unwrap();
                        processing.await
                    }
                };
                assert!(matches!(result, Err(Error::Closed)));
                None
            } else {
                let batch = crate::service::RemoteTxSubmissionBatch::try_new(
                    transactions.into_iter().map(|tx| (tx, 1)).collect(),
                    62.into(),
                )
                .unwrap();
                let (peer, submissions) = batch.into_parts();
                let mut processing = Box::pin(running.submit_remote_batch(peer, submissions));
                let first = futures_util::poll!(processing.as_mut());
                let installed = running.store.capture_all().owners.len();
                observed.send((first.is_pending(), installed)).unwrap();
                let result = match first {
                    std::task::Poll::Ready(result) => result,
                    std::task::Poll::Pending => {
                        resumed.await.unwrap();
                        processing.await
                    }
                };
                Some(match result {
                    Ok(()) => crate::service::RemoteTxBatchOutcome::complete(offered),
                    Err((completed, error)) => crate::service::RemoteTxBatchOutcome::failed(
                        offered,
                        completed,
                        error.into(),
                    ),
                })
            }
        });
        let (pending, installed) = within(first_poll).await.unwrap();
        assert!(pending, "the admitted batch ran to completion in one poll");
        assert!(installed > 0 && installed < offered);
        for (index, hash) in hashes.iter().enumerate() {
            assert_eq!(pool.store.point(hash).1.is_some(), index < installed);
        }
        pool.stop();
        resume.send(()).unwrap();
        let outcome = within(handler).await.unwrap();
        if let Some(outcome) = outcome {
            let (reported, completed, error) = outcome.into_parts();
            assert_eq!(reported, offered);
            assert_eq!(completed, installed);
            assert!(error.is_some());
        }
        assert_eq!(pool.store.capture_all().owners.len(), installed);
        assert!(pool.verification.resume().is_err());
        pool.close_outbox();
        assert!(pool.persistence_eligible());
        assert!(!pool.is_faulted());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parent_pressure_rebuilds_waiters_without_invalidating_accepted_results() {
    let (pool, _, _, _) = fixture();
    let (sink, receiver) =
        crate::authority::relay::production_authority_relay_mailbox(2, 1).unwrap();
    let drain = RelayDrain::new(receiver, &pool.store);
    let missing = tx(8130).hash();
    let waiter = entry(&pool.store, tx(8131), remote(61, 1))
        .with_phase(Phase::Waiting([OutPoint::new(missing.clone(), 0)].into()));
    insert(&pool.store, waiter);
    for byte in [1, 2] {
        sink.publish(TxVerificationResult::Ok {
            tx_hash: Byte32::new([byte; 32]),
            original_peer: None,
        });
    }
    sink.publish(TxVerificationResult::UnknownParents {
        peer: 61.into(),
        parents: [missing.clone()].into_iter().collect(),
    });
    within(drain.wait_for_drain()).await;
    for byte in [1, 2] {
        assert!(
            matches!(drain.try_recv(), Some(TxVerificationResult::Ok { tx_hash, .. }) if tx_hash == Byte32::new([byte;32]))
        );
    }
    within(drain.wait_for_drain()).await;
    assert!(
        matches!(drain.try_recv(), Some(TxVerificationResult::UnknownParents { peer, parents })
        if peer == PeerIndex::from(61) && parents == [missing].into_iter().collect())
    );
    assert!(drain.try_recv().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relay_overflow_rechecks_pending_hashes_against_accepted_owners() {
    let (pool, sink, drain, _) = fixture();
    let accepted = accept(&pool.store, tx(8120), 1, 1, Status::Pending);
    let unverified = entry(&pool.store, tx(8121), Source::Local);
    insert(&pool.store, Arc::clone(&unverified));
    let receiver = crate::service::TxVerificationResultReceiver::from_authority(drain);
    for i in 0..=crate::service::ORDINARY_REQUEST_CAPACITY {
        sink.publish(TxVerificationResult::Reject {
            tx_hash: tx(u32::try_from(i).unwrap()).hash(),
        });
    }
    assert!(matches!(
        receiver.try_recv(),
        Some(TxVerificationResult::GenerationReset)
    ));
    let absent = tx(8122).hash();
    let mut pending = vec![unverified.hash(), accepted.clone(), absent.clone()];
    receiver.retain_stale_announcements(&mut pending);
    assert_eq!(pending, vec![unverified.hash(), absent]);
    drop(pool);
    let mut pending = vec![accepted.clone()];
    receiver.retain_stale_announcements(&mut pending);
    assert_eq!(pending, vec![accepted]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_relay_batch_drain_keeps_raw_reset_order_before_waiter_reconstruction() {
    for limit in [0, 1, 2, 3, usize::MAX] {
        let (pool, sink, drain, _) = fixture();
        let missing = tx(8130).hash();
        let waiter = entry(&pool.store, tx(8131), remote(61, 1))
            .with_phase(Phase::Waiting([OutPoint::new(missing.clone(), 0)].into()));
        insert(&pool.store, waiter);
        sink.publish(TxVerificationResult::GenerationReset);
        sink.publish(TxVerificationResult::Reject {
            tx_hash: tx(8132).hash(),
        });
        let receiver = crate::service::TxVerificationResultReceiver::from_authority(drain);
        let mut results = receiver.drain(limit);
        assert_eq!(results.len(), limit.min(3));
        results.extend(receiver.drain(16));
        let [reset, rejected, rebuilt]: [TxVerificationResult; 3] = results.try_into().unwrap();
        assert!(matches!(reset, TxVerificationResult::GenerationReset));
        assert!(
            matches!(rejected, TxVerificationResult::Reject { tx_hash } if tx_hash == tx(8132).hash())
        );
        assert!(
            matches!(rebuilt, TxVerificationResult::UnknownParents { peer, parents } if peer == PeerIndex::from(61) && parents == [missing].into_iter().collect())
        );
        assert!(receiver.drain(16).is_empty());
        assert!(receiver.try_recv().is_none());
        assert!(!pool.is_faulted());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relay_batch_rebuild_has_a_fixed_page_budget_and_resumes_next_call() {
    let (pool, sink, drain, _) = fixture();
    let peer = PeerIndex::from(62);
    let missing: BTreeSet<_> = (0..9)
        .map(|index| {
            let hash = tx(8200 + index).hash();
            let waiter = entry(&pool.store, tx(8300 + index), remote(62, 1))
                .with_phase(Phase::Waiting([OutPoint::new(hash.clone(), 0)].into()));
            insert(&pool.store, waiter);
            hash
        })
        .collect();
    sink.publish(TxVerificationResult::GenerationReset);
    let receiver = crate::service::TxVerificationResultReceiver::from_authority(drain);
    within(receiver.wait_for_drain()).await;
    let first = receiver.drain(usize::MAX);
    assert_eq!(first.len(), 5);
    assert!(matches!(
        first.first(),
        Some(TxVerificationResult::GenerationReset)
    ));
    assert!(receiver.wait_for_drain().now_or_never().is_some());
    let second = receiver.drain(usize::MAX);
    assert_eq!(second.len(), 4);
    assert!(receiver.wait_for_drain().now_or_never().is_some());
    let third = receiver.drain(usize::MAX);
    assert_eq!(third.len(), 1);
    let rebuilt: BTreeSet<_> = first
        .into_iter()
        .chain(second)
        .chain(third)
        .filter_map(|result| match result {
            TxVerificationResult::UnknownParents {
                peer: origin,
                parents,
            } => {
                assert_eq!(origin, peer);
                assert_eq!(parents.len(), 1);
                parents.into_iter().next()
            }
            TxVerificationResult::GenerationReset => None,
            other => panic!("unexpected relay result: {other:?}"),
        })
        .collect();
    assert_eq!(rebuilt, missing);
    assert!(receiver.drain(usize::MAX).is_empty());
    assert!(!pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_cold_start_dispatch_failure_rejects_single_tx_and_keeps_pool_alive() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // 1. Verify BOTH ordinary Resolve worker (`resolve_job`) and fused Verify
    // worker (`resolve_and_verify_fused`) settle a single cold-start compute
    // dispatch failure cleanly without dropping an unhandled Job or faulting.
    for stage in [WorkStage::Resolve, WorkStage::Verify] {
        let (pool, _, _, _) = fixture_with_config(TxPoolConfig {
            max_tx_verify_workers: 1,
            ..config()
        });
        let tx_fail = fund(
            &pool,
            9_500 + if stage == WorkStage::Resolve { 0 } else { 10 },
        );
        let tx_ok = fund(
            &pool,
            9_501 + if stage == WorkStage::Resolve { 0 } else { 10 },
        );

        let attempts = Arc::new(AtomicUsize::new(0));
        let (failed_tx, failed_rx) = std::sync::mpsc::channel();
        let attempts_hook = Arc::clone(&attempts);
        pool.set_compute_spawn_hook(Some(Arc::new(move |_| {
            if attempts_hook.fetch_add(1, Ordering::SeqCst) == 0 {
                let _ = failed_tx.send(());
                Some(Err(std::io::Error::other(
                    "injected first compute thread creation failure",
                )))
            } else {
                None
            }
        })));

        let worker = tokio::spawn(Arc::clone(&pool).worker(stage, 0));
        pool.submit_proposal_batch(vec![bounded(tx_fail.clone())])
            .await
            .unwrap();

        tokio::task::spawn_blocking(move || {
            failed_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("worker must observe injected cold-start dispatch failure");
        })
        .await
        .unwrap();

        within(async {
            loop {
                let changed = pool.store.budget.active_changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if pool.store.point(&tx_fail.hash()).1.is_none()
                    && pool.store.budget.active_is_empty_for_test()
                {
                    break;
                }
                assert!(!pool.is_faulted(), "dispatch failure must not fault pool");
                changed.await;
            }
        })
        .await;
        assert!(!pool.is_faulted());
        assert!(!worker.is_finished());

        // Subsequent proposal submission recovers on the next worker spawn attempt.
        pool.submit_proposal_batch(vec![bounded(tx_ok.clone())])
            .await
            .unwrap();
        observe(&pool, &tx_ok.hash(), |entry| {
            if stage == WorkStage::Resolve {
                matches!(entry.phase, Phase::Verify(_))
            } else {
                entry.accepted().is_some()
            }
        })
        .await;
        pool.stop();
        within(worker).await.unwrap().unwrap();
        assert!(!pool.is_faulted());
    }

    // 2. End-to-end service acceptance through public proposal ingress (`notify_txs`),
    // followed by `get_tx_pool_info`, new proposal & local submissions, and clean shutdown.
    let directory = tempfile::tempdir().unwrap();
    let configuration = TxPoolConfig {
        persisted_data: directory.path().join("pool"),
        recent_reject: Default::default(),
        max_tx_verify_workers: 2,
        ..config()
    };
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let (builder, controller, _relay) = crate::service::TxPoolServiceBuilder::new(
        configuration,
        chain_snapshot(),
        None,
        Arc::new(RwLock::new(init_cache())),
        &handle,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let pool = builder.pool_for_test();
    let tx_first = fund(&pool, 9_520);
    let tx_proposal = fund(&pool, 9_521);
    let tx_local = fund(&pool, 9_522);

    let attempts = Arc::new(AtomicUsize::new(0));
    let (failed_tx, failed_rx) = std::sync::mpsc::channel();
    let attempts_hook = Arc::clone(&attempts);
    pool.set_compute_spawn_hook(Some(Arc::new(move |_| {
        if attempts_hook.fetch_add(1, Ordering::SeqCst) == 0 {
            let _ = failed_tx.send(());
            Some(Err(std::io::Error::other(
                "injected service cold-start compute thread failure",
            )))
        } else {
            None
        }
    })));

    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    within(async {
        while !controller.service_started() {
            tokio::task::yield_now().await;
        }
    })
    .await;

    controller.notify_txs(vec![tx_first.clone()]).unwrap();
    tokio::task::spawn_blocking(move || {
        failed_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("service proposal dispatch must hit injected first thread failure");
    })
    .await
    .unwrap();

    within(async {
        loop {
            let changed = pool.store.budget.active_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if pool.store.point(&tx_first.hash()).1.is_none()
                && pool.store.budget.active_is_empty_for_test()
            {
                break;
            }
            assert!(!pool.is_faulted());
            changed.await;
        }
    })
    .await;

    assert!(!pool.is_faulted());
    assert!(controller.service_started());
    assert!(!generation.is_finished());

    let info_client = controller.clone();
    let info = within(tokio::task::spawn_blocking(move || {
        info_client.get_tx_pool_info().unwrap()
    }))
    .await
    .unwrap();
    assert_eq!(info.pending_size, 3);

    controller.notify_txs(vec![tx_proposal.clone()]).unwrap();
    observe(&pool, &tx_proposal.hash(), |entry| {
        entry.accepted().is_some()
    })
    .await;

    within(controller.submit_local_tx_async(tx_local.clone()))
        .await
        .unwrap()
        .unwrap();
    observe(&pool, &tx_local.hash(), |entry| entry.accepted().is_some()).await;

    controller.stop();
    within(generation).await.unwrap();
    assert!(pool.persistence_eligible());
    assert!(!pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_view_budget_timeout_cannot_cooldown_new_view_while_same_view_timeout_does() {
    use crate::authority::model::hash_key;
    use ckb_types::{
        bytes::Bytes,
        core::{Capacity, ScriptHashType, TransactionBuilder},
        packed::{CellDep, CellInput, CellOutput, Script},
        prelude::*,
    };

    const INFINITE_LOOP: &[u8] = include_bytes!("../../../../script/testdata/infinite_loop");
    let seed_infinite_loop_tx = |pool: &Pool, nonce: u32| -> TransactionView {
        let code_data = Bytes::from_static(INFINITE_LOOP);
        let code_hash = CellOutput::calc_data_hash(&code_data);
        let code_tx = TransactionBuilder::default()
            .version(nonce)
            .output(CellOutput::default())
            .output_data(code_data.pack())
            .build();
        accept(&pool.store, code_tx.clone(), 1, 1, Status::Pending);
        let code_owner = pool.store.point(&code_tx.hash()).1.unwrap();
        let mut code_accepted = code_owner.accepted().unwrap().clone();
        code_accepted.timestamp = ckb_systemtime::unix_time_as_millis();
        replace(&pool.store, code_owner, Phase::Accepted(code_accepted));

        let lock = Script::new_builder()
            .code_hash(code_hash)
            .hash_type(ScriptHashType::Data)
            .build();
        let parent = TransactionBuilder::default()
            .version(nonce + 10_000)
            .output(
                CellOutput::new_builder()
                    .capacity(Capacity::shannons(20_000_000_000))
                    .lock(lock.clone())
                    .build(),
            )
            .output_data(Bytes::new().pack())
            .build();
        accept(&pool.store, parent.clone(), 1, 1, Status::Pending);
        let parent_owner = pool.store.point(&parent.hash()).1.unwrap();
        let mut parent_accepted = parent_owner.accepted().unwrap().clone();
        parent_accepted.timestamp = ckb_systemtime::unix_time_as_millis();
        replace(&pool.store, parent_owner, Phase::Accepted(parent_accepted));

        TransactionBuilder::default()
            .input(CellInput::new(OutPoint::new(parent.hash(), 0), 0))
            .cell_dep(
                CellDep::new_builder()
                    .out_point(OutPoint::new(code_tx.hash(), 0))
                    .build(),
            )
            .output(
                CellOutput::new_builder()
                    .capacity(Capacity::shannons(19_999_999_000))
                    .lock(lock)
                    .build(),
            )
            .output_data(Bytes::new().pack())
            .build()
    };

    let configuration = TxPoolConfig {
        max_tx_verify_workers: 1,
        max_tx_verify_time_ms: 1,
        ..config()
    };
    let (pool, sink, drain, handle) = fixture_with_config(configuration);
    let peer: PeerIndex = 77.into();
    let declared_cycles = pool.store.snapshot().1.consensus().max_block_cycles();
    let tx_stale = seed_infinite_loop_tx(&pool, 9_600);
    let tx_stale_hash = tx_stale.hash();

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let paused_target = tx_stale_hash.clone();
    *pool.store.verify_observer.lock() = Some(Arc::new(move |hash| {
        if *hash == paused_target {
            let _ = entered_tx.send(());
            release_rx
                .lock()
                .recv_timeout(Duration::from_secs(10))
                .expect("test must release paused stale-view verification");
        }
    }));

    let (_chain, chain) = mpsc::channel(2);
    let BackgroundHandles {
        workers: tasks,
        publisher,
        ..
    } = pool.start_background(
        &handle,
        endpoints(sink, Callbacks::new()),
        chain,
        &CancellationToken::new(),
    );

    // Direction 1: tx_stale begins verification in old view V, then clear switches
    // to view V+1 (old owner gone, cooldown empty). When old verification returns
    // ExcessiveVerifyTime, it must NOT write cooldown into view V+1.
    within(pool.submit_remote(bounded(tx_stale.clone()), declared_cycles, peer))
        .await
        .unwrap();
    tokio::task::spawn_blocking(move || {
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("tx_stale must enter verification in old view");
    })
    .await
    .unwrap();

    chain::commit_clear(&pool.store, ClearScope::All).unwrap();
    assert!(pool.store.point(&tx_stale_hash).1.is_none());
    assert!(!pool.store.is_budget_cooled_down(
        hash_key(&tx_stale_hash),
        hash_key(&tx_stale.witness_hash()),
        Instant::now(),
    ));

    release_tx.send(()).unwrap();
    within(async {
        loop {
            let changed = pool.store.budget.active_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if pool.store.budget.active_is_empty_for_test() {
                break;
            }
            assert!(!pool.is_faulted());
            changed.await;
        }
    })
    .await;

    assert!(
        !pool.store.is_budget_cooled_down(
            hash_key(&tx_stale_hash),
            hash_key(&tx_stale.witness_hash()),
            Instant::now(),
        ),
        "stale-view verification timeout must not write cooldown into new view"
    );
    let resubmitted = ingress::commit_ingress_chunk(
        &pool.store,
        &[(
            Arc::new(tx_stale.clone()),
            ingress::remote_source(peer, declared_cycles).unwrap(),
        )],
    )
    .unwrap();
    assert_eq!(
        resubmitted, 1,
        "remote resubmission in new view must not be shed by stale cooldown"
    );

    // Clear again and verify Direction 2: a real ExcessiveVerifyTime timeout in
    // the SAME view MUST record cooldown and shed immediate remote replay.
    *pool.store.verify_observer.lock() = None;
    chain::commit_clear(&pool.store, ClearScope::All).unwrap();
    let tx_live = seed_infinite_loop_tx(&pool, 9_601);
    let tx_live_hash = tx_live.hash();

    within(pool.submit_remote(bounded(tx_live.clone()), declared_cycles, peer))
        .await
        .unwrap();
    within(async {
        let mut saw_reject = false;
        loop {
            while let Some(result) = drain.try_recv() {
                if matches!(result, TxVerificationResult::Reject { tx_hash } if tx_hash == tx_live_hash)
                {
                    saw_reject = true;
                }
            }
            if saw_reject
                && pool.store.point(&tx_live_hash).1.is_none()
                && pool.store.budget.active_is_empty_for_test()
            {
                break;
            }
            assert!(!pool.is_faulted());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;

    assert!(
        pool.store.is_budget_cooled_down(
            hash_key(&tx_live_hash),
            hash_key(&tx_live.witness_hash()),
            Instant::now(),
        ),
        "same-view ExcessiveVerifyTime timeout must record cooldown"
    );
    assert_eq!(
        ingress::commit_ingress_chunk(
            &pool.store,
            &[(
                Arc::new(tx_live.clone()),
                ingress::remote_source(peer, declared_cycles).unwrap(),
            )],
        )
        .unwrap(),
        0,
        "immediate remote replay in the same view must be shed by cooldown"
    );
    assert!(pool.store.point(&tx_live_hash).1.is_none());

    shutdown(&pool, tasks, publisher).await;
    assert!(!pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn single_worker_verification_preparation_pause_keeps_control_tasks_live() {
    let directory = tempfile::tempdir().unwrap();
    let configuration = TxPoolConfig {
        persisted_data: directory.path().join("pool"),
        recent_reject: Default::default(),
        max_tx_verify_workers: 1,
        ..config()
    };
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let (builder, controller, _relay) = crate::service::TxPoolServiceBuilder::new(
        configuration,
        chain_snapshot(),
        None,
        Arc::new(RwLock::new(init_cache())),
        &handle,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let pool = builder.pool_for_test();
    let tx_valid = fund(&pool, 9_620);
    let target = tx_valid.hash();
    let cycles = within(pool.test_accept(bounded(tx_valid.clone())))
        .await
        .unwrap()
        .unwrap()
        .cycles;
    *pool.cache.write().await = init_cache();

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let target_hook = target.clone();
    *pool.store.verify_observer.lock() = Some(Arc::new(move |hash| {
        if *hash == target_hook {
            let _ = entered_tx.send(());
            release_rx
                .lock()
                .recv_timeout(Duration::from_secs(10))
                .expect("test must release preparation barrier");
        }
    }));

    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    within(async {
        while !controller.service_started() {
            tokio::task::yield_now().await;
        }
    })
    .await;

    within(pool.submit_remote(bounded(tx_valid.clone()), cycles, 81.into()))
        .await
        .unwrap();
    tokio::task::spawn_blocking(move || {
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("valid remote tx must enter verification preparation");
    })
    .await
    .unwrap();

    // While preparation is still paused, independent control tasks and pool
    // queries must complete on the single Tokio runtime worker.
    let control = within(tokio::spawn(async {
        tokio::task::yield_now().await;
        true
    }))
    .await
    .unwrap();
    assert!(control);
    let info_client = controller.clone();
    let info = within(tokio::task::spawn_blocking(move || {
        info_client.get_tx_pool_info().unwrap()
    }))
    .await
    .unwrap();
    assert_eq!(info.pending_size, 1);
    assert!(
        pool.store
            .point(&target)
            .1
            .as_deref()
            .is_some_and(|entry| entry.accepted().is_none()),
        "transaction must still be paused before release"
    );

    release_tx.send(()).unwrap();
    observe(&pool, &target, |entry| entry.accepted().is_some()).await;

    controller.stop();
    within(generation).await.unwrap();
    assert!(pool.persistence_eligible());
    assert!(!pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_waits_for_its_own_publication_without_running_a_successor_callback() {
    use crate::authority::model::Source;
    let (pool, sink, _drain, _handle) = fixture();
    let outbox = Arc::clone(&pool.store.outbox);
    let (entered, mut observed) = tokio::sync::mpsc::unbounded_channel();
    let (release, gate) = std::sync::mpsc::channel();
    let gate = Mutex::new(gate);
    let mut callbacks = Callbacks::new();
    callbacks.register_pending(Box::new(move |_| {
        entered.send(()).unwrap();
        gate.lock().recv_timeout(Duration::from_secs(10)).unwrap();
    }));

    // Register the publisher but park it until both batches are in the FIFO.
    let mut publisher =
        Box::pin(Arc::clone(&outbox).run(endpoints(sink, callbacks), CancellationToken::new()));
    assert!(futures_util::poll!(publisher.as_mut()).is_pending());
    let mut clear = Box::pin(pool.clear(ClearScope::All));
    assert!(futures_util::poll!(clear.as_mut()).is_pending());
    let candidate = entry(&pool.store, output_tx(1_234), Source::Local);
    let (next, reject) = commit_admission(
        &pool.store,
        &candidate,
        10000,
        1,
        Status::Pending,
        &config(),
    )
    .unwrap();
    assert!(reject.is_none());
    let next = next.unwrap();
    let task = tokio::spawn(publisher);
    within(observed.recv()).await.unwrap();
    assert!(!next.is_published());
    assert!(matches!(
        futures_util::poll!(clear.as_mut()),
        std::task::Poll::Ready(Ok(()))
    ));
    release.send(()).unwrap();
    within(pool.wait_batch(next)).await.unwrap();
    outbox.close();
    within(task).await.unwrap().unwrap();
}
