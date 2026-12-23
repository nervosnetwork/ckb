//! Lifecycle, pre-start ownership, hot-template, soak, and upgrade-replay tests.

use crate::{
    persisted::{PersistenceSnapshot, write_snapshot},
    service::{
        BoundedTransaction, ORDINARY_REQUEST_CAPACITY, READ_REQUEST_CAPACITY, TxPoolController,
        TxPoolServiceBuilder, TxVerificationResultReceiver,
    },
    test_support::DummyTxPoolNetwork,
    test_support::genesis_snapshot,
    tests::common::{
        runtime::{blocking, wait_until, within},
        service::ServiceHarness,
        store::CommitPause,
        txs::{
            chain_store, funded_parent, funded_test_genesis, funded_tx, snapshot_with,
            template_config,
        },
    },
};
use ckb_app_config::TxPoolConfig;
use ckb_async_runtime::Handle;
use ckb_error::AnyError;
use ckb_fee_estimator::FeeEstimator;
use ckb_snapshot::Snapshot;
use ckb_types::{
    U256,
    core::{BlockBuilder, BlockView, Capacity, FeeRate, TransactionBuilder},
    packed::{Byte32, CellInput, CellOutput, OutPoint, Script, TransactionVec},
    prelude::*,
};
use ckb_verification::cache::init_cache;
use std::{
    collections::{BTreeSet, HashSet, VecDeque},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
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
    let prev = genesis_snapshot();
    let tip = BlockBuilder::default()
        .number(1)
        .epoch(prev.epoch_ext().number_with_fraction(1))
        .parent_hash(prev.tip_hash())
        .build()
        .header();
    snapshot_with(&prev, tip, Default::default())
}

pub(super) async fn started(controller: &TxPoolController) {
    wait_until(|| controller.service_started()).await;
    let client = controller.clone();
    blocking(move || {
        client.get_tx_pool_info().unwrap();
        assert!(
            client
                .submit_local_tx(TransactionBuilder::default().build())
                .unwrap()
                .is_err()
        );
    })
    .await;
}

async fn queue_reorg(
    controller: &TxPoolController,
    attached_blocks: VecDeque<BlockView>,
    snapshot: Arc<Snapshot>,
) -> JoinHandle<Result<(), AnyError>> {
    assert!(!controller.service_started() && controller.accepts_chain_updates());
    let client = controller.clone();
    let request = tokio::task::spawn_blocking(move || {
        client.update_tx_pool_for_reorg(Default::default(), attached_blocks, snapshot)
    });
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

fn zero_worker_cfg(dir: &Path) -> TxPoolConfig {
    TxPoolConfig {
        max_tx_verify_workers: 0,
        persisted_data: dir.join("pool"),
        recent_reject: Default::default(),
        ..TxPoolConfig::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn aborting_the_builder_cancels_workers_and_releases_publication_endpoints() {
    let dir = tempfile::tempdir().unwrap();
    let (mut builder, controller, _relay) = service(dir.path());
    let pool = builder.pool_for_test();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    builder.register_pending(Box::new(move |_| {
        let _ = &release;
    }));
    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    started(&controller).await;

    generation.abort();
    assert!(within(generation).await.unwrap_err().is_cancelled());
    assert!(!controller.service_started() && pool.is_stopped() && pool.is_faulted());
    assert!(within(released).await.is_err());
    wait_until(|| controller.direct.gate.is_closed()).await;
    assert!(!pool.config.persisted_data.with_extension("v2").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_joins_a_request_waiting_for_verification_resume() {
    let dir = tempfile::tempdir().unwrap();
    let h = ServiceHarness::start(zero_worker_cfg(dir.path()), genesis_snapshot(), None).await;
    h.controller.suspend_chunk_process().unwrap();

    let submitter = h.controller.clone();
    let mut submission = tokio::spawn(async move {
        submitter
            .submit_local_tx_async(TransactionBuilder::default().build())
            .await
    });
    wait_until(|| h.controller.direct.gate.ordinary_available() != ORDINARY_REQUEST_CAPACITY).await;
    let reader = h.controller.clone();
    blocking(move || reader.get_tx_pool_info().unwrap()).await;
    assert!(futures_util::poll!(&mut submission).is_pending());

    let (controller, pool) = (h.controller.clone(), Arc::clone(&h.pool));
    h.stop().await;
    assert!(within(submission).await.unwrap().is_err());
    assert!(
        !pool.is_faulted() && !controller.service_started() && controller.direct.gate.is_closed()
    );
}

#[test]
fn runtime_drop_releases_idle_request_workers_under_default_and_single_blocking_thread() {
    for blocking_threads in [None, Some(1)] {
        let (finished, completion) = std::sync::mpsc::channel();
        let owner = std::thread::spawn(move || {
            let dir = tempfile::tempdir().unwrap();
            let mut builder = tokio::runtime::Builder::new_multi_thread();
            builder.worker_threads(1).enable_all();
            if let Some(threads) = blocking_threads {
                builder.max_blocking_threads(threads);
            }
            let runtime = builder.build().unwrap();
            let (controller, retained) = runtime.block_on(async {
                let (builder, controller, _relay) = service(dir.path());
                let retained = Arc::downgrade(&builder.pool_for_test());
                drop(builder.start_with_handle(DummyTxPoolNetwork));
                started(&controller).await;
                (controller, retained)
            });
            drop(runtime);
            assert!(retained.upgrade().is_none());
            assert!(!controller.service_started() && controller.direct.gate.is_closed());
            finished.send(()).unwrap();
        });
        completion.recv_timeout(Duration::from_secs(10)).unwrap();
        owner.join().unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prestart_chain_transitions_complete_release_on_drop_and_close_on_stop() {
    // 1. Builder start completes a pre-start chain transition.
    {
        let dir = tempfile::tempdir().unwrap();
        let (builder, controller, _relay) = service(dir.path());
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
        assert!(
            !pool.is_faulted()
                && !controller.service_started()
                && !controller.accepts_chain_updates()
        );
    }
    // 2. Dropping an unstarted builder releases its queued chain payload.
    {
        let dir = tempfile::tempdir().unwrap();
        let (builder, controller, _relay) = service(dir.path());
        let snapshot = next_snapshot();
        let retained = Arc::downgrade(&snapshot);
        let request = queue_reorg(&controller, Default::default(), snapshot).await;
        assert!(retained.upgrade().is_some());
        drop(builder);
        assert!(within(request).await.unwrap().is_err());
        assert!(!controller.accepts_chain_updates() && retained.upgrade().is_none());
    }
    // 3. Stopping before start closes the chain lane and prevents resume.
    {
        let dir = tempfile::tempdir().unwrap();
        let (builder, controller, _relay) = service(dir.path());
        let pool = builder.pool_for_test();
        let request = queue_reorg(&controller, Default::default(), next_snapshot()).await;
        controller.stop();
        assert!(controller.accepts_chain_updates());
        let generation = builder.start_with_handle(DummyTxPoolNetwork);
        within(generation).await.unwrap();
        let _ = within(request).await.unwrap();
        assert!(pool.is_stopped() && !pool.is_faulted());
        assert!(!controller.service_started() && !controller.accepts_chain_updates());
        assert!(controller.continue_chunk_process().is_err());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chain_failure_during_builder_replay_releases_request_and_preserves_persistence() {
    let dir = tempfile::tempdir().unwrap();
    let (builder, controller, _relay) = service(dir.path());
    let pool = builder.pool_for_test();
    let tx = TransactionBuilder::default().build();
    assert!(BoundedTransaction::try_new(tx.clone()).is_ok());
    write_snapshot(
        &pool.config.persisted_data,
        PersistenceSnapshot::new(vec![tx], Vec::new()),
    )
    .unwrap();
    let persisted = pool.config.persisted_data.with_extension("v2");
    let before = std::fs::read(&persisted).unwrap();
    controller.suspend_chunk_process().unwrap();

    let snapshot = next_snapshot();
    let attached = BlockBuilder::default().build();
    assert_ne!(attached.hash(), snapshot.tip_hash());
    let retained = Arc::downgrade(&snapshot);
    let request = queue_reorg(&controller, VecDeque::from([attached]), snapshot).await;

    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    assert!(within(request).await.unwrap().is_err());
    within(generation).await.unwrap();

    assert!(pool.is_faulted() && pool.is_stopped() && !pool.persistence_eligible());
    assert!(
        !controller.service_started()
            && !controller.accepts_chain_updates()
            && controller.direct.gate.is_closed()
    );
    assert!(retained.upgrade().is_none() && controller.continue_chunk_process().is_err());
    assert_eq!(std::fs::read(persisted).unwrap(), before);
    let retry = tokio::task::spawn_blocking(move || {
        controller.update_tx_pool_for_reorg(Default::default(), Default::default(), next_snapshot())
    });
    assert!(within(retry).await.unwrap().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_batch_admitted_work_runs_when_response_unpolled_dropped_or_stopped_mid_batch() {
    let make_batch = |base: u32, count: u32| {
        (0..count)
            .map(|offset| {
                (
                    TransactionBuilder::default()
                        .input(CellInput::new(
                            OutPoint::new(Byte32::zero(), base + offset),
                            0,
                        ))
                        .output(CellOutput::default())
                        .output_data(ckb_types::packed::Bytes::default())
                        .build(),
                    0u64,
                )
            })
            .collect::<Vec<_>>()
    };

    // 1. Unpolled response future never blocks execution, permits, or graceful shutdown/persistence.
    {
        let dir = tempfile::tempdir().unwrap();
        let h = ServiceHarness::start(zero_worker_cfg(dir.path()), genesis_snapshot(), None).await;
        let batch = make_batch(10_000, 40);
        let expected: BTreeSet<_> = batch.iter().map(|(tx, _)| tx.hash()).collect();
        let unpolled = h.controller.submit_remote_txs(batch, 1.into()).unwrap();
        wait_until(|| h.controller.direct.gate.ordinary_available() == ORDINARY_REQUEST_CAPACITY)
            .await;
        assert_eq!(h.pool.owner_hashes(), expected);
        let pool = Arc::clone(&h.pool);
        h.stop().await;
        assert!(!pool.is_faulted() && pool.persistence_eligible());
        assert!(pool.config.persisted_data.with_extension("v2").exists());
        drop(unpolled);
    }

    // 2. Shutdown mid-batch drains promptly and reports exact prefix before stop.
    {
        let dir = tempfile::tempdir().unwrap();
        let h = ServiceHarness::start(zero_worker_cfg(dir.path()), genesis_snapshot(), None).await;
        let batch = make_batch(30_000, 64);
        let first_chunk: BTreeSet<_> = batch[..32].iter().map(|(tx, _)| tx.hash()).collect();
        let second_chunk: BTreeSet<_> = batch[32..].iter().map(|(tx, _)| tx.hash()).collect();
        let pause = Arc::new(CommitPause::first_on_pool(&h.pool));
        let response = h.controller.submit_remote_txs(batch, 3.into()).unwrap();
        let pause_wait = Arc::clone(&pause);
        blocking(move || pause_wait.wait()).await;
        h.controller.stop();
        wait_until(|| h.pool.is_stopped()).await;
        assert!(h.pool.owner_hashes().is_empty());
        pause.release();
        let outcome = within(response).await.unwrap();
        let pool = Arc::clone(&h.pool);
        within(h.generation).await.unwrap();
        let (offered, completed, error) = outcome.into_parts();
        assert_eq!((offered, completed), (64, 32));
        assert!(matches!(
            error
                .as_ref()
                .and_then(|err| err.downcast_ref::<crate::runtime::pool::Error>()),
            Some(crate::runtime::pool::Error::Closed)
        ));
        let stored = pool.owner_hashes();
        assert_eq!(stored, first_chunk);
        assert!(stored.is_disjoint(&second_chunk));
        assert!(!pool.is_faulted() && pool.persistence_eligible());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn startup_replay_callback_reads_succeed_while_external_read_slots_are_saturated() {
    use ckb_store::attach_block_cell;
    use ckb_test_chain_utils::always_success_consensus;

    let dir = tempfile::tempdir().unwrap();
    let consensus = Arc::new(always_success_consensus());
    let (mock_store, base) = chain_store(Arc::clone(&consensus));
    let funding = funded_parent(50_000, 20_000_000_000);
    let block = BlockBuilder::default()
        .number(1)
        .epoch(base.epoch_ext().number_with_fraction(1))
        .parent_hash(base.tip_hash())
        .transaction(funding.clone())
        .build();
    let db = mock_store.store().begin_transaction();
    db.insert_block(&block).unwrap();
    db.attach_block(&block).unwrap();
    attach_block_cell(&db, &block).unwrap();
    db.commit().unwrap();
    let snapshot = Arc::new(Snapshot::new(
        block.header(),
        base.total_difficulty().clone(),
        base.epoch_ext().clone(),
        mock_store.store().get_snapshot(),
        Default::default(),
        consensus,
    ));
    let replay_tx = funded_tx(OutPoint::new(funding.hash(), 0), 19_999_999_000);
    let persisted = dir.path().join("pool");
    write_snapshot(
        &persisted,
        PersistenceSnapshot::new(vec![replay_tx.clone()], Vec::new()),
    )
    .unwrap();

    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let (mut builder, controller, _relay) = TxPoolServiceBuilder::new(
        TxPoolConfig {
            max_tx_verify_workers: 1,
            persisted_data: persisted,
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
            && let Some(tx) = cb_tx.lock().take()
        {
            let _ = tx.send((
                !cb_controller.service_started(),
                cb_controller.get_tx_pool_info(),
            ));
        }
    }));

    let readers: Vec<_> = (0..READ_REQUEST_CAPACITY)
        .map(|_| {
            let c = controller.clone();
            tokio::task::spawn_blocking(move || c.get_tx_pool_info())
        })
        .collect();
    wait_until(|| controller.direct.gate.read_available() == 0).await;
    assert!(
        controller
            .get_tx_pool_info()
            .unwrap_err()
            .to_string()
            .contains("no available capacity")
    );

    let generation = builder.start_with_handle(DummyTxPoolNetwork);
    let (was_prestart, cb_info) = within(cb_rx).await.unwrap();
    assert!(was_prestart && cb_info.unwrap().pending_size == 1);
    for reader in readers {
        assert_eq!(within(reader).await.unwrap().unwrap().pending_size, 1);
    }
    controller.stop();
    within(generation).await.unwrap();
    assert!(!pool.is_faulted() && pool.persistence_eligible());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hot_block_template_respects_capacity_deadline_response_pause_and_callback_isolation() {
    use ckb_proposal_table::ProposalView;

    const TEMPLATE_TX_COUNT: usize = 16;
    const OUTPUT_CAP: u64 = 20_000_000_000;

    let (consensus, funding_hash) = funded_test_genesis(TEMPLATE_TX_COUNT, OUTPUT_CAP);
    let (mock_store, base) = chain_store(Arc::clone(&consensus));
    let txs: Vec<_> = (0..TEMPLATE_TX_COUNT as u32)
        .map(|i| funded_tx(OutPoint::new(funding_hash.clone(), i), 19_000_000_000))
        .collect();
    let proposed: HashSet<_> = txs.iter().map(|tx| tx.proposal_short_id()).collect();
    let snapshot = Arc::new(Snapshot::new(
        base.tip_header().clone(),
        U256::zero(),
        base.epoch_ext().clone(),
        mock_store.store().get_snapshot(),
        ProposalView::new(HashSet::new(), proposed),
        consensus,
    ));
    let h = ServiceHarness::start(
        TxPoolConfig {
            max_tx_verify_workers: 2,
            min_fee_rate: FeeRate::zero(),
            max_tx_pool_size: 16_000_000,
            recent_reject: Default::default(),
            ..TxPoolConfig::default()
        },
        snapshot,
        Some(template_config(50)),
    )
    .await;

    for tx in &txs {
        within(h.controller.submit_local_tx_async(tx.clone()))
            .await
            .unwrap()
            .unwrap();
    }
    within(async {
        loop {
            let c = h.controller.clone();
            let tpl = tokio::task::spawn_blocking(move || {
                c.get_block_template(None, None, None).unwrap().unwrap()
            })
            .await
            .unwrap();
            if tpl.transactions.len() == TEMPLATE_TX_COUNT {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let expected_hashes: HashSet<_> = txs.iter().map(|tx| tx.hash().unpack()).collect();

    // 1. Saturated ordinary lane rejects hot template; nested CallbackRead stays isolated even with both lanes full.
    let ordinary_permits: Vec<_> =
        std::iter::from_fn(|| h.controller.direct.gate.try_reserve_ordinary()).collect();
    assert_eq!(h.controller.direct.gate.ordinary_available(), 0);
    assert!(
        h.controller
            .get_block_template(None, None, None)
            .unwrap_err()
            .to_string()
            .contains("no available capacity")
    );
    let read_permits: Vec<_> =
        std::iter::from_fn(|| h.controller.direct.gate.try_reserve_read()).collect();
    let cb_client = h.controller.clone();
    let cb_tpl = blocking(move || {
        crate::callback::with_callback_context(|| cb_client.get_block_template(None, None, None))
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(cb_tpl.transactions.len(), TEMPLATE_TX_COUNT);
    drop((read_permits, ordinary_permits));

    // 2. Write-lock contention tracks inflight drain counter and honors validation deadline.
    let write_lock = h.pool.lock_state_write_for_test();
    let hot_client = h.controller.clone();
    let hot_call =
        tokio::task::spawn_blocking(move || hot_client.get_block_template(None, None, None));
    wait_until(|| h.controller.direct.gate.inflight() != 0).await;
    assert_eq!(
        (
            h.controller.direct.gate.inflight(),
            h.controller.direct.gate.ordinary_available()
        ),
        (1, ORDINARY_REQUEST_CAPACITY - 1)
    );
    drop(write_lock);
    within(hot_call).await.unwrap().unwrap().unwrap();
    assert_eq!(h.controller.direct.gate.inflight(), 0);

    assert!(matches!(
        h.pool.current_block_template(tokio::time::Instant::now()),
        Err(crate::runtime::pool::Error::Full(_))
    ));
    let write_lock = h.pool.lock_state_write_for_test();
    let timed_client = h.controller.clone();
    let t0 = Instant::now();
    let timed_val = blocking(move || {
        timed_client.get_block_template_at(tokio::time::Instant::now() + Duration::from_millis(40))
    })
    .await;
    drop(write_lock);
    assert!(t0.elapsed() < Duration::from_millis(500) && matches!(timed_val, Ok(Err(_))));

    // 3. Paused response construction times out at deadline, retains permit until resume,
    //    preserves callback isolation, reclaims permit cleanly, and later succeeds in full.
    let armed = Arc::new(AtomicBool::new(true));
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(ckb_util::parking_lot::Mutex::new(release_rx));
    let (resumed_tx, resumed_rx) = std::sync::mpsc::channel::<()>();
    h.pool.set_template_response_hook(Some(Arc::new(move || {
        if armed.swap(false, Ordering::SeqCst) {
            let _ = entered_tx.send(());
            let _ = release_rx.lock().recv();
            let _ = resumed_tx.send(());
        }
    })));
    let timed_client = h.controller.clone();
    let timed_call = tokio::task::spawn_blocking(move || {
        timed_client.get_block_template_at(tokio::time::Instant::now() + Duration::from_millis(80))
    });
    blocking(move || entered_rx.recv().unwrap()).await;
    assert_eq!(
        (
            h.controller.direct.gate.inflight(),
            h.controller.direct.gate.ordinary_available()
        ),
        (1, ORDINARY_REQUEST_CAPACITY - 1)
    );

    let err = within(timed_call).await.unwrap().unwrap().unwrap_err();
    assert!(
        err.to_string().contains("template refresh timeout"),
        "{err}"
    );
    assert_eq!(
        (
            h.controller.direct.gate.inflight(),
            h.controller.direct.gate.ordinary_available()
        ),
        (1, ORDINARY_REQUEST_CAPACITY - 1)
    );

    let ord: Vec<_> =
        std::iter::from_fn(|| h.controller.direct.gate.try_reserve_ordinary()).collect();
    let rd: Vec<_> = std::iter::from_fn(|| h.controller.direct.gate.try_reserve_read()).collect();
    assert_eq!(ord.len(), ORDINARY_REQUEST_CAPACITY - 1);
    let cb_client = h.controller.clone();
    let cb_tpl = blocking(move || {
        crate::callback::with_callback_context(|| cb_client.get_block_template(None, None, None))
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(cb_tpl.transactions.len(), TEMPLATE_TX_COUNT);
    drop((rd, ord));

    release_tx.send(()).unwrap();
    blocking(move || resumed_rx.recv().unwrap()).await;
    wait_until(|| h.controller.direct.gate.inflight() == 0).await;
    assert_eq!(
        h.controller.direct.gate.ordinary_available(),
        ORDINARY_REQUEST_CAPACITY
    );

    h.pool.set_template_response_hook(None);
    let ok_client = h.controller.clone();
    let full_tpl = blocking(move || ok_client.get_block_template(None, None, None))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        full_tpl
            .transactions
            .iter()
            .map(|t| t.hash.clone())
            .collect::<HashSet<_>>(),
        expected_hashes
    );

    // 4. After stop, hot template returns channel closed.
    let (controller, pool) = (h.controller.clone(), Arc::clone(&h.pool));
    h.stop().await;
    assert!(
        controller
            .get_block_template(None, None, None)
            .unwrap_err()
            .to_string()
            .contains("channel closed")
    );
    assert!(!pool.is_faulted() && pool.persistence_eligible());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn adversarial_mixed_local_and_hostile_remote_flood_preserves_local_fairness_and_invariants()
{
    use ckb_network::PeerIndex;
    use ckb_types::bytes::Bytes;

    const OUTPUT_CAP: u64 = 20_000_000_000;
    const LOCAL_COUNT: usize = 48;
    const REMOTE_COUNT: usize = 64;

    let (h, _chain, _snap, funding_hash) = ServiceHarness::funded(
        LOCAL_COUNT + REMOTE_COUNT,
        OUTPUT_CAP,
        TxPoolConfig {
            max_tx_verify_workers: 2,
            min_fee_rate: FeeRate::from_u64(1_000),
            min_rbf_rate: FeeRate::from_u64(1_500),
            max_tx_pool_size: 40_000,
            ..TxPoolConfig::default()
        },
        Some(template_config(50)),
    )
    .await;

    let local_txs: Vec<_> = (0..LOCAL_COUNT as u32)
        .map(|i| {
            funded_tx(
                OutPoint::new(funding_hash.clone(), i),
                OUTPUT_CAP - 5_000_000,
            )
        })
        .collect();
    let remote_batches: Vec<_> = (0..8usize)
        .map(|peer_off| {
            let peer = PeerIndex::from(100 + peer_off);
            (0..8usize)
                .flat_map(|k| {
                    let idx = (LOCAL_COUNT + peer_off * 8 + k) as u32;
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
                    [
                        (
                            funded_tx(
                                OutPoint::new(funding_hash.clone(), idx),
                                OUTPUT_CAP - 10_000,
                            ),
                            1_000_000,
                            peer,
                        ),
                        (
                            funded_tx(
                                OutPoint::new(funding_hash.clone(), idx),
                                OUTPUT_CAP - 50_000,
                            ),
                            1_000_000,
                            peer,
                        ),
                        (
                            funded_tx(
                                OutPoint::new(
                                    Byte32::new([(peer_off as u8).wrapping_add(1); 32]),
                                    k as u32,
                                ),
                                OUTPUT_CAP - 10_000,
                            ),
                            1_000_000,
                            peer,
                        ),
                        (bad_tx, 1_000_000, peer),
                    ]
                })
                .collect::<Vec<_>>()
        })
        .collect();

    let remote_ctrl = h.controller.clone();
    let flood = tokio::spawn(async move {
        for batch in remote_batches {
            for (tx, cycles, peer) in batch {
                let _ = remote_ctrl.submit_remote_tx(tx, cycles, peer).await;
            }
            tokio::task::yield_now().await;
        }
    });
    for tx in &local_txs {
        within(h.controller.submit_local_tx_async(tx.clone()))
            .await
            .unwrap()
            .unwrap();
    }
    within(flood).await.unwrap();

    let ids = h.controller.get_all_ids().unwrap();
    for tx in &local_txs {
        assert!(ids.pending.contains(&tx.hash()) || ids.proposed.contains(&tx.hash()));
    }
    h.pool.assert_state_invariants_for_test();
    assert!(!h.pool.is_faulted());
    let (controller, pool) = (h.controller.clone(), Arc::clone(&h.pool));
    h.stop().await;
    assert_eq!(controller.direct.gate.inflight(), 0);
    assert!(!pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn read_only_preview_completes_while_commit_is_in_flight() {
    const OUTPUT_CAP: u64 = 20_000_000_000;
    let (h, _chain, _snap, funding_hash) = ServiceHarness::funded(
        2,
        OUTPUT_CAP,
        TxPoolConfig {
            max_tx_verify_workers: 2,
            min_fee_rate: FeeRate::zero(),
            max_tx_pool_size: 4_000_000,
            ..TxPoolConfig::default()
        },
        None,
    )
    .await;
    let write_tx = funded_tx(OutPoint::new(funding_hash.clone(), 0), OUTPUT_CAP - 100_000);
    let preview_tx = funded_tx(OutPoint::new(funding_hash, 1), OUTPUT_CAP - 100_000);

    let pause = Arc::new(CommitPause::first_on_pool(&h.pool));
    let write_task = tokio::spawn({
        let c = h.controller.clone();
        let tx = write_tx.clone();
        async move { c.submit_local_tx_async(tx).await }
    });
    let pause_wait = Arc::clone(&pause);
    blocking(move || pause_wait.wait()).await;
    h.pool.set_before_commit_hook(None);
    assert!(h.pool.owner_hashes().is_empty());

    let preview_res = blocking({
        let c = h.controller.clone();
        let tx = preview_tx.clone();
        move || c.test_accept_tx(tx)
    })
    .await
    .unwrap();
    assert!(preview_res.is_ok() && h.pool.owner_hashes().is_empty());

    pause.release();
    within(write_task).await.unwrap().unwrap().unwrap();
    assert_eq!(h.pool.owner_hashes(), BTreeSet::from([write_tx.hash()]));
    h.pool.assert_state_invariants_for_test();
    let (controller, pool) = (h.controller.clone(), Arc::clone(&h.pool));
    h.stop().await;
    assert_eq!(controller.direct.gate.inflight(), 0);
    assert!(!pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_multi_subsystem_soak_preserves_state_and_descendant_invariants() {
    const OUTPUT_CAP: u64 = 20_000_000_000;
    const CHAIN_COUNT: usize = 24;
    const CHAIN_DEPTH: usize = 3;

    let (h, mock_store, base_snapshot, funding_hash) = ServiceHarness::funded(
        CHAIN_COUNT + 8,
        OUTPUT_CAP,
        TxPoolConfig {
            max_tx_verify_workers: 2,
            min_fee_rate: FeeRate::zero(),
            max_tx_pool_size: 4_000_000,
            ..TxPoolConfig::default()
        },
        Some(template_config(25)),
    )
    .await;

    let chains: Vec<_> = (0..CHAIN_COUNT as u32)
        .map(|idx| {
            let mut prev = OutPoint::new(funding_hash.clone(), idx);
            let mut cap = OUTPUT_CAP;
            (0..CHAIN_DEPTH)
                .map(|_| {
                    cap -= 100_000;
                    let tx = funded_tx(prev.clone(), cap);
                    prev = OutPoint::new(tx.hash(), 0);
                    tx
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let preview_txs: Vec<_> = (CHAIN_COUNT as u32..(CHAIN_COUNT + 8) as u32)
        .map(|idx| {
            funded_tx(
                OutPoint::new(funding_hash.clone(), idx),
                OUTPUT_CAP - 100_000,
            )
        })
        .collect();

    let consensus = base_snapshot.cloned_consensus();
    let genesis = consensus.genesis_block();
    let epoch_ext = base_snapshot.epoch_ext().clone();
    let fork_block = |timestamp| {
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

    let stop_readers = Arc::new(AtomicBool::new(false));
    let live_writers = Arc::new(AtomicUsize::new(CHAIN_COUNT + 1));
    let (burst_started_tx, burst_started_rx) = std::sync::mpsc::sync_channel::<()>(1);

    let preview_handle = tokio::task::spawn_blocking({
        let c = h.controller.clone();
        let live = Arc::clone(&live_writers);
        let txs = preview_txs.clone();
        move || {
            burst_started_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut rounds = 0usize;
            while live.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
                let mut saw_ok = false;
                for tx in &txs {
                    if live.load(Ordering::SeqCst) == 0 || Instant::now() >= deadline {
                        break;
                    }
                    match c.test_accept_tx(tx.clone()).unwrap() {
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
    let reader_handle = tokio::task::spawn_blocking({
        let c = h.controller.clone();
        let stop = Arc::clone(&stop_readers);
        move || {
            for reads in 0..10 {
                let _ = c.get_tx_pool_info().unwrap();
                let _ = c.get_block_template(None, None, None).unwrap();
                if stop.load(Ordering::SeqCst) && reads >= 2 {
                    break;
                }
            }
        }
    });
    let submit_tasks: Vec<_> = chains
        .into_iter()
        .map(|chain| {
            let c = h.controller.clone();
            let live = Arc::clone(&live_writers);
            tokio::spawn(async move {
                let _g = crate::util::OnDrop::new(move || {
                    live.fetch_sub(1, Ordering::SeqCst);
                });
                for tx in chain {
                    c.submit_local_tx_async(tx).await.unwrap().unwrap();
                }
            })
        })
        .collect();
    let reorg_handle = tokio::task::spawn_blocking({
        let c = h.controller.clone();
        let live = Arc::clone(&live_writers);
        move || {
            let _g = crate::util::OnDrop::new(move || {
                live.fetch_sub(1, Ordering::SeqCst);
            });
            let _ = burst_started_tx.try_send(());
            c.update_tx_pool_for_reorg(
                VecDeque::new(),
                VecDeque::from([block_a.clone()]),
                Arc::clone(&snap_a),
            )
            .unwrap();
            c.save_pool().unwrap();
            c.update_tx_pool_for_reorg(
                VecDeque::from([block_a]),
                VecDeque::from([block_b.clone()]),
                Arc::clone(&snap_b),
            )
            .unwrap();
            c.save_pool().unwrap();
            c.update_tx_pool_for_reorg(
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

    for tx in &preview_txs {
        assert!(h.controller.test_accept_tx(tx.clone()).unwrap().is_ok());
    }
    assert_eq!(
        h.controller.get_tx_pool_info().unwrap().pending_size,
        CHAIN_COUNT * CHAIN_DEPTH
    );
    h.pool.assert_state_invariants_for_test();
    let (controller, pool) = (h.controller.clone(), Arc::clone(&h.pool));
    h.stop().await;
    assert_eq!(controller.direct.gate.inflight(), 0);
    assert!(!pool.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_v1_persisted_pool_and_legacy_toml_upgrade_replay_cleanly() {
    use ckb_app_config::CKBAppConfig;

    const OUTPUT_CAP: u64 = 20_000_000_000;
    let (consensus, funding_hash) = funded_test_genesis(2, OUTPUT_CAP);
    let (_chain, snapshot) = chain_store(consensus);

    let base_toml = include_str!("../../../../resource/ckb.toml");
    let before = base_toml.split("[tx_pool]").next().unwrap();
    let after = base_toml.split("[store]").nth(1).unwrap();
    let legacy_toml = format!(
        "{before}[tx_pool]\nmax_tx_pool_size = 180_000_000\nmin_fee_rate = 1000\nmin_rbf_rate = 1500\n\
         max_tx_verify_cycles = 70_000_000\nmax_ancestors_count = 125\nmax_verify_cache_size = 100_000\n\
         max_conflict_cache_size = 1_000\nmax_committed_txs_hash_cache_size = 100_000\n\n[store]{after}"
    );
    let parsed = CKBAppConfig::load_from_slice(legacy_toml.as_bytes()).unwrap();
    assert_eq!(
        (
            parsed.tx_pool.max_tx_pool_size,
            parsed.tx_pool.max_ancestors_count
        ),
        (180_000_000, 1_000)
    );

    let dir = tempfile::tempdir().unwrap();
    let base_path = dir.path().join("persisted_data");
    let (v1_path, v2_path) = (
        base_path.with_extension("v1"),
        base_path.with_extension("v2"),
    );
    let parent = funded_tx(OutPoint::new(funding_hash, 0), OUTPUT_CAP - 10_000_000);
    let child = funded_tx(OutPoint::new(parent.hash(), 0), OUTPUT_CAP - 20_000_000);
    let v1 = TransactionVec::new_builder()
        .push(child.data())
        .push(parent.data())
        .build();
    std::fs::write(&v1_path, v1.as_slice()).unwrap();

    let mut cfg = parsed.tx_pool;
    cfg.persisted_data = base_path;
    cfg.recent_reject = dir.path().join("recent_reject");
    cfg.max_tx_verify_workers = 1;

    // Gen 1 boots from v1 and writes v2; Gen 2 boots from v2 after v1 removal.
    for round in 0..2 {
        let h = ServiceHarness::start(cfg.clone(), Arc::clone(&snapshot), None).await;
        let ids = h.controller.get_all_ids().unwrap();
        assert!(ids.pending.contains(&parent.hash()) && ids.pending.contains(&child.hash()));
        h.pool.assert_state_invariants_for_test();
        if round == 0 {
            h.controller.save_pool().unwrap();
            assert!(v2_path.exists());
        }
        let pool = Arc::clone(&h.pool);
        h.stop().await;
        assert!(!pool.is_faulted());
        if round == 0 {
            let _ = std::fs::remove_file(&v1_path);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sequential_public_administrations_observe_released_gate_before_return() {
    let h = ServiceHarness::start(TxPoolConfig::default(), genesis_snapshot(), None).await;
    let client = h.controller.clone();
    blocking(move || {
        for round in 0..64 {
            if round % 2 == 0 {
                client.clear_verify_queue().unwrap();
            } else {
                client.clear_current_pool().unwrap();
            }
        }
    })
    .await;
    h.stop().await;
}
