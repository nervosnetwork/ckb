use super::*;
use crate::persisted::PersistenceSnapshot;
use crate::service::{TxPoolController, TxPoolServiceBuilder, TxVerificationResult};
use crate::{
    callback::Callbacks, policy::ingress::non_contextual_verify, test_support::DummyTxPoolNetwork,
};
use crate::{
    core::{
        entry::{Entry, Phase, Premises, Resolution, Status, hash_key},
        outbox::Class,
        queue::WorkSelection,
        state::OwnerEdit,
    },
    policy::{chain::ClearScope, ingress},
    runtime::{compute::PauseScope, jobs},
    service::ChainControl,
    tests::common::*,
};
use ckb_network::PeerIndex;
use ckb_types::{
    core::{TransactionView, error::OutPointError, tx_pool::TxStatus},
    packed::{Byte32, OutPoint},
};
use ckb_util::Mutex;
use ckb_verification::cache::init_cache;
use futures_util::FutureExt;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use tokio::sync::mpsc;

impl Pool {
    pub(crate) fn set_before_commit_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.store.before_commit.lock() = hook;
    }

    pub(crate) fn set_compute_spawn_hook(&self, hook: Option<crate::runtime::compute::SpawnHook>) {
        self.compute.set_spawn_hook(hook);
    }

    pub(crate) fn owner_hashes(&self) -> BTreeSet<Byte32> {
        self.store
            .capture_all()
            .owners
            .into_iter()
            .map(|e| e.hash())
            .collect()
    }

    pub(crate) fn lock_state_write_for_test(&self) -> impl Drop + '_ {
        self.store.state_write()
    }

    pub(crate) async fn pool_info(&self) -> Result<ckb_types::core::tx_pool::TxPoolInfo, Error> {
        let _permit = self.read_permit().await?;
        block_offload(|| query::summary(&self.store, &self.config))
    }

    pub(crate) async fn pool_ids(&self) -> Result<ckb_types::core::tx_pool::TxPoolIds, Error> {
        let _permit = self.read_permit().await?;
        block_offload(|| Ok(query::ids(&self.store)))
    }

    pub(crate) fn set_template_response_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        if let Some(template) = &self.template {
            template.set_build_response_hook(hook);
        }
    }

    pub(crate) fn current_block_template(
        &self,
        deadline: tokio::time::Instant,
    ) -> Result<Option<ckb_jsonrpc_types::BlockTemplate>, Error> {
        self.template
            .as_ref()
            .ok_or(Error::Full("block assembler disabled".into()))?
            .current(deadline)
    }

    pub(crate) async fn transaction(
        &self,
        hash: &Byte32,
    ) -> Result<ckb_types::core::tx_pool::TransactionWithStatus, ckb_error::AnyError> {
        self.transaction_sync(hash)
    }

    pub(crate) fn assert_state_invariants_for_test(&self) {
        crate::tests::oracle::assert_store_invariants(
            &self.store,
            self.config.max_ancestors_count,
            "pool invariants",
        );
    }
}

#[path = "stability.rs"]
mod stability;

fn service_builder(
    configuration: TxPoolConfig,
) -> (
    TxPoolServiceBuilder,
    TxPoolController,
    crate::service::TxVerificationResultReceiver,
) {
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    TxPoolServiceBuilder::new(
        configuration,
        chain_snapshot(),
        None,
        Arc::new(RwLock::new(init_cache())),
        &handle,
        FeeEstimator::new_dummy(),
    )
    .unwrap()
}

fn sync_pool_parts() -> (Arc<Pool>, RelaySink, RelayDrain) {
    Pool::with_store(
        config(),
        store(),
        Arc::new(RwLock::new(init_cache())),
        None,
        None,
        FeeEstimator::new_dummy(),
    )
    .unwrap()
}

async fn wait_service_started(controller: &TxPoolController) {
    wait_until(|| controller.service_started()).await;
}

async fn wait_active_settled(pool: &Pool, removed: Option<&Byte32>) {
    within(async {
        loop {
            let changed = pool.store.budget.active_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if removed.is_none_or(|h| pool.store.owner_of(h).is_none())
                && pool.store.budget.active_is_empty_for_test()
            {
                break;
            }
            assert!(!pool.is_faulted());
            changed.await;
        }
    })
    .await;
}

fn reserve_outbox_slots(pool: &Pool, count: usize, class: Class) -> Vec<impl Drop + use<>> {
    (0..count)
        .map(|_| pool.store.outbox.hold_quota_for_test(class))
        .collect()
}

fn install_fail_first_spawn(pool: &Pool) -> std::sync::mpsc::Receiver<()> {
    let attempts = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = std::sync::mpsc::channel();
    pool.set_compute_spawn_hook(Some(Arc::new(move |_| {
        if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            let _ = tx.send(());
            Some(Err(std::io::Error::other(
                "injected first compute thread failure",
            )))
        } else {
            None
        }
    })));
    rx
}

fn paused_maintenance_runtimes() -> (
    tokio::runtime::Runtime,
    tokio::runtime::Runtime,
    Arc<Pool>,
    RelaySink,
    RelayDrain,
) {
    let fixture_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (pool, sink, drain, _) = fixture_rt.block_on(async { pool_fixture() });
    let clock_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    (fixture_rt, clock_rt, pool, sink, drain)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn maintenance_exports_accepted_statuses_and_observes_clear() {
    use crate::tests::entry_metrics::exported_entries;

    async fn wait_entries(expected: [i64; 3]) {
        within(async {
            let mut poll = tokio::time::interval(Duration::from_millis(10));
            while exported_entries() != expected {
                poll.tick().await;
            }
        })
        .await;
    }

    ckb_metrics::METRICS_SERVICE_ENABLED.set(true).unwrap();
    let (pool, _, _, _) = pool_fixture();
    for (i, status) in [Status::Pending, Status::Gap, Status::Proposed]
        .into_iter()
        .enumerate()
    {
        accept_live(&pool.store, output_tx(31_200 + i as u32), 1, 1, status);
    }
    let maintenance = tokio::spawn(Arc::clone(&pool).maintain());
    wait_entries([1, 1, 1]).await;
    chain::commit_clear(&pool.store, ClearScope::All).unwrap();
    wait_entries([0, 0, 0]).await;
    pool.stop();
    within(maintenance).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_workers_leave_remote_work_queued_while_direct_submission_completes() {
    let (pool, sink, _, handle) = pool_with_config(TxPoolConfig {
        max_tx_verify_workers: 0,
        ..config()
    });
    let (remote, local) = (fund(&pool, 9040), fund(&pool, 9041));
    let cycles = pool.preview_ok(remote.clone()).await.cycles;
    let (tasks, publisher, _chain) = start_bg(&pool, &handle, sink, Callbacks::new());
    pool.remote_ok(remote.clone(), cycles, 95).await;
    pool.local_ok(local.clone()).await;
    assert!(pool.store.is_accepted(&local.hash()));
    assert_eq!(pool.pool_info().await.unwrap().verify_queue_size, 1);
    shutdown_pool(&pool, tasks, publisher).await;
    assert!(matches!(
        pool.store.must_owner(&remote.hash()).phase,
        Phase::Resolve
    ));
    assert_eq!(pool.store.capture_summary().queued, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commit_observes_notice_refund_before_its_first_wait_poll() {
    let (pool, sink, drain, _) = pool_fixture();
    let hash = tx(4110).hash();
    let effect = || {
        Effect::relay(TxVerificationResult::Reject {
            tx_hash: hash.clone(),
        })
    };
    let mut reservations = reserve_outbox_slots(
        &pool,
        crate::constants::EFFECT_JOURNAL_REMOTE_MAX_BATCHES,
        Class::Remote,
    );
    let mut attempts = 0;
    let batch = within(pool.commit_attempt(|| {
        attempts += 1;
        if attempts == 1 {
            let refused = pool
                .store
                .outbox
                .commit(vec![effect()], Class::Remote)
                .err()
                .unwrap();
            assert!(matches!(refused, Error::Full(FullReason::NoticeOutbox)));
            drop(reservations.pop().unwrap());
            return Err(refused);
        }
        Ok(pool
            .store
            .commit_with(|tx| tx.commit_effects(vec![effect()], Class::Remote))?
            .1)
    }))
    .await
    .unwrap()
    .unwrap();
    assert_eq!(attempts, 2);
    drop(reservations);
    drain_outbox(&pool, sink).await;
    within(batch.wait(&pool.store.outbox)).await.unwrap();
    let relayed = drain_relay(&drain);
    assert!(matches!(&relayed[..], [TxVerificationResult::Reject { tx_hash }] if *tx_hash == hash));
    pool.stop();
    assert!(pool.persistence_eligible());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn empty_workers_observe_store_faults_while_compute_capacity_is_full() {
    let (pool, _, _, _) = pool_fixture();
    let _cap = Arc::clone(&pool.cpu)
        .try_acquire_many_owned(pool.cpu.available_permits() as u32)
        .unwrap();
    let woken = WakeCounter::new();
    let waker = woken.waker();
    let mut ctx = Context::from_waker(&waker);
    let mut worker = Box::pin(Arc::clone(&pool).worker(WorkStage::Resolve, 0));
    assert!(worker.as_mut().poll(&mut ctx).is_pending());
    drop(pool.store.budget.active(Source::Local).unwrap());
    assert!(woken.take() > 0 && worker.as_mut().poll(&mut ctx).is_pending());
    pool.store.fault();
    assert!(
        woken.wakes() > 0
            && matches!(
                worker.as_mut().poll(&mut ctx),
                Poll::Ready(Err(Error::Fault("worker generation")))
            )
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_work_still_observes_peer_capacity_refunds() {
    let (pool, sink, _, _) = pool_fixture();
    let transaction = fund(&pool, 4111);
    let source = ingress::remote_source(71.into(), 1).unwrap();
    let mut held = Vec::new();
    while let Ok(p) = pool.store.budget.active(source) {
        held.push(p);
    }
    insert(&pool.store, entry(&pool.store, transaction.clone(), source));
    let cap = pool.cpu.available_permits();
    let mut worker = Box::pin(Arc::clone(&pool).worker(WorkStage::Resolve, 0));
    assert!(futures_util::poll!(worker.as_mut()).is_pending());
    assert!(pool.store.has_queued_work() && pool.cpu.available_permits() == cap);
    drop(held.pop().unwrap());
    let worker = tokio::spawn(worker);
    observe(&pool, &transaction.hash(), |e| {
        matches!(e.phase, Phase::Verify(_))
    })
    .await;
    pool.stop();
    within(worker).await.unwrap().unwrap();
    drop(held);
    assert!(pool.cpu.available_permits() == cap && pool.store.budget.active_is_empty_for_test());
    drain_outbox(&pool, sink).await;
    assert!(pool.persistence_eligible());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn active_pipeline_resolver_progresses_while_eight_remote_jobs_hold_their_memory() {
    let (pool, sink, _, _) = pool_with_config(TxPoolConfig {
        max_tx_verify_workers: 8,
        ..config()
    });
    let transaction = fund(&pool, 4112);
    pool.submit_remote(bounded(transaction.clone()), 1, 1.into())
        .await
        .unwrap();
    let held: Vec<_> = [1, 1, 2, 2, 3, 3, 4, 4]
        .into_iter()
        .map(|peer| {
            pool.store
                .budget
                .active(ingress::remote_source(peer.into(), 1).unwrap())
                .unwrap()
        })
        .collect();
    let resolver = tokio::spawn(Arc::clone(&pool).worker(WorkStage::Resolve, 0));
    observe(&pool, &transaction.hash(), |e| {
        matches!(e.phase, Phase::Verify(_))
    })
    .await;
    pool.stop();
    within(resolver).await.unwrap().unwrap();
    drop(held);
    drain_outbox(&pool, sink).await;
    assert!(pool.persistence_eligible());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_receive_resolve_verify_commit_publish_and_join() {
    let (pool, sink, drain, handle) = pool_fixture();
    let tx = fund(&pool, 4001);
    let cycles = pool
        .test_accept(bounded(tx.clone()))
        .await
        .unwrap()
        .unwrap()
        .cycles;
    assert!(pool.store.owner_of(&tx.hash()).is_none());
    let (sent, mut received) = mpsc::unbounded_channel();
    let (expected, current) = (tx.hash(), Arc::clone(&pool));
    let mut callbacks = Callbacks::new();
    callbacks.register_pending(Box::new(move |e| {
        if e.transaction.hash() == expected {
            assert!(current.store.is_accepted(&expected));
            assert!(crate::callback::in_callback());
            sent.send(e.transaction.hash()).unwrap();
        }
    }));
    let (tasks, publisher, _chain) = start_bg(&pool, &handle, sink, callbacks);
    pool.submit_remote(bounded(tx.clone()), cycles, PeerIndex::from(41))
        .await
        .unwrap();
    assert_eq!(within(received.recv()).await.unwrap(), tx.hash());
    pool.observe_accepted(&tx.hash()).await;
    shutdown_pool(&pool, tasks, publisher).await;
    assert!(drain_relay(&drain).into_iter().any(|r| {
        matches!(r, TxVerificationResult::Ok { original_peer: Some(p), tx_hash } if p == 41.into() && tx_hash == tx.hash())
    }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn suspended_workers_keep_verification_queued_and_dry_run_declines_without_waiting() {
    for resume_before_stop in [true, false] {
        let (pool, sink, _, handle) = pool_fixture();
        let tx = fund(&pool, if resume_before_stop { 4002 } else { 4006 });
        let cycles = pool
            .test_accept(bounded(tx.clone()))
            .await
            .unwrap()
            .unwrap()
            .cycles;
        pool.verification.suspend().unwrap();
        let (tasks, publisher, chain_sender) = start_bg(&pool, &handle, sink, Callbacks::new());
        pool.submit_remote(bounded(tx.clone()), cycles, PeerIndex::from(42))
            .await
            .unwrap();
        assert!(matches!(
            pool.store.must_owner(&tx.hash()).phase,
            Phase::Resolve
        ));
        if resume_before_stop {
            assert!(matches!(
                within(pool.test_accept(bounded(tx.clone()))).await.unwrap(),
                Err(Reject::Full(_))
            ));
            let (view, snapshot) = pool.store.snapshot();
            let (reply, response) = ckb_channel::oneshot::channel();
            chain_sender
                .send(ChainControl::Reconcile {
                    reply,
                    args: ChainReorgArgs::for_test(
                        Default::default(),
                        Default::default(),
                        snapshot,
                    ),
                })
                .await
                .unwrap();
            blocking(move || response.recv_timeout(Duration::from_secs(5)))
                .await
                .unwrap();
            assert!(
                pool.store.snapshot().0 > view
                    && within(pool.pool_info()).await.unwrap().verify_queue_size == 1
            );
            pool.verification.resume().unwrap();
            pool.observe_accepted(&tx.hash()).await;
            shutdown_pool(&pool, tasks, publisher).await;
            assert!(pool.verification.resume().is_err());
        } else {
            shutdown_pool(&pool, tasks, publisher).await;
            assert!(
                pool.store.capture_accepted().owners.len() == 1
                    && pool.store.owner_of(&tx.hash()).is_some()
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pause_during_compute_capacity_wait_and_suspended_futures_preserve_permits() {
    // 1. Pause refunds CPU permit, advances epoch, and stop wakes suspended waiters.
    let (pool, _, _, _) = pool_fixture();
    let cap = pool.cpu.available_permits();
    let occupied = Arc::clone(&pool.cpu)
        .try_acquire_many_owned(cap as u32)
        .unwrap();
    let mut compute = Box::pin(pool.compute_background());
    assert!(futures_util::poll!(compute.as_mut()).is_pending());
    let epoch = pool.compute.capacity_epoch();
    pool.verification.suspend().unwrap();
    drop(occupied);
    assert!(
        futures_util::poll!(compute.as_mut()).is_pending() && pool.cpu.available_permits() == cap
    );
    assert!(matches!(
        pool.try_direct_capacity(),
        Err(Error::Full(FullReason::Other("verification is suspended")))
    ));
    assert_eq!(
        (pool.cpu.available_permits(), pool.compute.capacity_epoch()),
        (cap, epoch.wrapping_add(1))
    );
    pool.verification.resume().unwrap();
    let admitted = within(compute).await.unwrap();
    assert!(pool.cpu.available_permits() < cap);
    drop(admitted);
    assert_eq!(pool.cpu.available_permits(), cap);
    pool.verification.suspend().unwrap();
    let mut compute = Box::pin(pool.compute_background());
    assert!(futures_util::poll!(compute.as_mut()).is_pending());
    pool.stop();
    assert!(
        matches!(within(compute).await, Err(Error::Closed))
            && pool.verification.resume().is_err()
            && pool.cpu.available_permits() == cap
    );

    // 2. Suspended computation leaves resolver, verifier, and local submission unstarted.
    let (pool, _, _, _) = pool_fixture();
    let queued = entry(&pool.store, tx(4007), Source::Local);
    insert(&pool.store, Arc::clone(&queued));
    let local = fund(&pool, 4008);
    pool.verification.suspend().unwrap();
    let cap = pool.cpu.available_permits();
    let mut resolver = Box::pin(Arc::clone(&pool).worker(WorkStage::Resolve, 0));
    let mut verifier = Box::pin(Arc::clone(&pool).worker(WorkStage::Verify, 0));
    let mut submission = Box::pin(pool.submit_local(bounded(local.clone())));
    assert!(futures_util::poll!(resolver.as_mut()).is_pending());
    assert!(futures_util::poll!(verifier.as_mut()).is_pending());
    assert!(futures_util::poll!(submission.as_mut()).is_pending());
    assert_eq!(pool.cpu.available_permits(), cap);
    assert!(Arc::ptr_eq(&pool.store.must_owner(&queued.hash()), &queued));
    assert!(
        pool.store.owner_of(&local.hash()).is_none()
            && pool.pool_info().await.unwrap().verify_queue_size == 1
    );
    pool.stop();
    within(resolver).await.unwrap();
    within(verifier).await.unwrap();
    assert!(matches!(within(submission).await, Err(Error::Closed)) && !pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn suspended_transaction_handlers_leave_chain_completion_independent() {
    use crate::service::ORDINARY_REQUEST_CAPACITY;

    let dir = tempfile::tempdir().unwrap();
    let (builder, controller, _) = service_builder(TxPoolConfig {
        max_tx_verify_workers: 1,
        persisted_data: dir.path().join("pool"),
        recent_reject: Default::default(),
        ..config()
    });
    let pool = builder.pool_for_test();
    controller.suspend_chunk_process().unwrap();
    let count = 4usize;
    let submissions: Vec<_> = (0..count)
        .map(|i| {
            let (c, tx) = (controller.clone(), fund(&pool, 91_100 + i as u32));
            tokio::spawn(async move { c.submit_local_tx_async(tx).await })
        })
        .collect();
    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    wait_until(|| {
        controller.service_started()
            || controller.direct.gate.ordinary_available() != ORDINARY_REQUEST_CAPACITY - count
    })
    .await;
    assert_eq!(*pool.commands.borrow(), ChunkCommand::Suspend);
    assert!(submissions.iter().all(|r| !r.is_finished()));
    let (client, snapshot) = (controller.clone(), pool.store.snapshot().1);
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
        Ok(res) => res.unwrap().unwrap(),
        Err(_) => within(completion).await.unwrap().unwrap(),
    }
    for response in submissions {
        within(response).await.unwrap().unwrap().unwrap();
    }
    controller.stop();
    within(generation).await.unwrap();
    assert!(!pool.is_faulted() && independent);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dry_run_under_active_pressure_returns_without_owner_or_publication_changes() {
    let (pool, _, _, _) = pool_fixture();
    let tx = fund(&pool, 4003);
    let mut active = Vec::new();
    while let Ok(m) = pool.store.budget.active(Source::Local) {
        active.push(m);
    }
    let (cpu_before, before) = (
        pool.cpu.available_permits(),
        pool.store.capture_all().owners.len(),
    );
    assert!(cpu_before > 0);
    assert!(matches!(
        within(pool.test_accept(bounded(tx))).await.unwrap(),
        Err(Reject::Full(_))
    ));
    assert_eq!(
        (
            pool.cpu.available_permits(),
            pool.store.capture_all().owners.len()
        ),
        (cpu_before, before)
    );
    assert!(!pool.is_faulted());
    drop(active);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relay_reset_and_batch_drain_rebuild_missing_levels_in_order_with_page_budget() {
    // 1. Reset rebuilds current missing levels and ignores retired owners.
    let (pool, sink, drain) = sync_pool_parts();
    let (peer, missing) = (PeerIndex::from(43), out(&tx(4444).hash()));
    let first = entry(
        &pool.store,
        tx(4004),
        ingress::remote_source(peer, 0).unwrap(),
    );
    insert(&pool.store, Arc::clone(&first));
    let first = replace(
        &pool.store,
        first,
        Phase::Waiting(op_keys([missing.clone()])),
    );
    let second = entry(
        &pool.store,
        tx(4005),
        ingress::remote_source(peer, 0).unwrap(),
    );
    insert(&pool.store, Arc::clone(&second));
    replace(
        &pool.store,
        second,
        Phase::Waiting(op_keys([missing.clone()])),
    );
    sink.publish(TxVerificationResult::GenerationReset);
    assert!(matches!(
        drain.try_recv(),
        Some(TxVerificationResult::GenerationReset)
    ));
    delete(&pool.store, first).unwrap();
    let levels = drain_relay(&drain);
    assert!(
        matches!(&levels[..], [TxVerificationResult::UnknownParents { peer: p, parents }] if *p == peer && parents.len() == 1 && parents.contains(&missing.tx_hash()))
    );
    assert!(!pool.is_faulted());

    // 2. Public batch drain keeps raw reset order before waiter reconstruction across all limits.
    for limit in [0, 1, 2, 3, usize::MAX] {
        let (pool, sink, drain) = sync_pool_parts();
        let missing = tx(8130).hash();
        insert(
            &pool.store,
            entry(&pool.store, tx(8131), remote(61, 1))
                .with_phase(Phase::Waiting(op_keys([out(&missing)]))),
        );
        sink.publish(TxVerificationResult::GenerationReset);
        sink.publish(TxVerificationResult::Reject {
            tx_hash: tx(8132).hash(),
        });
        let rx = crate::service::TxVerificationResultReceiver::from_authority(drain);
        let mut results = rx.drain(limit);
        assert_eq!(results.len(), limit.min(3));
        results.extend(rx.drain(16));
        let [reset, rejected, rebuilt]: [TxVerificationResult; 3] = results.try_into().unwrap();
        assert!(matches!(reset, TxVerificationResult::GenerationReset));
        assert!(
            matches!(rejected, TxVerificationResult::Reject { tx_hash } if tx_hash == tx(8132).hash())
        );
        assert!(
            matches!(rebuilt, TxVerificationResult::UnknownParents { peer, parents } if peer == 61.into() && parents == [missing].into_iter().collect())
        );
        assert!(rx.drain(16).is_empty() && rx.try_recv().is_none() && !pool.is_faulted());
    }

    // 3. Batch rebuild enforces fixed page budget (5, 4, 1) and resumes on next call.
    let (pool, sink, drain, _) = pool_fixture();
    let missing: BTreeSet<_> = (0..9)
        .map(|i| {
            let h = tx(8200 + i).hash();
            insert(
                &pool.store,
                entry(&pool.store, tx(8300 + i), remote(62, 1))
                    .with_phase(Phase::Waiting(op_keys([out(&h)]))),
            );
            h
        })
        .collect();
    sink.publish(TxVerificationResult::GenerationReset);
    let rx = crate::service::TxVerificationResultReceiver::from_authority(drain);
    within(rx.wait_for_drain()).await;
    let first = rx.drain(usize::MAX);
    assert!(
        first.len() == 5 && matches!(first.first(), Some(TxVerificationResult::GenerationReset))
    );
    assert!(rx.wait_for_drain().now_or_never().is_some());
    let second = rx.drain(usize::MAX);
    assert!(second.len() == 4 && rx.wait_for_drain().now_or_never().is_some());
    let third = rx.drain(usize::MAX);
    assert_eq!(third.len(), 1);
    let rebuilt: BTreeSet<_> = first
        .into_iter()
        .chain(second)
        .chain(third)
        .filter_map(|r| match r {
            TxVerificationResult::UnknownParents { peer, parents } => {
                assert!(peer == 62.into() && parents.len() == 1);
                parents.into_iter().next()
            }
            TxVerificationResult::GenerationReset => None,
            other => panic!("unexpected relay result: {other:?}"),
        })
        .collect();
    assert_eq!(rebuilt, missing);
    assert!(rx.drain(usize::MAX).is_empty() && !pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relay_overflow_rechecks_accepted_owners_and_parent_pressure_preserves_accepted() {
    // 1. Overflow rechecks pending hashes against accepted owners (and retains all after pool drop).
    let (pool, sink, drain) = sync_pool_parts();
    let accepted = pool.store.accept_pending(tx(8120));
    let unverified = entry(&pool.store, tx(8121), Source::Local);
    insert(&pool.store, Arc::clone(&unverified));
    let rx = crate::service::TxVerificationResultReceiver::from_authority(drain);
    for i in 0..=crate::service::ORDINARY_REQUEST_CAPACITY {
        sink.publish(TxVerificationResult::Reject {
            tx_hash: tx(i as u32).hash(),
        });
    }
    assert!(matches!(
        rx.try_recv(),
        Some(TxVerificationResult::GenerationReset)
    ));
    let absent = tx(8122).hash();
    let mut pending = vec![unverified.hash(), accepted.clone(), absent.clone()];
    rx.retain_stale_announcements(&mut pending);
    assert_eq!(pending, vec![unverified.hash(), absent]);
    drop(pool);
    let mut pending = vec![accepted.clone()];
    rx.retain_stale_announcements(&mut pending);
    assert_eq!(pending, vec![accepted]);

    // 2. Parent pressure rebuilds waiters without invalidating accepted results.
    let (pool, _, _, _) = pool_fixture();
    let (sink, receiver) = crate::core::outbox::production_authority_relay_mailbox(2, 1).unwrap();
    let drain = RelayDrain::new(receiver, &pool.store);
    let missing = tx(8130).hash();
    insert(
        &pool.store,
        entry(&pool.store, tx(8131), remote(61, 1))
            .with_phase(Phase::Waiting(op_keys([out(&missing)]))),
    );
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
            matches!(drain.try_recv(), Some(TxVerificationResult::Ok { tx_hash, .. }) if tx_hash == Byte32::new([byte; 32]))
        );
    }
    within(drain.wait_for_drain()).await;
    assert!(
        matches!(drain.try_recv(), Some(TxVerificationResult::UnknownParents { peer, parents }) if peer == 61.into() && parents == [missing].into_iter().collect())
    );
    assert!(drain.try_recv().is_none());
}

#[test]
fn live_cell_query_rejects_a_faulted_or_closed_generation() {
    let point = out(&tx(4006).hash());
    let pool = sync_pool(store());
    assert!(pool.live_cell(&point, false).is_ok());
    pool.fault();
    assert!(matches!(
        pool.live_cell(&point, false)
            .unwrap_err()
            .downcast_ref::<Error>(),
        Some(Error::Fault(_))
    ));
    let pool = sync_pool(store());
    pool.stop();
    assert!(matches!(
        pool.live_cell(&point, false)
            .unwrap_err()
            .downcast_ref::<Error>(),
        Some(Error::Closed)
    ));
}

#[cfg(feature = "internal")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn public_callback_queries_dry_runs_and_rejects_reentrant_mutation_then_service_joins() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = TxPoolConfig {
        persisted_data: dir.path().join("pool"),
        recent_reject: Default::default(),
        max_tx_verify_workers: 0,
        ..config()
    };
    let (mut builder, controller, _) = service_builder(cfg.clone());
    let pool = builder.pool_for_test();
    let (transaction, dry) = (fund(&pool, 4010), fund(&pool, 4011));
    let (expected, read_ctrl) = (transaction.hash(), controller.clone());
    let (sent, mut received) = mpsc::unbounded_channel();
    builder.register_pending(Box::new(move |e| {
        if e.transaction.hash() == expected {
            assert!(read_ctrl.get_tx_pool_info().unwrap().pending_size >= 3);
            assert!(read_ctrl.test_accept_tx(dry.clone()).unwrap().is_ok());
            assert!(read_ctrl.remove_local_tx(expected.clone()).is_err());
            assert!(read_ctrl.update_ibd_state(true).is_err());
            assert!(read_ctrl.package_txs(None).is_ok());
            sent.send(()).unwrap();
        }
    }));
    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    wait_service_started(&controller).await;
    let submit = controller.clone();
    blocking(move || submit.submit_local_tx(transaction))
        .await
        .unwrap()
        .unwrap();
    within(received.recv()).await.unwrap();
    controller.stop();
    within(generation).await.unwrap();
    assert!(pool.persistence_eligible() && !controller.service_started());
    let saved = crate::persisted::load_persistence_snapshot(&cfg).unwrap();
    assert!(saved.accepted.len() == 3 && saved.recovery.is_empty());
}

async fn public_requests_commit_while_publication_is_held(workers: usize, requests: usize) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = TxPoolConfig {
        max_tx_verify_workers: workers,
        persisted_data: dir.path().join("pool"),
        recent_reject: Default::default(),
        ..config()
    };
    let (mut builder, controller, _) = service_builder(cfg.clone());
    let pool = builder.pool_for_test();
    let txs: Vec<_> = (0..requests)
        .map(|i| fund(&pool, 4_030 + i as u32))
        .collect();
    let target = txs[0].hash();
    let (entered, mut callback) = mpsc::unbounded_channel();
    let (release, held) = std::sync::mpsc::channel();
    let held = Mutex::new(held);
    builder.register_pending(Box::new(move |e| {
        if e.transaction.hash() == target {
            entered.send(()).unwrap();
            assert!(!matches!(
                held.lock().recv_timeout(Duration::from_secs(10)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ));
        }
    }));
    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    wait_service_started(&controller).await;
    let mut responses = Vec::new();
    for (i, tx) in txs.iter().enumerate() {
        let (c, tx) = (controller.clone(), tx.clone());
        responses.push(tokio::spawn(
            async move { c.submit_local_tx_async(tx).await },
        ));
        if i == 0 {
            within(callback.recv()).await.unwrap();
        }
    }
    for tx in &txs {
        pool.observe_accepted(&tx.hash()).await;
    }
    assert!(responses.iter().all(|r| !r.is_finished()));
    let client = controller.clone();
    let info = blocking(move || {
        let info = client.get_tx_pool_info().unwrap();
        client.update_ibd_state(false).unwrap();
        info
    })
    .await;
    assert_eq!(info.pending_size, requests * 2);
    controller.stop();
    wait_until(|| !(controller.service_started())).await;
    assert!(
        !generation.is_finished(),
        "stop must join the entered callback"
    );
    release.send(()).unwrap();
    for r in responses {
        within(r).await.unwrap().unwrap().unwrap();
    }
    within(generation).await.unwrap();
    assert!(pool.persistence_eligible());
    assert_eq!(
        crate::persisted::load_persistence_snapshot(&cfg)
            .unwrap()
            .accepted
            .len(),
        requests * 2
    );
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
    let ((entered, cb_entered), (release, held)) =
        (std::sync::mpsc::channel(), std::sync::mpsc::channel());
    let ((ready, ctrl_rx), (finished, done_rx)) =
        (std::sync::mpsc::channel(), std::sync::mpsc::channel());
    let (endpoint, ep_released) = std::sync::mpsc::channel::<()>();
    let owner = std::thread::spawn(move || {
        let dir = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(if abort_generation { 1 } else { 2 })
            .enable_all()
            .build()
            .unwrap();
        let (controller, pool, submission, generation) = rt.block_on(async {
            let (mut builder, controller, _) = service_builder(TxPoolConfig {
                persisted_data: dir.path().join("pool"),
                recent_reject: Default::default(),
                max_tx_verify_workers: 0,
                ..config()
            });
            let pool = builder.pool_for_test();
            let tx = fund(&pool, 4_021);
            let (target, query, held) = (tx.hash(), controller.clone(), Mutex::new(held));
            builder.register_pending(Box::new(move |e| {
                let _ = &endpoint;
                if e.transaction.hash() == target {
                    assert_eq!(query.get_tx_pool_info().unwrap().pending_size, 2);
                    entered.send(()).unwrap();
                    held.lock().recv_timeout(timeout).unwrap();
                }
            }));
            let generation = builder.start_with_handle(DummyTxPoolNetwork);
            wait_service_started(&controller).await;
            let submit = controller.clone();
            let submission = std::thread::spawn(move || submit.submit_local_tx(tx));
            (controller, Arc::downgrade(&pool), submission, generation)
        });
        cb_entered.recv_timeout(timeout).unwrap();
        if abort_generation {
            generation.abort();
            rt.block_on(async {
                assert!(within(generation).await.unwrap_err().is_cancelled());
                blocking(|| ()).await;
            });
            assert!(matches!(
                ep_released.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));
        }
        ready.send(controller).unwrap();
        drop(rt);
        assert!(matches!(
            ep_released.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
        finished.send(()).unwrap();
        let _ = submission.join().unwrap();
        assert!(pool.upgrade().is_none());
    });
    let controller = ctrl_rx.recv_timeout(timeout).unwrap();
    let deadline = Instant::now() + timeout;
    while !controller.direct.gate.is_closed() {
        assert!(Instant::now() < deadline, "shutdown closes request intake");
        std::thread::yield_now();
    }
    assert!(matches!(
        done_rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    release.send(()).unwrap();
    done_rx.recv_timeout(timeout).unwrap();
    owner.join().unwrap();
}

#[cfg(feature = "internal")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fatal_generation_keeps_previous_persistence_file_unchanged_on_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = TxPoolConfig {
        persisted_data: dir.path().join("pool"),
        recent_reject: Default::default(),
        ..config()
    };
    crate::persisted::write_snapshot(&cfg.persisted_data, PersistenceSnapshot::default()).unwrap();
    let persisted = cfg.persisted_data.with_extension("v2");
    let before = std::fs::read(&persisted).unwrap();
    let (builder, controller, _) = service_builder(cfg);
    let pool = builder.pool_for_test();
    fund(&pool, 4012);
    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    wait_service_started(&controller).await;
    pool.fault();
    within(generation).await.unwrap();
    assert!(!pool.persistence_eligible() && std::fs::read(persisted).unwrap() == before);
}

#[cfg(feature = "internal")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn internal_insertion_preserves_metadata_duplicates_and_never_replaces_or_evicts() {
    // 1. Metadata & duplicate no-op without outbox effects.
    let (pool, _, _, _) = pool_fixture();
    let mut e =
        crate::TxEntry::dummy_resolve(tx(4200), 7, ckb_types::core::Capacity::shannons(100), 1234);
    e.timestamp = 123;
    pool.plug(vec![e.clone()], crate::PlugTarget::Proposed)
        .await
        .unwrap();
    let owner = pool.store.must_owner(&e.transaction().hash());
    let v = owner.accepted().unwrap();
    assert_eq!(
        (
            v.timestamp,
            v.size,
            v.scripts.cycles(),
            v.status(&owner.transaction, &pool.store.snapshot().1)
        ),
        (123, 1234, 7, Status::Proposed)
    );
    e.fee = ckb_types::core::Capacity::shannons(200);
    pool.plug(vec![e], crate::PlugTarget::Pending)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&pool.store.must_owner(&owner.hash()), &owner));
    pool.close_outbox();
    assert!(pool.store.outbox.drained());

    // 2. Plug never replaces or evicts an existing owner.
    for replacement in [false, true] {
        let (pool, _, _, _) = pool_with_config(TxPoolConfig {
            min_rbf_rate: ckb_types::core::FeeRate::from_u64(1),
            max_tx_pool_size: 1000,
            ..config()
        });
        let mk = |n| {
            if replacement {
                spend(n, &[OutPoint::default()], &[])
            } else {
                tx(n)
            }
        };
        let sz = if replacement { 100 } else { 750 };
        let first = crate::TxEntry::dummy_resolve(
            mk(4201),
            1,
            ckb_types::core::Capacity::shannons(100),
            sz,
        );
        let second = crate::TxEntry::dummy_resolve(
            mk(4202),
            1,
            ckb_types::core::Capacity::shannons(1_000_000),
            sz,
        );
        pool.plug(vec![first.clone()], crate::PlugTarget::Pending)
            .await
            .unwrap();
        let owner = pool.store.must_owner(&first.transaction().hash());
        assert!(
            pool.plug(vec![second], crate::PlugTarget::Pending)
                .await
                .is_err()
        );
        assert!(Arc::ptr_eq(&pool.store.must_owner(&owner.hash()), &owner));
        assert_eq!(pool.store.capture_all().owners.len(), 1);
        pool.close_outbox();
        assert!(pool.store.outbox.drained() && !pool.is_faulted());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_waiting_transaction_accepts_after_its_parent_completes_normal_verification() {
    let (pool, sink, _, handle) = pool_fixture();
    let parent = fund(&pool, 9013);
    let parent_pt = out(&parent.hash());
    let child = funded_tx(parent_pt.clone(), 19_999_998_000);
    let cycles = pool
        .test_accept(bounded(parent.clone()))
        .await
        .unwrap()
        .unwrap()
        .cycles;
    assert!(
        matches!(within(pool.test_accept(bounded(child.clone()))).await.unwrap(), Err(Reject::Resolve(OutPointError::Unknown(p))) if p == parent_pt)
    );
    assert!(pool.store.owner_of(&child.hash()).is_none());
    let (tasks, publisher, _chain) = start_bg(&pool, &handle, sink, Callbacks::new());
    for res in [
        within(pool.submit_local(bounded(child.clone())))
            .await
            .unwrap()
            .map(|_| ()),
        within(pool.enqueue_local_test(bounded(child.clone())))
            .await
            .unwrap(),
    ] {
        assert!(matches!(res, Err(Reject::Resolve(OutPointError::Unknown(p))) if p == parent_pt));
    }
    pool.submit_remote(bounded(child.clone()), cycles, 93.into())
        .await
        .unwrap();
    observe(&pool, &child.hash(), |e| {
        matches!(e.phase, Phase::Waiting(_))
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
    let h = Handle::new(tokio::runtime::Handle::current(), None);
    assert_eq!(
        pool.detail_blocking(&h, &child.hash())
            .unwrap()
            .entry_status,
        "unknown"
    );
    let waiting = pool.store.must_owner(&child.hash());
    assert!(matches!(
        within(pool.submit_local(bounded(child.clone())))
            .await
            .unwrap(),
        Err(Reject::Resolve(OutPointError::Unknown(_)))
    ));
    assert!(Arc::ptr_eq(&waiting, &pool.store.must_owner(&child.hash())));
    pool.submit_remote(bounded(parent.clone()), cycles, 94.into())
        .await
        .unwrap();
    pool.observe_accepted(&parent.hash()).await;
    pool.observe_accepted(&child.hash()).await;
    let info = pool.pool_info().await.unwrap();
    assert_eq!(
        (info.pending_size, info.proposed_size, info.orphan_size),
        (3, 0, 0)
    );
    assert_eq!(
        pool.detail_blocking(&h, &child.hash())
            .unwrap()
            .entry_status,
        "pending"
    );
    assert!(
        pool.store
            .must_owner(&child.hash())
            .accepted()
            .unwrap()
            .parents
            .contains(&hash_key(&parent.hash()))
    );
    shutdown_pool(&pool, tasks, publisher).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_test_duplicate_precedes_preparation_rejection() {
    let (pool, _, _, _) = pool_fixture();
    let missing = funded_tx(out(&tx(9016).hash()), 20_000_000_000);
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
    for t in [missing, invalid] {
        let orig = entry(&pool.store, t.clone(), Source::Local);
        insert(&pool.store, Arc::clone(&orig));
        assert!(
            matches!(within(pool.enqueue_local_test(bounded(t.clone()))).await.unwrap(), Err(Reject::Duplicated(h)) if h == t.hash())
        );
        assert!(Arc::ptr_eq(&orig, &pool.store.must_owner(&t.hash())));
    }
    pool.stop();
    pool.close_outbox();
    assert!(pool.persistence_eligible());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_rejections_retry_original_owner_changes_before_publication() {
    for terminal in ["non_contextual", "missing", "waiting", "verification"] {
        for present in [false, true] {
            for preview in [false, true] {
                let (pool, sink, _, _) = pool_fixture();
                let transaction = match terminal {
                    "non_contextual" => fund(&pool, 9020)
                        .as_advanced_builder()
                        .version(1u32)
                        .build(),
                    "missing" => funded_tx(out(&tx(9021).hash()), 20_000_000_000),
                    "waiting" => {
                        let p = funded_parent(9022, 20_000_000_000);
                        insert(&pool.store, entry(&pool.store, p.clone(), Source::Local));
                        funded_tx(out(&p.hash()), 19_999_999_000)
                    }
                    _ => fund(&pool, 9023)
                        .as_advanced_builder()
                        .set_cell_deps(vec![])
                        .build(),
                };
                let hash = transaction.hash();
                let cand = entry(&pool.store, transaction.clone(), Source::Local);
                let res_premises = if terminal == "non_contextual" {
                    assert!(
                        non_contextual_verify(pool.store.snapshot().1.consensus(), &transaction)
                            .is_err()
                    );
                    None
                } else {
                    non_contextual_verify(pool.store.snapshot().1.consensus(), &transaction)
                        .unwrap();
                    Some(
                        match jobs::resolve(&pool.store, &cand, &pool.config, None)
                            .unwrap()
                            .1
                        {
                            Resolution::Ready(r) if terminal == "verification" => {
                                r.premises.clone()
                            }
                            Resolution::Waiting(k, p) if terminal == "waiting" => {
                                assert!(k.contains(&op_key(
                                    &transaction.input_pts_iter().next().unwrap()
                                )));
                                p
                            }
                            Resolution::Rejected(Reject::Resolve(OutPointError::Unknown(_)), p)
                                if terminal == "missing" =>
                            {
                                p
                            }
                            _ => panic!("unexpected terminal: {terminal}"),
                        },
                    )
                };
                let before = present.then(|| {
                    insert(&pool.store, Arc::clone(&cand));
                    Arc::clone(&cand)
                });
                let successor = entry(&pool.store, transaction.clone(), Source::Recovery);
                let dir = tempfile::tempdir().unwrap();
                let recent = Arc::new(RecentReject::new(dir.path(), 100, 3600).unwrap());
                let publisher = tokio::spawn(Arc::clone(&pool.publisher).run(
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
                let (obs, weak, target, next, recs) = (
                    Arc::clone(&attempts),
                    Arc::downgrade(&pool),
                    hash.clone(),
                    Arc::clone(&successor),
                    Arc::clone(&recent),
                );
                *pool.store.before_commit.lock() = Some(Arc::new(move || {
                    let pool = weak.upgrade().unwrap();
                    let attempt = obs.fetch_add(1, Ordering::SeqCst);
                    assert!(attempt < 2 && recs.get(&target).unwrap().is_none());
                    if attempt == 0 {
                        let cur = pool.store.owner_of(&target);
                        assert!(match (before.as_ref(), cur.as_ref()) {
                            (None, None) => true,
                            (Some(e), Some(c)) => Arc::ptr_eq(e, c),
                            _ => false,
                        });
                        let view = pool.store.snapshot().0;
                        let edit = OwnerEdit::from_pair(cur, Some(Arc::clone(&next)))
                            .unwrap()
                            .unwrap();
                        commit_edits(&pool.store, vec![edit], Vec::new()).unwrap();
                        if let Some(p) = &res_premises {
                            pool.store.check_premises(view, p).unwrap();
                        }
                    } else {
                        assert!(Arc::ptr_eq(&next, &pool.store.must_owner(&target)));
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
                        assert!(matches!(reject, Reject::Verification(_)))
                    }
                    _ => assert!(
                        matches!(reject, Reject::Resolve(OutPointError::Unknown(p)) if p == transaction.input_pts_iter().next().unwrap())
                    ),
                }
                assert_eq!(
                    attempts.load(Ordering::SeqCst),
                    2,
                    "{terminal}/{present}/{preview}"
                );
                assert!(
                    Arc::ptr_eq(&successor, &pool.store.must_owner(&hash))
                        && pool.store.budget.active_is_empty_for_test()
                );
                shutdown_pool(&pool, JoinSet::new(), publisher).await;
                assert_eq!(recent.get(&hash).unwrap().is_some(), !preview);
                assert_eq!(recent.get_estimate_total_keys_num(), u64::from(!preview));
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suspended_direct_replan_releases_active_work_before_resume() {
    let (pool, sink, _, _) = pool_with_config(rbf_config());
    let transaction = fund(&pool, 9031);
    let _victim = pool
        .store
        .accept_fee(transaction.clone(), 1000, Status::Pending);
    let replacement = funded_tx(transaction.input_pts_iter().next().unwrap(), 19_999_990_000);
    arm_once_before_commit(&pool, |p| {
        let (_, snap) = p.store.snapshot();
        install_snapshot(&p.store, snap, Vec::new()).unwrap();
        p.verification.suspend().unwrap();
    });
    let publisher = spawn_publisher(&pool, sink, Callbacks::new());
    let (sub, hash) = (Arc::clone(&pool), replacement.hash());
    let task = tokio::spawn(async move { sub.submit_local(bounded(replacement)).await });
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
    assert!(pool.store.owner_of(&hash).is_none());
    pool.verification.resume().unwrap();
    within(task).await.unwrap().unwrap().unwrap();
    assert!(pool.store.is_accepted(&hash));
    shutdown_pool(&pool, JoinSet::new(), publisher).await;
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
        let (pool, sink, _, _) = pool_fixture();
        let transaction = fund(&pool, 9030);
        let (hash, input) = (
            transaction.hash(),
            transaction.input_pts_iter().next().unwrap(),
        );
        let successor = entry(&pool.store, transaction.clone(), Source::Recovery);
        let (next, producer) = (Arc::clone(&successor), input.tx_hash());
        arm_once_before_commit(&pool, move |p| match change {
            Change::Predecessor => insert(&p.store, Arc::clone(&next)),
            Change::Producer => {
                let owner = p.store.must_owner(&producer);
                membership::commit_removal(&p.store, &owner, &p.config, None).unwrap();
            }
            Change::View => {
                let (_, snap) = p.store.snapshot();
                install_snapshot(&p.store, snap, Vec::new()).unwrap();
            }
        });
        let publisher = spawn_publisher(&pool, sink, Callbacks::new());
        let before = pool.store.snapshot().0;
        let result = within(pool.submit_local(bounded(transaction)))
            .await
            .unwrap();
        assert!(pool.store.before_commit.lock().is_none());
        if matches!(change, Change::Producer) {
            assert!(
                matches!(result, Err(Reject::Resolve(OutPointError::Unknown(p))) if p == input)
            );
            assert!(pool.store.owner_of(&hash).is_none());
        } else {
            result.unwrap();
            let owner = pool.store.must_owner(&hash);
            assert!(owner.accepted().is_some());
            if matches!(change, Change::Predecessor) {
                assert_eq!(owner.arrival, successor.arrival);
            } else {
                assert_eq!(pool.store.snapshot().0, before + 1);
            }
        }
        assert!(pool.store.budget.active_is_empty_for_test());
        shutdown_pool(&pool, JoinSet::new(), publisher).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_test_queue_acknowledges_and_retries_original_absence_before_duplicate() {
    // 1. Retries original absence before duplicate when concurrent owner arrives.
    let (pool, sink, _, _) = pool_fixture();
    let transaction = fund(&pool, 9024);
    let hash = transaction.hash();
    let successor = entry(&pool.store, transaction.clone(), Source::Recovery);
    let inserted = Arc::new(AtomicBool::new(false));
    let (obs, target, next) = (Arc::clone(&inserted), hash.clone(), Arc::clone(&successor));
    arm_once_before_commit(&pool, move |p| {
        assert!(!obs.swap(true, Ordering::SeqCst) && p.store.owner_of(&target).is_none());
        insert(&p.store, Arc::clone(&next));
    });
    let publisher = spawn_publisher(&pool, sink, Callbacks::new());
    assert!(
        matches!(within(pool.enqueue_local_test(bounded(transaction))).await.unwrap(), Err(Reject::Duplicated(d)) if d == hash)
    );
    assert!(
        inserted.load(Ordering::SeqCst) && Arc::ptr_eq(&successor, &pool.store.must_owner(&hash))
    );
    assert!(
        matches!(successor.phase, Phase::Resolve) && pool.store.budget.active_is_empty_for_test()
    );
    shutdown_pool(&pool, JoinSet::new(), publisher).await;

    // 2. Acknowledges Verify queue before background validation runs.
    let dir = tempfile::tempdir().unwrap();
    let recent = Arc::new(RecentReject::new(dir.path(), 100, 3600).unwrap());
    let (mut pool, sink, _, _) = pool_fixture();
    Arc::get_mut(&mut pool).unwrap().recent = Some(Arc::clone(&recent));
    let valid = fund(&pool, 9014);
    let invalid = fund(&pool, 9015)
        .as_advanced_builder()
        .set_cell_deps(vec![])
        .build();
    let publisher = tokio::spawn(Arc::clone(&pool.publisher).run(
        Endpoints::new(
            Arc::new(DummyTxPoolNetwork),
            sink,
            Arc::new(Callbacks::new()),
            Some(recent),
            FeeEstimator::new_dummy(),
        ),
        CancellationToken::new(),
    ));
    for t in [&valid, &invalid] {
        within(pool.enqueue_local_test(bounded(t.clone())))
            .await
            .unwrap()
            .unwrap();
        let queued = pool.store.must_owner(&t.hash());
        assert!(matches!(queued.phase, Phase::Verify(_)));
        assert!(
            matches!(within(pool.enqueue_local_test(bounded(t.clone()))).await.unwrap(), Err(Reject::Duplicated(h)) if h == t.hash())
        );
        assert!(Arc::ptr_eq(&queued, &pool.store.must_owner(&t.hash())));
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
    pool.observe_accepted(&valid.hash()).await;
    observe_absent(&pool, &invalid.hash()).await;
    assert!(
        matches!(pool.transaction(&invalid.hash()).await.unwrap().tx_status, TxStatus::Rejected(r) if r.contains("ScriptNotFound"))
    );
    shutdown_pool(&pool, tasks, publisher).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dependency_readers_follow_admission_order_including_prepared_reads() {
    use ckb_types::{
        core::DepType,
        packed::{CellDep, OutPointVec},
        prelude::*,
    };

    let cfg = rbf_config();
    let (pool, sink, _, handle) =
        pool_with_store(cfg.clone(), Store::new(chain_snapshot(), &cfg).unwrap());
    let publisher = handle.spawn(
        Arc::clone(&pool.publisher)
            .run(endpoints(sink, Callbacks::new()), CancellationToken::new()),
    );
    for (idx, (dep_type, spend_group)) in [
        (DepType::Code, false),
        (DepType::DepGroup, false),
        (DepType::DepGroup, true),
    ]
    .into_iter()
    .enumerate()
    {
        let nonce = 91_000 + idx as u32 * 10;
        let producer = funded_parent(nonce, 20_000_000_000);
        pool.store.accept_pending(producer.clone());
        let member = out(&producer.hash());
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
        pool.store.accept_pending(group.clone());
        let group_pt = out(&group.hash());
        let dep = if dep_type == DepType::Code {
            member.clone()
        } else {
            group_pt.clone()
        };
        let spent = if spend_group { group_pt } else { member };
        let cand = fund(&pool, nonce + 2)
            .as_advanced_builder()
            .cell_dep(
                CellDep::new_builder()
                    .out_point(dep)
                    .dep_type(dep_type)
                    .build(),
            )
            .build();
        pool.preview_ok(cand.clone()).await;
        let earlier = fund(&pool, nonce + 3)
            .as_advanced_builder()
            .set_cell_deps(cand.cell_deps_iter().collect())
            .build();
        pool.local_ok(earlier.clone()).await;

        // Prepared plan built before spender wins must fail Stale afterward.
        let delayed = entry(&pool.store, cand.clone(), Source::Local);
        let (_, crate::core::entry::Resolution::Ready(resolved)) =
            jobs::resolve(&pool.store, &delayed, &pool.config, None).unwrap()
        else {
            panic!()
        };
        let verified = jobs::tests::verify(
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
        pool.local_ok(spender.clone()).await;
        assert!(matches!(
            commit_verified(
                &pool.store,
                &delayed,
                None,
                &verified,
                &pool.config,
                Admission::Commit
            ),
            Err(Error::Stale)
        ));
        assert!(pool.store.is_accepted(&earlier.hash()));

        // Symmetric read-before-spend: non-ancestor reader arriving after spender admits cleanly.
        pool.preview_ok(cand.clone()).await;
        pool.local_ok(cand.clone()).await;
        assert!(pool.store.is_accepted(&cand.hash()));
        assert!(pool.store.is_accepted(&spender.hash()));

        // Strict-ancestor conflict: descendant of spender reading spent cell rejects Dead(spent).
        let bad = funded_tx(out(&spender.hash()), 19_999_998_000)
            .as_advanced_builder()
            .set_cell_deps(cand.cell_deps_iter().collect())
            .build();
        let before = pool.pool_info().await.unwrap();
        for dry_run in [true, false] {
            let res = within(async {
                if dry_run {
                    pool.test_accept(bounded(bad.clone())).await
                } else {
                    pool.submit_local(bounded(bad.clone())).await
                }
            })
            .await
            .unwrap();
            assert!(matches!(res, Err(Reject::Resolve(OutPointError::Dead(p))) if p == spent));
            let after = pool.pool_info().await.unwrap();
            assert!(
                pool.store.owner_of(&bad.hash()).is_none()
                    && after.pending_size == before.pending_size
                    && after.orphan_size == 0
            );
        }
    }
    shutdown_pool(&pool, JoinSet::new(), publisher).await;
}

#[cfg(feature = "internal")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replay_query_unwind_is_counted_before_startup_and_faults_the_generation() {
    ckb_metrics::METRICS_SERVICE_ENABLED.set(true).unwrap();
    let failures = &ckb_metrics::handle().unwrap().ckb_tx_pool_pipeline_failures;
    let before = failures.handler_unwind.get();
    let dir = tempfile::tempdir().unwrap();
    let cfg = TxPoolConfig {
        persisted_data: dir.path().join("pool"),
        recent_reject: Default::default(),
        ..config()
    };
    let (mut builder, controller, _) = service_builder(cfg.clone());
    let pool = builder.pool_for_test();
    let (replayed, preview) = (fund(&pool, 9_015), fund(&pool, 9_016));
    crate::persisted::write_snapshot(
        &cfg.persisted_data,
        PersistenceSnapshot::new(vec![replayed.clone()], Vec::new()),
    )
    .unwrap();
    let path = cfg.persisted_data.with_extension("v2");
    let persisted = std::fs::read(&path).unwrap();
    let (target, query, hook_pool) = (replayed.hash(), controller.clone(), Arc::clone(&pool));
    let (sent, mut received) = mpsc::unbounded_channel();
    let (release, held) = std::sync::mpsc::sync_channel(1);
    let held = Mutex::new(held);
    builder.register_pending(Box::new(move |e| {
        if e.transaction.hash() == target {
            assert!(!query.service_started());
            *hook_pool.store.before_commit.lock() =
                Some(Arc::new(|| panic!("injected replay query unwind")));
            let res = query.test_accept_tx(preview.clone());
            *hook_pool.store.before_commit.lock() = None;
            sent.send(res).unwrap();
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
    assert!(
        pool.is_stopped()
            && !controller.service_started()
            && controller.direct.gate.is_closed()
            && !pool.persistence_eligible()
    );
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claimed_worker_retains_rejection_under_remote_notice_pressure_while_trusted_work_progresses_and_shutdown_joins()
 {
    let (pool, sink, drain, handle) = pool_fixture();
    let trusted = fund(&pool, 4090);
    let remote = funded_tx(out(&tx(4091).hash()), 20_000_000_000);
    let source = ingress::remote_source(94.into(), 1).unwrap();
    ingress::commit_ingress(&pool.store, Arc::new(remote.clone()), source).unwrap();
    let mut job = pool
        .store
        .pop(WorkStage::Resolve, WorkSelection::Any)
        .unwrap()
        .unwrap();
    let owner = Arc::clone(&job.entry);
    let reservations = reserve_outbox_slots(
        &pool,
        crate::constants::EFFECT_JOURNAL_REMOTE_MAX_BATCHES,
        Class::Remote,
    );
    let settling = Arc::clone(&pool);
    let mut settlement = Box::pin(async move {
        settling
            .reject_job(
                &job,
                Reject::Full("retained result".into()),
                &Premises::default(),
            )
            .await?;
        job.mark_handled();
        Ok::<(), Error>(())
    });
    assert!(poll_now(&mut settlement).is_pending());
    assert!(Arc::ptr_eq(&pool.store.must_owner(&remote.hash()), &owner));
    assert!(matches!(
        pool.store.budget.active(source),
        Err(Error::Full(FullReason::Other("peer active work")))
    ));
    let settlement = tokio::spawn(settlement);
    let (tasks, publisher, _chain) = start_bg(&pool, &handle, sink, Callbacks::new());
    pool.local_ok(trusted.clone()).await;
    assert!(pool.store.is_accepted(&trusted.hash()) && !settlement.is_finished());
    pool.stop();
    assert!(
        !settlement.is_finished() && Arc::ptr_eq(&pool.store.must_owner(&remote.hash()), &owner)
    );
    drop(reservations);
    within(settlement).await.unwrap().unwrap();
    assert!(
        pool.store.owner_of(&remote.hash()).is_none() && pool.store.budget.active(source).is_ok()
    );
    shutdown_pool(&pool, tasks, publisher).await;
    assert!(drain_relay(&drain).into_iter().any(
        |r| matches!(r, TxVerificationResult::Reject { tx_hash } if tx_hash == remote.hash())
    ));
    assert!(!pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn one_runtime_worker_preserves_direct_verification_query_and_shutdown_progress() {
    let (pool, sink, _, handle) = pool_fixture();
    let tx = fund(&pool, 4093);
    let (tasks, publisher, _chain) = start_bg(&pool, &handle, sink, Callbacks::new());
    pool.local_ok(tx.clone()).await;
    assert!(
        within(pool.pool_ids())
            .await
            .unwrap()
            .pending
            .contains(&tx.hash())
    );
    shutdown_pool(&pool, tasks, publisher).await;
}

async fn control_progress_while_sync_computation_is_at_capacity(workers: usize, capacity: usize) {
    let (pool, _, _, _) = pool_with_config(TxPoolConfig {
        max_tx_verify_workers: workers,
        ..config()
    });
    assert_eq!(pool.cpu.available_permits(), capacity);
    let (entered, mut received) = mpsc::unbounded_channel();
    let (mut releases, mut tasks) = (Vec::new(), JoinSet::new());
    for _ in 0..capacity {
        let (p, entered) = (Arc::clone(&pool), entered.clone());
        let (rel, wait) = std::sync::mpsc::sync_channel(1);
        releases.push(rel);
        tasks.spawn(async move {
            p.compute_background().await.unwrap().run(|| {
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
    within(tokio::spawn(async move {
        control.pool_ids().await.unwrap();
        tokio::time::sleep(Duration::from_millis(1)).await;
        control.stop();
    }))
    .await
    .unwrap();
    assert!(pool.is_stopped() && matches!(within(waiter).await, Err(Error::Closed)));
    for rel in releases {
        rel.send(()).unwrap();
    }
    while let Some(res) = within(tasks.join_next()).await {
        res.unwrap();
    }
    assert!(pool.cpu.available_permits() == capacity && !pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn four_runtime_workers_preserve_progress_across_sync_compute_capacities() {
    for (w, c) in [(3, 4), (2, 3), (0, 1)] {
        control_progress_while_sync_computation_is_at_capacity(w, c).await;
    }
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
    use crate::core::limits::ConcurrencyPlan;

    for (w, rt, bg, hr, active) in [
        (13, 19, 14, 2, 16),
        (12, 18, 13, 2, 15),
        (13, 18, 14, 1, 15),
        (13, 17, 14, 0, 15),
        (3, 4, 4, 0, 5),
        (0, 18, 1, 0, 2),
        (0, 2, 1, 0, 2),
    ] {
        let p = ConcurrencyPlan::derive(w, Some(rt)).unwrap();
        assert_eq!(
            (p.bg_compute, p.local_headroom, p.active_jobs),
            (bg, hr, active)
        );
    }
    let (snap, handle) = (
        chain_snapshot(),
        Handle::new(tokio::runtime::Handle::current(), None),
    );
    let new_pool = |w| {
        Pool::new(
            TxPoolConfig {
                max_tx_verify_workers: w,
                ..config()
            },
            Arc::clone(&snap),
            &handle,
            Arc::new(RwLock::new(init_cache())),
            None,
            None,
            FeeEstimator::new_dummy(),
        )
        .unwrap()
        .0
    };
    let p13 = new_pool(13);
    assert_eq!(
        (
            p13.cpu.available_permits(),
            p13.local_headroom_cpu
                .as_ref()
                .map(|s| s.available_permits()),
            p13.store.budget.limits.concurrency.active_jobs
        ),
        (14, Some(1), 15)
    );

    let pool = new_pool(12);
    assert_eq!(
        (
            pool.cpu.available_permits(),
            pool.local_headroom_cpu
                .as_ref()
                .map(|s| s.available_permits()),
            pool.store.budget.limits.concurrency.active_jobs
        ),
        (13, Some(2), 15)
    );

    let (mut bg, mut bg_mem) = (Vec::new(), Vec::new());
    for i in 0..13 {
        bg.push(pool.compute_background().await.unwrap());
        bg_mem.push(pool.store.budget.active(remote(i % 4, 1)).unwrap());
    }
    assert_eq!(pool.cpu.available_permits(), 0);
    let mut extra_bg = Box::pin(pool.compute_background());
    assert!(futures_util::poll!(extra_bg.as_mut()).is_pending());
    drop(extra_bg);

    let (l1_cpu, l1_mem) = pool.try_fast_direct_capacity().ok().unwrap();
    let (l2_cpu, l2_mem) = pool.try_fast_direct_capacity().ok().unwrap();
    assert!(matches!(
        pool.try_fast_direct_capacity(),
        Err(FastCapacityError::Contended)
    ));

    drop(l1_cpu);
    let epoch = pool.compute.capacity_epoch();
    assert!(
        matches!(
            pool.try_fast_direct_capacity(),
            Err(FastCapacityError::Contended)
        ) && pool.compute.capacity_epoch() == epoch
    );
    drop(l1_mem);
    assert_eq!(pool.compute.capacity_epoch(), epoch.wrapping_add(1));
    let reclaimed = pool.try_fast_direct_capacity().ok().unwrap();
    drop((l2_cpu, l2_mem, reclaimed));

    pool.verification.suspend().unwrap();
    assert!(matches!(
        pool.try_fast_direct_capacity(),
        Err(FastCapacityError::Suspended)
    ));
    pool.verification.resume().unwrap();
    drop((bg, bg_mem));

    // `compute_local` awaits both `cpu` and `local_headroom_cpu` concurrently.
    let headroom = Arc::clone(pool.local_headroom_cpu.as_ref().unwrap());
    let bg_held = Arc::clone(&pool.cpu)
        .try_acquire_many_owned(pool.cpu.available_permits() as u32)
        .unwrap();
    let hr_held = Arc::clone(&headroom)
        .try_acquire_many_owned(headroom.available_permits() as u32)
        .unwrap();
    let mut waiter = Box::pin(pool.compute_local());
    assert!(futures_util::poll!(waiter.as_mut()).is_pending());
    drop(hr_held);
    let acquired = within(waiter).await.unwrap();
    drop((acquired, bg_held));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_worker_low_concurrency_preserves_proposal_queue_capacity_under_64kib_pipeline() {
    let cfg = TxPoolConfig {
        max_tx_verify_workers: 0,
        ..config()
    };
    let (snap, handle) = (
        chain_snapshot(),
        Handle::new(tokio::runtime::Handle::current(), None),
    );
    let (default_pool, _, _) = Pool::new(
        cfg.clone(),
        Arc::clone(&snap),
        &handle,
        Arc::new(RwLock::new(init_cache())),
        None,
        None,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    assert_eq!(
        (
            default_pool.store.budget.limits.concurrency.active_jobs,
            default_pool.store.budget.limits.pipeline.bytes
        ),
        (2, 192_000_000)
    );
    assert!(default_pool.local_headroom_cpu.is_none());

    let limits = crate::core::limits::Limits::with_residency_for_runtime(
        &cfg,
        snap.consensus(),
        crate::constants::ResidencyLimits {
            accepted: 32_000_000,
            pipeline: 64 * 1024,
        },
        Some(2),
    )
    .unwrap();
    assert_eq!(
        (limits.concurrency.active_jobs, limits.pipeline.bytes),
        (2, 32 * 1024)
    );
    let (pool, sink, _, _) = pool_with_store(
        cfg.clone(),
        Store::with_limits(Arc::clone(&snap), &cfg, limits).unwrap(),
    );
    let (tasks, publisher, _chain) = start_bg(&pool, &handle, sink, Callbacks::new());
    let proposals = (0..48u32)
        .map(|n| bounded(funded_tx(out(&tx(80_000 + n).hash()), 20_000_000_000)))
        .collect();
    pool.submit_proposal_batch(proposals).await.unwrap();
    assert!(pool.owner_hashes().len() >= 8);
    shutdown_pool(&pool, tasks, publisher).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requeue_handles_view_change_concurrent_reconcile_stop_successor_and_removal() {
    // 1. View change requeues once and updates view.
    let (pool, _, _, _) = pool_fixture();
    let orig = entry(&pool.store, tx(4094), Source::Local);
    insert(&pool.store, Arc::clone(&orig));
    let mut sel = pool
        .store
        .pop(WorkStage::Resolve, WorkSelection::Any)
        .unwrap()
        .unwrap();
    install_snapshot(&pool.store, pool.store.snapshot().1, Vec::new()).unwrap();
    assert!(
        sel.current()
            && pool
                .store
                .pop(WorkStage::Resolve, WorkSelection::Any)
                .unwrap()
                .is_none()
    );
    assert!(matches!(
        pool.store.check_premises(sel.view, &Premises::default()),
        Err(Error::Stale)
    ));
    within(pool.requeue(&sel)).await.unwrap();
    sel.mark_handled();
    let succ = pool
        .store
        .pop(WorkStage::Resolve, WorkSelection::Any)
        .unwrap()
        .unwrap();
    assert!(
        !Arc::ptr_eq(&succ.entry, &orig)
            && succ.view == pool.store.snapshot().0
            && pool
                .store
                .pop(WorkStage::Resolve, WorkSelection::Any)
                .unwrap()
                .is_none()
    );
    chain::commit_clear(&pool.store, ClearScope::All).unwrap();
    drop((sel, succ));
    assert!(!pool.is_faulted() && !pool.store.budget.faulted());

    // 2. Concurrent chain reconciles even during stop.
    for stop in [false, true] {
        let (pool, _, _, _) = pool_fixture();
        let orig = entry(&pool.store, tx(4095), remote(1, 1));
        insert(&pool.store, Arc::clone(&orig));
        let mut sel = pool
            .store
            .pop(WorkStage::Resolve, WorkSelection::Any)
            .unwrap()
            .unwrap();
        arm_once_before_commit(&pool, move |p| {
            for _ in 0..3 {
                let cmd = ChainReorgArgs::for_test(
                    Default::default(),
                    Default::default(),
                    p.store.snapshot().1,
                );
                chain::commit_reconcile(&p.store, &cmd, &p.config).unwrap();
            }
            if stop {
                p.stop();
            }
        });
        within(pool.requeue(&sel)).await.unwrap();
        let succ = pool.store.must_owner(&orig.hash());
        assert!(!sel.current() && pool.store.snapshot().0 == sel.view + 3);
        assert!(
            matches!(succ.phase, Phase::Resolve)
                && succ.source == orig.source
                && succ.arrival == orig.arrival
        );
        assert!(
            pool.store.capture_summary().queued == 1
                && !pool.store.budget.active_is_empty_for_test()
        );
        sel.mark_handled();
        drop(sel);
        assert!(pool.store.budget.active_is_empty_for_test() && !pool.is_faulted());
    }

    // 3. Concurrent successor or removal is preserved.
    for remove in [false, true] {
        let (pool, _, _, _) = pool_fixture();
        let orig = entry(&pool.store, tx(4096), remote(1, 1));
        insert(&pool.store, Arc::clone(&orig));
        let mut sel = pool
            .store
            .pop(WorkStage::Resolve, WorkSelection::Any)
            .unwrap()
            .unwrap();
        let succ = (!remove).then(|| orig.with_source(Source::Recovery));
        let (o, next) = (Arc::clone(&orig), succ.clone());
        arm_once_before_commit(&pool, move |p| {
            let edit = OwnerEdit::from_pair(Some(Arc::clone(&o)), next.clone())
                .unwrap()
                .unwrap();
            commit_edits(&p.store, vec![edit], Vec::new()).unwrap();
        });
        within(pool.requeue(&sel)).await.unwrap();
        assert!(!sel.current());
        if let Some(s) = succ {
            assert!(
                Arc::ptr_eq(&pool.store.must_owner(&s.hash()), &s)
                    && pool.store.capture_summary().queued == 1
            );
        } else {
            assert!(
                pool.store.owner_of(&sel.entry.hash()).is_none()
                    && pool.store.capture_summary().queued == 0
            );
        }
        sel.mark_handled();
        drop(sel);
        assert!(pool.store.budget.active_is_empty_for_test() && !pool.is_faulted());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn legal_ingress_pressure_releases_remote_filter_without_ban_or_generation_loss() {
    let (pool, sink, drain, handle) = pool_with_pipeline(config(), 1_000_000);
    let transaction = funded_tx(out(&tx(4200).hash()), 20_000_000_000)
        .as_advanced_builder()
        .set_inputs(
            (0..128)
                .map(|n| ckb_types::packed::CellInput::new(out(&tx(4201 + n).hash()), 0))
                .collect(),
        )
        .build();
    let (tasks, publisher, _chain) = start_bg(&pool, &handle, sink, Callbacks::new());
    pool.remote_ok(transaction.clone(), 1, 97).await;
    assert!(
        pool.store.owner_of(&transaction.hash()).is_none() && !pool.store.peer_banned(97.into())
    );
    assert!(
        matches!(drain.try_recv(), Some(TxVerificationResult::Reject { tx_hash }) if tx_hash == transaction.hash())
    );
    assert!(!pool.is_faulted());
    shutdown_pool(&pool, tasks, publisher).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peer_pressure_refuses_rbf_without_losing_victim_and_same_peer_retry_succeeds() {
    let records = capture_rejections();
    let (pool, sink, drain, _) = pool_with_pipeline(rbf_config(), 1_000_000);
    let victim = fund(&pool, 4300);
    let replacement = funded_tx(victim.input_pts_iter().next().unwrap(), 19_999_990_000);
    let publisher = spawn_publisher(&pool, sink, Callbacks::new());
    let cycles = pool.local_ok(victim.clone()).await.cycles;
    let victim_owner = pool.store.must_owner(&victim.hash());
    let mut expected_ok = BTreeSet::from([
        (victim.input_pts_iter().next().unwrap().tx_hash(), None),
        (victim.hash(), None),
    ]);
    let peer = PeerIndex::from(97);
    let (mut queued, mut first_refused) = (Vec::new(), None);
    for nonce in 4301..4429 {
        let t = fund(&pool, nonce);
        expected_ok.insert((t.input_pts_iter().next().unwrap().tx_hash(), None));
        within(pool.submit_remote(bounded(t.clone()), cycles, peer))
            .await
            .unwrap();
        if pool.store.owner_of(&t.hash()).is_none() {
            first_refused = Some(t.hash());
            break;
        }
        queued.push(t);
    }
    let first_refused = first_refused.expect("bounded same-peer queue reaches quota");
    assert!(!queued.is_empty());
    let before = pool.store.owner_usage();
    within(pool.submit_remote(bounded(replacement.clone()), cycles, peer))
        .await
        .unwrap();
    assert!(
        pool.store.owner_of(&replacement.hash()).is_none()
            && Arc::ptr_eq(&pool.store.must_owner(&victim.hash()), &victim_owner)
    );
    assert!(pool.store.owner_usage() == before && !pool.store.peer_banned(peer));
    {
        let recs = records.lock();
        assert_eq!(recs.len(), 2);
        let r = recs
            .iter()
            .find(|r| r["hash"] == diagnostic_hash(&replacement.hash()))
            .unwrap();
        assert_eq!(
            (&r["event"], &r["reason"], &r["stage"], &r["peer"]),
            (
                &serde_json::json!("committed_rejection"),
                &serde_json::json!("Full(\"peer pipeline\")"),
                &serde_json::json!("ingress"),
                &serde_json::json!(peer.value())
            )
        );
        let acct = r["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["account"] == "peer")
            .unwrap();
        let bytes = acct["usage"]["bytes"].as_u64().unwrap();
        assert!(
            acct["usage"]["items"] == queued.len()
                && bytes > 0
                && bytes <= acct["limit"]["bytes"].as_u64().unwrap()
        );
    }

    let mut tasks = JoinSet::new();
    tasks.spawn(Arc::clone(&pool).worker(WorkStage::Resolve, 0));
    tasks.spawn(Arc::clone(&pool).worker(WorkStage::Verify, 0));
    let mut expected_rejects = BTreeSet::from([first_refused, replacement.hash()]);
    for t in queued {
        within(async {
            loop {
                let changed = pool.store.changed.notified();
                if pool
                    .store
                    .owner_of(&t.hash())
                    .as_deref()
                    .is_none_or(|e| e.accepted().is_some())
                {
                    break;
                }
                changed.await;
            }
        })
        .await;
        if pool.store.owner_of(&t.hash()).is_some() {
            expected_ok.insert((t.hash(), Some(peer)));
        } else {
            expected_rejects.insert(t.hash());
        }
    }
    within(pool.submit_remote(bounded(replacement.clone()), cycles, peer))
        .await
        .unwrap();
    pool.observe_accepted(&replacement.hash()).await;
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
        let recs = records.lock();
        let mut diagnosed = BTreeSet::new();
        for r in recs.iter() {
            assert!(
                r["reason"] == "Full(\"peer pipeline\")"
                    && r["peer"] == peer.value()
                    && diagnosed.insert(r["hash"].as_str().unwrap().to_owned())
            );
        }
        assert_eq!(
            diagnosed,
            expected_rejects.iter().map(diagnostic_hash).collect()
        );
    }
    expected_rejects.insert(victim.hash());
    let (mut ok, mut rejected) = (BTreeSet::new(), BTreeSet::new());
    for res in drain_relay(&drain) {
        match res {
            TxVerificationResult::Ok {
                tx_hash,
                original_peer,
            } => assert!(ok.insert((tx_hash, original_peer))),
            TxVerificationResult::Reject { tx_hash } => assert!(rejected.insert(tx_hash)),
            other => panic!("unexpected terminal: {other:?}"),
        }
    }
    assert!(ok == expected_ok && rejected == expected_rejects && !pool.store.peer_banned(peer));
    drop(victim_owner);
    within(pool.clear(ClearScope::All)).await.unwrap();
    shutdown_pool(&pool, tasks, publisher).await;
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
    let (pool, sink, _) = Pool::with_store(
        config(),
        store,
        Arc::new(RwLock::new(init_cache())),
        Some(assembler),
        None,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let (tasks, publisher, _chain) = start_bg(&pool, &handle, sink, Callbacks::new());
    let detached = BlockBuilder::default()
        .number(1)
        .parent_hash(snapshot.consensus().genesis_block().hash())
        .timestamp(201)
        .compact_target(snapshot.tip_header().compact_target())
        .epoch(snapshot.epoch_ext().number_with_fraction(1))
        .build();
    let cmd = ChainReorgArgs::for_test([detached.clone()].into(), Default::default(), snapshot);
    pool.reconcile(&cmd).await.unwrap();
    let template = pool.template.as_ref().unwrap();
    within(async {
        while !template
            .read(tokio::time::Instant::now() + crate::constants::BLOCK_TEMPLATE_TIMEOUT)
            .await
            .unwrap()
            .uncles
            .iter()
            .any(|u| u.hash == detached.hash().into())
        {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(!pool.is_faulted());
    shutdown_pool(&pool, tasks, publisher).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_templates_use_current_work_or_return_to_their_ordinary_slot() {
    use crate::service::RequestGate;

    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let (builder, mut client, _) = TxPoolServiceBuilder::new(
        config(),
        template_snapshot_with_child(None),
        Some(template_config(60_000)),
        Arc::new(RwLock::new(init_cache())),
        &handle,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let pool = builder.pool_for_test();
    client.direct.gate = RequestGate::new(2, 2);
    let request = || {
        let c = client.clone();
        tokio::task::spawn_blocking(move || c.get_block_template(None, None, None))
    };

    let _held = client.direct.gate.try_reserve_ordinary().unwrap();
    let startup = request();
    wait_until(|| client.direct.gate.ordinary_available() == 0).await;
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
    client.direct.gate.open();
    let first = within(startup).await.unwrap().unwrap().unwrap().work_id;
    drop(_held);
    assert_eq!(client.direct.gate.ordinary_available(), 2);

    // Hot hit obeys ordinary capacity while staying independent of external read permits.
    let (_o1, o2) = (
        client.direct.gate.try_reserve_ordinary().unwrap(),
        client.direct.gate.try_reserve_ordinary().unwrap(),
    );
    let (_r1, _r2) = (
        client.direct.gate.try_reserve_read().unwrap(),
        client.direct.gate.try_reserve_read().unwrap(),
    );
    assert!(
        within(request())
            .await
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("no available capacity")
    );
    drop(o2);
    assert_eq!(
        within(request()).await.unwrap().unwrap().unwrap().work_id,
        first
    );
    assert_eq!(client.direct.gate.ordinary_available(), 1);
    pool.stop();
    within(driver).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_parent_wait_and_request_commit_together_after_notice_pressure() {
    let (pool, sink, drain, _) = pool_fixture();
    let missing = out(&tx(4100).hash());
    let transaction = funded_tx(missing.clone(), 20_000_000_000);
    let source = ingress::remote_source(196.into(), 1).unwrap();
    ingress::commit_ingress(&pool.store, Arc::new(transaction.clone()), source).unwrap();
    let mut job = pool
        .store
        .pop(WorkStage::Resolve, WorkSelection::Any)
        .unwrap()
        .unwrap();
    let working = Arc::clone(&job.entry);
    let reservations = reserve_outbox_slots(
        &pool,
        crate::constants::EFFECT_JOURNAL_REMOTE_MAX_BATCHES,
        Class::Remote,
    );
    let cpu = pool.compute_background().await.unwrap();
    let mut settle = Box::pin(pool.resolve_job(&job, cpu, None));
    assert!(poll_now(&mut settle).is_pending());
    assert!(
        Arc::ptr_eq(&working, &pool.store.must_owner(&transaction.hash()))
            && drain.try_recv().is_none()
    );
    assert!(matches!(
        pool.store.budget.active(source),
        Err(Error::Full(FullReason::Other("peer active work")))
    ));
    drop(reservations);
    within(settle).await.unwrap();
    job.mark_handled();
    assert!(
        matches!(&pool.store.must_owner(&transaction.hash()).phase, Phase::Waiting(k) if k == &op_keys([missing.clone()]))
    );
    drop(job);
    assert!(pool.store.budget.active(source).is_ok());
    drain_outbox(&pool, sink).await;
    let relayed = drain_relay(&drain);
    assert!(
        matches!(&relayed[..], [TxVerificationResult::UnknownParents { peer, parents }] if *peer == 196.into() && *parents == [missing.tx_hash()].into_iter().collect())
    );
    pool.stop();
    assert!(!pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_non_contextual_rejection_preserves_empty_membership_for_send_and_dry_run() {
    let (pool, sink, _, _) = pool_fixture();
    let publisher = spawn_publisher(&pool, sink, Callbacks::new());
    let invalid = funded_tx(out(&tx(4102).hash()), 20_000_000_000)
        .as_advanced_builder()
        .version(1u32)
        .build();
    let mut occupied = Vec::new();
    for _ in 0..pool.cpu.available_permits() {
        occupied.push(pool.compute_background().await.unwrap());
    }
    assert!(
        matches!(within(pool.test_accept(bounded(invalid.clone()))).await.unwrap(), Err(Reject::Full(r)) if r == "active computation")
    );
    assert!(pool.store.capture_all().owners.is_empty());
    drop(occupied);
    for dry_run in [true, false] {
        let res = within(async {
            if dry_run {
                pool.test_accept(bounded(invalid.clone())).await
            } else {
                pool.submit_local(bounded(invalid.clone())).await
            }
        })
        .await
        .unwrap();
        assert!(
            matches!(res, Err(Reject::Verification(_)))
                && pool.store.capture_all().owners.is_empty()
                && pool.store.budget.active(Source::Local).is_ok()
        );
    }
    assert!(matches!(
        within(pool.enqueue_local_test(bounded(invalid)))
            .await
            .unwrap(),
        Err(Reject::Verification(_))
    ));
    assert!(pool.store.capture_all().owners.is_empty());
    shutdown_pool(&pool, JoinSet::new(), publisher).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_limit_diagnostics_do_not_wait_for_capacity_events() {
    let (pool, _, _, _) = pool_fixture();
    for reason in [
        "notice outbox",
        "chain transition",
        "pipeline",
        "replacement history",
    ] {
        let mut attempts = 0;
        let res = within(pool.commit_attempt::<()>(|| {
            attempts += 1;
            Err(Error::Full(reason.into()))
        }))
        .await;
        assert!(
            matches!(res, Err(Error::Full(FullReason::Other(v))) if v == reason) && attempts == 1
        );
    }
    pool.stop();
    pool.close_outbox();
    assert!(pool.persistence_eligible());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_replacement_history_and_chain_spent_filtering_replay_cleanly() {
    use crate::core::entry::RecoveryTriggers;
    use ckb_store::ChainStore;
    use ckb_test_chain_utils::{always_success_consensus, create_always_success_out_point};
    use ckb_types::{core::DepType, packed::CellDep, prelude::*};

    // 1. Replacement history saves in recovery partition and re-enters through verified recovery.
    let dir = tempfile::tempdir().unwrap();
    let cfg = TxPoolConfig {
        persisted_data: dir.path().join("pool"),
        ..rbf_config()
    };
    let (pool, sink, _, _) = pool_with_config(cfg.clone());
    let transaction = fund(&pool, 6403);
    let replacement = funded_tx(transaction.input_pts_iter().next().unwrap(), 19_999_990_000);
    let publisher = spawn_publisher(&pool, sink, Callbacks::new());
    pool.local_ok(transaction.clone()).await;
    pool.local_ok(replacement.clone()).await;
    assert!(matches!(
        pool.store.must_owner(&transaction.hash()).phase,
        Phase::Replaced(_)
    ));
    within(pool.save()).await.unwrap();
    let saved = crate::persisted::load_persistence_snapshot(&cfg).unwrap();
    assert!(
        saved
            .accepted
            .iter()
            .any(|t| t.hash() == replacement.hash())
            && !saved
                .accepted
                .iter()
                .any(|t| t.hash() == transaction.hash())
    );
    assert!(saved.recovery.len() == 1 && saved.recovery[0].hash() == transaction.hash());
    shutdown_pool(&pool, JoinSet::new(), publisher).await;

    let (restored, sink, _, _) = pool_fixture();
    fund(&restored, 6403);
    let publisher = spawn_publisher(&restored, sink, Callbacks::new());
    let blocked = within(
        restored.replay(
            PersistenceSnapshot::new(vec![replacement.clone()], saved.recovery.clone())
                .prepare_replay()
                .unwrap(),
        ),
    )
    .await
    .unwrap();
    assert!(blocked == (1, 1) && restored.store.owner_of(&transaction.hash()).is_none());
    assert!(
        within(restored.remove_local(&replacement.hash()))
            .await
            .unwrap()
            .unwrap()
    );
    let ok = within(
        restored.replay(
            PersistenceSnapshot::new(Vec::new(), saved.recovery)
                .prepare_replay()
                .unwrap(),
        ),
    )
    .await
    .unwrap();
    assert!(
        ok == (1, 0)
            && restored
                .store
                .must_owner(&transaction.hash())
                .accepted()
                .unwrap()
                .scripts
                .cycles()
                > 0
    );
    shutdown_pool(&restored, JoinSet::new(), publisher).await;

    // 2. Chain-spent history is omitted from saved snapshot while live recovery and revivable owners remain.
    let dir = tempfile::tempdir().unwrap();
    let cfg = TxPoolConfig {
        persisted_data: dir.path().join("pool"),
        ..config()
    };
    let (pool, _, _, _) = pool_with_config(cfg.clone());
    let (chain, live) = chain_store(Arc::new(always_success_consensus()));
    let point = create_always_success_out_point();
    assert!(live.have_cell(&point) && live.transaction_exists(&point.tx_hash()));
    install_snapshot(&pool.store, Arc::clone(&live), vec![]).unwrap();

    let history = |n, inp: OutPoint| {
        let o = entry(
            &pool.store,
            spend(n, std::slice::from_ref(&inp), &[]),
            Source::Recovery,
        );
        insert(&pool.store, Arc::clone(&o));
        replace(
            &pool.store,
            o,
            Phase::Replaced(RecoveryTriggers::BlockedDependencies(op_keys([inp]))),
        )
    };
    let old = history(6404, point.clone());
    let child = history(6405, out(&old.hash()));
    let group_reader = |n, member| {
        let group = CellDep::new_builder()
            .out_point(out(&tx(n).hash()))
            .dep_type(DepType::DepGroup)
            .build();
        let o = entry(
            &pool.store,
            output_tx(n).as_advanced_builder().cell_dep(group).build(),
            Source::Recovery,
        );
        insert(&pool.store, Arc::clone(&o));
        replace(
            &pool.store,
            o,
            Phase::Replaced(RecoveryTriggers::BlockedDependencies(op_keys([member]))),
        )
    };
    let reader = group_reader(6407, point.clone());
    let indirect = group_reader(6408, out(&child.hash()));
    let active = entry(
        &pool.store,
        spend(6406, std::slice::from_ref(&point), &[]),
        Source::Recovery,
    );
    insert(&pool.store, Arc::clone(&active));

    within(pool.save()).await.unwrap();
    assert_eq!(
        crate::persisted::load_persistence_snapshot(&cfg)
            .unwrap()
            .recovery
            .len(),
        5
    );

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
    assert!(!spent.have_cell(&point) && spent.transaction_exists(&point.tx_hash()));
    install_snapshot(&pool.store, spent, vec![]).unwrap();
    let expected = vec![active.transaction.as_ref().clone()];
    let mut captured = pool.store.capture_all();
    captured.owners.sort_by_key(|e| !Arc::ptr_eq(e, &indirect));
    assert_eq!(
        persistence::persistence_snapshot(captured)
            .unwrap()
            .recovery,
        expected
    );
    within(pool.save()).await.unwrap();
    assert_eq!(
        crate::persisted::load_persistence_snapshot(&cfg)
            .unwrap()
            .recovery,
        expected
    );
    for o in [old, child, reader, indirect] {
        assert!(Arc::ptr_eq(&o, &pool.store.must_owner(&o.hash())));
    }
    install_snapshot(&pool.store, live, vec![]).unwrap();
    within(pool.save()).await.unwrap();
    assert_eq!(
        crate::persisted::load_persistence_snapshot(&cfg)
            .unwrap()
            .recovery
            .len(),
        5
    );

    // 3. Explicit save reports disk write failure.
    let dir = tempfile::tempdir().unwrap();
    let bad_cfg = TxPoolConfig {
        persisted_data: dir.path().join("pool"),
        ..config()
    };
    std::fs::create_dir(bad_cfg.persisted_data.with_extension("v2")).unwrap();
    let (pool, _, _, _) = pool_with_config(bad_cfg);
    assert!(
        pool.save()
            .await
            .unwrap_err()
            .to_string()
            .contains("Failed to rename temp file")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persistence_save_and_replay_recovers_dep_group_member_in_reverse_order() {
    use ckb_types::{
        core::DepType,
        packed::{CellDep, OutPointVec},
        prelude::*,
    };

    let dir = tempfile::tempdir().unwrap();
    let cfg = TxPoolConfig {
        persisted_data: dir.path().join("pool_dep_group"),
        ..config()
    };
    let (pool, _, _, _) = pool_with_config(cfg.clone());
    let (member_m, group_seed, reader_seed) =
        (fund(&pool, 6901), fund(&pool, 6902), fund(&pool, 6903));
    let group_data = OutPointVec::new_builder()
        .push(out(&member_m.hash()))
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
                .out_point(out(&group_g.hash()))
                .dep_type(DepType::DepGroup)
                .build(),
        )
        .build();
    for t in [&member_m, &group_g, &reader_r] {
        insert(&pool.store, entry(&pool.store, t.clone(), Source::Recovery));
    }
    within(pool.save()).await.unwrap();
    let saved = crate::persisted::load_persistence_snapshot(&cfg).unwrap();
    assert_eq!(saved.recovery.len(), 3);

    // Full 6-permutation v1/v2 ordering is covered in persisted.rs; here verify
    // end-to-end Pool replay on both saved snapshot and worst-case reverse order.
    for recovery in [
        vec![reader_r.clone(), group_g.clone(), member_m.clone()],
        saved.recovery,
    ] {
        let (restored, sink, _, _) = pool_fixture();
        for n in [6901, 6902, 6903] {
            let _ = fund(&restored, n);
        }
        let publisher = spawn_publisher(&restored, sink, Callbacks::new());
        let prepared = PersistenceSnapshot::new(Vec::new(), recovery)
            .prepare_replay_with_snapshot(&restored.current_snapshot())
            .unwrap();
        assert_eq!(within(restored.replay(prepared)).await.unwrap(), (3, 0));
        assert!([&member_m, &group_g, &reader_r].iter().all(|t| {
            restored
                .store
                .owner_of(&t.hash())
                .and_then(|o| o.accepted().cloned())
                .is_some()
        }));
        shutdown_pool(&restored, JoinSet::new(), publisher).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn optional_history_pressure_preserves_local_and_owned_job_admission() {
    for (local, stop) in [(false, false), (true, false), (false, true), (true, true)] {
        let cfg = TxPoolConfig {
            max_tx_verify_workers: 1,
            ..rbf_config()
        };
        let (pool, sink, _, _) = pool_with_pipeline(cfg, if local { 64_000 } else { 96_000 });
        let transaction = fund(&pool, 7300);
        let input = transaction.input_pts_iter().next().unwrap();
        let incumbent = pool.store.accept_fee(transaction, 1_000, Status::Pending);
        let replacement = funded_tx(input.clone(), 19_999_990_000);
        let source = if local {
            Source::Local
        } else {
            remote(7300, 1)
        };
        let cand = entry(&pool.store, replacement.clone(), source);
        let verified = verification_fixture(&pool.store, &cand, 10_000, 1, Status::Pending);
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut callbacks = Callbacks::new();
        {
            let (ev, v) = (Arc::clone(&events), incumbent.clone());
            callbacks.register_reject(Box::new(move |e, _| {
                if e.transaction.hash() == v {
                    ev.lock().push("rejected");
                }
            }));
            let (ev, a) = (Arc::clone(&events), cand.hash());
            callbacks.register_pending(Box::new(move |e| {
                if e.transaction.hash() == a {
                    ev.lock().push("accepted");
                }
            }));
        }
        let publisher = spawn_publisher(&pool, sink, callbacks);
        let attempts = Arc::new(AtomicUsize::new(0));
        let arm_stop = || {
            let (weak, att) = (Arc::downgrade(&pool), Arc::clone(&attempts));
            *pool.store.before_commit.lock() = Some(Arc::new(move || {
                if att.fetch_add(1, Ordering::SeqCst) == 0 && stop {
                    weak.upgrade().unwrap().stop();
                }
            }));
        };
        if local {
            arm_stop();
            let res = within(pool.submit_local(bounded(replacement))).await;
            if stop {
                assert!(res.is_ok() || matches!(res, Err(Error::Closed)));
            } else {
                res.unwrap().unwrap();
            }
        } else {
            let queued = cand.with_phase(Phase::Verify(Arc::clone(verified.resolved())));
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
        *pool.store.before_commit.lock() = None;
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "local={local}, stop={stop}"
        );
        if !stop {
            assert!(pool.store.is_accepted(&cand.hash()));
            assert!(pool.store.owner_of(&incumbent).is_none());
            assert!(
                !pool
                    .store
                    .state_read()
                    .waiters
                    .contains_key(&crate::core::entry::OutPointKey::from_out_point(&input))
            );
        }
        assert!(!pool.is_faulted());
        shutdown_pool(&pool, JoinSet::new(), publisher).await;
        if !stop {
            assert_eq!(*events.lock(), vec!["rejected", "accepted"]);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_queries_expose_acceptance_and_count_remaining_verification_work() {
    let (pool, sink, _, _) = pool_fixture();
    let cand = entry(&pool.store, tx(7350), Source::Local);
    insert(&pool.store, Arc::clone(&cand));
    assert_eq!(
        pool.transaction_status(&cand.hash()).unwrap(),
        (TxStatus::Unknown, None)
    );
    assert_eq!(pool.pool_info().await.unwrap().verify_queue_size, 1);

    let waiting = replace(
        &pool.store,
        cand,
        Phase::Waiting(op_keys([out(&tx(7351).hash())])),
    );
    let s = pool.pool_info().await.unwrap();
    assert_eq!((s.orphan_size, s.verify_queue_size), (1, 0));
    let cand = replace(&pool.store, waiting, Phase::Resolve);
    let verified = verification_fixture(&pool.store, &cand, 1, 7, Status::Pending);
    let queued = replace(
        &pool.store,
        cand,
        Phase::Verify(Arc::clone(verified.resolved())),
    );
    assert_eq!(pool.pool_info().await.unwrap().verify_queue_size, 1);
    let mut job = pool
        .store
        .pop(WorkStage::Verify, WorkSelection::Any)
        .unwrap()
        .unwrap();
    assert!(
        Arc::ptr_eq(&job.entry, &queued) && pool.pool_info().await.unwrap().verify_queue_size == 0
    );
    assert_eq!(
        pool.transaction_status(&queued.hash()).unwrap(),
        (TxStatus::Unknown, None)
    );
    pool.accept_job(&job, &verified).await.unwrap();
    job.mark_handled();
    drop(job);
    assert_eq!(
        pool.transaction_status(&queued.hash()).unwrap(),
        (TxStatus::Pending, Some(7))
    );
    let accepted = pool.transaction(&queued.hash()).await.unwrap();
    assert_eq!(
        (
            accepted.transaction.unwrap().hash(),
            accepted.cycles,
            accepted.fee
        ),
        (
            queued.hash(),
            Some(7),
            Some(ckb_types::core::Capacity::shannons(1))
        )
    );
    let s = pool.pool_info().await.unwrap();
    assert_eq!((s.pending_size, s.verify_queue_size), (1, 0));
    pool.stop();
    drain_outbox(&pool, sink).await;
    assert!(pool.persistence_eligible());
}

#[test]
fn maintenance_retries_refused_notice_page_on_refund_and_ignores_refunds_when_idle() {
    // 1. Retries refused notice page immediately on refund without advancing paused clock.
    for publish_refund in [false, true] {
        let (_f, clock_rt, pool, sink, drain) = paused_maintenance_runtimes();
        clock_rt.block_on(async {
            let parent = entry(&pool.store, output_tx(6127), Source::Local);
            let pt = out(&parent.hash());
            let child = entry(&pool.store, spend(6128, std::slice::from_ref(&pt), &[]), Source::Recovery).with_phase(Phase::Waiting(op_keys([pt])));
            insert(&pool.store, Arc::clone(&parent));
            insert(&pool.store, Arc::clone(&child));
            delete(&pool.store, parent).unwrap();

            let filler = tx(6129).hash();
            let total_trusted = crate::constants::EFFECT_JOURNAL_REMOTE_MAX_BATCHES + crate::constants::EFFECT_TRUSTED_HEADROOM_BATCHES;
            let mut reservations = reserve_outbox_slots(&pool, total_trusted - usize::from(publish_refund), Class::Trusted);
            if publish_refund {
                pool.store.outbox.commit(vec![Effect::relay(TxVerificationResult::Reject { tx_hash: filler.clone() })], Class::Trusted).unwrap().unwrap().activate(&pool.store.outbox);
            }
            assert!(matches!(commit_wake_sync(&pool.store, &mut None), Err(Error::Full(FullReason::NoticeOutbox))));
            let publisher = Arc::clone(&pool.publisher).run(endpoints(sink, Callbacks::new()), CancellationToken::new());
            let maintenance = Arc::clone(&pool).maintain();
            tokio::pin!(publisher, maintenance);
            assert!(futures_util::poll!(maintenance.as_mut()).is_pending() && futures_util::poll!(maintenance.as_mut()).is_pending());
            assert!(Arc::ptr_eq(&pool.store.must_owner(&child.hash()), &child) && pool.store.wake_page(&mut None).is_some());
            let before = tokio::time::Instant::now();
            let (mut changed, mut room) = (NotifiedProbe::new(&pool.store.changed), NotifiedProbe::new(&pool.store.outbox.room));
            if publish_refund { assert!(futures_util::poll!(publisher.as_mut()).is_pending()); } else { drop(reservations.pop().unwrap()); }
            assert!(room.is_ready() && !changed.is_ready());
            assert!(futures_util::poll!(maintenance.as_mut()).is_pending() && tokio::time::Instant::now() == before);
            assert!(pool.store.owner_of(&child.hash()).is_none() && pool.store.wake_page(&mut None).is_none());

            pool.stop();
            within(maintenance).await.unwrap();
            drop(reservations);
            pool.close_outbox();
            within(publisher).await.unwrap();
            if publish_refund {
                assert!(matches!(drain.try_recv(), Some(TxVerificationResult::Reject { tx_hash }) if tx_hash == filler));
            }
            assert!(drain.try_recv().is_none() && pool.persistence_eligible());
        });
    }

    // 2. Idle maintenance ignores notice refunds.
    let (_f, clock_rt, pool, sink, _) = paused_maintenance_runtimes();
    clock_rt.block_on(async {
        let woken = WakeCounter::new();
        let waker = woken.waker();
        let mut ctx = Context::from_waker(&waker);
        let maintenance = Arc::clone(&pool).maintain();
        tokio::pin!(maintenance);
        assert!(
            maintenance.as_mut().poll(&mut ctx).is_pending()
                && maintenance.as_mut().poll(&mut ctx).is_pending()
        );
        woken.take();
        drop(reserve_outbox_slots(&pool, 1, Class::Trusted));
        assert_eq!(woken.wakes(), 0);
        pool.stop();
        within(maintenance).await.unwrap();
        drain_outbox(&pool, sink).await;
        assert!(pool.persistence_eligible());
    });
}

#[test]
fn maintenance_expires_accepted_work_while_wake_pages_remain() {
    let (_f, clock_rt, pool, sink, _) = paused_maintenance_runtimes();
    clock_rt.block_on(async {
        let parent = output_tx(6124);
        let (ready, missing) = (out(&parent.hash()), out(&output_tx(6125).hash()));
        for nonce in 6200..6360 {
            insert(
                &pool.store,
                entry(&pool.store, tx(nonce), remote(1, 1))
                    .with_phase(Phase::Waiting(op_keys([ready.clone(), missing.clone()]))),
            );
        }
        accept_live(&pool.store, parent.clone(), 1, 1, Status::Pending);
        let expired = pool.store.accept_pending(tx(6126));
        let maintenance = Arc::clone(&pool).maintain();
        tokio::pin!(maintenance);
        assert!(futures_util::poll!(maintenance.as_mut()).is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(futures_util::poll!(maintenance.as_mut()).is_pending());
        assert!(
            pool.store.owner_of(&expired).is_none()
                && pool.store.owner_of(&parent.hash()).is_some()
        );
        assert!(!pool.store.wake_page(&mut None).unwrap().hashes().is_empty());
        pool.stop();
        within(maintenance).await.unwrap();
        drain_outbox(&pool, sink).await;
        assert!(pool.persistence_eligible());
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_removal_completes_the_accepted_closure_beyond_an_expiry_page() {
    let (pool, sink, _, _) = pool_fixture();
    let root_hash = pool.store.accept_pending(output_tx(7400));
    let dep = out(&root_hash);
    for n in 0..(crate::constants::MAX_POOL_MUTATION_CANDIDATES - 2) {
        pool.store
            .accept_pending(spend(7401 + n as u32, &[], std::slice::from_ref(&dep)));
    }
    let unrelated = pool.store.accept_pending(output_tx(7600));
    let late = pool.store.accept_pending(spend(7601, &[], &[dep]));
    assert!(pool.store.owner_of(&root_hash).is_some() && pool.store.owner_of(&late).is_some());
    let publisher = spawn_publisher(&pool, sink, Callbacks::new());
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
    assert!(remaining.len() == 1 && remaining[0].hash() == unrelated);
    shutdown_pool(&pool, JoinSet::new(), publisher).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn background_rejection_releases_work_before_a_blocked_callback_and_preserves_join() {
    for cancel_publisher in [false, true] {
        let (pool, sink, drain, _) = pool_fixture();
        let victim = pool.store.accept_pending(output_tx(8120));
        let (independent, local_tx) = (fund(&pool, 8121), fund(&pool, 8122));
        let mut callbacks = Callbacks::new();
        let gate = Arc::new(CallbackGate::on_reject(&mut callbacks));
        let head = membership::commit_removal(
            &pool.store,
            &pool.store.must_owner(&victim),
            &pool.config,
            Some(Reject::Expiry(0)),
        )
        .unwrap()
        .unwrap();
        let publisher = spawn_publisher(&pool, sink, callbacks);
        blocking({
            let g = Arc::clone(&gate);
            move || g.wait_entered()
        })
        .await;
        assert!(
            !publisher.is_finished()
                && futures_util::poll!(Box::pin(head.wait(&pool.store.outbox)).as_mut())
                    .is_pending()
        );

        let source = ingress::remote_source(8120.into(), 1).unwrap();
        let rejected = entry(
            &pool.store,
            funded_tx(out(&tx(8123).hash()), 20_000_000_000)
                .as_advanced_builder()
                .header_dep(tx(8124).hash())
                .build(),
            source,
        );
        assert!(matches!(
            jobs::resolve(&pool.store, &rejected, &pool.config, None),
            Ok((_, Resolution::Rejected(Reject::Resolve(_), _)))
        ));
        insert(&pool.store, Arc::clone(&rejected));
        let worker = tokio::spawn(Arc::clone(&pool).worker(WorkStage::Resolve, 0));
        within(async {
            loop {
                let changed = pool.store.budget.active_changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if pool.store.owner_of(&rejected.hash()).is_none()
                    && pool.store.budget.active(source).is_ok()
                {
                    break;
                }
                assert!(!pool.is_faulted());
                changed.await;
            }
        })
        .await;
        assert!(
            pool.store.outbox.pending_reject(&rejected.hash()).is_some()
                && !publisher.is_finished()
        );
        pool.submit_remote(bounded(independent.clone()), 1, 8120.into())
            .await
            .unwrap();
        observe(&pool, &independent.hash(), |e| {
            matches!(e.phase, Phase::Verify(_))
        })
        .await;

        let local = (!cancel_publisher).then(|| {
            let (sub, h) = (Arc::clone(&pool), local_tx.hash());
            (
                tokio::spawn(async move { sub.submit_local(bounded(local_tx)).await }),
                h,
            )
        });
        if let Some((ref resp, ref h)) = local {
            pool.observe_accepted(h).await;
            assert!(!resp.is_finished());
        }
        pool.stop();
        within(worker).await.unwrap().unwrap();
        assert!(
            pool.verification.resume().is_err()
                && !publisher.is_finished()
                && !pool.persistence_eligible()
        );
        if cancel_publisher {
            publisher.abort();
            assert!(!publisher.is_finished());
        } else {
            pool.close_outbox();
        }
        gate.release();
        let res = within(publisher).await;
        if cancel_publisher {
            assert!(
                res.unwrap_err().is_cancelled()
                    && pool.is_faulted()
                    && matches!(pool.ensure_open(), Err(Error::Fault(_)))
            );
            pool.close_outbox();
            assert!(!pool.persistence_eligible());
        } else {
            res.unwrap().unwrap();
            assert!(
                within(local.unwrap().0).await.unwrap().unwrap().is_ok()
                    && pool.persistence_eligible()
                    && !pool.is_faulted()
            );
        }
        within(head.wait(&pool.store.outbox)).await.unwrap();
        assert!(pool.store.budget.active_is_empty_for_test());
        if !cancel_publisher {
            assert!(pool.store.budget.active(source).is_ok());
        }
        assert!(drain_relay(&drain).into_iter().any(
            |r| matches!(r, TxVerificationResult::Reject { tx_hash } if tx_hash == rejected.hash())
        ));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn admitted_ingress_batch_returns_a_poll_boundary_and_preserves_the_stopped_prefix() {
    for proposal in [false, true] {
        let (pool, _, _, _) = pool_fixture();
        let txs: Vec<_> = (8200..8712)
            .map(|n| funded_tx(out(&tx(n).hash()), 20_000_000_000))
            .collect();
        let hashes: Vec<_> = txs.iter().map(TransactionView::hash).collect();
        let offered = txs.len();
        let ((observed, first_poll), (resume, resumed)) = (
            tokio::sync::oneshot::channel(),
            tokio::sync::oneshot::channel(),
        );
        let running = Arc::clone(&pool);
        let handler = tokio::spawn(async move {
            if proposal {
                let mut proc = Box::pin(
                    running.submit_proposal_batch(crate::service::bound_notify_txs(txs).unwrap()),
                );
                let first = futures_util::poll!(proc.as_mut());
                observed
                    .send((first.is_pending(), running.store.capture_all().owners.len()))
                    .unwrap();
                let res = match first {
                    Poll::Ready(r) => r,
                    Poll::Pending => {
                        resumed.await.unwrap();
                        proc.await
                    }
                };
                assert!(matches!(res, Err(Error::Closed)));
                None
            } else {
                let subs =
                    crate::service::bound_remote_txs(txs.into_iter().map(|t| (t, 1)).collect())
                        .unwrap();
                let mut proc = Box::pin(running.submit_remote_batch(62.into(), subs));
                let first = futures_util::poll!(proc.as_mut());
                observed
                    .send((first.is_pending(), running.store.capture_all().owners.len()))
                    .unwrap();
                let res = match first {
                    Poll::Ready(r) => r,
                    Poll::Pending => {
                        resumed.await.unwrap();
                        proc.await
                    }
                };
                Some(match res {
                    Ok(()) => crate::service::RemoteTxBatchOutcome::complete(offered),
                    Err((done, err)) => {
                        crate::service::RemoteTxBatchOutcome::failed(offered, done, err.into())
                    }
                })
            }
        });
        let (pending, installed) = within(first_poll).await.unwrap();
        assert!(pending && installed > 0 && installed < offered);
        for (i, h) in hashes.iter().enumerate() {
            assert_eq!(pool.store.owner_of(h).is_some(), i < installed);
        }
        pool.stop();
        resume.send(()).unwrap();
        if let Some(outcome) = within(handler).await.unwrap() {
            let (rep, done, err) = outcome.into_parts();
            assert!(rep == offered && done == installed && err.is_some());
        }
        assert!(
            pool.store.capture_all().owners.len() == installed
                && pool.verification.resume().is_err()
        );
        pool.close_outbox();
        assert!(pool.persistence_eligible() && !pool.is_faulted());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_cold_start_dispatch_failure_rejects_single_tx_and_keeps_pool_alive() {
    // 1. Both Resolve and fused Verify workers survive cold-start spawn failure.
    for stage in [WorkStage::Resolve, WorkStage::Verify] {
        let (pool, _, _, _) = pool_with_config(TxPoolConfig {
            max_tx_verify_workers: 1,
            ..config()
        });
        let base = if stage == WorkStage::Resolve {
            9_500
        } else {
            9_510
        };
        let (tx_fail, tx_ok) = (fund(&pool, base), fund(&pool, base + 1));
        let failed_rx = install_fail_first_spawn(&pool);
        let worker = tokio::spawn(Arc::clone(&pool).worker(stage, 0));
        pool.submit_proposal_batch(vec![bounded(tx_fail.clone())])
            .await
            .unwrap();
        blocking(move || failed_rx.recv_timeout(Duration::from_secs(5)).unwrap()).await;
        wait_active_settled(&pool, Some(&tx_fail.hash())).await;
        assert!(!pool.is_faulted() && !worker.is_finished());

        pool.submit_proposal_batch(vec![bounded(tx_ok.clone())])
            .await
            .unwrap();
        observe(&pool, &tx_ok.hash(), |e| {
            if stage == WorkStage::Resolve {
                matches!(e.phase, Phase::Verify(_))
            } else {
                e.accepted().is_some()
            }
        })
        .await;
        pool.stop();
        within(worker).await.unwrap().unwrap();
        assert!(!pool.is_faulted());
    }

    // 2. End-to-end service proposal ingress recovers after first compute spawn failure.
    let harness = ServiceHarness::start(
        TxPoolConfig {
            max_tx_verify_workers: 2,
            recent_reject: Default::default(),
            ..config()
        },
        chain_snapshot(),
        None,
    )
    .await;
    let (tx_first, tx_prop, tx_local) = (
        fund(&harness.pool, 9_520),
        fund(&harness.pool, 9_521),
        fund(&harness.pool, 9_522),
    );
    let failed_rx = install_fail_first_spawn(&harness.pool);
    harness
        .controller
        .notify_txs(vec![tx_first.clone()])
        .unwrap();
    blocking(move || failed_rx.recv_timeout(Duration::from_secs(5)).unwrap()).await;
    wait_active_settled(&harness.pool, Some(&tx_first.hash())).await;
    assert!(
        !harness.pool.is_faulted()
            && harness.controller.service_started()
            && !harness.generation.is_finished()
    );
    let c = harness.controller.clone();
    assert_eq!(
        blocking(move || c.get_tx_pool_info().unwrap())
            .await
            .pending_size,
        3
    );
    harness
        .controller
        .notify_txs(vec![tx_prop.clone()])
        .unwrap();
    harness.pool.observe_accepted(&tx_prop.hash()).await;
    within(harness.controller.submit_local_tx_async(tx_local.clone()))
        .await
        .unwrap()
        .unwrap();
    harness.pool.observe_accepted(&tx_local.hash()).await;
    let pool = Arc::clone(&harness.pool);
    harness.stop().await;
    assert!(pool.persistence_eligible() && !pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_view_budget_timeout_cannot_cooldown_new_view_while_same_view_timeout_does() {
    use ckb_types::{
        bytes::Bytes,
        core::{Capacity, ScriptHashType, TransactionBuilder},
        packed::{CellDep, CellInput, CellOutput, Script},
        prelude::*,
    };

    const INFINITE_LOOP: &[u8] = include_bytes!("../../../../script/testdata/infinite_loop");
    let seed_loop_tx = |pool: &Pool, nonce: u32| -> TransactionView {
        let code_data = Bytes::from_static(INFINITE_LOOP);
        let code_tx = TransactionBuilder::default()
            .version(nonce)
            .output(CellOutput::default())
            .output_data(code_data.pack())
            .build();
        accept_live(&pool.store, code_tx.clone(), 1, 1, Status::Pending);
        let lock = Script::new_builder()
            .code_hash(CellOutput::calc_data_hash(&code_data))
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
        accept_live(&pool.store, parent.clone(), 1, 1, Status::Pending);
        TransactionBuilder::default()
            .input(CellInput::new(out(&parent.hash()), 0))
            .cell_dep(
                CellDep::new_builder()
                    .out_point(out(&code_tx.hash()))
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

    let (pool, sink, drain, handle) = pool_with_config(TxPoolConfig {
        max_tx_verify_workers: 1,
        max_tx_verify_time_ms: 1,
        ..config()
    });
    let (peer, cycles) = (
        PeerIndex::from(77),
        pool.store.snapshot().1.consensus().max_block_cycles(),
    );
    let tx_stale = seed_loop_tx(&pool, 9_600);
    let rendezvous = Arc::new(ObserverRendezvous::install(
        &pool.store.verify_observer,
        [tx_stale.hash()],
    ));
    let (tasks, publisher, _chain) = start_bg(&pool, &handle, sink, Callbacks::new());

    // Direction 1: stale-view ExcessiveVerifyTime must not write cooldown into new view.
    within(pool.submit_remote(bounded(tx_stale.clone()), cycles, peer))
        .await
        .unwrap();
    blocking({
        let r = Arc::clone(&rendezvous);
        move || r.wait_count(1)
    })
    .await;
    chain::commit_clear(&pool.store, ClearScope::All).unwrap();
    rendezvous.release();
    wait_active_settled(&pool, None).await;
    assert!(!pool.store.is_budget_cooled_down(
        hash_key(&tx_stale.hash()),
        hash_key(&tx_stale.witness_hash()),
        Instant::now()
    ));
    assert_eq!(
        ingress::commit_ingress_chunk(
            &pool.store,
            &[(
                Arc::new(tx_stale),
                ingress::remote_source(peer, cycles).unwrap()
            )]
        )
        .unwrap(),
        1
    );

    // Direction 2: same-view ExcessiveVerifyTime records cooldown and sheds immediate replay.
    *pool.store.verify_observer.lock() = None;
    chain::commit_clear(&pool.store, ClearScope::All).unwrap();
    let tx_live = seed_loop_tx(&pool, 9_601);
    let live_hash = tx_live.hash();
    within(pool.submit_remote(bounded(tx_live.clone()), cycles, peer))
        .await
        .unwrap();
    within(async {
        let mut saw_reject = false;
        loop {
            saw_reject |= drain_relay(&drain).into_iter().any(
                |r| matches!(r, TxVerificationResult::Reject { tx_hash } if tx_hash == live_hash),
            );
            if saw_reject
                && pool.store.owner_of(&live_hash).is_none()
                && pool.store.budget.active_is_empty_for_test()
            {
                break;
            }
            assert!(!pool.is_faulted());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(pool.store.is_budget_cooled_down(
        hash_key(&live_hash),
        hash_key(&tx_live.witness_hash()),
        Instant::now()
    ));
    assert_eq!(
        ingress::commit_ingress_chunk(
            &pool.store,
            &[(
                Arc::new(tx_live),
                ingress::remote_source(peer, cycles).unwrap()
            )]
        )
        .unwrap(),
        0
    );
    assert!(pool.store.owner_of(&live_hash).is_none());
    shutdown_pool(&pool, tasks, publisher).await;
    assert!(!pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn single_worker_verification_preparation_pause_keeps_control_tasks_live() {
    let harness = ServiceHarness::start(
        TxPoolConfig {
            max_tx_verify_workers: 1,
            recent_reject: Default::default(),
            ..config()
        },
        chain_snapshot(),
        None,
    )
    .await;
    let tx_valid = fund(&harness.pool, 9_620);
    let target = tx_valid.hash();
    let cycles = harness.pool.preview_ok(tx_valid.clone()).await.cycles;
    *harness.pool.cache.write().await = init_cache();
    let rendezvous = Arc::new(ObserverRendezvous::install(
        &harness.pool.store.verify_observer,
        [target.clone()],
    ));
    within(
        harness
            .pool
            .submit_remote(bounded(tx_valid), cycles, 81.into()),
    )
    .await
    .unwrap();
    blocking({
        let r = Arc::clone(&rendezvous);
        move || r.wait_count(1)
    })
    .await;

    assert!(
        within(tokio::spawn(async {
            tokio::task::yield_now().await;
            true
        }))
        .await
        .unwrap()
    );
    let c = harness.controller.clone();
    assert_eq!(
        blocking(move || c.get_tx_pool_info().unwrap())
            .await
            .pending_size,
        1
    );
    assert!(
        harness
            .pool
            .store
            .owner_of(&target)
            .as_deref()
            .is_some_and(|e| e.accepted().is_none())
    );
    rendezvous.release();
    harness.pool.observe_accepted(&target).await;
    let pool = Arc::clone(&harness.pool);
    harness.stop().await;
    assert!(pool.persistence_eligible() && !pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_waits_for_its_own_publication_without_running_a_successor_callback() {
    let (pool, sink, _, _) = pool_fixture();
    let outbox = Arc::clone(&pool.store.outbox);
    let mut callbacks = Callbacks::new();
    let gate = Arc::new(CallbackGate::on_pending(&mut callbacks));
    let mut publisher = Box::pin(
        crate::runtime::publisher::Publisher::new(Arc::clone(&outbox))
            .run(endpoints(sink, callbacks), CancellationToken::new()),
    );
    assert!(futures_util::poll!(publisher.as_mut()).is_pending());
    let mut clear = Box::pin(pool.clear(ClearScope::All));
    assert!(futures_util::poll!(clear.as_mut()).is_pending());
    let cand = entry(&pool.store, output_tx(1_234), Source::Local);
    let (next, reject) =
        commit_admission(&pool.store, &cand, 10000, 1, Status::Pending, &config()).unwrap();
    assert!(reject.is_none());
    let next = next.unwrap();
    let task = tokio::spawn(publisher);
    blocking({
        let g = Arc::clone(&gate);
        move || g.wait_entered()
    })
    .await;
    assert!(
        !next.is_published() && matches!(futures_util::poll!(clear.as_mut()), Poll::Ready(Ok(())))
    );
    gate.release();
    within(pool.wait_batch(next)).await.unwrap();
    outbox.close();
    within(task).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cold_detail_rebuild_respects_heavy_read_permits_single_flights_and_recovers() {
    let handle = Handle::new(tokio::runtime::Handle::current(), None);

    // 1. Point query (inside LocalSet, no runtime handoff) & unknown/hot detail bypass `reads`;
    //    cold detail waits for a heavy-read permit and runs once.
    let (pool, _, _, _) = pool_with_config(rbf_config());
    let mut target = None;
    for n in 0..100u32 {
        let h = accept(
            &pool.store,
            output_tx(51_000 + n),
            1_000 + u64::from(n),
            17,
            Status::Pending,
        );
        if n == 50 {
            target = Some(h);
        }
    }
    let (target, unknown) = (target.unwrap(), output_tx(59_999).hash());
    let (rebuilds, last_captured) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    {
        let (r, c) = (Arc::clone(&rebuilds), Arc::clone(&last_captured));
        *pool.store.rank_rebuild_observer.lock() = Some(Arc::new(move |owners| {
            r.fetch_add(1, Ordering::SeqCst);
            c.store(owners, Ordering::SeqCst);
        }));
    }
    assert!(
        pool.store
            .state_read()
            .unproposed_ranks(config().max_ancestors_count)
            .is_none()
    );

    let (permit_a, permit_b) = (
        pool.reads.acquire().await.unwrap(),
        pool.reads.acquire().await.unwrap(),
    );
    let found = tokio::task::LocalSet::new()
        .run_until(pool.transaction(&target))
        .await
        .unwrap();
    assert!(
        found.transaction.unwrap().hash() == target
            && found.cycles == Some(17)
            && found.min_replace_fee.is_some()
    );
    assert_eq!(
        pool.detail_blocking(&handle, &unknown)
            .unwrap()
            .entry_status,
        "unknown"
    );
    assert_eq!(rebuilds.load(Ordering::SeqCst), 0);

    let cold_task = tokio::task::spawn_blocking({
        let (p, h, t) = (Arc::clone(&pool), handle.clone(), target.clone());
        move || p.detail_blocking(&h, &t)
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        !cold_task.is_finished()
            && rebuilds.load(Ordering::SeqCst) == 0
            && last_captured.load(Ordering::SeqCst) == 0
    );
    drop(permit_b);
    let info = within(cold_task).await.unwrap().unwrap();
    assert!(
        info.entry_status == "pending"
            && info.pending_count == 100
            && rebuilds.load(Ordering::SeqCst) == 1
            && last_captured.load(Ordering::SeqCst) == 100
            && pool.reads.available_permits() == 1
    );

    let permit_b = pool.reads.acquire().await.unwrap();
    assert_eq!(
        pool.detail_blocking(&handle, &target)
            .unwrap()
            .rank_in_pending,
        info.rank_in_pending
    );
    assert_eq!(rebuilds.load(Ordering::SeqCst), 1);
    drop((permit_a, permit_b));
    pool.stop();
    assert!(pool.transaction(&target).await.is_err() && pool.reads.available_permits() == 2);

    // 2. Single-flight: 8 concurrent cold callers share 1 rebuild, leaving 2nd permit free for `pool_ids`.
    let (pool, _, _, _) = pool_fixture();
    let mut target = None;
    for n in 0..64u32 {
        let h = accept(
            &pool.store,
            output_tx(52_000 + n),
            2_000 + u64::from(n),
            10,
            Status::Pending,
        );
        if n == 10 {
            target = Some(h);
        }
    }
    let target = target.unwrap();
    let rebuilds = Arc::new(AtomicUsize::new(0));
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    *pool.store.rank_rebuild_observer.lock() = Some(Arc::new({
        let (r, rel) = (Arc::clone(&rebuilds), Arc::clone(&release));
        move |_| {
            r.fetch_add(1, Ordering::SeqCst);
            let _ = entered_tx.send(());
            let mut open = rel.0.lock().unwrap();
            while !*open {
                open = rel.1.wait(open).unwrap();
            }
        }
    }));
    let mut tasks = JoinSet::new();
    for _ in 0..8 {
        let (p, h, t) = (Arc::clone(&pool), handle.clone(), target.clone());
        tasks.spawn_blocking(move || p.detail_blocking(&h, &t));
    }
    blocking(move || entered_rx.recv_timeout(Duration::from_secs(5)).unwrap()).await;
    assert!(
        pool.reads.available_permits() == 1
            && within(pool.pool_ids()).await.unwrap().pending.len() == 64
            && rebuilds.load(Ordering::SeqCst) == 1
    );
    {
        *release.0.lock().unwrap() = true;
        release.1.notify_all();
    }
    let mut expected_rank = None;
    while let Some(res) = within(tasks.join_next()).await {
        let i = res.unwrap().unwrap();
        assert_eq!(i.pending_count, 64);
        assert_eq!(
            *expected_rank.get_or_insert(i.rank_in_pending),
            i.rank_in_pending
        );
    }
    assert!(rebuilds.load(Ordering::SeqCst) == 1 && pool.reads.available_permits() == 2);

    // 3. Mid-rebuild chain update or membership re-entry prevents installing stale ranks.
    for invalidate_by_chain in [true, false] {
        let (pool, _, _, _) = pool_fixture();
        let victim = output_tx(53_000 + u32::from(invalidate_by_chain));
        let victim_id = accept(&pool.store, victim.clone(), 5_000, 10, Status::Pending);
        let probe = accept(
            &pool.store,
            output_tx(53_010 + u32::from(invalidate_by_chain)),
            1_000,
            10,
            Status::Pending,
        );
        let (hook_store, body) = (Arc::clone(&pool.store), victim.clone());
        *pool.store.rank_rebuild_observer.lock() = Some(Arc::new(move |_| {
            if invalidate_by_chain {
                let snap = hook_store.snapshot().1;
                install_snapshot(&hook_store, snap, Vec::new()).unwrap();
            } else {
                delete(&hook_store, hook_store.must_owner(&victim_id)).unwrap();
                accept(&hook_store, body.clone(), 100, 10, Status::Pending);
            }
        }));
        let _ = pool.detail_blocking(&handle, &probe).unwrap();
        assert!(
            pool.store
                .state_read()
                .unproposed_ranks(config().max_ancestors_count)
                .is_none()
        );
        *pool.store.rank_rebuild_observer.lock() = None;
        assert_eq!(
            pool.detail_blocking(&handle, &probe)
                .unwrap()
                .rank_in_pending,
            if invalidate_by_chain { 2 } else { 1 }
        );
        assert!(
            pool.store
                .state_read()
                .unproposed_ranks(config().max_ancestors_count)
                .is_some()
        );
    }

    // 4. Error recovery releases rebuild lock & heavy-read permit cleanly.
    let (pool, _, _, _) = pool_with_config(TxPoolConfig {
        max_ancestors_count: 2,
        ..config()
    });
    let root = accept(&pool.store, output_tx(54_000), 1_000, 10, Status::Pending);
    let child = accept(
        &pool.store,
        spend_in(54_001, &[&root]),
        1_000,
        10,
        Status::Pending,
    );
    let deep = accept(
        &pool.store,
        spend_in(54_002, &[&child]),
        1_000,
        10,
        Status::Pending,
    );
    assert!(pool.detail_blocking(&handle, &root).is_err() && pool.reads.available_permits() == 2);
    delete(&pool.store, pool.store.must_owner(&deep)).unwrap();
    assert!(
        pool.detail_blocking(&handle, &child)
            .unwrap()
            .ancestors_count
            == 1
            && pool.reads.available_permits() == 2
    );

    // 5. Async permit cancellation and shutdown wake blocked `detail_blocking` callers cleanly.
    let (pool, _, _, _) = pool_fixture();
    let target = accept(&pool.store, output_tx(55_000), 1_000, 10, Status::Pending);
    let held = pool.reads.acquire_many(2).await.unwrap();
    {
        let _guard = pool.rank_rebuild_permit().await.unwrap();
        let mut canceled = Box::pin(pool.read_permit());
        assert!(futures_util::poll!(canceled.as_mut()).is_pending());
    }
    let waiters: Vec<_> = (0..2)
        .map(|_| {
            let (p, h, t) = (Arc::clone(&pool), handle.clone(), target.clone());
            tokio::task::spawn_blocking(move || p.detail_blocking(&h, &t))
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(waiters.iter().all(|w| !w.is_finished()));
    pool.stop();
    for w in waiters {
        assert!(matches!(within(w).await.unwrap(), Err(Error::Closed)));
    }
    drop(held);
    assert_eq!(pool.reads.available_permits(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_local_vm_interrupts_on_block_scripts_pause() {
    use ckb_chain_spec::consensus::ConsensusBuilder;
    use ckb_script::ScriptVersion;
    use ckb_types::core::hardfork::HardForks;
    use ckb_verification::TxVerifyEnv;

    let compute = ComputePool::new(2);
    let (verification, _bg_rx, local_rx) =
        VerificationControl::channel(ChunkCommand::Resume, compute.worker_pauses());
    let snap = crate::runtime::verification::tests::snapshot(Arc::new(
        ConsensusBuilder::default()
            .hardfork_switch(HardForks::new_dev())
            .build(),
    ));
    let rtx = crate::runtime::verification::tests::program_transaction(
        ScriptVersion::V2,
        &[include_bytes!("../../../../script/testdata/infinite_loop")],
    );
    let (env, cache) = (
        Arc::new(TxVerifyEnv::new_submit(snap.tip_header())),
        Arc::new(RwLock::new(init_cache())),
    );
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let sync_task = tokio::spawn(async move {
        compute
            .run_permitted(move || {
                let _ = entered_tx.send(());
                crate::runtime::verification::try_verify_rtx_sync(
                    &snap,
                    &rtx,
                    env,
                    &cache,
                    &local_rx,
                    u64::MAX,
                )
            })
            .await
    });
    blocking(move || entered_rx.recv_timeout(Duration::from_secs(5)).unwrap()).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    verification
        .set_paused(PauseScope::BlockScripts, true)
        .unwrap();
    assert!(within(sync_task).await.unwrap().unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_submission_preserves_prepare_error_priority_across_shutdown() {
    let make_pool = || {
        let handle = Handle::new(tokio::runtime::Handle::current(), None);
        Pool::new(
            TxPoolConfig {
                max_tx_verify_workers: 0,
                ..config()
            },
            chain_snapshot(),
            &handle,
            Arc::new(RwLock::new(init_cache())),
            None,
            None,
            FeeEstimator::new_dummy(),
        )
        .unwrap()
        .0
    };
    let make_edge_limited_pool = || {
        let (cfg, snap) = (
            TxPoolConfig {
                max_tx_verify_workers: 0,
                ..config()
            },
            chain_snapshot(),
        );
        let mut limits = crate::core::limits::Limits::new(&cfg, snap.consensus()).unwrap();
        limits.per_job.edges = 2;
        let (pool, _, _, _) =
            pool_with_store(cfg.clone(), Store::with_limits(snap, &cfg, limits).unwrap());
        let cell = funded_parent(8_910, 20_000_000_000).output(0).unwrap();
        let mut pb = ckb_types::core::TransactionBuilder::default();
        for _ in 0..3 {
            pb = pb
                .output(cell.clone())
                .output_data(ckb_types::packed::Bytes::default());
        }
        let parent = pb.build();
        accept_live(&pool.store, parent.clone(), 1, 1, Status::Pending);
        let mut cb = ckb_types::core::TransactionBuilder::default()
            .cell_dep(
                funded_tx(out(&parent.hash()), 19_999_999_000)
                    .cell_deps_iter()
                    .next()
                    .unwrap(),
            )
            .output(cell)
            .output_data(ckb_types::packed::Bytes::default());
        for i in 0..3u32 {
            cb = cb.input(ckb_types::packed::CellInput::new(
                OutPoint::new(parent.hash(), i),
                0,
            ));
        }
        (pool, cb.build())
    };
    // Deterministic single-worker ComputePool barrier: park the sole worker
    // before polling `fut` (guaranteeing Pending with zero scheduling race),
    // release it, run a FIFO fence so preparation finishes before `stop()`,
    // then await `fut`.
    async fn run_stopped_after_prepare<F: std::future::Future>(
        pool: &Arc<Pool>,
        fut: F,
    ) -> F::Output {
        let ((entered_tx, entered_rx), (release_tx, release_rx)) =
            (std::sync::mpsc::channel(), std::sync::mpsc::channel());
        let blocker = tokio::spawn({
            let p = Arc::clone(pool);
            async move {
                p.compute
                    .run_permitted(move || {
                        let _ = entered_tx.send(());
                        let _ = release_rx.recv_timeout(Duration::from_secs(5));
                    })
                    .await
                    .unwrap();
            }
        });
        blocking(move || entered_rx.recv_timeout(Duration::from_secs(5)).unwrap()).await;
        let mut fut = Box::pin(fut);
        assert!(futures_util::poll!(fut.as_mut()).is_pending());
        release_tx.send(()).unwrap();
        within(blocker).await.unwrap();
        pool.compute.run_permitted(|| ()).await.unwrap();
        pool.stop();
        within(fut).await
    }

    // 0. Baseline (non-stopped): prove each fixture enters its exact expected reject path.
    {
        let (pool, sink, _, _) = pool_with_config(TxPoolConfig {
            max_tx_verify_workers: 0,
            ..config()
        });
        let publisher = spawn_publisher(&pool, sink, Callbacks::new());
        let dup_tx = fund(&pool, 8_901);
        accept_live(&pool.store, dup_tx.clone(), 1, 1, Status::Pending);
        assert!(matches!(
            pool.local_err(dup_tx).await,
            Reject::Duplicated(_)
        ));
        let unknown_pt = fake_out(0xaa);
        let unknown_tx = funded_tx(unknown_pt.clone(), 19_999_999_000);
        assert!(matches!(
            pool.local_err(unknown_tx).await,
            Reject::Resolve(OutPointError::Unknown(p)) if p == unknown_pt
        ));
        let bad_script_tx = fund(&pool, 8_902)
            .as_advanced_builder()
            .set_cell_deps(vec![])
            .build();
        assert!(matches!(
            pool.local_err(bad_script_tx).await,
            Reject::Verification(_)
        ));
        shutdown_pool(&pool, JoinSet::new(), publisher).await;

        let (edge_pool, full_tx) = make_edge_limited_pool();
        assert!(matches!(
            edge_pool.preview_err(full_tx).await,
            Reject::Full(_)
        ));
    }

    // 1. Preparation-produced `Duplicated` and `Full` win over concurrent stop across submit & preview.
    for preview in [false, true] {
        let pool = make_pool();
        let dup_tx = fund(&pool, 8_910);
        accept_live(&pool.store, dup_tx.clone(), 1, 1, Status::Pending);
        let cpu = pool.cpu.available_permits();
        let res = if preview {
            run_stopped_after_prepare(&pool, pool.test_accept(bounded(dup_tx))).await
        } else {
            run_stopped_after_prepare(&pool, pool.submit_local(bounded(dup_tx))).await
        };
        assert!(matches!(res, Ok(Err(Reject::Duplicated(_)))));
        assert!(
            pool.cpu.available_permits() == cpu && pool.store.budget.active_is_empty_for_test()
        );

        let (pool, full_tx) = make_edge_limited_pool();
        let cpu = pool.cpu.available_permits();
        let res = if preview {
            run_stopped_after_prepare(&pool, pool.test_accept(bounded(full_tx))).await
        } else {
            run_stopped_after_prepare(&pool, pool.submit_local(bounded(full_tx))).await
        };
        assert!(matches!(res, Ok(Err(Reject::Full(_)))));
        assert!(
            pool.cpu.available_permits() == cpu && pool.store.budget.active_is_empty_for_test()
        );
    }

    // 2. Post-prepare `Unknown` resolution & script `Verification` rejections cross stop as `Error::Closed`.
    for bad_script in [false, true] {
        let pool = make_pool();
        let tx = if bad_script {
            fund(&pool, 8_913)
                .as_advanced_builder()
                .set_cell_deps(vec![])
                .build()
        } else {
            funded_tx(fake_out(0xaa), 19_999_999_000)
        };
        let cpu = pool.cpu.available_permits();
        assert!(matches!(
            run_stopped_after_prepare(&pool, pool.submit_local(bounded(tx))).await,
            Err(Error::Closed)
        ));
        assert!(
            pool.cpu.available_permits() == cpu && pool.store.budget.active_is_empty_for_test()
        );
    }

    // 3. Normal commit interrupted during verify_observer (with or without Stale) returns `Closed`.
    for stale_before_stop in [false, true] {
        let pool = make_pool();
        let valid_tx = fund(&pool, 8_920 + u32::from(stale_before_stop));
        let rendezvous = Arc::new(ObserverRendezvous::install(
            &pool.store.verify_observer,
            [valid_tx.hash()],
        ));
        let cpu = pool.cpu.available_permits();
        let task = tokio::spawn({
            let p = Arc::clone(&pool);
            async move { p.submit_local(bounded(valid_tx)).await }
        });
        blocking({
            let r = Arc::clone(&rendezvous);
            move || r.wait_count(1)
        })
        .await;
        *pool.store.verify_observer.lock() = None;
        if stale_before_stop {
            chain::commit_clear(&pool.store, ClearScope::All).unwrap();
        }
        pool.stop();
        rendezvous.release();
        assert!(matches!(within(task).await.unwrap(), Err(Error::Closed)));
        assert!(
            pool.cpu.available_permits() == cpu && pool.store.budget.active_is_empty_for_test()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saturated_remote_outbox_does_not_starve_trusted_wake_or_stall_shutdown() {
    let cfg = config();
    let store = Store::new(chain_snapshot(), &cfg).unwrap();
    let (pool, _sink, _drain, _handle) = pool_with_store(cfg, Arc::clone(&store));

    // Double-attaching a capacity signal must fail loudly rather than silently
    // leaving a mismatched signal installed.
    assert!(matches!(
        {
            let signal = pool.compute.signal();
            store
                .budget
                .attach_capacity_wake(Arc::new(move || signal.notify()))
        },
        Err(Error::Fault(_))
    ));

    // Saturate ONLY `Class::Remote`, keeping `Class::Trusted` headroom open.
    let remote_full = store
        .outbox
        .exhaust_quota_for_test(crate::core::outbox::Class::Remote);

    // Seed an already-expired remote preaccepted entry so `expire_and_publish_metrics`
    // hits `NoticeOutbox` saturation on `Class::Remote`.
    let expired_remote = Entry::try_new(
        Arc::new(output_tx(9_101)),
        1,
        crate::core::entry::Source::Remote {
            origin: crate::core::entry::RemoteOrigin {
                peer: 1.into(),
                deadline: Instant::now()
                    .checked_sub(Duration::from_secs(1))
                    .unwrap_or_else(Instant::now),
            },
            cycles: Some(1_000),
        },
        Phase::Resolve,
    )
    .unwrap();
    insert(&store, expired_remote);

    // Seed a trusted local waiter blocked on `parent`'s output.
    let parent_tx = output_tx(9_102);
    let parent_out = OutPoint::new(parent_tx.hash(), 0);
    let waiter_tx = spend(9_103, std::slice::from_ref(&parent_out), &[]);
    let waiter_hash = waiter_tx.hash();
    let waiter = Entry::try_new(
        Arc::new(waiter_tx),
        2,
        crate::core::entry::Source::Local,
        Phase::Waiting([crate::core::entry::OutPointKey::from_out_point(&parent_out)].into()),
    )
    .unwrap();
    insert(&store, waiter);

    let maintain = tokio::spawn(Arc::clone(&pool).maintain());
    // Directly exercise the synchronous expiry pass under Remote saturation;
    // it must return immediately without blocking on Remote outbox room.
    let mut expiry_cursors = crate::core::store::ExpiryCursors::default();
    pool.expire_and_publish_metrics(&mut expiry_cursors)
        .unwrap();

    // Now admit `parent_tx` with a live wall-clock timestamp so `maintain()`
    // wakes the `Class::Trusted` waiter without racing with accepted expiry.
    accept_live(&store, parent_tx, 10_000, 1_000, Status::Pending);
    wait_until(|| {
        store
            .owner_of(&waiter_hash)
            .is_some_and(|e| matches!(e.phase, Phase::Resolve))
    })
    .await;

    // Stopping `pool` while `Class::Remote` outbox is still saturated (before
    // `close_outbox()` runs) must terminate `maintain()` promptly.
    pool.stop();
    within(maintain).await.unwrap().unwrap();
    drop(remote_full);
}

fn make_expired_remote(nonce: u32, arrival: u64, deadline: Instant) -> (Byte32, Arc<Entry>) {
    let tx = output_tx(nonce);
    let hash = tx.hash();
    let entry = Entry::try_new(
        Arc::new(tx),
        arrival,
        crate::core::entry::Source::Remote {
            origin: crate::core::entry::RemoteOrigin {
                peer: 1.into(),
                deadline,
            },
            cycles: Some(1_000),
        },
        Phase::Resolve,
    )
    .unwrap();
    (hash, entry)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expiry_cursors_fixed_backlog_and_single_index_borrowing() {
    use crate::core::store::ExpiryCursors;

    let expired_at = Instant::now()
        .checked_sub(Duration::from_secs(10))
        .unwrap_or_else(Instant::now);

    for blocked_remote in [31usize, 32, 33, 64] {
        let cfg = config();
        let store = Store::new(chain_snapshot(), &cfg).unwrap();
        let (pool, _sink, _drain, _handle) = pool_with_store(cfg, Arc::clone(&store));
        let remote_full = store
            .outbox
            .exhaust_quota_for_test(crate::core::outbox::Class::Remote);

        let mut remote_hashes = Vec::with_capacity(blocked_remote);
        for i in 0..blocked_remote {
            let (hash, remote) = make_expired_remote(
                9_200 + u32::try_from(i).unwrap(),
                u64::try_from(i + 1).unwrap(),
                expired_at,
            );
            remote_hashes.push(hash);
            insert(&store, remote);
        }

        let expired_accepted = output_tx(9_999);
        let accepted_hash = expired_accepted.hash();
        store.accept_pending(expired_accepted);

        let mut cursors = ExpiryCursors::default();
        pool.expire_and_publish_metrics(&mut cursors).unwrap();
        assert!(
            store.owner_of(&accepted_hash).is_none(),
            "blocked_remote={blocked_remote}: expired accepted entry must retire on tick 1"
        );
        assert_eq!(
            remote_hashes
                .iter()
                .filter(|h| store.owner_of(h).is_some())
                .count(),
            blocked_remote
        );

        // Once Class::Remote pressure lifts, single-index borrowing drains at
        // the full 32/tick budget (`ceil(blocked_remote / 32)` ticks) plus one
        // empty sweep to reset cursors.
        drop(remote_full);
        let drain_ticks = blocked_remote.div_ceil(32);
        for _ in 0..drain_ticks {
            pool.expire_and_publish_metrics(&mut cursors).unwrap();
        }
        assert!(
            remote_hashes.iter().all(|h| store.owner_of(h).is_none()),
            "blocked_remote={blocked_remote}: all expired remotes must drain in {drain_ticks} ticks"
        );
        pool.expire_and_publish_metrics(&mut cursors).unwrap();
        assert_eq!(
            cursors,
            ExpiryCursors::default(),
            "completed empty sweep must reset both cursors"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expiry_cursors_continuous_remote_arrival_never_starves_accepted() {
    use crate::core::store::ExpiryCursors;

    let expired_at = Instant::now()
        .checked_sub(Duration::from_secs(10))
        .unwrap_or_else(Instant::now);
    let cfg = config();
    let store = Store::new(chain_snapshot(), &cfg).unwrap();
    let (pool, _sink, _drain, _handle) = pool_with_store(cfg, Arc::clone(&store));
    let expired_accepted = output_tx(9_998);
    let accepted_hash = expired_accepted.hash();
    store.accept_pending(expired_accepted);

    let mut cursors = ExpiryCursors::default();
    let mut next_nonce = 10_000u32;
    let mut next_arrival = 100u64;
    for tick in 0..60usize {
        for _ in 0..33 {
            let (_, remote) = make_expired_remote(next_nonce, next_arrival, expired_at);
            next_nonce += 1;
            next_arrival += 1;
            insert(&store, remote);
        }
        let before_owners = store.capture_all().owners.len();
        pool.expire_and_publish_metrics(&mut cursors).unwrap();
        let retired = before_owners - store.capture_all().owners.len();
        assert_eq!(retired, 32, "tick {tick}: must use full 32-entry budget");
        if tick == 0 {
            assert!(
                store.owner_of(&accepted_hash).is_none(),
                "expired accepted entry must retire on tick 1 under continuous remote arrival"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expiry_cursors_intra_index_rotation_reaches_third_page() {
    use crate::core::store::ExpiryCursors;

    // Place the target Proposal strictly AFTER all 64 blocked Remote entries in
    // `state.deadlines` (`remote_deadline < proposal_deadline <= now`) so it is
    // deterministically rank #65 (page 3), never accidentally sorted earlier by
    // blake2b transaction hash.
    let proposal_deadline = Instant::now();
    let remote_deadline = proposal_deadline
        .checked_sub(Duration::from_millis(1))
        .expect("process uptime must exceed 1ms");
    assert!(remote_deadline < proposal_deadline);

    let cfg = config();
    let store = Store::new(chain_snapshot(), &cfg).unwrap();
    let (pool, _sink, _drain, _handle) = pool_with_store(cfg, Arc::clone(&store));
    let remote_full = store
        .outbox
        .exhaust_quota_for_test(crate::core::outbox::Class::Remote);

    for i in 0..64u32 {
        let (_, remote) = make_expired_remote(20_000 + i, u64::from(i + 1), remote_deadline);
        insert(&store, remote);
    }
    let proposal_tx = output_tx(29_999);
    let proposal_hash = proposal_tx.hash();
    let proposal_entry = Entry::try_new(
        Arc::new(proposal_tx),
        100,
        crate::core::entry::Source::Proposal {
            remote: Some(crate::core::entry::RemoteOrigin {
                peer: 1.into(),
                deadline: proposal_deadline,
            }),
        },
        Phase::Resolve,
    )
    .unwrap();
    insert(&store, proposal_entry);

    let mut cursors = ExpiryCursors::default();
    for tick in 1..=2usize {
        pool.expire_and_publish_metrics(&mut cursors).unwrap();
        assert!(
            store.owner_of(&proposal_hash).is_some(),
            "rank #65 Proposal must still remain unvisited after page {tick}"
        );
    }
    pool.expire_and_publish_metrics(&mut cursors).unwrap();
    assert!(
        store.owner_of(&proposal_hash).is_none(),
        "deadline cursor must reach page 3 and retire rank #65 Proposal on tick 3"
    );
    drop(remote_full);
}

#[test]
fn expiry_cursors_reverse_borrowing_wrap_around_and_deleted_cursor_target() {
    use crate::core::store::ExpiryCursors;
    use std::collections::{BTreeSet, HashSet};

    // Independent closed-form mathematical oracle: with budget M and A/D
    // expired candidates, the exact quotas are:
    //   accepted_target = M - min(D, floor(M / 2))
    //   deadline_target = M - min(A, ceil(M / 2))
    // and each cursor resets iff available candidates fall strictly short of
    // its target quota (an exact-budget fill preserves the last key).
    fn ref_step(
        accepted: &BTreeSet<(u64, [u8; 32])>,
        deadlines: &BTreeSet<(Instant, [u8; 32])>,
        now: Instant,
        accepted_before: u64,
        max: usize,
        cur_a: &mut Option<(u64, [u8; 32])>,
        cur_d: &mut Option<(Instant, [u8; 32])>,
    ) -> Vec<[u8; 32]> {
        fn rotated_expired<T: Copy + Ord>(
            set: &BTreeSet<(T, [u8; 32])>,
            cur: Option<(T, [u8; 32])>,
            pred: impl Fn(T) -> bool,
        ) -> Vec<(T, [u8; 32])> {
            let expired: Vec<_> = set.iter().copied().filter(|&(t, _)| pred(t)).collect();
            let Some(k) = cur else {
                return expired;
            };
            let split = expired.partition_point(|&entry| entry <= k);
            let mut out = Vec::with_capacity(expired.len());
            out.extend_from_slice(&expired[split..]);
            out.extend_from_slice(&expired[..split]);
            out
        }
        let a_list = rotated_expired(accepted, *cur_a, |t| t < accepted_before);
        let d_list = rotated_expired(deadlines, *cur_d, |t| t <= now);
        let accepted_target = max.saturating_sub(d_list.len().min(max / 2));
        let deadline_target = max.saturating_sub(a_list.len().min(max.div_ceil(2)));
        let a_take = a_list.len().min(accepted_target);
        let d_take = d_list.len().min(deadline_target);
        let a_first = a_take.min(max.div_ceil(2));

        let mut res = Vec::with_capacity(a_take + d_take);
        res.extend(a_list[..a_first].iter().map(|&(_, h)| h));
        res.extend(d_list[..d_take].iter().map(|&(_, h)| h));
        res.extend(a_list[a_first..a_take].iter().map(|&(_, h)| h));

        if a_list.len() < accepted_target {
            *cur_a = None;
        } else if a_take > 0 {
            *cur_a = Some(a_list[a_take - 1]);
        }
        if d_list.len() < deadline_target {
            *cur_d = None;
        } else if d_take > 0 {
            *cur_d = Some(d_list[d_take - 1]);
        }
        res
    }

    // 1. Small budget (`max == 2`, `accepted_share == 1`): covers n in {1, 2, 3}
    //    reverse borrowing and wrap-around with zero duplicates and clean reset.
    for count in [1usize, 2, 3] {
        let cfg = config();
        let store = Store::new(chain_snapshot(), &cfg).unwrap();
        let mut ref_a = BTreeSet::new();
        let ref_d = BTreeSet::new();
        for i in 0..count {
            let hash = store.accept_pending(output_tx(30_000 + u32::try_from(i).unwrap()));
            ref_a.insert((0u64, crate::core::entry::hash_key(&hash)));
        }
        let mut cursors = ExpiryCursors::default();
        let mut cur_a = None;
        let mut cur_d = None;
        let now = Instant::now();
        for _ in 0..4 {
            let actual: Vec<[u8; 32]> = store
                .expired(now, 1, 2, &mut cursors)
                .into_iter()
                .map(|e| e.hash_bytes())
                .collect();
            let expected = ref_step(&ref_a, &ref_d, now, 1, 2, &mut cur_a, &mut cur_d);
            assert_eq!(actual, expected, "count={count}");
            let unique: HashSet<_> = actual.iter().copied().collect();
            assert_eq!(unique.len(), actual.len(), "no duplicates in one tick");
        }
    }

    // 2. Reverse borrowing (>16 expired Accepted + 4 expired Remote) + wrap-around
    //    + deleted cursor target between ticks + symmetric `>= 32` Accepted vs 1 Remote.
    let cfg = config();
    let store = Store::new(chain_snapshot(), &cfg).unwrap();
    let now = Instant::now();
    let mut ref_a = BTreeSet::new();
    let mut ref_d = BTreeSet::new();
    let mut accepted_hashes = Vec::new();
    for i in 0..40u32 {
        let hash = store.accept_pending(output_tx(31_000 + i));
        ref_a.insert((0u64, crate::core::entry::hash_key(&hash)));
        accepted_hashes.push(hash);
    }
    for i in 0..4u32 {
        let (hash, remote) = make_expired_remote(32_000 + i, u64::from(i + 1), now);
        ref_d.insert((now, crate::core::entry::hash_key(&hash)));
        insert(&store, remote);
    }

    let mut cursors = ExpiryCursors::default();
    let mut cur_a = None;
    let mut cur_d = None;

    // Tick 1: takes 16 Accepted + 4 Remote + 12 borrowed Accepted = 32 unique.
    let page1 = store.expired(now, 1, 32, &mut cursors);
    let page1_keys: Vec<[u8; 32]> = page1.iter().map(|e| e.hash_bytes()).collect();
    let exp1 = ref_step(&ref_a, &ref_d, now, 1, 32, &mut cur_a, &mut cur_d);
    assert_eq!(page1_keys, exp1);
    assert_eq!(page1.len(), 32);
    assert_eq!(
        page1.iter().filter(|e| e.accepted().is_some()).count(),
        28,
        "accepted must borrow 12 unused deadline slots"
    );
    assert_eq!(
        page1.iter().filter(|e| e.accepted().is_none()).count(),
        4,
        "deadlines must not starve behind 40 expired accepted entries"
    );
    assert_eq!(page1_keys.iter().copied().collect::<HashSet<_>>().len(), 32);

    // Delete the exact owner pointed to by `cursors.accepted` before Tick 2.
    let last_accepted = Arc::clone(page1.last().unwrap());
    ref_a.remove(&(0u64, last_accepted.hash_bytes()));
    delete(&store, last_accepted).unwrap();

    // Tick 2 wraps across the deleted cursor target cleanly with zero duplicates.
    let page2 = store.expired(now, 1, 32, &mut cursors);
    let page2_keys: Vec<[u8; 32]> = page2.iter().map(|e| e.hash_bytes()).collect();
    let exp2 = ref_step(&ref_a, &ref_d, now, 1, 32, &mut cur_a, &mut cur_d);
    assert_eq!(page2_keys, exp2);
    assert_eq!(
        page2_keys.iter().copied().collect::<HashSet<_>>().len(),
        page2_keys.len()
    );

    // Delete all remaining expired entries and verify empty sweep resets cursors.
    for entry in store.capture_all().owners {
        delete(&store, entry).unwrap();
    }
    assert!(store.expired(now, 1, 32, &mut cursors).is_empty());
    assert_eq!(cursors, ExpiryCursors::default());
}

#[test]
fn waiting_resolution_prepared_batch_survives_outbox_backpressure_without_rebuild() {
    let cfg = config();
    let store = Store::new(chain_snapshot(), &cfg).unwrap();
    let missing = [
        OutPoint::new(output_tx(40_001).hash(), 0),
        OutPoint::new(output_tx(40_002).hash(), 0),
        OutPoint::new(output_tx(40_003).hash(), 0),
    ];
    let remote_tx = spend(40_004, &missing, &[]);
    let remote_entry = entry(&store, remote_tx, remote(1, 1));
    insert(&store, remote_entry);

    let mut job = store
        .pop(WorkStage::Resolve, WorkSelection::Any)
        .unwrap()
        .unwrap();
    let mut change = ingress::ResolutionChange::prepare(
        &job.entry,
        Resolution::Waiting(op_keys(missing), Premises::default()),
    )
    .unwrap();
    let prepared_weak = change
        .waiting_notice_weak()
        .expect("remote waiting resolution must prebuild its notice batch off-lock");

    // Exhaust `Class::Remote` outbox quota and attempt commit 3 consecutive
    // times: every failure must keep the exact same `PreparedBatch` intact
    // (zero rebuild and zero under-lock drop).
    let remote_full = store
        .outbox
        .exhaust_quota_for_test(crate::core::outbox::Class::Remote);
    for attempt in 0..3 {
        match change.commit(&job) {
            Err(Error::Full(FullReason::NoticeOutbox)) => {}
            Ok(_) => panic!("attempt {attempt} unexpectedly succeeded under saturated outbox"),
            Err(err) => panic!("attempt {attempt} must fail with NoticeOutbox full, got {err:?}"),
        }
        let current = change
            .waiting_notice_weak()
            .and_then(|weak| weak.upgrade())
            .expect("prepared batch must stay alive across outbox backpressure");
        let original = prepared_weak
            .upgrade()
            .expect("original prepared batch must never drop or rebuild on backpressure");
        assert!(
            Arc::ptr_eq(&current, &original),
            "attempt {attempt} must retain the exact prebuilt batch without rebuilding or dropping"
        );
    }

    // Releasing quota allows the 4th attempt to commit and move the EXACT same
    // `Arc<Batch>` into `Outbox`.
    drop(remote_full);
    let committed = change
        .commit(&job)
        .unwrap()
        .expect("waiting resolution must emit its prepared notice batch");
    let original = prepared_weak
        .upgrade()
        .expect("committed batch must remain alive in outbox");
    assert!(Arc::ptr_eq(&committed, &original));
    assert!(
        change.waiting_notice_weak().is_none(),
        "successful commit must consume the prepared batch"
    );
    job.mark_handled();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_and_fused_resolve_abort_stale_view_before_resolution_and_requeue() {
    use ckb_proposal_table::ProposalView;
    use ckb_types::core::BlockBuilder;

    // For both ordinary (`fuse = false`) and fused (`fuse = true`) resolution
    // paths: pop a Resolve job at view V, advance the chain view to V + 1
    // before resolution begins, and verify `resolve_job` short-circuits on
    // `job.view` (never running cell/fee verification), requeues cleanly into
    // `Phase::Resolve` without emitting rejections or notices, and leaves the
    // pool healthy.
    for fuse in [false, true] {
        let cfg = config();
        let store = Store::new(chain_snapshot(), &cfg).unwrap();
        let (pool, _sink, drain, _handle) = pool_with_store(cfg, Arc::clone(&store));

        // Use a valid-version missing-input transaction: if stale detection did
        // NOT fire before resolution, `resolve` would transition this entry to
        // `Phase::Waiting` instead of short-circuiting `Stale` and requeuing
        // cleanly into `Phase::Resolve`.
        let missing_tx = funded_tx(out(&tx(49_600 + u32::from(fuse)).hash()), 20_000_000_000);
        let source = ingress::remote_source(42.into(), 1).unwrap();
        ingress::commit_ingress(&store, Arc::new(missing_tx.clone()), source).unwrap();

        let mut job = store
            .pop(WorkStage::Resolve, WorkSelection::Any)
            .unwrap()
            .expect("resolve job must be popped");
        let original_entry = Arc::clone(&job.entry);
        let original_view = job.view;

        // Advance the chain view between pop and `resolve_job` via an empty
        // lifecycle commit (leaving `original_entry` still the current owner).
        let empty_block = BlockBuilder::default().transaction(tx(49_700)).build();
        let next = snapshot_with(
            &store.snapshot().1,
            empty_block.header(),
            ProposalView::default(),
        );
        install_snapshot(&store, next, vec![]).unwrap();
        assert_eq!(store.snapshot().0, original_view + 1);
        assert!(
            job.current(),
            "owner must remain current across empty tip advance"
        );

        let cpu = pool.compute_background().await.unwrap();
        let mut commands = pool.commands.clone();
        assert_eq!(store.resolve_prefetched_calls(), 0);
        pool.resolve_job(&job, cpu, fuse.then_some(&mut commands))
            .await
            .unwrap();
        assert_eq!(
            store.resolve_prefetched_calls(),
            0,
            "fuse={fuse}: stale view must short-circuit before entering resolve_prefetched"
        );
        job.mark_handled();
        drop(job);

        let after = store.must_owner(&missing_tx.hash());
        assert!(
            matches!(after.phase, Phase::Resolve),
            "fuse={fuse}: stale job must requeue into Phase::Resolve, not Phase::Waiting/Rejected"
        );
        assert!(
            !Arc::ptr_eq(&after, &original_entry),
            "fuse={fuse}: requeue must install a fresh Resolve owner"
        );
        assert!(
            store.has_queued_work(),
            "fuse={fuse}: requeued entry must be runnable in resolve queue"
        );
        assert!(
            drain.try_recv().is_none() && store.outbox.idle_for_test(),
            "fuse={fuse}: stale short-circuit must enqueue zero outbox notices or relay rejections"
        );

        // Positive control: the freshly requeued job at the current view MUST
        // actually enter `resolve_prefetched`, proving the test counter observes
        // real resolution execution.
        let mut fresh_job = store
            .pop(WorkStage::Resolve, WorkSelection::Any)
            .unwrap()
            .expect("requeued resolve job must be popped");
        let cpu = pool.compute_background().await.unwrap();
        pool.resolve_job(&fresh_job, cpu, fuse.then_some(&mut commands))
            .await
            .unwrap();
        assert_eq!(
            store.resolve_prefetched_calls(),
            1,
            "fuse={fuse}: current-view job must enter resolve_prefetched once"
        );
        fresh_job.mark_handled();
        drop(fresh_job);
        assert!(!pool.is_faulted());
        pool.stop();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_pacing_linearizes_atomically_with_full_clear() {
    use ckb_network::PeerIndex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    // Exercise both atomic remote pacing paths:
    // 1. Timeout rejection (`Reject::ExcessiveVerifyTime` via `reject_job`)
    // 2. Heavy-CPU admission (`spent_cpu >= 1s` via `accept_job`)
    // For each path:
    // - Interleaving `ClearScope::All` right before `state.write()` makes the
    //   old job `Stale` and leaves the fresh generation unpaced.
    // - A committed timeout/heavy-CPU job atomically paces `Peer(7)`, proven by
    //   advancing `lane.cursor` to `Peer(8)` and verifying the next wrap skips
    //   `Peer(7)` in favor of `Peer(8)`'s second tx (cannot pass via round-robin).
    // - Once only `Peer(7)` remains, work-conserving scheduling serves it immediately.
    // - A subsequent `ClearScope::All` clears pacing so `Peer(7)` beats `Peer(8)` again.
    let cfg = config();
    let store = Store::new(chain_snapshot(), &cfg).unwrap();
    let (pool, _sink, _drain, _handle) = pool_with_store(cfg, Arc::clone(&store));

    let paced_peer = PeerIndex::new(7);
    let normal_peer = PeerIndex::new(8);

    // Helper: assert `Peer(7)` IS currently paced by popping two `Peer(8)` txs
    // consecutively (first advances cursor to Peer(8); second wraps to Peer(7)
    // and must skip it), then verify work-conserving fallback pops `Peer(7)`.
    let assert_peer7_paced_then_clear = |nonce_base: u32| {
        let p_tx = funded_tx(out(&tx(nonce_base).hash()), 20_000_000_000);
        let n_tx1 = funded_tx(out(&tx(nonce_base + 1).hash()), 20_000_000_000);
        let n_tx2 = funded_tx(out(&tx(nonce_base + 2).hash()), 20_000_000_000);
        ingress::commit_ingress(
            &store,
            Arc::new(p_tx.clone()),
            ingress::remote_source(paced_peer, 1).unwrap(),
        )
        .unwrap();
        ingress::commit_ingress(
            &store,
            Arc::new(n_tx1.clone()),
            ingress::remote_source(normal_peer, 1).unwrap(),
        )
        .unwrap();
        ingress::commit_ingress(
            &store,
            Arc::new(n_tx2.clone()),
            ingress::remote_source(normal_peer, 1).unwrap(),
        )
        .unwrap();

        let mut pop1 = store
            .pop(WorkStage::Resolve, WorkSelection::Any)
            .unwrap()
            .unwrap();
        assert_eq!(
            pop1.entry.transaction.hash(),
            n_tx1.hash(),
            "pop #1 must prefer normal_peer over paced_peer"
        );
        pop1.mark_handled();
        drop(pop1);

        // Cursor is now at `Peer(8)`, so round-robin visits `Peer(7)` first;
        // returning `n_tx2` proves `paced_peers` genuinely skipped `Peer(7)`.
        let mut pop2 = store
            .pop(WorkStage::Resolve, WorkSelection::Any)
            .unwrap()
            .unwrap();
        assert_eq!(
            pop2.entry.transaction.hash(),
            n_tx2.hash(),
            "pop #2 wraps past cursor=Peer(8) to Peer(7) and must skip paced Peer(7)"
        );
        pop2.mark_handled();
        drop(pop2);

        // Work-conserving: once only `Peer(7)` remains, it runs immediately.
        let mut pop3 = store
            .pop(WorkStage::Resolve, WorkSelection::Any)
            .unwrap()
            .unwrap();
        assert_eq!(pop3.entry.transaction.hash(), p_tx.hash());
        pop3.mark_handled();
        drop(pop3);

        // Full generation clear wipes pacing so `Peer(7)` resumes beating `Peer(8)`.
        chain::commit_clear(&store, ClearScope::All).unwrap();
        let p_post = funded_tx(out(&tx(nonce_base + 3).hash()), 20_000_000_000);
        let n_post = funded_tx(out(&tx(nonce_base + 4).hash()), 20_000_000_000);
        ingress::commit_ingress(
            &store,
            Arc::new(p_post.clone()),
            ingress::remote_source(paced_peer, 1).unwrap(),
        )
        .unwrap();
        ingress::commit_ingress(
            &store,
            Arc::new(n_post),
            ingress::remote_source(normal_peer, 1).unwrap(),
        )
        .unwrap();
        let mut post = store
            .pop(WorkStage::Resolve, WorkSelection::Any)
            .unwrap()
            .unwrap();
        assert_eq!(
            post.entry.transaction.hash(),
            p_post.hash(),
            "ClearScope::All must wipe peer pacing"
        );
        post.mark_handled();
        drop(post);
        chain::commit_clear(&store, ClearScope::All).unwrap();
    };

    // --- Path 1: Timeout rejection (`reject_job`) ---
    let slow_tx = funded_tx(out(&tx(49_801).hash()), 20_000_000_000);
    ingress::commit_ingress(
        &store,
        Arc::new(slow_tx),
        ingress::remote_source(paced_peer, 1).unwrap(),
    )
    .unwrap();
    let mut stale_job = store
        .pop(WorkStage::Resolve, WorkSelection::Any)
        .unwrap()
        .unwrap();
    let fired = Arc::new(AtomicBool::new(false));
    let fired_hook = Arc::clone(&fired);
    let store_hook = Arc::clone(&store);
    *store.before_commit.lock() = Some(Arc::new(move || {
        if !fired_hook.swap(true, Ordering::SeqCst) {
            chain::commit_clear(&store_hook, ClearScope::All).unwrap();
        }
    }));
    pool.reject_job(
        &stale_job,
        Reject::ExcessiveVerifyTime,
        &Premises::default(),
    )
    .await
    .unwrap();
    store.before_commit.lock().take();
    stale_job.mark_handled();
    drop(stale_job);
    assert!(fired.load(Ordering::SeqCst));
    assert!(
        store.take_pace_events().is_empty(),
        "stale pre-clear timeout must record zero pacing writes"
    );

    // Pre-clear stale timeout must NOT pace `Peer(7)`.
    let p_a = funded_tx(out(&tx(49_802).hash()), 20_000_000_000);
    let n_a = funded_tx(out(&tx(49_803).hash()), 20_000_000_000);
    ingress::commit_ingress(
        &store,
        Arc::new(p_a.clone()),
        ingress::remote_source(paced_peer, 1).unwrap(),
    )
    .unwrap();
    ingress::commit_ingress(
        &store,
        Arc::new(n_a),
        ingress::remote_source(normal_peer, 1).unwrap(),
    )
    .unwrap();
    let mut first = store
        .pop(WorkStage::Resolve, WorkSelection::Any)
        .unwrap()
        .unwrap();
    assert_eq!(
        first.entry.transaction.hash(),
        p_a.hash(),
        "stale pre-clear timeout must never write pacing into the cleared generation"
    );
    // Clean committed timeout MUST pace `Peer(7)` atomically inside `state.write()`.
    pool.reject_job(&first, Reject::ExcessiveVerifyTime, &Premises::default())
        .await
        .unwrap();
    assert_eq!(
        store.take_pace_events(),
        vec![(paced_peer, true)],
        "committed timeout pacing must execute while holding state.write()"
    );
    first.mark_handled();
    drop(first);
    let mut leftover = store
        .pop(WorkStage::Resolve, WorkSelection::Any)
        .unwrap()
        .unwrap();
    leftover.mark_handled();
    drop(leftover);
    assert_peer7_paced_then_clear(49_810);

    // --- Path 2: Heavy-CPU admission (`accept_job`) ---
    // First prove a stale pre-clear heavy-CPU admission records zero pacing writes.
    let stale_heavy_tx = funded_tx(out(&tx(49_819).hash()), 20_000_000_000);
    ingress::commit_ingress(
        &store,
        Arc::new(stale_heavy_tx),
        ingress::remote_source(paced_peer, 1).unwrap(),
    )
    .unwrap();
    let mut stale_heavy_job = store
        .pop(WorkStage::Resolve, WorkSelection::Any)
        .unwrap()
        .unwrap();
    let stale_heavy_verified = verification_fixture(
        &store,
        &stale_heavy_job.entry,
        10_000,
        1_000,
        Status::Pending,
    )
    .with_spent_cpu(Duration::from_secs(2));
    let fired_accept = Arc::new(AtomicBool::new(false));
    let fired_accept_hook = Arc::clone(&fired_accept);
    let store_accept_hook = Arc::clone(&store);
    *store.before_commit.lock() = Some(Arc::new(move || {
        if !fired_accept_hook.swap(true, Ordering::SeqCst) {
            chain::commit_clear(&store_accept_hook, ClearScope::All).unwrap();
        }
    }));
    pool.accept_job(&stale_heavy_job, &stale_heavy_verified)
        .await
        .unwrap();
    store.before_commit.lock().take();
    stale_heavy_job.mark_handled();
    drop(stale_heavy_job);
    assert!(fired_accept.load(Ordering::SeqCst));
    assert!(
        store.take_pace_events().is_empty(),
        "stale pre-clear heavy-CPU admission must record zero pacing writes"
    );

    // Next prove a clean committed heavy-CPU admission records pacing inside `state.write()`.
    let heavy_tx = funded_tx(out(&tx(49_820).hash()), 20_000_000_000);
    ingress::commit_ingress(
        &store,
        Arc::new(heavy_tx.clone()),
        ingress::remote_source(paced_peer, 1).unwrap(),
    )
    .unwrap();
    let mut heavy_job = store
        .pop(WorkStage::Resolve, WorkSelection::Any)
        .unwrap()
        .unwrap();
    let verified = verification_fixture(&store, &heavy_job.entry, 10_000, 1_000, Status::Pending)
        .with_spent_cpu(Duration::from_secs(2));
    pool.accept_job(&heavy_job, &verified).await.unwrap();
    assert_eq!(
        store.take_pace_events(),
        vec![(paced_peer, true)],
        "committed heavy-CPU admission pacing must execute while holding state.write()"
    );
    heavy_job.mark_handled();
    drop(heavy_job);
    assert!(
        store.must_owner(&heavy_tx.hash()).accepted().is_some(),
        "heavy-CPU remote tx must commit as Accepted"
    );
    assert_peer7_paced_then_clear(49_830);

    pool.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_fast_inline_publish_propagates_quota_release_fault() {
    let (pool, sink, drain, _handle) = pool_fixture();
    let outbox = Arc::clone(&pool.store.outbox);
    let fault_target: Arc<ckb_util::Mutex<Option<Byte32>>> = Arc::new(ckb_util::Mutex::new(None));
    let observed_hashes: Arc<ckb_util::Mutex<Vec<Byte32>>> =
        Arc::new(ckb_util::Mutex::new(Vec::new()));

    let outbox_cb = Arc::clone(&outbox);
    let target_cb = Arc::clone(&fault_target);
    let hashes_cb = Arc::clone(&observed_hashes);
    let mut callbacks = Callbacks::new();
    callbacks.register_nonblocking(
        Some(Box::new(move |entry| {
            assert!(
                !crate::util::in_state_write_for_test(),
                "inline publication callback must execute strictly after state.write() unlocks"
            );
            let hash = entry.transaction().hash();
            hashes_cb.lock().push(hash.clone());
            if target_cb.lock().as_ref() == Some(&hash) {
                outbox_cb.state_lock_for_test().budget.total.used.items = 0;
            }
        })),
        None,
        None,
    );
    // Install endpoints directly without spawning the background thread so
    // `try_execute_local_fast` deterministically performs inline publication.
    pool.publisher
        .install_endpoints_for_test(endpoints(sink, callbacks));

    // 1. Healthy inline fast-path commit flat-combines the parent and child
    // batches in exact FIFO order without waking a background publisher.
    let tx_ok = fund(&pool, 49_901);
    let tx_ok_hash = tx_ok.hash();
    let mut arrival_ok = None;
    match pool.try_execute_local_fast(&bounded(tx_ok), &mut arrival_ok) {
        LocalFastOutcome::Done(Ok(Ok(()))) => {}
        other => panic!(
            "expected healthy inline fast commit to finish Done(Ok(Ok(()))), got {}",
            match other {
                LocalFastOutcome::Done(res) => format!("Done({res:?})"),
                LocalFastOutcome::WaitPublish { .. } => "WaitPublish".to_owned(),
                LocalFastOutcome::RetryCapacity => "RetryCapacity".to_owned(),
                LocalFastOutcome::FallbackAsync => "FallbackAsync".to_owned(),
            }
        ),
    }
    assert_eq!(observed_hashes.lock().len(), 2);
    assert_eq!(observed_hashes.lock().last(), Some(&tx_ok_hash));
    assert!(outbox.idle_for_test());
    assert!(!pool.is_faulted());
    let relayed = drain_relay(&drain);
    assert!(
        relayed.iter().any(|item| matches!(
            item,
            crate::service::TxVerificationResult::Ok { tx_hash, .. } if *tx_hash == tx_ok_hash
        )),
        "inline publication must emit relay acceptance"
    );

    // 2. Quota-release fault during inline publication of `tx_fault` must
    // propagate Error::Fault to the initiating local RPC instead of returning
    // Done(Ok(Ok(()))).
    let tx_fault = fund(&pool, 49_902);
    let tx_fault_hash = tx_fault.hash();
    *fault_target.lock() = Some(tx_fault_hash.clone());
    let mut arrival_fault = None;
    match pool.try_execute_local_fast(&bounded(tx_fault), &mut arrival_fault) {
        LocalFastOutcome::Done(Err(Error::Fault("committed projection"))) => {}
        other => panic!(
            "expected inline quota-release fault to propagate Error::Fault(\"committed projection\"), got {}",
            match other {
                LocalFastOutcome::Done(res) => format!("Done({res:?})"),
                LocalFastOutcome::WaitPublish { .. } => "WaitPublish".to_owned(),
                LocalFastOutcome::RetryCapacity => "RetryCapacity".to_owned(),
                LocalFastOutcome::FallbackAsync => "FallbackAsync".to_owned(),
            }
        ),
    }
    assert_eq!(observed_hashes.lock().last(), Some(&tx_fault_hash));
    assert!(pool.is_faulted());
    assert!(outbox.is_faulted());
}
