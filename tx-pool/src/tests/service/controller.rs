use super::*;
use crate::runtime::compute::VerificationControl;
use crate::runtime::pool::{Error, Pool};
use crate::service::{ChainControl, ORDINARY_REQUEST_CAPACITY, RemoteTxBatchOutcome, RequestGate};
use crate::test_support::genesis_snapshot;
use crate::tests::common::runtime::wait_until;
use ckb_app_config::TxPoolConfig;
use ckb_async_runtime::new_background_runtime;
use ckb_error::AnyError;
use ckb_fee_estimator::FeeEstimator;
use ckb_script::ChunkCommand;
use ckb_types::{
    core::{BlockBuilder, TransactionBuilder},
    prelude::Entity,
};
use ckb_verification::cache::init_cache;
use futures_util::FutureExt;
use std::{
    collections::{HashSet, VecDeque},
    future::Future,
    sync::Arc,
    time::Duration,
};
use tokio::sync::RwLock;

#[path = "lifecycle.rs"]
mod lifecycle;

fn build_controller(
    pool: std::sync::Weak<Pool>,
    verification_command: VerificationControl,
    handle: ckb_async_runtime::Handle,
    ordinary_capacity: usize,
    read_capacity: usize,
    open: bool,
) -> (TxPoolController, mpsc::Receiver<ChainControl>) {
    let gate = RequestGate::new(ordinary_capacity, read_capacity);
    if open {
        gate.open();
    }
    let (chain_control_sender, chain_control_receiver) = mpsc::channel(1);
    let controller = TxPoolController {
        direct: DirectContext {
            pool,
            gate,
            signal: tokio_util::sync::CancellationToken::new(),
        },
        chain_control_sender,
        verification_command,
        handle,
        administration_gate: AdministrationGate::new(),
        chain_reorg_payload_limit: ChainReorgPayloadLimit::for_test(usize::MAX),
        candidate_uncle_payload_limit: usize::MAX,
    };
    (controller, chain_control_receiver)
}

fn test_controller(
    ordinary_capacity: usize,
    read_capacity: usize,
) -> (
    TxPoolController,
    Arc<Pool>,
    mpsc::Receiver<ChainControl>,
    crate::runtime::pool::RelaySink,
    crate::runtime::pool::RelayDrain,
) {
    let handle = new_background_runtime();
    let (pool, sink, drain) = Pool::new(
        TxPoolConfig {
            max_tx_verify_workers: 0,
            recent_reject: Default::default(),
            ..TxPoolConfig::default()
        },
        genesis_snapshot(),
        &handle,
        Arc::new(RwLock::new(init_cache())),
        None,
        None,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let (controller, chain_rx) = build_controller(
        Arc::downgrade(&pool),
        pool.verification.clone(),
        handle,
        ordinary_capacity,
        read_capacity,
        true,
    );
    (controller, pool, chain_rx, sink, drain)
}

fn detached_controller(
    ordinary_capacity: usize,
    read_capacity: usize,
    open: bool,
) -> (TxPoolController, mpsc::Receiver<ChainControl>) {
    let (verification_command, _bg, _local) =
        VerificationControl::channel(ChunkCommand::Resume, Arc::from([]));
    build_controller(
        std::sync::Weak::new(),
        verification_command,
        new_background_runtime(),
        ordinary_capacity,
        read_capacity,
        open,
    )
}

fn assert_fast_error<F, T>(future: F, expected: &str)
where
    F: Future<Output = Result<T, AnyError>>,
{
    let error = future
        .now_or_never()
        .expect("controller refusal must be ready without waiting")
        .err()
        .expect("controller admission must fail");
    assert!(error.to_string().contains(expected), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_submission_preserves_error_layers_and_survives_caller_drop() {
    let directory = tempfile::tempdir().unwrap();
    let (builder, controller, _relay) = lifecycle::service(directory.path());
    let pool = builder.pool_for_test();
    let generation = builder.start_with_handle(crate::test_support::DummyTxPoolNetwork);
    lifecycle::started(&controller).await;

    let tx = TransactionBuilder::default().build();
    let reject = controller
        .submit_local_tx_async(tx.clone())
        .await
        .expect("transport succeeds for a domain rejection")
        .expect_err("empty transaction is rejected by consensus checks");
    assert!(!pool.is_faulted());
    assert!(matches!(
        reject,
        ckb_types::core::tx_pool::Reject::Verification(_)
            | ckb_types::core::tx_pool::Reject::Resolve(_)
    ));

    // Dropping the async future after admission abandons only the reply, not the admitted task.
    controller.suspend_chunk_process().unwrap();
    let mut dropped_request = Box::pin(controller.submit_local_tx_async(tx.clone()));
    assert!(dropped_request.as_mut().now_or_never().is_none());
    assert_eq!(
        controller.direct.gate.ordinary_available(),
        ORDINARY_REQUEST_CAPACITY - 1
    );
    drop(dropped_request);
    assert_eq!(
        controller.direct.gate.ordinary_available(),
        ORDINARY_REQUEST_CAPACITY - 1
    );
    controller.continue_chunk_process().unwrap();
    wait_until(|| controller.direct.gate.ordinary_available() == ORDINARY_REQUEST_CAPACITY).await;

    controller.stop();
    tokio::time::timeout(Duration::from_secs(10), generation)
        .await
        .unwrap()
        .unwrap();
    let closed_err = controller.submit_local_tx_async(tx).await.unwrap_err();
    assert!(closed_err.to_string().contains("channel closed"));
    assert!(!pool.is_faulted());
}

#[test]
fn controller_gates_refuse_full_closed_and_reentrant_calls_without_lane_leakage() {
    // 1. Ordinary gate (local, remote, notify) and callback reentrancy.
    for closed in [false, true] {
        let (controller, _chain) = detached_controller(1, 1, true);
        let _held = if closed {
            controller.direct.gate.close();
            None
        } else {
            Some(controller.direct.gate.try_reserve_ordinary().unwrap())
        };
        let expected = if closed {
            "channel closed"
        } else {
            "no available capacity"
        };
        let empty_tx = || TransactionBuilder::default().build();
        assert_fast_error(controller.submit_local_tx_async(empty_tx()), expected);
        assert!(
            controller
                .submit_local_tx(empty_tx())
                .unwrap_err()
                .to_string()
                .contains(expected)
        );
        assert_fast_error(controller.notify_txs_async(Vec::new()), expected);
        assert_fast_error(
            controller.submit_remote_tx(empty_tx(), 0, ckb_network::PeerIndex::from(1)),
            expected,
        );
        if !closed {
            assert!(
                controller
                    .submit_remote_txs(vec![(empty_tx(), 0)], ckb_network::PeerIndex::from(1))
                    .err()
                    .unwrap()
                    .to_string()
                    .contains(expected)
            );
            let ibd_err =
                crate::callback::with_callback_context(|| controller.update_ibd_state(true))
                    .unwrap_err();
            assert!(ibd_err.to_string().contains(
                "tx-pool callback cannot synchronously invoke mutating controller operation update_ibd_state"
            ));
            assert!(!crate::callback::in_callback());
        }
        let async_cb = crate::callback::with_callback_context(|| {
            controller
                .submit_local_tx_async(empty_tx())
                .now_or_never()
                .expect("callback rejection precedes the first await")
        })
        .unwrap_err();
        assert!(async_cb.to_string().contains("tx-pool callback"));
        let sync_cb =
            crate::callback::with_callback_context(|| controller.submit_local_tx(empty_tx()))
                .unwrap_err();
        assert!(sync_cb.to_string().contains("tx-pool callback"));
    }

    // 2. Reserved read lane refuses full/closed without borrowing ordinary slots.
    for closed in [false, true] {
        let (controller, _chain) = detached_controller(2, 1, true);
        let (_held, expected) = if closed {
            controller.direct.gate.close();
            (None, "channel closed")
        } else {
            (
                Some(controller.direct.gate.try_reserve_read().unwrap()),
                "no available capacity",
            )
        };
        assert_fast_error(controller.fresh_proposals_filter(Vec::new()), expected);
        assert_fast_error(controller.fetch_txs(HashSet::new()), expected);
        assert_fast_error(controller.fetch_txs_with_cycles(HashSet::new()), expected);
        if !closed {
            assert_eq!(controller.direct.gate.ordinary_available(), 2);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operational_closed_and_competing_failures_stay_nonfatal_while_fault_escalates() {
    let (controller, pool, _chain, _sink, _drain) = test_controller(4, 4);
    let competing = controller
        .direct
        .settle_error::<(), crate::service::LocalRemovalCompetingProgress>(
            &pool,
            Err(crate::service::LocalRemovalCompetingProgress),
        )
        .unwrap_err();
    assert!(
        competing
            .downcast_ref::<crate::service::LocalRemovalCompetingProgress>()
            .is_some()
    );
    assert!(!pool.is_faulted());

    pool.stop();
    let info_err = tokio::task::spawn_blocking({
        let c = controller.clone();
        move || c.get_tx_pool_info()
    })
    .await
    .unwrap()
    .unwrap_err();
    assert!(matches!(
        info_err.downcast_ref::<Error>(),
        Some(Error::Closed)
    ));
    let remote_err = controller
        .submit_remote_tx(TransactionBuilder::default().build(), 0, 1.into())
        .await
        .unwrap_err();
    assert!(matches!(
        remote_err.downcast_ref::<Error>(),
        Some(Error::Closed)
    ));
    assert!(!pool.is_faulted());

    let (controller, pool, _chain, _sink, _drain) = test_controller(4, 4);
    let err = controller
        .direct
        .settle_error::<(), Error>(&pool, Err(Error::Fault("fixture integrity")))
        .unwrap_err();
    assert!(matches!(
        err.downcast_ref::<Error>(),
        Some(Error::Fault("fixture integrity"))
    ));
    assert!(pool.is_faulted());
    assert!(controller.direct.gate.is_closed());
    assert!(controller.direct.signal.is_cancelled());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asynchronous_queries_and_callback_reads_use_reserved_lane_when_ordinary_is_full() {
    let (controller, _pool, _chain, _sink, _drain) = test_controller(1, 2);
    let _full_ordinary = controller.direct.gate.try_reserve_ordinary().unwrap();
    assert_eq!(controller.direct.gate.ordinary_available(), 0);

    let tx = TransactionBuilder::default().version(7_003u32).build();
    let proposal = tx.proposal_short_id();
    let hash = tx.hash();
    assert_eq!(
        controller
            .fresh_proposals_filter(vec![proposal.clone()])
            .await
            .unwrap(),
        vec![proposal.clone()]
    );
    assert!(
        controller
            .fetch_txs(HashSet::from([proposal]))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        controller
            .fetch_txs_with_cycles(HashSet::from([hash]))
            .await
            .unwrap()
            .is_empty()
    );

    let client = controller.clone();
    assert_eq!(
        tokio::task::spawn_blocking(move || client.get_tx_pool_info())
            .await
            .unwrap()
            .unwrap()
            .pending_size,
        0
    );
    let client = controller.clone();
    assert!(
        tokio::task::spawn_blocking(move || client.input_snapshot())
            .await
            .unwrap()
            .unwrap()
            .inputs
            .is_empty()
    );

    let client = controller.clone();
    let preview = tokio::task::spawn_blocking(move || {
        crate::callback::with_callback_context(|| {
            client.test_accept_tx(TransactionBuilder::default().build())
        })
    })
    .await
    .unwrap()
    .unwrap();
    assert!(preview.is_err());

    #[cfg(feature = "internal")]
    {
        let client = controller.clone();
        let packaged = tokio::task::spawn_blocking(move || {
            crate::callback::with_callback_context(|| client.package_txs(None))
        })
        .await
        .unwrap()
        .unwrap();
        assert!(packaged.is_empty());
    }

    let err = controller
        .test_accept_tx(TransactionBuilder::default().build())
        .unwrap_err();
    assert!(err.to_string().contains("no available capacity"));
}

#[test]
fn candidate_uncle_is_bounded_and_compacted_before_admission() {
    let (mut controller, _pool, _chain, _sink, _drain) = test_controller(2, 2);
    let uncle = BlockBuilder::default().build().as_uncle();
    let retained_bytes =
        BoundedCandidateUncle::payload_limit(u64::try_from(uncle.data().total_size()).unwrap())
            .unwrap();
    assert_eq!(
        retained_bytes,
        uncle.data().total_size() + uncle.hash().as_slice().len()
    );
    assert!(BoundedCandidateUncle::payload_limit(u64::MAX).is_none());
    controller.candidate_uncle_payload_limit = retained_bytes - 1;

    let error = controller.notify_new_uncle(uncle.clone()).unwrap_err();
    assert!(error.to_string().contains("TooLarge"));
    assert_eq!(controller.direct.gate.ordinary_available(), 2);

    controller.candidate_uncle_payload_limit = retained_bytes;
    controller.notify_new_uncle(uncle).unwrap();
    assert_eq!(controller.direct.gate.ordinary_available(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reorg_payload_bounds_and_authoritative_delivery() {
    // 1. Config overflow and oversized-payload snapshot-only reduction.
    let overflow_cfg = TxPoolConfig {
        max_tx_pool_size: usize::MAX,
        ..TxPoolConfig::default()
    };
    assert!(ChainReorgPayloadLimit::from_config(&overflow_cfg).is_none());
    let snapshot = genesis_snapshot();
    let reduced = ChainReorgArgs::bounded(
        VecDeque::new(),
        VecDeque::new(),
        Arc::clone(&snapshot),
        ChainReorgPayloadLimit::for_test(0),
    );
    assert!(reduced.fork().is_none() && Arc::ptr_eq(reduced.snapshot(), &snapshot));

    // 2. Closed consumer fails fast without waiting.
    let (closed_ctrl, closed_rx) = detached_controller(1, 1, false);
    drop(closed_rx);
    let err = closed_ctrl
        .update_tx_pool_for_reorg(VecDeque::new(), VecDeque::new(), Arc::clone(&snapshot))
        .unwrap_err();
    assert!(err.to_string().contains("channel closed"));

    // 3. Authoritative reorg delivery bypasses RPC readiness.
    let (controller, mut chain_rx) = detached_controller(1, 1, false);
    assert!(!controller.service_started());
    let (pub_ctrl, pub_snap) = (controller.clone(), Arc::clone(&snapshot));
    let publisher = tokio::task::spawn_blocking(move || {
        pub_ctrl.update_tx_pool_for_reorg(VecDeque::new(), VecDeque::new(), pub_snap)
    });
    let ChainControl::Reconcile { reply, args } = chain_rx.recv().await.unwrap() else {
        panic!("expected Reconcile");
    };
    let fork = args.fork().unwrap();
    assert!(fork.detached_blocks.is_empty() && fork.attached_blocks.is_empty());
    assert!(Arc::ptr_eq(args.snapshot(), &snapshot));
    reply.send(()).unwrap();
    publisher.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordered_chain_and_administration_lanes_serialize_and_release_cleanly() {
    // 1. Generation clear cannot overtake a prior chain transition.
    let (controller, mut chain_rx) = detached_controller(1, 1, true);
    let snapshot = genesis_snapshot();
    let reorg = tokio::task::spawn_blocking({
        let (c, s) = (controller.clone(), Arc::clone(&snapshot));
        move || c.update_tx_pool_for_reorg(VecDeque::new(), VecDeque::new(), s)
    });
    let ChainControl::Reconcile {
        reply: reorg_reply, ..
    } = chain_rx.recv().await.unwrap()
    else {
        panic!("prior chain transition must arrive first");
    };
    let clear = tokio::task::spawn_blocking({
        let c = controller.clone();
        move || c.clear_current_pool()
    });
    reorg_reply.send(()).unwrap();
    reorg.await.unwrap().unwrap();
    let ChainControl::Clear {
        admission,
        scope,
        reply,
    } = chain_rx.recv().await.unwrap()
    else {
        panic!("clear must follow prior reorg");
    };
    assert!(matches!(scope, ClearScope::All));
    drop(admission);
    reply.send(()).unwrap();
    clear.await.unwrap().unwrap();

    // 2. Public administration is strictly linear across clones and reusable afterward.
    let first = tokio::task::spawn_blocking({
        let (c, s) = (controller.clone(), Arc::clone(&snapshot));
        move || c.clear_pool(s)
    });
    let ChainControl::Clear {
        admission: first_adm,
        scope,
        reply,
    } = chain_rx.recv().await.unwrap()
    else {
        panic!("expected Clear::ResetTo");
    };
    assert!(matches!(scope, ClearScope::ResetTo(_)));
    let concurrent = tokio::time::timeout(
        Duration::from_millis(100),
        tokio::task::spawn_blocking({
            let c = controller.clone();
            move || c.clear_verify_queue()
        }),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap_err();
    assert!(
        concurrent
            .to_string()
            .contains("another tx-pool administration is already admitted")
    );
    assert!(matches!(
        chain_rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    drop(first_adm);
    reply.send(()).unwrap();
    first.await.unwrap().unwrap();

    let sequential = tokio::task::spawn_blocking({
        let c = controller.clone();
        move || c.clear_verify_queue()
    });
    let ChainControl::Clear {
        admission: seq_adm,
        scope,
        reply,
    } = chain_rx.recv().await.unwrap()
    else {
        panic!("expected sequential Clear::Unaccepted");
    };
    assert!(matches!(scope, ClearScope::Unaccepted));
    drop(seq_adm);
    reply.send(()).unwrap();
    sequential.await.unwrap().unwrap();

    // 3. Closed administration lane releases the unique admission capability.
    drop(chain_rx);
    let err = controller.clear_pool(snapshot).unwrap_err();
    assert!(err.to_string().contains("channel closed"));
    drop(controller.administration_gate.try_acquire().unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_batch_admission_uses_one_gate_slot_and_reports_exact_prefix() {
    // 1. Empty batch completes even when full or closed.
    let (detached, _chain) = detached_controller(1, 1, true);
    let _full = detached.direct.gate.try_reserve_ordinary().unwrap();
    for closed in [false, true] {
        if closed {
            detached.direct.gate.close();
        }
        let outcome = detached
            .submit_remote_txs(Vec::new(), ckb_network::PeerIndex::from(1))
            .unwrap()
            .now_or_never()
            .unwrap()
            .unwrap();
        assert_eq!((outcome.offered(), outcome.completed()), (0, 0));
    }

    // 2. Outcome carries exact offered/completed prefix.
    let failed = RemoteTxBatchOutcome::failed(3, 2, Error::Closed.into());
    let (offered, completed, error) = failed.into_parts();
    assert_eq!((offered, completed), (3, 2));
    assert!(matches!(
        error.unwrap().downcast_ref::<Error>(),
        Some(Error::Closed)
    ));
    let complete = RemoteTxBatchOutcome::complete(3);
    assert_eq!((complete.offered(), complete.completed()), (3, 3));

    // 3. A batch larger than ORDINARY_REQUEST_CAPACITY uses 1 gate slot and survives caller drop.
    const BATCH_LEN: usize = ORDINARY_REQUEST_CAPACITY + 1;
    let (mut controller, pool, _chain, _sink, _drain) = test_controller(1, 1);
    controller.direct.gate = RequestGate::new(1, 1);
    let submissions: Vec<_> = (0..BATCH_LEN)
        .map(|i| {
            (
                TransactionBuilder::default()
                    .input(ckb_types::packed::CellInput::new(
                        OutPoint::new(Byte32::zero(), u32::try_from(i).unwrap()),
                        0,
                    ))
                    .output(ckb_types::packed::CellOutput::default())
                    .output_data(ckb_types::packed::Bytes::default())
                    .build(),
                0,
            )
        })
        .collect();
    let expected: std::collections::BTreeSet<_> =
        submissions.iter().map(|(tx, _)| tx.hash()).collect();

    let future = controller
        .submit_remote_txs(submissions, ckb_network::PeerIndex::from(1))
        .unwrap();
    assert_eq!(controller.direct.gate.ordinary_available(), 0);
    drop(future);
    assert_eq!(controller.direct.gate.ordinary_available(), 0);
    controller.direct.gate.open();
    wait_until(|| controller.direct.gate.ordinary_available() == 1).await;
    assert_eq!(pool.owner_hashes(), expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_start_worker_spawn_failure_returns_reject_full_on_fast_path() {
    let (controller, pool, _chain, _sink, _drain) = test_controller(2, 2);
    controller.direct.gate.open();
    pool.set_compute_spawn_hook(Some(Arc::new(|_| {
        Some(Err(std::io::Error::other("simulated spawn failure")))
    })));
    let tx = TransactionBuilder::default().version(77_700u32).build();
    let outcome = controller
        .submit_local_tx_async(tx)
        .await
        .expect("WorkerSpawnFailed must return inner Reject::Full, not transport Err");
    assert!(matches!(outcome, Err(crate::error::Reject::Full(_))));
    assert!(!pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_fast_path_fallback_bounds_active_budget_and_releases_permits() {
    use crate::tests::common::{
        runtime::within,
        service::ServiceHarness,
        txs::{chain_store, funded_test_genesis, funded_tx},
    };
    use ckb_types::core::FeeRate;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut cfg = TxPoolConfig {
        min_fee_rate: FeeRate::zero(),
        min_rbf_rate: FeeRate::zero(),
        max_tx_verify_workers: 1,
        ..TxPoolConfig::default()
    };
    cfg.recent_reject = Default::default();

    // 1. Pause/resume and proof-cache contention fall back without retaining
    //    unbudgeted heavy payloads (`Snapshot`/`Resolved`/`Verified`) across the
    //    wait boundary, and release `RequestPermit` before waking callers.
    let (consensus, funding) = funded_test_genesis(24, 200_000_000_000);
    let (_chain, snapshot) = chain_store(consensus);
    let harness = ServiceHarness::start(cfg.clone(), Arc::clone(&snapshot), None).await;
    let limit = harness.pool.active_jobs_limit_for_test();
    let burst = limit + 4;

    // Suspended: fast path falls back immediately with zero active budget or
    // live `Resolved` payloads retained while waiting.
    harness.controller.suspend_chunk_process().unwrap();
    let paused_tasks: Vec<_> = (0..3u32)
        .map(|i| {
            let c = harness.controller.clone();
            let tx = funded_tx(OutPoint::new(funding.clone(), i), 199_000_000_000);
            tokio::spawn(async move { c.submit_local_tx_async(tx).await })
        })
        .collect();
    wait_until(|| harness.controller.direct.gate.inflight() == paused_tasks.len()).await;
    assert_eq!(harness.pool.active_total_for_test(), 0);
    assert_eq!(harness.pool.live_resolved_for_test(), 0);
    harness.controller.continue_chunk_process().unwrap();
    for task in paused_tasks {
        within(task).await.unwrap().unwrap().unwrap();
    }
    assert_eq!(harness.pool.active_total_for_test(), 0);
    assert_eq!(harness.pool.live_resolved_for_test(), 0);
    assert_eq!(harness.controller.direct.gate.inflight(), 0);

    // Proof-cache write-locked: submitting `limit + 4` requests forces fast-path
    // `NeedsAsyncVerify -> FallbackAsync`. Old handoff retained `limit + 4`
    // unbudgeted `Resolved` payloads; new design bounds both `active_total` AND
    // live `Resolved` allocations strictly by `limit`.
    let cache = harness.pool.cache_for_test();
    let cache_guard = cache.write().await;
    let contended_tasks: Vec<_> = (3..u32::try_from(3 + burst).unwrap())
        .map(|i| {
            let c = harness.controller.clone();
            let tx = funded_tx(OutPoint::new(funding.clone(), i), 199_000_000_000);
            tokio::spawn(async move { c.submit_local_tx_async(tx).await })
        })
        .collect();
    wait_until(|| {
        harness.controller.direct.gate.inflight() == contended_tasks.len()
            && harness.pool.active_total_for_test() > 0
    })
    .await;
    assert!(harness.pool.active_total_for_test() <= limit);
    assert!(
        harness.pool.live_resolved_for_test() <= limit,
        "waiting fallback tasks must not retain unbudgeted Resolved payloads"
    );
    drop(cache_guard);
    for task in contended_tasks {
        within(task).await.unwrap().unwrap().unwrap();
    }
    assert_eq!(harness.pool.active_total_for_test(), 0);
    assert_eq!(harness.pool.live_resolved_for_test(), 0);
    assert_eq!(harness.controller.direct.gate.inflight(), 0);
    assert_eq!(
        harness.controller.get_tx_pool_info().unwrap().pending_size,
        3 + burst
    );

    // Shutdown while falling back under cache contention releases all permits cleanly.
    let cache_guard = cache.write().await;
    let shutdown_tx = funded_tx(
        OutPoint::new(funding.clone(), u32::try_from(3 + burst).unwrap()),
        199_000_000_000,
    );
    let shutdown_task = {
        let c = harness.controller.clone();
        tokio::spawn(async move { c.submit_local_tx_async(shutdown_tx).await })
    };
    wait_until(|| harness.controller.direct.gate.inflight() == 1).await;
    harness.controller.stop();
    drop(cache_guard);
    let outcome = within(shutdown_task).await.unwrap();
    assert!(outcome.is_err());
    within(harness.generation).await.unwrap();
    assert_eq!(harness.pool.active_total_for_test(), 0);
    assert_eq!(harness.pool.live_resolved_for_test(), 0);
    assert_eq!(harness.controller.direct.gate.inflight(), 0);

    // 2. Real NoticeOutbox exhaustion (`Class::Trusted` quota fully reserved)
    //    deterministically hits `Error::Full(FullReason::NoticeOutbox)` ->
    //    `FallbackAsync` across `limit + 4` concurrent requests, keeps active
    //    budget and live `Resolved` count bounded, and notifies each tx once.
    let (consensus, funding) = funded_test_genesis(24, 200_000_000_000);
    let (_chain, snapshot) = chain_store(consensus);
    let notified = Arc::new(AtomicUsize::new(0));
    let notified_cb = Arc::clone(&notified);
    let harness = ServiceHarness::start_with(cfg, Arc::clone(&snapshot), None, move |b| {
        b.register_pending(Box::new(move |_| {
            notified_cb.fetch_add(1, Ordering::SeqCst);
        }));
    })
    .await;
    let limit = harness.pool.active_jobs_limit_for_test();
    let burst = limit + 4;
    let outbox_full = harness.pool.exhaust_trusted_outbox_for_test();
    let outbox_tasks: Vec<_> = (0..u32::try_from(burst).unwrap())
        .map(|i| {
            let c = harness.controller.clone();
            let tx = funded_tx(OutPoint::new(funding.clone(), i), 199_000_000_000);
            tokio::spawn(async move { c.submit_local_tx_async(tx).await })
        })
        .collect();
    // All `limit` active/direct slots saturate in `commit_attempt` behind the
    // full outbox while the remaining `burst - limit` requests wait without
    // retaining unbudgeted `Resolved` payloads.
    wait_until(|| {
        harness.controller.direct.gate.inflight() == outbox_tasks.len()
            && harness.pool.active_total_for_test() == limit
    })
    .await;
    assert_eq!(notified.load(Ordering::SeqCst), 0);
    assert!(harness.pool.active_total_for_test() <= limit);
    assert!(
        harness.pool.live_resolved_for_test() <= limit,
        "outbox fallback tasks must not retain unbudgeted Resolved payloads"
    );
    drop(outbox_full);
    for task in outbox_tasks {
        within(task).await.unwrap().unwrap().unwrap();
    }
    assert_eq!(notified.load(Ordering::SeqCst), burst);
    assert_eq!(harness.pool.active_total_for_test(), 0);
    assert_eq!(harness.pool.live_resolved_for_test(), 0);
    assert_eq!(harness.controller.direct.gate.inflight(), 0);
    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_fast_path_preserves_original_arrival_across_fallback_and_tiebreak() {
    use crate::tests::common::{
        runtime::within,
        service::ServiceHarness,
        txs::{chain_store, funded_test_genesis, funded_tx},
    };
    use ckb_types::core::FeeRate;

    let (consensus, funding) = funded_test_genesis(4, 200_000_000_000);
    let (_chain, snapshot) = chain_store(consensus);
    let tx_a = funded_tx(OutPoint::new(funding.clone(), 0), 199_000_000_000);
    let tx_b = funded_tx(OutPoint::new(funding.clone(), 1), 199_000_000_000);
    assert_eq!(
        tx_a.data().serialized_size_in_block(),
        tx_b.data().serialized_size_in_block()
    );

    // 1. Both fit: tx_a enters fast path first while Trusted outbox is full
    //    (takes FallbackAsync), tx_b enters after, yet tx_a keeps arrival < tx_b.
    let mut cfg = TxPoolConfig {
        min_fee_rate: FeeRate::zero(),
        min_rbf_rate: FeeRate::zero(),
        max_tx_verify_workers: 1,
        ..TxPoolConfig::default()
    };
    cfg.recent_reject = Default::default();
    let harness = ServiceHarness::start(cfg.clone(), Arc::clone(&snapshot), None).await;
    let outbox_full = harness.pool.exhaust_trusted_outbox_for_test();
    let submit_a = {
        let c = harness.controller.clone();
        let tx = tx_a.clone();
        tokio::spawn(async move { c.submit_local_tx_async(tx).await })
    };
    wait_until(|| {
        harness.pool.arrival_counter_for_test() == 1 && harness.pool.active_total_for_test() == 1
    })
    .await;
    let submit_b = {
        let c = harness.controller.clone();
        let tx = tx_b.clone();
        tokio::spawn(async move { c.submit_local_tx_async(tx).await })
    };
    wait_until(|| harness.pool.arrival_counter_for_test() == 2).await;
    drop(outbox_full);
    within(submit_a).await.unwrap().unwrap().unwrap();
    within(submit_b).await.unwrap().unwrap().unwrap();
    let arrival_a = harness
        .pool
        .accepted_arrival_for_test(&tx_a.hash())
        .unwrap();
    let arrival_b = harness
        .pool
        .accepted_arrival_for_test(&tx_b.hash())
        .unwrap();
    assert_eq!((arrival_a, arrival_b), (0, 1));
    harness.stop().await;

    // 2. One-tx pool tie-break: tx_a falls back under proof-cache write lock
    //    keeping original arrival 0; once committed, equal-fee-rate tx_b
    //    (arrival 1 > 0) evicts tx_a (if fallback had reassigned tx_a to
    //    arrival 2, tx_b would have been rejected instead).
    let mut one_tx_cfg = cfg;
    one_tx_cfg.max_tx_pool_size = tx_a.data().serialized_size_in_block();
    let harness = ServiceHarness::start(one_tx_cfg, snapshot, None).await;
    let cache = harness.pool.cache_for_test();
    let cache_guard = cache.write().await;
    let submit_a = {
        let c = harness.controller.clone();
        let tx = tx_a.clone();
        tokio::spawn(async move { c.submit_local_tx_async(tx).await })
    };
    wait_until(|| {
        harness.pool.arrival_counter_for_test() == 1 && harness.pool.active_total_for_test() == 1
    })
    .await;
    drop(cache_guard);
    within(submit_a).await.unwrap().unwrap().unwrap();
    assert_eq!(
        harness.pool.accepted_arrival_for_test(&tx_a.hash()),
        Some(0)
    );
    harness
        .controller
        .submit_local_tx_async(tx_b.clone())
        .await
        .unwrap()
        .expect("higher arrival (1 > 0) with equal fee rate must evict earlier arrival 0");
    assert_eq!(
        harness.controller.get_tx_pool_info().unwrap().pending_size,
        1
    );
    assert!(
        harness
            .pool
            .accepted_arrival_for_test(&tx_a.hash())
            .is_none()
    );
    assert_eq!(
        harness.pool.accepted_arrival_for_test(&tx_b.hash()),
        Some(1)
    );
    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_commit_drops_displaced_verify_before_owner_prior_to_publication_wait() {
    use crate::tests::common::{
        runtime::within,
        service::ServiceHarness,
        txs::{chain_store, funded_test_genesis, funded_tx},
    };
    use ckb_types::core::FeeRate;

    let mut cfg = TxPoolConfig {
        min_fee_rate: FeeRate::zero(),
        min_rbf_rate: FeeRate::zero(),
        max_tx_verify_workers: 0,
        ..TxPoolConfig::default()
    };
    cfg.recent_reject = Default::default();

    let (consensus, funding) = funded_test_genesis(2, 200_000_000_000);
    let (_chain, snapshot) = chain_store(consensus);
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let entered_tx = std::sync::Mutex::new(Some(entered_tx));
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = std::sync::Mutex::new(release_rx);
    let harness = ServiceHarness::start_with(cfg, Arc::clone(&snapshot), None, move |b| {
        b.register_pending(Box::new(move |_| {
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let _ = release_rx.lock().unwrap().recv();
        }));
    })
    .await;

    let tx = funded_tx(OutPoint::new(funding, 0), 199_000_000_000);
    // Seed a `Phase::Verify(Arc<Resolved>)` owner so `submit_local` supersedes it
    // as `before` inside `settle_local_decision`.
    let controller = harness.controller.clone();
    let seed_tx = tx.clone();
    within(tokio::task::spawn_blocking(move || {
        controller.submit_local_test_tx(seed_tx)
    }))
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    assert_eq!(harness.pool.live_resolved_for_test(), 1);

    // Execute through async `Pool::submit_local` (`settle_local_decision`).
    let submit_pool = Arc::clone(&harness.pool);
    let bounded = crate::service::BoundedTransaction::try_new(tx).unwrap();
    let submit_task = tokio::spawn(async move { submit_pool.submit_local(bounded).await });
    within(entered_rx).await.unwrap();

    // Wait for `submit_task` to finish its post-commit drop sequence while the
    // publication callback remains blocked: both `ActivePermit` and the displaced
    // `Phase::Verify` `before` owner (and its `Arc<Resolved>`) must drop before
    // publication completes.
    wait_until(|| {
        harness.pool.active_total_for_test() == 0 && harness.pool.live_resolved_for_test() == 0
    })
    .await;

    release_tx.send(()).unwrap();
    within(submit_task).await.unwrap().unwrap().unwrap();
    harness.stop().await;
}

struct BlockedPublication {
    harness: crate::tests::common::service::ServiceHarness,
    notified: Arc<std::sync::atomic::AtomicUsize>,
    entered: Option<tokio::sync::oneshot::Receiver<()>>,
    release: Option<std::sync::mpsc::Sender<()>>,
    tx: TransactionView,
}

impl BlockedPublication {
    async fn start() -> Self {
        use crate::tests::common::{
            service::ServiceHarness,
            txs::{chain_store, funded_test_genesis, funded_tx},
        };
        use ckb_types::core::FeeRate;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut cfg = TxPoolConfig {
            min_fee_rate: FeeRate::zero(),
            min_rbf_rate: FeeRate::zero(),
            max_tx_verify_workers: 1,
            ..TxPoolConfig::default()
        };
        cfg.recent_reject = Default::default();

        let (consensus, funding) = funded_test_genesis(2, 200_000_000_000);
        let (_chain, snapshot) = chain_store(consensus);
        let notified = Arc::new(AtomicUsize::new(0));
        let notified_cb = Arc::clone(&notified);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let entered_tx = std::sync::Mutex::new(Some(entered_tx));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        let harness = ServiceHarness::start_with(cfg, Arc::clone(&snapshot), None, move |b| {
            b.register_pending(Box::new(move |_| {
                notified_cb.fetch_add(1, Ordering::SeqCst);
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _ = release_rx.lock().unwrap().recv();
            }));
        })
        .await;
        Self {
            harness,
            notified,
            entered: Some(entered_rx),
            release: Some(release_tx),
            tx: funded_tx(OutPoint::new(funding, 0), 199_000_000_000),
        }
    }

    /// Wait until the pending callback is actively blocked AND the service-owned
    /// `wait_publish` task has taken ownership of `LocalReply` after releasing
    /// `ActivePermit` and `Resolved`.
    async fn wait_service_owns_reply(&mut self) {
        use crate::tests::common::runtime::within;
        if let Some(entered) = self.entered.take() {
            within(entered)
                .await
                .expect("pending callback must fire after commit");
        }
        wait_until(|| {
            self.harness.pool.wait_publish_entered_for_test() == 1
                && self.harness.pool.active_total_for_test() == 0
                && self.harness.pool.live_resolved_for_test() == 0
        })
        .await;
    }

    fn release(&mut self) {
        if let Some(tx) = self.release.take() {
            tx.send(()).unwrap();
        }
    }

    async fn finish_graceful_shutdown(self, expected_notifications: usize) {
        use crate::tests::common::runtime::within;
        let notified = Arc::clone(&self.notified);
        let pool = Arc::clone(&self.harness.pool);
        within(self.harness.generation).await.unwrap();
        assert!(!pool.is_faulted());
        assert!(pool.persistence_eligible());
        assert_eq!(
            notified.load(std::sync::atomic::Ordering::SeqCst),
            expected_notifications
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_fast_path_wait_publish_caller_drop_releases_permit_publishes_once_and_drains() {
    let mut scenario = BlockedPublication::start().await;
    let tx = scenario.tx.clone();
    let controller = scenario.harness.controller.clone();
    // Drive the fast path until the service-owned `wait_publish` task owns the
    // reply while the pending callback is blocked, then drop the caller future.
    tokio::select! {
        res = controller.submit_local_tx_async(tx) => {
            panic!("local submit must block on publication callback, got {res:?}");
        }
        _ = scenario.wait_service_owns_reply() => {}
    }

    // Dropping the caller future triggers `reply.closed()` inside the
    // service-owned `wait_publish` task, releasing `RequestPermit` immediately
    // while `Outbox` still owns publication and shutdown drain.
    wait_until(|| scenario.harness.controller.direct.gate.inflight() == 0).await;
    assert_eq!(scenario.harness.pool.active_total_for_test(), 0);
    assert_eq!(scenario.harness.pool.live_resolved_for_test(), 0);

    // Request shutdown and verify `drain_publisher_and_save` closes `Outbox`
    // and waits for the committed batch to finish publishing.
    scenario.harness.controller.stop();
    wait_until(|| {
        scenario.harness.pool.is_stopped() && scenario.harness.pool.outbox_closed_for_test()
    })
    .await;
    assert!(
        !scenario.harness.generation.is_finished(),
        "shutdown must wait for the committed WaitPublish batch to finish publishing"
    );

    scenario.release();
    scenario.finish_graceful_shutdown(1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_fast_path_unpolled_wait_publish_releases_permit_and_drains_cleanly() {
    use futures_util::FutureExt;

    let mut scenario = BlockedPublication::start().await;
    let tx = scenario.tx.clone();
    let controller = scenario.harness.controller.clone();
    // Poll the fast-path future ONCE so it submits and awaits `reply_rx`, then
    // keep the pinned future alive without polling it again.
    let mut unpolled = std::pin::pin!(controller.submit_local_tx_async(tx));
    assert!(
        unpolled.as_mut().now_or_never().is_none(),
        "local submit must suspend while publication callback is blocked"
    );

    // Wait directly for the service-owned `wait_publish` task before releasing
    // the callback so the test provably exercises `WaitPublish`, never `Done`.
    scenario.wait_service_owns_reply().await;

    // Release publication; the service-owned `wait_publish` task must release
    // `RequestPermit` on completion even though `unpolled` is never polled again.
    scenario.release();
    wait_until(|| scenario.harness.controller.direct.gate.inflight() == 0).await;

    // Graceful shutdown must drain promptly without faulting or skipping persistence.
    scenario.harness.controller.stop();
    scenario.finish_graceful_shutdown(1).await;

    // Keep `unpolled` alive across the entire shutdown and read its buffered result.
    assert!(unpolled.await.unwrap().is_ok());
}
