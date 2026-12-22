//! The real builder owns pre-start requests until it starts or is dropped.

use crate::{
    network::DummyTxPoolNetwork,
    persisted::{PersistenceSnapshot, write_snapshot},
    service::{
        BoundedTransaction, TxPoolController, TxPoolServiceBuilder, TxVerificationResultReceiver,
    },
    test_support::genesis_snapshot,
};
use ckb_app_config::TxPoolConfig;
use ckb_async_runtime::Handle;
use ckb_error::AnyError;
use ckb_fee_estimator::FeeEstimator;
use ckb_snapshot::Snapshot;
use ckb_types::{
    core::{BlockBuilder, BlockView, TransactionBuilder},
    prelude::Unpack,
};
use ckb_verification::cache::init_cache;
use std::{collections::VecDeque, future::Future, path::Path, sync::Arc, time::Duration};
use tokio::{sync::RwLock, task::JoinHandle};

pub(super) fn service(
    directory: &Path,
) -> (
    TxPoolServiceBuilder,
    TxPoolController,
    TxVerificationResultReceiver,
) {
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    TxPoolServiceBuilder::new(
        TxPoolConfig {
            max_tx_verify_workers: 0,
            persisted_data: directory.join("pool"),
            recent_reject: Default::default(),
            ..TxPoolConfig::default()
        },
        genesis_snapshot(),
        None,
        Arc::new(RwLock::new(init_cache())),
        &handle,
        FeeEstimator::new_dummy(),
    )
    .unwrap()
}

fn next_snapshot() -> Arc<Snapshot> {
    let previous = genesis_snapshot();
    let tip = BlockBuilder::default()
        .number(1)
        .epoch(previous.epoch_ext().number_with_fraction(1))
        .parent_hash(previous.tip_hash())
        .build()
        .header();
    crate::authority::tests::common::snapshot_with(&previous, tip, Default::default())
}

async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), future)
        .await
        .expect("lifecycle event completes")
}

pub(super) async fn started(controller: &TxPoolController) {
    within(async {
        while !controller.service_started() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    // Exercise both lanes before abandoning their owner.
    let client = controller.clone();
    within(tokio::task::spawn_blocking(move || {
        client.get_tx_pool_info().unwrap();
        assert!(
            client
                .submit_local_tx(TransactionBuilder::default().build())
                .unwrap()
                .is_err()
        );
    }))
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn aborting_the_builder_cancels_workers_and_releases_publication_endpoints() {
    let directory = tempfile::tempdir().unwrap();
    let (mut builder, controller, _relay) = service(directory.path());
    let pool = builder.pool_for_test();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    builder.register_pending(Box::new(move |_| {
        let _ = &release;
    }));
    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    started(&controller).await;

    generation.abort();
    assert!(within(generation).await.unwrap_err().is_cancelled());
    assert!(!controller.service_started());
    assert!(pool.is_stopped());
    assert!(pool.is_faulted());
    assert!(within(released).await.is_err(), "the endpoint was released");
    within(async {
        while !controller.gate.is_closed() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(!pool.config.persisted_data.with_extension("v2").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_joins_a_request_waiting_for_verification_resume() {
    let directory = tempfile::tempdir().unwrap();
    let (builder, controller, _relay) = service(directory.path());
    let pool = builder.pool_for_test();
    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    started(&controller).await;
    controller.suspend_chunk_process().unwrap();

    let submitter = controller.clone();
    let mut submission = tokio::spawn(async move {
        submitter
            .submit_local_tx_async(TransactionBuilder::default().build())
            .await
    });
    within(async {
        while controller.gate.ordinary_available() == crate::service::ORDINARY_REQUEST_CAPACITY {
            tokio::task::yield_now().await;
        }
    })
    .await;
    // Reserved reads stay responsive while the local submission awaits resume.
    let reader = controller.clone();
    within(tokio::task::spawn_blocking(move || {
        reader.get_tx_pool_info().unwrap()
    }))
    .await
    .unwrap();
    assert!(futures_util::poll!(&mut submission).is_pending());

    controller.stop();
    within(generation).await.unwrap();
    assert!(within(submission).await.unwrap().is_err());
    assert!(!pool.is_faulted());
    assert!(!controller.service_started());
    assert!(controller.gate.is_closed());
}

#[test]
fn runtime_drop_releases_idle_request_workers() {
    idle_runtime_shutdown(None);
}

#[test]
fn idle_request_workers_do_not_exhaust_runtime_blocking_capacity() {
    idle_runtime_shutdown(Some(1));
}

fn idle_runtime_shutdown(blocking_threads: Option<usize>) {
    let (finished, completion) = std::sync::mpsc::channel();
    let owner = std::thread::spawn(move || {
        let directory = tempfile::tempdir().unwrap();
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        builder.worker_threads(1).enable_all();
        if let Some(threads) = blocking_threads {
            builder.max_blocking_threads(threads);
        }
        let runtime = builder.build().unwrap();
        let (controller, retained) = runtime.block_on(async {
            let (builder, controller, _relay) = service(directory.path());
            let retained = Arc::downgrade(&builder.pool_for_test());
            drop(builder.start_with_handle(DummyTxPoolNetwork));
            started(&controller).await;
            (controller, retained)
        });
        drop(runtime);
        assert!(retained.upgrade().is_none());
        assert!(!controller.service_started());
        assert!(controller.gate.is_closed());
        finished.send(()).unwrap();
    });
    completion
        .recv_timeout(Duration::from_secs(10))
        .expect("runtime drop joins idle request workers");
    owner.join().unwrap();
}

async fn queue_reorg(
    controller: &TxPoolController,
    attached_blocks: VecDeque<BlockView>,
    snapshot: Arc<Snapshot>,
) -> JoinHandle<Result<(), AnyError>> {
    assert!(!controller.service_started());
    assert!(controller.accepts_chain_updates());
    let client = controller.clone();
    let request = tokio::task::spawn_blocking(move || {
        client.update_tx_pool_for_reorg(Default::default(), attached_blocks, snapshot)
    });
    // Observe the public sender owning the sole lane slot before changing
    // its receiver's lifecycle. Elapsed time does not establish admission.
    within(async {
        while controller.chain_control_sender.capacity() != 0 {
            assert!(!request.is_finished(), "pre-start reorg must wait");
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(!request.is_finished());
    request
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn builder_start_completes_a_prestart_chain_transition() {
    let directory = tempfile::tempdir().unwrap();
    let (builder, controller, _relay) = service(directory.path());
    let pool = builder.pool_for_test();
    let snapshot = next_snapshot();
    let expected_tip = snapshot.tip_hash();
    assert_ne!(pool.pool_info().await.unwrap().tip_hash, expected_tip);
    let request = queue_reorg(&controller, Default::default(), snapshot).await;

    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    within(request).await.unwrap().unwrap();
    assert_eq!(pool.pool_info().await.unwrap().tip_hash, expected_tip);

    controller.stop();
    within(generation).await.unwrap();
    assert!(!pool.is_faulted());
    assert!(!controller.service_started());
    assert!(!controller.accepts_chain_updates());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_an_unstarted_builder_releases_its_chain_request() {
    let directory = tempfile::tempdir().unwrap();
    let (builder, controller, _relay) = service(directory.path());
    let snapshot = next_snapshot();
    let retained = Arc::downgrade(&snapshot);
    let request = queue_reorg(&controller, Default::default(), snapshot).await;
    assert!(retained.upgrade().is_some());

    drop(builder);
    assert!(within(request).await.unwrap().is_err());
    assert!(!controller.accepts_chain_updates());
    assert!(
        retained.upgrade().is_none(),
        "abandoned payload is released"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_before_start_closes_the_chain_lane_and_prevents_resume() {
    let directory = tempfile::tempdir().unwrap();
    let (builder, controller, _relay) = service(directory.path());
    let pool = builder.pool_for_test();
    let request = queue_reorg(&controller, Default::default(), next_snapshot()).await;

    controller.stop();
    assert!(
        controller.accepts_chain_updates(),
        "the unstarted builder still owns its receiver after cancellation"
    );
    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    within(generation).await.unwrap();
    // The chain consumer can finish the admitted command before shutdown or
    // close it without a response. Either outcome must release its caller.
    let _outcome = within(request).await.unwrap();
    assert!(pool.is_stopped());
    assert!(!pool.is_faulted());
    assert!(!controller.service_started());
    assert!(!controller.accepts_chain_updates());
    assert!(controller.continue_chunk_process().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chain_failure_during_builder_replay_releases_request_and_preserves_persistence() {
    let directory = tempfile::tempdir().unwrap();
    let (builder, controller, _relay) = service(directory.path());
    let pool = builder.pool_for_test();
    let transaction = TransactionBuilder::default().build();
    assert!(BoundedTransaction::try_new(transaction.clone()).is_ok());
    write_snapshot(
        &pool.config.persisted_data,
        PersistenceSnapshot::new(vec![transaction], Vec::new()),
    )
    .unwrap();
    let persisted = pool.config.persisted_data.with_extension("v2");
    let before = std::fs::read(&persisted).unwrap();
    // A nonempty bounded replay must acquire computation capacity before even
    // checking validity. Suspension prevents successful startup, including a
    // transient ready state that a final service_started() check would miss.
    controller.suspend_chunk_process().unwrap();

    // Deliberately violate the caller contract to exercise the real structural
    // error gate and its cleanup; a valid chain update does not have this shape.
    let snapshot = next_snapshot();
    let attached = BlockBuilder::default().build();
    assert_ne!(attached.hash(), snapshot.tip_hash());
    assert_ne!(
        pool.pool_info().await.unwrap().tip_hash,
        snapshot.tip_hash()
    );
    let retained = Arc::downgrade(&snapshot);
    let request = queue_reorg(&controller, VecDeque::from([attached]), snapshot).await;
    assert!(retained.upgrade().is_some());

    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    assert!(within(request).await.unwrap().is_err());
    within(generation).await.unwrap();

    assert!(pool.is_faulted());
    assert!(pool.is_stopped());
    assert!(!controller.service_started());
    assert!(!controller.accepts_chain_updates());
    assert!(controller.gate.is_closed());
    assert!(retained.upgrade().is_none(), "rejected payload is released");
    assert!(controller.continue_chunk_process().is_err());
    assert!(!pool.persistence_eligible());
    assert_eq!(std::fs::read(persisted).unwrap(), before);

    let retry = tokio::task::spawn_blocking(move || {
        controller.update_tx_pool_for_reorg(Default::default(), Default::default(), next_snapshot())
    });
    assert!(within(retry).await.unwrap().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_batch_admitted_work_runs_when_response_unpolled_dropped_or_stopped_mid_batch() {
    use crate::authority::service::Error;
    use crate::service::ORDINARY_REQUEST_CAPACITY;
    use std::collections::BTreeSet;

    let make_batch = |base: u32, count: u32| -> Vec<(ckb_types::core::TransactionView, u64)> {
        (0..count)
            .map(|offset| {
                (
                    TransactionBuilder::default()
                        .input(ckb_types::packed::CellInput::new(
                            ckb_types::packed::OutPoint::new(
                                ckb_types::packed::Byte32::zero(),
                                base + offset,
                            ),
                            0,
                        ))
                        .output(ckb_types::packed::CellOutput::default())
                        .output_data(ckb_types::packed::Bytes::default())
                        .build(),
                    0,
                )
            })
            .collect()
    };

    // 1. Holding the response future unpolled must not block execution, pin
    //    permits, or stall graceful shutdown & persistence.
    {
        let directory = tempfile::tempdir().unwrap();
        let (builder, controller, _relay) = service(directory.path());
        let pool = builder.pool_for_test();
        let generation = builder.start_with_handle(DummyTxPoolNetwork);
        started(&controller).await;

        let batch = make_batch(10_000, 40);
        let expected: BTreeSet<_> = batch.iter().map(|(tx, _)| tx.hash()).collect();
        let unpolled_response = controller
            .submit_remote_txs(batch, 1.into())
            .expect("batch is admitted");

        within(async {
            while controller.gate.ordinary_available() != ORDINARY_REQUEST_CAPACITY {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert_eq!(pool.owner_hashes(), expected);

        // Shut down while the caller STILL holds the response future unpolled.
        controller.stop();
        within(generation).await.unwrap();
        assert!(!pool.is_faulted());
        assert!(pool.persistence_eligible());
        assert!(pool.config.persisted_data.with_extension("v2").exists());
        drop(unpolled_response);
    }

    // 2. Shutdown mid-batch drains promptly and reports the exact prefix of
    //    transactions processed before the service stopped.
    {
        let directory = tempfile::tempdir().unwrap();
        let (builder, controller, _relay) = service(directory.path());
        let pool = builder.pool_for_test();
        let generation = builder.start_with_handle(DummyTxPoolNetwork);
        started(&controller).await;

        let batch = make_batch(30_000, 64);
        let first_chunk: BTreeSet<_> = batch[..32].iter().map(|(tx, _)| tx.hash()).collect();
        let second_chunk: BTreeSet<_> = batch[32..].iter().map(|(tx, _)| tx.hash()).collect();

        let (entered, first_commit) = tokio::sync::oneshot::channel();
        let (resume, release) = std::sync::mpsc::channel();
        let pause = ckb_util::parking_lot::Mutex::new(Some((entered, release)));
        pool.set_before_commit_hook(Some(Arc::new(move || {
            let Some((entered, release)) = pause.lock().take() else {
                return;
            };
            entered.send(()).unwrap();
            release
                .recv_timeout(Duration::from_secs(10))
                .expect("release the first chunk");
        })));

        let response = controller
            .submit_remote_txs(batch, 3.into())
            .expect("batch is admitted");

        within(first_commit).await.unwrap();
        controller.stop();
        // stop() only requests cancellation. Hold the first chunk past its
        // open check until the next chunk is guaranteed to see Closed.
        within(async {
            while !pool.is_stopped() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(pool.owner_hashes().is_empty());
        resume.send(()).unwrap();

        let outcome = within(response).await.unwrap();
        within(generation).await.unwrap();
        pool.set_before_commit_hook(None);

        let (offered, completed, error) = outcome.into_parts();
        assert_eq!(offered, 64);
        assert_eq!(completed, 32);
        assert!(matches!(
            error.as_ref().and_then(|err| err.downcast_ref::<Error>()),
            Some(Error::Closed)
        ));
        let stored = pool.owner_hashes();
        assert_eq!(stored, first_chunk);
        assert!(stored.is_disjoint(&second_chunk));
        assert!(!pool.is_faulted());
        assert!(pool.persistence_eligible());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn startup_replay_callback_reads_succeed_while_external_read_slots_are_saturated() {
    use crate::authority::tests::common::{chain_store, funded_parent, funded_tx};
    use crate::service::READ_REQUEST_CAPACITY;
    use ckb_store::attach_block_cell;
    use ckb_test_chain_utils::always_success_consensus;
    use ckb_types::packed::OutPoint;

    let directory = tempfile::tempdir().unwrap();
    let consensus = Arc::new(always_success_consensus());
    let (mock_store, base_snapshot) = chain_store(Arc::clone(&consensus));
    let funding = funded_parent(50_000, 20_000_000_000);
    let funding_block = BlockBuilder::default()
        .number(1)
        .epoch(base_snapshot.epoch_ext().number_with_fraction(1))
        .parent_hash(base_snapshot.tip_hash())
        .transaction(funding.clone())
        .build();
    {
        let db_txn = mock_store.store().begin_transaction();
        db_txn.insert_block(&funding_block).unwrap();
        db_txn.attach_block(&funding_block).unwrap();
        attach_block_cell(&db_txn, &funding_block).unwrap();
        db_txn.commit().unwrap();
    }
    let snapshot = Arc::new(Snapshot::new(
        funding_block.header(),
        base_snapshot.total_difficulty().clone(),
        base_snapshot.epoch_ext().clone(),
        mock_store.store().get_snapshot(),
        Default::default(),
        consensus,
    ));
    let replay_tx = funded_tx(OutPoint::new(funding.hash(), 0), 19_999_999_000);
    let persisted_path = directory.path().join("pool");
    write_snapshot(
        &persisted_path,
        PersistenceSnapshot::new(vec![replay_tx.clone()], Vec::new()),
    )
    .unwrap();

    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let (mut builder, controller, _relay) = TxPoolServiceBuilder::new(
        TxPoolConfig {
            max_tx_verify_workers: 1,
            persisted_data: persisted_path,
            recent_reject: Default::default(),
            ..TxPoolConfig::default()
        },
        snapshot,
        None,
        Arc::new(RwLock::new(init_cache())),
        &handle,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let pool = builder.pool_for_test();

    let (cb_tx, cb_rx) = tokio::sync::oneshot::channel();
    let cb_tx = Arc::new(ckb_util::parking_lot::Mutex::new(Some(cb_tx)));
    let cb_controller = controller.clone();
    builder.register_pending(Box::new(move |entry| {
        if entry.transaction.hash() == replay_tx.hash()
            && let Some(sender) = cb_tx.lock().take()
        {
            let prestart = !cb_controller.service_started();
            let info = cb_controller.get_tx_pool_info();
            let _ = sender.send((prestart, info));
        }
    }));

    // Saturate all external read slots with pre-start queries awaiting readiness.
    let mut external_readers = Vec::with_capacity(READ_REQUEST_CAPACITY);
    for _ in 0..READ_REQUEST_CAPACITY {
        let client = controller.clone();
        external_readers.push(tokio::task::spawn_blocking(move || {
            client.get_tx_pool_info()
        }));
    }
    within(async {
        while controller.gate.read_available() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;

    // An additional external pre-start read must fail fast (bounded waiting).
    let overflow_err = controller
        .get_tx_pool_info()
        .expect_err("external pre-start reads stay bounded by READ_REQUEST_CAPACITY");
    assert!(
        overflow_err.to_string().contains("no available capacity"),
        "{overflow_err}"
    );

    // Start the service: replay callback must succeed while all 16 external
    // read slots are occupied, and then gate.open() releases all 16 waiters.
    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    let (was_prestart, callback_info) = within(cb_rx).await.unwrap();
    assert!(
        was_prestart,
        "replay callback must execute before external readiness opens"
    );
    let callback_info = callback_info.expect("replay callback read must succeed");
    assert_eq!(callback_info.pending_size, 1);

    for reader in external_readers {
        let info = within(reader).await.unwrap().unwrap();
        assert_eq!(info.pending_size, 1);
    }

    controller.stop();
    within(generation).await.unwrap();
    assert!(!pool.is_faulted());
    assert!(pool.persistence_eligible());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hot_block_template_respects_ordinary_capacity_drain_deadline_and_callback_isolation() {
    use crate::authority::tests::common::{template_config, template_snapshot_with_child};
    use crate::service::{ORDINARY_REQUEST_CAPACITY, READ_REQUEST_CAPACITY};

    let directory = tempfile::tempdir().unwrap();
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let (builder, controller, _relay) = TxPoolServiceBuilder::new(
        TxPoolConfig {
            max_tx_verify_workers: 1,
            persisted_data: directory.path().join("pool"),
            recent_reject: Default::default(),
            ..TxPoolConfig::default()
        },
        template_snapshot_with_child(None),
        Some(template_config(100)),
        Arc::new(RwLock::new(init_cache())),
        &handle,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let pool = builder.pool_for_test();
    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    started(&controller).await;

    // Warm the block template cache so subsequent requests take the hot path.
    let warm_client = controller.clone();
    within(tokio::task::spawn_blocking(move || {
        warm_client
            .get_block_template(None, None, None)
            .unwrap()
            .unwrap()
    }))
    .await
    .unwrap();

    // 1. Saturate ordinary admission slots: hot template hit must be rejected.
    let mut ordinary_permits = Vec::with_capacity(ORDINARY_REQUEST_CAPACITY);
    while let Some(permit) = controller.gate.try_reserve_ordinary() {
        ordinary_permits.push(permit);
    }
    assert_eq!(controller.gate.ordinary_available(), 0);
    let full_err = controller
        .get_block_template(None, None, None)
        .expect_err("hot template hit must obey ordinary capacity limits");
    assert!(
        full_err.to_string().contains("no available capacity"),
        "{full_err}"
    );

    // 2. Even with both ordinary and external read lanes saturated, a nested
    //    callback retains its template read capability.
    let mut read_permits = Vec::with_capacity(READ_REQUEST_CAPACITY);
    while let Some(permit) = controller.gate.try_reserve_read() {
        read_permits.push(permit);
    }
    let cb_client = controller.clone();
    let cb_template = within(tokio::task::spawn_blocking(move || {
        crate::callback::with_callback_context(|| cb_client.get_block_template(None, None, None))
    }))
    .await
    .unwrap()
    .expect("callback template read bypasses saturated ordinary/external lanes")
    .expect("cached template is valid");
    assert!(u64::from(cb_template.number) >= 1);
    drop(read_permits);
    drop(ordinary_permits);

    // 3. Hot template hit must be tracked by the shutdown drain counter.
    let write_lock = pool.lock_state_write_for_test();
    let hot_client = controller.clone();
    let hot_call =
        tokio::task::spawn_blocking(move || hot_client.get_block_template(None, None, None));
    within(async {
        while controller.gate.inflight() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert_eq!(controller.gate.inflight(), 1);
    assert_eq!(
        controller.gate.ordinary_available(),
        ORDINARY_REQUEST_CAPACITY - 1
    );
    drop(write_lock);
    within(hot_call).await.unwrap().unwrap().unwrap();
    assert_eq!(controller.gate.inflight(), 0);

    // 4. An already-expired deadline on the hot path returns timeout error, and
    //    a deadline expiring while waiting to validate the cache also times out
    //    promptly via the controller before the write lock is released.
    let expired = pool.current_block_template(tokio::time::Instant::now());
    assert!(
        matches!(expired, Err(crate::authority::service::Error::Full(_))),
        "expired deadline must reject even a hot cached template"
    );
    let write_lock = pool.lock_state_write_for_test();
    let timed_client = controller.clone();
    let started_at = std::time::Instant::now();
    let timeout_during_validation = within(tokio::task::spawn_blocking(move || {
        timed_client.get_block_template_at(
            tokio::time::Instant::now() + std::time::Duration::from_millis(40),
        )
    }))
    .await
    .unwrap();
    let elapsed = started_at.elapsed();
    drop(write_lock);
    assert!(
        elapsed < std::time::Duration::from_millis(500),
        "controller must time out at deadline before write lock release, elapsed={elapsed:?}"
    );
    assert!(
        matches!(timeout_during_validation, Ok(Err(_))),
        "deadline expiring during cache validation must return timeout error: {timeout_during_validation:?}"
    );

    // 5. After stop/drain, hot template returns channel closed.
    controller.stop();
    within(generation).await.unwrap();
    let closed_err = controller
        .get_block_template(None, None, None)
        .expect_err("closed gate rejects hot template reads");
    assert!(
        closed_err.to_string().contains("channel closed"),
        "{closed_err}"
    );
    assert!(!pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hot_template_response_construction_enforces_deadline_and_reclaims_permit() {
    use crate::authority::tests::common::{
        chain_store, funded_test_genesis, funded_tx, template_config,
    };
    use crate::service::{ORDINARY_REQUEST_CAPACITY, READ_REQUEST_CAPACITY};
    use ckb_proposal_table::ProposalView;
    use ckb_types::{U256, core::FeeRate, packed::OutPoint};
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, Ordering};

    const TEMPLATE_TX_COUNT: usize = 16;
    const OUTPUT_CAPACITY: u64 = 20_000_000_000;
    const SPEND_CAPACITY: u64 = 19_000_000_000;

    // Build a real consensus + genesis with independent always-success funding
    // cells and mark all child transactions proposed so the hot template packs them all.
    let (consensus, funding_hash) = funded_test_genesis(TEMPLATE_TX_COUNT, OUTPUT_CAPACITY);
    let (mock_store, base_snapshot) = chain_store(Arc::clone(&consensus));

    let txs: Vec<_> = (0..TEMPLATE_TX_COUNT as u32)
        .map(|idx| funded_tx(OutPoint::new(funding_hash.clone(), idx), SPEND_CAPACITY))
        .collect();
    let proposed_ids: HashSet<_> = txs.iter().map(|tx| tx.proposal_short_id()).collect();
    let proposals = ProposalView::new(HashSet::new(), proposed_ids);
    let snapshot = Arc::new(Snapshot::new(
        base_snapshot.tip_header().clone(),
        U256::zero(),
        base_snapshot.epoch_ext().clone(),
        mock_store.store().get_snapshot(),
        proposals,
        consensus,
    ));

    let directory = tempfile::tempdir().unwrap();
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let (builder, controller, _relay) = TxPoolServiceBuilder::new(
        TxPoolConfig {
            max_tx_verify_workers: 2,
            min_fee_rate: FeeRate::zero(),
            max_tx_pool_size: 16_000_000,
            persisted_data: directory.path().join("pool"),
            recent_reject: Default::default(),
            ..TxPoolConfig::default()
        },
        snapshot,
        Some(template_config(50)),
        Arc::new(RwLock::new(init_cache())),
        &handle,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let pool = builder.pool_for_test();
    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    started(&controller).await;

    // Submit all 1,500 transactions via the public controller API.
    for tx in &txs {
        within(controller.submit_local_tx_async(tx.clone()))
            .await
            .unwrap()
            .unwrap();
    }

    // Warm the block template cache until it contains all 1,500 transactions.
    let warmed = within(async {
        loop {
            let client = controller.clone();
            let tpl = tokio::task::spawn_blocking(move || {
                client
                    .get_block_template(None, None, None)
                    .unwrap()
                    .unwrap()
            })
            .await
            .unwrap();
            if tpl.transactions.len() == TEMPLATE_TX_COUNT {
                break tpl;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert_eq!(warmed.transactions.len(), TEMPLATE_TX_COUNT);
    let expected_hashes: HashSet<_> = txs.iter().map(|tx| tx.hash().unpack()).collect();

    // Pause response construction on the first call AFTER the 1,500-tx hot
    // template passes cache validation, using explicit sync channels rather
    // than microsecond timing assumptions.
    let armed = Arc::new(AtomicBool::new(true));
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(ckb_util::parking_lot::Mutex::new(release_rx));
    let (resumed_tx, resumed_rx) = std::sync::mpsc::channel::<()>();
    pool.set_template_response_hook(Some(Arc::new({
        let armed = Arc::clone(&armed);
        let release_rx = Arc::clone(&release_rx);
        move || {
            if armed.swap(false, Ordering::SeqCst) {
                let _ = entered_tx.send(());
                let _ = release_rx.lock().recv();
                let _ = resumed_tx.send(());
            }
        }
    })));

    // 1. Start public get_block_template_at with a short deadline and wait for
    //    confirmation that cache validation passed and response construction is
    //    now paused at our sync signal.
    let timed_client = controller.clone();
    let timed_call = tokio::task::spawn_blocking(move || {
        timed_client.get_block_template_at(tokio::time::Instant::now() + Duration::from_millis(80))
    });
    within(tokio::task::spawn_blocking(move || {
        entered_rx
            .recv()
            .expect("hot 1,500-tx template must pass validation and enter response construction");
    }))
    .await
    .unwrap();
    assert_eq!(controller.gate.inflight(), 1);
    assert_eq!(
        controller.gate.ordinary_available(),
        ORDINARY_REQUEST_CAPACITY - 1
    );

    // 2. BEFORE releasing response construction, the caller must independently
    //    time out with the original timeout error.
    let timed_result = within(timed_call).await.unwrap();
    let timeout_err = timed_result
        .expect("public controller must deliver inner timeout result")
        .expect_err("paused response construction must time out at caller deadline");
    assert!(
        timeout_err.to_string().contains("template refresh timeout"),
        "expected original template refresh timeout error, got: {timeout_err}"
    );

    // 3. While the late construction task is still paused after caller timeout,
    //    the executor must keep holding its admission/drain permit, AND the
    //    CallbackRead lane must remain isolated even if ordinary/read lanes fill.
    assert_eq!(
        controller.gate.inflight(),
        1,
        "executor must retain drain permit until late construction finishes"
    );
    assert_eq!(
        controller.gate.ordinary_available(),
        ORDINARY_REQUEST_CAPACITY - 1,
        "executor must retain ordinary admission permit until late construction finishes"
    );
    let mut ordinary_permits = Vec::with_capacity(ORDINARY_REQUEST_CAPACITY - 1);
    while let Some(permit) = controller.gate.try_reserve_ordinary() {
        ordinary_permits.push(permit);
    }
    assert_eq!(ordinary_permits.len(), ORDINARY_REQUEST_CAPACITY - 1);
    let mut read_permits = Vec::with_capacity(READ_REQUEST_CAPACITY);
    while let Some(permit) = controller.gate.try_reserve_read() {
        read_permits.push(permit);
    }
    let cb_client = controller.clone();
    let cb_tpl = within(tokio::task::spawn_blocking(move || {
        crate::callback::with_callback_context(|| cb_client.get_block_template(None, None, None))
    }))
    .await
    .unwrap()
    .expect("callback template read stays isolated while late ordinary build runs")
    .expect("1,500-tx hot template remains valid");
    assert_eq!(cb_tpl.transactions.len(), TEMPLATE_TX_COUNT);
    drop(read_permits);
    drop(ordinary_permits);

    // 4. Release the paused response construction, confirm it resumes, discards
    //    the late template cleanly, and reclaims the admission/drain permit.
    release_tx.send(()).unwrap();
    within(tokio::task::spawn_blocking(move || {
        resumed_rx
            .recv()
            .expect("released response construction must run to completion");
    }))
    .await
    .unwrap();
    within(async {
        while controller.gate.inflight() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert_eq!(controller.gate.inflight(), 0);
    assert_eq!(
        controller.gate.ordinary_available(),
        ORDINARY_REQUEST_CAPACITY
    );
    assert!(!pool.is_faulted());

    // 5. With sufficient budget, the exact same 1,500-tx hot template returns
    //    complete contents normally via the public API.
    pool.set_template_response_hook(None);
    let ok_client = controller.clone();
    let full_tpl = within(tokio::task::spawn_blocking(move || {
        ok_client.get_block_template(None, None, None)
    }))
    .await
    .unwrap()
    .expect("sufficient budget succeeds")
    .expect("1,500-tx template returns cleanly");
    assert_eq!(full_tpl.transactions.len(), TEMPLATE_TX_COUNT);
    let actual_hashes: HashSet<_> = full_tpl
        .transactions
        .iter()
        .map(|tx| tx.hash.clone())
        .collect();
    assert_eq!(actual_hashes, expected_hashes);

    controller.stop();
    within(generation).await.unwrap();
    assert!(!pool.is_faulted());
    assert!(pool.persistence_eligible());
}

fn funded_test_genesis(
    output_count: usize,
    output_capacity: u64,
) -> (
    Arc<ckb_chain_spec::consensus::Consensus>,
    ckb_types::packed::Byte32,
) {
    crate::authority::tests::common::funded_test_genesis(output_count, output_capacity)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn adversarial_mixed_local_and_hostile_remote_flood_preserves_local_fairness_and_invariants()
{
    use crate::authority::tests::common::{chain_store, funded_tx, template_config};
    use ckb_network::PeerIndex;
    use ckb_types::{
        bytes::Bytes,
        core::{Capacity, FeeRate},
        packed::{Byte32, CellInput, CellOutput, OutPoint, Script},
        prelude::*,
    };

    const OUTPUT_CAP: u64 = 20_000_000_000;
    const LOCAL_COUNT: usize = 48;
    const REMOTE_COUNT: usize = 64;

    let (consensus, funding_hash) = funded_test_genesis(LOCAL_COUNT + REMOTE_COUNT, OUTPUT_CAP);
    let (_mock_store, snapshot) = chain_store(consensus);
    let directory = tempfile::tempdir().unwrap();
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let (builder, controller, _relay) = TxPoolServiceBuilder::new(
        TxPoolConfig {
            max_tx_verify_workers: 2,
            min_fee_rate: FeeRate::from_u64(1_000),
            min_rbf_rate: FeeRate::from_u64(1_500),
            max_tx_pool_size: 40_000,
            persisted_data: directory.path().join("pool"),
            recent_reject: directory.path().join("recent_reject"),
            ..TxPoolConfig::default()
        },
        snapshot,
        Some(template_config(50)),
        Arc::new(RwLock::new(init_cache())),
        &handle,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let pool = builder.pool_for_test();
    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    started(&controller).await;

    // Build honest high-fee local transactions (outputs 0..LOCAL_COUNT).
    let local_txs: Vec<_> = (0..LOCAL_COUNT as u32)
        .map(|i| {
            funded_tx(
                OutPoint::new(funding_hash.clone(), i),
                OUTPUT_CAP - 5_000_000,
            )
        })
        .collect();

    // Build hostile remote traffic: missing-parent orphans, low-fee valid
    // transactions, RBF conflicts, and malformed zero-input transactions across
    // multiple hostile peer indices.
    let mut remote_batches = Vec::new();
    for peer_offset in 0..8usize {
        let peer = PeerIndex::from(100 + peer_offset);
        let mut batch = Vec::new();
        for k in 0..8usize {
            let idx = (LOCAL_COUNT + peer_offset * 8 + k) as u32;
            // Low-fee valid tx + competing RBF tx on same input
            batch.push((
                funded_tx(
                    OutPoint::new(funding_hash.clone(), idx),
                    OUTPUT_CAP - 10_000,
                ),
                Some(1_000_000),
                peer,
            ));
            batch.push((
                funded_tx(
                    OutPoint::new(funding_hash.clone(), idx),
                    OUTPUT_CAP - 50_000,
                ),
                Some(1_000_000),
                peer,
            ));
            // Missing-parent orphan (exercises Waiting + waiters + dirty_wakes)
            let orphan_parent = Byte32::new([(peer_offset as u8).wrapping_add(1); 32]);
            batch.push((
                funded_tx(OutPoint::new(orphan_parent, k as u32), OUTPUT_CAP - 10_000),
                Some(1_000_000),
                peer,
            ));
            // Malformed tx with invalid empty-code-hash script
            let bad_tx = TransactionBuilder::default()
                .input(CellInput::new(OutPoint::new(funding_hash.clone(), idx), 0))
                .output(
                    CellOutput::new_builder()
                        .capacity(Capacity::shannons(OUTPUT_CAP + 1))
                        .lock(Script::default())
                        .build(),
                )
                .output_data(Bytes::new().pack())
                .build();
            batch.push((bad_tx, Some(1_000_000), peer));
        }
        remote_batches.push(batch);
    }

    // Flood hostile remote batches concurrently while submitting honest high-fee
    // local transactions.
    let remote_controller = controller.clone();
    let flood = tokio::spawn(async move {
        for batch in remote_batches {
            for (tx, cycles, peer) in batch {
                let _ = remote_controller
                    .submit_remote_tx(tx, cycles.unwrap_or(0), peer)
                    .await;
            }
            tokio::task::yield_now().await;
        }
    });

    for tx in &local_txs {
        within(controller.submit_local_tx_async(tx.clone()))
            .await
            .expect("honest local tx must not starve under remote flood")
            .expect("honest high-fee local tx must be accepted");
    }
    within(flood).await.unwrap();

    // Every honest high-fee local transaction must remain accepted in the pool
    // and all authority indexes/descendants/eviction_bounds must stay exact.
    let ids = controller.get_all_ids().unwrap();
    for tx in &local_txs {
        assert!(
            ids.pending.contains(&tx.hash()) || ids.proposed.contains(&tx.hash()),
            "honest high-fee local tx {} must survive hostile low-fee flood",
            tx.hash()
        );
    }
    pool.assert_state_invariants_for_test();
    assert!(!pool.is_faulted());

    controller.stop();
    within(generation).await.unwrap();
    assert_eq!(controller.gate.inflight(), 0);
    assert!(!pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn read_only_preview_completes_while_commit_is_in_flight() {
    use crate::authority::tests::common::{chain_store, funded_tx};
    use ckb_types::{core::FeeRate, packed::OutPoint};

    const OUTPUT_CAP: u64 = 20_000_000_000;
    let (consensus, funding_hash) = funded_test_genesis(2, OUTPUT_CAP);
    let (_mock_store, base_snapshot) = chain_store(consensus);
    let directory = tempfile::tempdir().unwrap();
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let (builder, controller, _relay) = TxPoolServiceBuilder::new(
        TxPoolConfig {
            max_tx_verify_workers: 2,
            min_fee_rate: FeeRate::zero(),
            max_tx_pool_size: 4_000_000,
            persisted_data: directory.path().join("pool"),
            recent_reject: directory.path().join("recent_reject"),
            ..TxPoolConfig::default()
        },
        base_snapshot,
        None,
        Arc::new(RwLock::new(init_cache())),
        &handle,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let pool = builder.pool_for_test();
    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    started(&controller).await;

    let write_tx = funded_tx(OutPoint::new(funding_hash.clone(), 0), OUTPUT_CAP - 100_000);
    let preview_tx = funded_tx(OutPoint::new(funding_hash, 1), OUTPUT_CAP - 100_000);

    // Pause a real write submission deterministically right before it acquires
    // the write lock, prove a read-only preview completes while the write is
    // in flight, and guarantee bounded cleanup even if any assertion panics.
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    struct ReleaseGuard<'a> {
        pool: &'a crate::authority::service::Pool,
        release: Option<std::sync::mpsc::Sender<()>>,
    }
    impl ReleaseGuard<'_> {
        fn release_now(&mut self) {
            self.pool.set_before_commit_hook(None);
            if let Some(tx) = self.release.take() {
                let _ = tx.send(());
            }
        }
    }
    impl Drop for ReleaseGuard<'_> {
        fn drop(&mut self) {
            self.release_now();
        }
    }
    let mut guard = ReleaseGuard {
        pool: &pool,
        release: Some(release_tx),
    };
    let pause = ckb_util::parking_lot::Mutex::new(Some((entered_tx, release_rx)));
    pool.set_before_commit_hook(Some(Arc::new(move || {
        let Some((entered, release)) = pause.lock().take() else {
            return;
        };
        let _ = entered.send(());
        let _ = release.recv_timeout(Duration::from_secs(10));
    })));

    let write_task = tokio::spawn({
        let controller = controller.clone();
        let tx = write_tx.clone();
        async move { controller.submit_local_tx_async(tx).await }
    });

    within(entered_rx).await.unwrap();
    // Disarm the one-shot hook before preview so only the paused writer is held.
    pool.set_before_commit_hook(None);
    assert!(
        pool.owner_hashes().is_empty(),
        "writer must still be paused before acquiring the write lock"
    );

    let preview_result = within(tokio::task::spawn_blocking({
        let controller = controller.clone();
        let tx = preview_tx.clone();
        move || controller.test_accept_tx(tx)
    }))
    .await
    .unwrap()
    .unwrap();
    assert!(
        preview_result.is_ok(),
        "read-only preview must succeed while a write submission is paused before commit: {preview_result:?}"
    );
    assert!(
        pool.owner_hashes().is_empty(),
        "preview must not mutate membership and paused writer must not have committed yet"
    );

    guard.release_now();
    within(write_task).await.unwrap().unwrap().unwrap();

    assert_eq!(pool.owner_hashes().len(), 1);
    assert!(pool.owner_hashes().contains(&write_tx.hash()));
    assert!(!pool.owner_hashes().contains(&preview_tx.hash()));
    pool.assert_state_invariants_for_test();
    assert!(!pool.is_faulted());

    controller.stop();
    within(generation).await.unwrap();
    assert_eq!(controller.gate.inflight(), 0);
    assert!(!pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_multi_subsystem_soak_preserves_state_and_descendant_invariants() {
    use crate::authority::tests::common::{chain_store, funded_tx, template_config};
    use ckb_types::{U256, core::FeeRate, packed::OutPoint};

    const OUTPUT_CAP: u64 = 20_000_000_000;
    const CHAIN_COUNT: usize = 24;
    const CHAIN_DEPTH: usize = 3;

    let (consensus, funding_hash) = funded_test_genesis(CHAIN_COUNT + 8, OUTPUT_CAP);
    let (mock_store, base_snapshot) = chain_store(Arc::clone(&consensus));
    let directory = tempfile::tempdir().unwrap();
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let (builder, controller, _relay) = TxPoolServiceBuilder::new(
        TxPoolConfig {
            max_tx_verify_workers: 2,
            min_fee_rate: FeeRate::zero(),
            max_tx_pool_size: 4_000_000,
            persisted_data: directory.path().join("pool"),
            recent_reject: directory.path().join("recent_reject"),
            ..TxPoolConfig::default()
        },
        Arc::clone(&base_snapshot),
        Some(template_config(25)),
        Arc::new(RwLock::new(init_cache())),
        &handle,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let pool = builder.pool_for_test();
    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    started(&controller).await;

    // Build 24 multi-hop parent->child->grandchild chains + 8 preview-only txs.
    let mut chains = Vec::with_capacity(CHAIN_COUNT);
    for idx in 0..CHAIN_COUNT as u32 {
        let mut chain = Vec::with_capacity(CHAIN_DEPTH);
        let mut prev = OutPoint::new(funding_hash.clone(), idx);
        let mut cap = OUTPUT_CAP;
        for _ in 0..CHAIN_DEPTH {
            cap -= 100_000;
            let tx = funded_tx(prev, cap);
            prev = OutPoint::new(tx.hash(), 0);
            chain.push(tx);
        }
        chains.push(chain);
    }
    let preview_txs: Vec<_> = (CHAIN_COUNT as u32..(CHAIN_COUNT + 8) as u32)
        .map(|idx| {
            funded_tx(
                OutPoint::new(funding_hash.clone(), idx),
                OUTPUT_CAP - 100_000,
            )
        })
        .collect();

    // Prepare alternating fork blocks (fork A and fork B) at height 1 for live reorgs.
    let genesis = consensus.genesis_block();
    let epoch_ext = base_snapshot.epoch_ext().clone();
    let fork_block = |timestamp: u64| -> (BlockView, Arc<Snapshot>) {
        let block = BlockBuilder::default()
            .number(1)
            .parent_hash(genesis.hash())
            .timestamp(timestamp)
            .compact_target(genesis.compact_target())
            .epoch(epoch_ext.number_with_fraction(1))
            .dao(genesis.dao())
            .build();
        mock_store.insert_block(&block, &epoch_ext);
        let snap = Arc::new(Snapshot::new(
            block.header(),
            U256::from(1u64),
            epoch_ext.clone(),
            mock_store.store().get_snapshot(),
            Default::default(),
            Arc::clone(&consensus),
        ));
        (block, snap)
    };
    let (block_a, snap_a) = fork_block(10_000);
    let (block_b, snap_b) = fork_block(20_000);

    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Instant;

    struct LiveWriterGuard(Arc<AtomicUsize>);
    impl Drop for LiveWriterGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    let stop_readers = Arc::new(AtomicBool::new(false));
    let live_writers = Arc::new(AtomicUsize::new(CHAIN_COUNT + 1));
    let (burst_started_tx, burst_started_rx) = std::sync::mpsc::sync_channel::<()>(1);

    // Subsystem 1: concurrent read-only previews (`test_accept_tx`) under
    // mixed write/reorg pressure. Deterministic concurrent-progress proof
    // lives in `read_only_preview_completes_while_commit_is_in_flight`; this
    // soak exercises concurrent backpressure, reorgs, and bounded exit (both
    // `live_writers == 0` and a hard wall-clock deadline cap persistent Full).
    let preview_handle = tokio::task::spawn_blocking({
        let controller = controller.clone();
        let live_writers = Arc::clone(&live_writers);
        let preview_txs = preview_txs.clone();
        move || {
            burst_started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("concurrent writers/reorgs must start");
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut rounds = 0usize;
            while live_writers.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
                let mut saw_ok = false;
                for tx in &preview_txs {
                    if live_writers.load(Ordering::SeqCst) == 0 || Instant::now() >= deadline {
                        break;
                    }
                    match controller.test_accept_tx(tx.clone()).unwrap() {
                        Ok(_) => saw_ok = true,
                        Err(crate::error::Reject::Full(_)) => {}
                        Err(other) => panic!("unexpected preview rejection: {other:?}"),
                    }
                }
                rounds += 1;
                if saw_ok && rounds >= 8 {
                    break;
                }
                if !saw_ok {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    });

    // Subsystem 2: concurrent block templates & pool info queries.
    let reader_handle = tokio::task::spawn_blocking({
        let controller = controller.clone();
        let stop = Arc::clone(&stop_readers);
        move || {
            let mut reads = 0usize;
            while !stop.load(Ordering::SeqCst) || reads < 3 {
                let _ = controller.get_tx_pool_info().unwrap();
                let _ = controller.get_block_template(None, None, None).unwrap();
                reads += 1;
                if reads >= 10 {
                    break;
                }
            }
        }
    });

    // Subsystem 4: concurrent multi-hop chain submissions (spawned before
    // releasing `burst_started_tx` so writers are live when previews begin).
    let mut submit_tasks = Vec::new();
    for chain in chains {
        let controller = controller.clone();
        let writer_guard = LiveWriterGuard(Arc::clone(&live_writers));
        submit_tasks.push(tokio::spawn(async move {
            let _guard = writer_guard;
            for tx in chain {
                controller.submit_local_tx_async(tx).await.unwrap().unwrap();
            }
        }));
    }

    // Subsystem 3: rapid fork reorgs + persistence saves.
    let reorg_handle = tokio::task::spawn_blocking({
        let controller = controller.clone();
        let writer_guard = LiveWriterGuard(Arc::clone(&live_writers));
        move || {
            let _guard = writer_guard;
            let _ = burst_started_tx.try_send(());
            controller
                .update_tx_pool_for_reorg(
                    VecDeque::new(),
                    VecDeque::from([block_a.clone()]),
                    Arc::clone(&snap_a),
                )
                .unwrap();
            controller.save_pool().unwrap();
            controller
                .update_tx_pool_for_reorg(
                    VecDeque::from([block_a]),
                    VecDeque::from([block_b.clone()]),
                    Arc::clone(&snap_b),
                )
                .unwrap();
            controller.save_pool().unwrap();
            controller
                .update_tx_pool_for_reorg(
                    VecDeque::from([block_b]),
                    VecDeque::new(),
                    Arc::clone(&base_snapshot),
                )
                .unwrap();
        }
    });

    for task in submit_tasks {
        within(task).await.unwrap();
    }
    within(reorg_handle).await.unwrap();
    assert_eq!(live_writers.load(Ordering::SeqCst), 0);
    stop_readers.store(true, Ordering::SeqCst);
    within(preview_handle).await.unwrap();
    within(reader_handle).await.unwrap();

    // Post-burst drain: all 72 chained transactions must be present, every
    // preview tx succeeds once pressure drains, and every derived index
    // (descendants, eviction_bounds, phase counts, usage) matches recomputation.
    let mut post_burst_ok = 0usize;
    for tx in &preview_txs {
        let res = controller.test_accept_tx(tx.clone()).unwrap();
        assert!(
            res.is_ok(),
            "post-burst read-only preview must succeed: {res:?}"
        );
        post_burst_ok += 1;
    }
    assert_eq!(post_burst_ok, preview_txs.len());
    let info = controller.get_tx_pool_info().unwrap();
    assert_eq!(info.pending_size, CHAIN_COUNT * CHAIN_DEPTH);
    pool.assert_state_invariants_for_test();
    assert!(!pool.is_faulted());

    controller.stop();
    within(generation).await.unwrap();
    assert_eq!(controller.gate.inflight(), 0);
    assert!(!pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_v1_persisted_pool_and_legacy_toml_upgrade_replay_cleanly() {
    use crate::authority::tests::common::chain_store;
    use crate::authority::tests::common::funded_tx;
    use ckb_app_config::CKBAppConfig;
    use ckb_types::{
        packed::{OutPoint, TransactionVec},
        prelude::*,
    };

    const OUTPUT_CAP: u64 = 20_000_000_000;
    let (consensus, funding_hash) = funded_test_genesis(2, OUTPUT_CAP);
    let (_mock_store, snapshot) = chain_store(consensus);

    // 1. Verify a real legacy ckb.toml [tx_pool] section (including pre-rewrite
    //    defaults and deprecated keys) loads cleanly into TxPoolConfig.
    let base_toml = include_str!("../../../../resource/ckb.toml");
    let before_tx_pool = base_toml
        .split("[tx_pool]")
        .next()
        .expect("bundled ckb.toml contains [tx_pool]");
    let after_tx_pool = base_toml
        .split("[store]")
        .nth(1)
        .expect("bundled ckb.toml contains [store]");
    let legacy_toml = format!(
        "{before_tx_pool}[tx_pool]\n\
max_tx_pool_size = 180_000_000\n\
min_fee_rate = 1000\n\
min_rbf_rate = 1500\n\
max_tx_verify_cycles = 70_000_000\n\
max_ancestors_count = 125\n\
max_verify_cache_size = 100_000\n\
max_conflict_cache_size = 1_000\n\
max_committed_txs_hash_cache_size = 100_000\n\n\
[store]{after_tx_pool}"
    );
    let parsed = CKBAppConfig::load_from_slice(legacy_toml.as_bytes())
        .expect("legacy ckb.toml must load without error");
    assert_eq!(parsed.tx_pool.max_tx_pool_size, 180_000_000);
    assert_eq!(parsed.tx_pool.max_ancestors_count, 1_000);

    // 2. Write a legacy v1 persisted tx-pool file (<base>.v1) containing a
    //    parent->child chain stored in reverse order (child before parent).
    let directory = tempfile::tempdir().unwrap();
    let base_path = directory.path().join("persisted_data");
    let v1_path = base_path.with_extension("v1");
    let v2_path = base_path.with_extension("v2");

    let parent = funded_tx(OutPoint::new(funding_hash, 0), OUTPUT_CAP - 10_000_000);
    let child = funded_tx(OutPoint::new(parent.hash(), 0), OUTPUT_CAP - 20_000_000);
    let legacy_v1 = TransactionVec::new_builder()
        .push(child.data())
        .push(parent.data())
        .build();
    std::fs::write(&v1_path, legacy_v1.as_slice()).unwrap();

    let mut upgraded_config = parsed.tx_pool;
    upgraded_config.persisted_data = base_path.clone();
    upgraded_config.recent_reject = directory.path().join("recent_reject");
    upgraded_config.max_tx_verify_workers = 1;

    // 3. Boot Generation 1 from the legacy v1 file: startup must sort & replay
    //    both transactions cleanly and persist v2 on save_pool().
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let (builder1, controller1, _relay1) = TxPoolServiceBuilder::new(
        upgraded_config.clone(),
        Arc::clone(&snapshot),
        None,
        Arc::new(RwLock::new(init_cache())),
        &handle,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let pool1 = builder1.pool_for_test();
    let gen1 = builder1.start_with_handle(DummyTxPoolNetwork);
    started(&controller1).await;

    let ids1 = controller1.get_all_ids().unwrap();
    assert!(ids1.pending.contains(&parent.hash()));
    assert!(ids1.pending.contains(&child.hash()));
    pool1.assert_state_invariants_for_test();

    controller1.save_pool().unwrap();
    assert!(
        v2_path.exists(),
        "save_pool must write upgraded v2 snapshot"
    );
    controller1.stop();
    within(gen1).await.unwrap();
    assert!(!pool1.is_faulted());

    // 4. Remove the legacy v1 file and boot Generation 2 from the newly written
    //    v2 snapshot to verify full upgrade persistence continuity.
    let _ = std::fs::remove_file(&v1_path);
    let (builder2, controller2, _relay2) = TxPoolServiceBuilder::new(
        upgraded_config,
        snapshot,
        None,
        Arc::new(RwLock::new(init_cache())),
        &handle,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let pool2 = builder2.pool_for_test();
    let gen2 = builder2.start_with_handle(DummyTxPoolNetwork);
    started(&controller2).await;

    let ids2 = controller2.get_all_ids().unwrap();
    assert!(ids2.pending.contains(&parent.hash()));
    assert!(ids2.pending.contains(&child.hash()));
    pool2.assert_state_invariants_for_test();

    controller2.stop();
    within(gen2).await.unwrap();
    assert!(!pool2.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sequential_public_administrations_observe_released_gate_before_return() {
    let directory = tempfile::tempdir().unwrap();
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let (builder, controller, _relay) = TxPoolServiceBuilder::new(
        TxPoolConfig {
            persisted_data: directory.path().join("pool"),
            recent_reject: directory.path().join("recent_reject"),
            ..TxPoolConfig::default()
        },
        genesis_snapshot(),
        None,
        Arc::new(RwLock::new(init_cache())),
        &handle,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    let task = builder.start_with_handle(DummyTxPoolNetwork);
    started(&controller).await;

    // Back-to-back sequential clears on a running service must never race with
    // `chain_loop` releasing `AdminAdmission` after waking the caller.
    let client = controller.clone();
    within(tokio::task::spawn_blocking(move || {
        for round in 0..64 {
            if round % 2 == 0 {
                client
                    .clear_verify_queue()
                    .expect("sequential clear_verify_queue must see free administration gate");
            } else {
                client
                    .clear_current_pool()
                    .expect("sequential clear_current_pool must see free administration gate");
            }
        }
    }))
    .await
    .unwrap();

    controller.stop();
    within(task).await.unwrap();
}
