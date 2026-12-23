//! Service-layer execution, controller callback, relay receiver, and ordered
//! chain-control lifecycle tests.

#[cfg(feature = "internal")]
use crate::persisted::PersistenceSnapshot;
use crate::{
    callback::Callbacks,
    core::{
        entry::{Error, Phase, Source},
        outbox::TxVerificationResult,
    },
    error::Reject,
    policy::{chain::ChainReorgArgs, ingress},
    service::{ChainControl, TxPoolController, TxPoolServiceBuilder},
    test_support::DummyTxPoolNetwork,
    tests::common::{policy::*, runtime::*, service::*, store::*, txs::*},
};
use ckb_app_config::TxPoolConfig;
use ckb_async_runtime::Handle;
use ckb_fee_estimator::FeeEstimator;
use ckb_network::PeerIndex;
use ckb_script::ChunkCommand;
use ckb_types::core::TransactionView;
use ckb_util::Mutex;
use ckb_verification::cache::init_cache;
use futures_util::FutureExt;
#[cfg(feature = "internal")]
use std::time::Instant;
use std::{collections::BTreeSet, sync::Arc, task::Poll, time::Duration};
use tokio::sync::{RwLock, mpsc};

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

async fn wait_service_started(controller: &TxPoolController) {
    wait_until(|| controller.service_started()).await;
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
        let (tasks, publisher, chain_sender) =
            start_bg_with_chain(&pool, &handle, sink, Callbacks::new());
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
    assert_eq!(*pool.commands_for_test().borrow(), ChunkCommand::Suspend);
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
    assert_eq!(*pool.commands_for_test().borrow(), ChunkCommand::Suspend);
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
    let driver = pool.run_template_driver_for_test();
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
    // End-to-end service proposal ingress recovers after first compute spawn failure.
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
    *harness.pool.cache_for_test().write().await = init_cache();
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
