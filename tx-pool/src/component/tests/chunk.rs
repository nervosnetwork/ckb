use crate::callback::Callbacks;
use crate::component::orphan::OrphanPool;
use crate::component::tests::util::build_tx;
use crate::component::verify_queue::{Entry, VerifyQueue};
use crate::pool::TxPool;
use crate::service::{TxPoolService, TxVerificationResult};
use crate::verify_mgr::VerifyMgr;
use ckb_app_config::{NetworkConfig, TxPoolConfig};
use ckb_async_runtime::new_background_runtime;
use ckb_chain_spec::consensus::{Consensus, ConsensusBuilder};
use ckb_db::RocksDB;
use ckb_fee_estimator::FeeEstimator;
use ckb_network::SessionId;
use ckb_network::network::TransportType;
use ckb_network::{Flags, NetworkService, NetworkState};
use ckb_proposal_table::ProposalView;
use ckb_script::ChunkCommand;
use ckb_snapshot::Snapshot;
use ckb_stop_handler::CancellationToken;
use ckb_store::ChainDB;
use ckb_types::H256;
use ckb_types::U256;
use ckb_types::core::{FeeRate, TransactionBuilder};
use ckb_verification::cache::init_cache;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::select;
use tokio::sync::watch;
use tokio::sync::{RwLock, mpsc};
use tokio::time::sleep;

const MAX_TX_VERIFY_CYCLES: u64 = 70_000_000;
const UNUSED_SNAPSHOT_COLUMNS: u32 = 1;
#[tokio::test]
async fn verify_queue_basic() {
    let tx = TransactionBuilder::default().build();
    let entry = Entry {
        tx: tx.clone(),
        remote: None,
    };
    let tx2 = build_tx(vec![(&tx.hash(), 0)], 1);

    let id = tx.proposal_short_id();
    let (exit_tx, mut exit_rx) = watch::channel(());
    let mut queue = VerifyQueue::new(MAX_TX_VERIFY_CYCLES);
    let queue_rx = queue.subscribe();
    let count = tokio::spawn(async move {
        let mut count = 0;
        loop {
            select! {
                _ = queue_rx.notified() => {
                    count += 1;
                }
                _ = exit_rx.changed() => {
                    break;
                }
            }
        }
        count
    });

    assert!(queue.add_tx(tx.clone(), false, None).unwrap());
    sleep(std::time::Duration::from_millis(100)).await;

    assert!(!queue.add_tx(tx.clone(), false, None).unwrap());

    assert_eq!(queue.pop_front(false).as_ref(), Some(&entry));
    assert!(!queue.contains_key(&id));

    assert!(queue.add_tx(tx.clone(), false, None).unwrap());
    sleep(std::time::Duration::from_millis(100)).await;

    assert_eq!(queue.pop_front(false).as_ref(), Some(&entry));

    assert!(queue.add_tx(tx.clone(), false, None).unwrap());
    sleep(std::time::Duration::from_millis(100)).await;

    assert!(queue.add_tx(tx2.clone(), false, None).unwrap());
    sleep(std::time::Duration::from_millis(100)).await;

    exit_tx.send(()).unwrap();
    let counts = count.await.unwrap();
    assert_eq!(counts, 4);

    let cur = queue.pop_front(false);
    assert_eq!(cur.unwrap().tx, tx);

    assert!(!queue.is_empty());
    let cur = queue.pop_front(false);
    assert_eq!(cur.unwrap().tx, tx2);

    assert!(queue.is_empty());

    queue.clear();
    assert!(!queue.contains_key(&id));
}

#[tokio::test]
async fn test_verify_different_cycles() {
    let (exit_tx, mut exit_rx) = watch::channel(());
    let mut queue = VerifyQueue::new(MAX_TX_VERIFY_CYCLES);
    let queue_rx = queue.subscribe();
    let count = tokio::spawn(async move {
        let mut count = 0;
        loop {
            select! {
                _ = queue_rx.notified() => {
                    count += 1;
                }
                _ = exit_rx.changed() => {
                    break;
                }
            }
        }
        count
    });

    let remote = |cycles| Some((cycles, SessionId::default()));

    let tx0 = build_tx(vec![(&H256([0; 32]).into(), 0)], 1);
    assert!(queue.add_tx(tx0.clone(), false, remote(1001)).unwrap());
    sleep(std::time::Duration::from_millis(100)).await;

    let tx1 = build_tx(vec![(&H256([1; 32]).into(), 0)], 1);
    assert!(
        queue
            .add_tx(tx1.clone(), false, remote(MAX_TX_VERIFY_CYCLES + 1))
            .unwrap()
    );
    sleep(std::time::Duration::from_millis(100)).await;

    let tx2 = build_tx(vec![(&H256([2; 32]).into(), 0)], 1);
    assert!(queue.add_tx(tx2.clone(), false, remote(1001)).unwrap());
    sleep(std::time::Duration::from_millis(100)).await;
    // now queue should be sorted by time (tx1, tx2)

    let tx3 = build_tx(vec![(&H256([3; 32]).into(), 0)], 1);
    assert!(queue.add_tx(tx3.clone(), false, remote(1001)).unwrap());
    sleep(std::time::Duration::from_millis(100)).await;

    let tx_size_sum = [&tx0, &tx1, &tx2, &tx3]
        .iter()
        .map(|tx| tx.data().serialized_size_in_block())
        .sum::<usize>();

    assert_eq!(queue.total_tx_size(), tx_size_sum);

    let tx_4_proposal = build_tx(vec![(&H256([4; 32]).into(), 0)], 1);
    assert!(
        queue
            .add_tx(tx_4_proposal.clone(), true, remote(2000000))
            .unwrap()
    );
    sleep(std::time::Duration::from_millis(100)).await;

    // first should pop the proposal tx
    let cur = queue.pop_front(false);
    assert_eq!(cur.unwrap().tx, tx_4_proposal);

    // tx0 should be the first tx in the queue
    let cur = queue.pop_front(true);
    assert_eq!(cur.unwrap().tx, tx0);

    let cur = queue.pop_front(true);
    assert_eq!(cur.unwrap().tx, tx2);

    let cur = queue.pop_front(true);
    assert_eq!(cur.unwrap().tx, tx3);

    // now there is no small cycle tx
    let cur = queue.pop_front(true);
    assert!(cur.is_none());

    // pop the tx with the large cycle
    let cur = queue.pop_front(false);
    assert_eq!(cur.unwrap().tx, tx1);

    let cur = queue.pop_front(false);
    assert!(cur.is_none());

    exit_tx.send(()).unwrap();
    let counts = count.await.unwrap();
    assert_eq!(counts, 5);
    assert_eq!(queue.total_tx_size(), 0);
}

#[tokio::test]
async fn verify_queue_renotify_does_not_store_permit() {
    let queue = VerifyQueue::new(MAX_TX_VERIFY_CYCLES);
    let queue_rx = queue.subscribe();

    queue.re_notify();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), queue_rx.notified())
            .await
            .is_err()
    );

    let queue_rx = queue.subscribe();
    let waiter = tokio::spawn(async move {
        tokio::time::timeout(std::time::Duration::from_millis(500), queue_rx.notified())
            .await
            .is_ok()
    });
    sleep(std::time::Duration::from_millis(10)).await;

    queue.re_notify();
    assert!(waiter.await.unwrap());
}

#[tokio::test]
async fn verify_queue_pops_proposals_by_arrival_order() {
    let mut queue = VerifyQueue::new(MAX_TX_VERIFY_CYCLES);
    let remote = |cycles| Some((cycles, SessionId::default()));

    let tx0 = build_tx(vec![(&H256([0; 32]).into(), 0)], 1);
    assert!(queue.add_tx(tx0.clone(), false, remote(1001)).unwrap());
    sleep(std::time::Duration::from_millis(100)).await;

    let tx1_proposal = build_tx(vec![(&H256([1; 32]).into(), 0)], 1);
    assert!(
        queue
            .add_tx(tx1_proposal.clone(), true, remote(1001))
            .unwrap()
    );
    sleep(std::time::Duration::from_millis(100)).await;

    let tx2_proposal = build_tx(vec![(&H256([2; 32]).into(), 0)], 1);
    assert!(
        queue
            .add_tx(tx2_proposal.clone(), true, remote(1001))
            .unwrap()
    );
    sleep(std::time::Duration::from_millis(100)).await;

    let tx3 = build_tx(vec![(&H256([3; 32]).into(), 0)], 1);
    assert!(queue.add_tx(tx3.clone(), false, remote(1001)).unwrap());

    let cur = queue.pop_front(false);
    assert_eq!(cur.unwrap().tx, tx1_proposal);

    let cur = queue.pop_front(false);
    assert_eq!(cur.unwrap().tx, tx2_proposal);

    let cur = queue.pop_front(false);
    assert_eq!(cur.unwrap().tx, tx0);

    let cur = queue.pop_front(false);
    assert_eq!(cur.unwrap().tx, tx3);
}

#[tokio::test]
async fn verify_queue_remove() {
    let entry1 = Entry {
        tx: TransactionBuilder::default()
            .set_outputs_data(vec![Default::default()])
            .build(),
        remote: Some((1, SessionId::new(1))),
    };
    let entry1_id = entry1.tx.proposal_short_id();
    eprintln!("entry1_id: {:?}", entry1_id);
    let entry2 = Entry {
        tx: TransactionBuilder::default()
            .set_cell_deps(vec![Default::default(), Default::default()])
            .build(),
        remote: Some((2, SessionId::new(2))),
    };
    let entry2_id = entry2.tx.proposal_short_id();
    eprintln!("entry2_id: {:?}", entry2_id);
    let entry3 = Entry {
        tx: TransactionBuilder::default().build(),
        remote: None,
    };
    let entry3_id = entry3.tx.proposal_short_id();
    eprintln!("entry3_id: {:?}", entry3_id);

    let entry4 = Entry {
        tx: TransactionBuilder::default()
            .set_cell_deps(vec![
                Default::default(),
                Default::default(),
                Default::default(),
            ])
            .build(),
        remote: Some((4, SessionId::new(1))),
    };
    let entry4_id = entry4.tx.proposal_short_id();

    let mut queue = VerifyQueue::new(MAX_TX_VERIFY_CYCLES);

    assert!(
        queue
            .add_tx(entry1.tx.clone(), false, entry1.remote)
            .unwrap()
    );
    assert!(
        queue
            .add_tx(entry2.tx.clone(), false, entry2.remote)
            .unwrap()
    );
    assert!(
        queue
            .add_tx(entry3.tx.clone(), false, entry3.remote)
            .unwrap()
    );
    assert!(
        queue
            .add_tx(entry4.tx.clone(), false, entry4.remote)
            .unwrap()
    );
    sleep(std::time::Duration::from_millis(100)).await;

    assert!(queue.contains_key(&entry1_id));
    assert!(queue.contains_key(&entry2_id));
    assert!(queue.contains_key(&entry3_id));
    assert!(queue.contains_key(&entry4_id));

    queue.remove_txs_by_peer(&SessionId::new(1));

    assert!(!queue.contains_key(&entry1_id));
    assert!(!queue.contains_key(&entry4_id));
    assert!(queue.contains_key(&entry2_id));
    assert!(queue.contains_key(&entry3_id));
}

pub(super) fn tx_pool_config() -> TxPoolConfig {
    TxPoolConfig {
        max_tx_pool_size: 180_000_000,
        min_fee_rate: FeeRate::zero(),
        min_rbf_rate: FeeRate::zero(),
        max_tx_verify_cycles: MAX_TX_VERIFY_CYCLES,
        max_tx_verify_workers: 1,
        max_ancestors_count: 125,
        keep_rejected_tx_hashes_days: 1,
        keep_rejected_tx_hashes_count: 1000,
        persisted_data: Default::default(),
        recent_reject: Default::default(),
        expiry_hours: 24,
    }
}

pub(super) fn snapshot(consensus: Arc<Consensus>) -> Arc<Snapshot> {
    let tmp_dir = TempDir::new().expect("create temp dir");
    let store = ChainDB::new(
        RocksDB::open_in(&tmp_dir, UNUSED_SNAPSHOT_COLUMNS),
        Default::default(),
    );
    Arc::new(Snapshot::new(
        consensus.genesis_block().header(),
        U256::zero(),
        Default::default(),
        store.get_snapshot(),
        Default::default(),
        consensus,
    ))
}

#[test]
fn limit_size_recovers_stale_totals_when_pool_becomes_empty() {
    use crate::TxEntry;
    use crate::component::pool_map::Status;
    use crate::error::Reject;
    use ckb_types::core::Capacity;

    let mut config = tx_pool_config();
    config.max_tx_pool_size = 100;
    let mut pool = TxPool::new(
        config,
        snapshot(Arc::new(ConsensusBuilder::default().build())),
    );
    let mut callbacks = Callbacks::new();
    let (sender, rejected) = std::sync::mpsc::channel();
    callbacks.register_reject(Box::new(move |_, entry, reason| {
        assert!(matches!(reason, Reject::Full(_)));
        sender.send(entry.proposal_short_id()).unwrap();
    }));

    pool.pool_map.total_tx_size = 101;
    pool.pool_map.total_tx_cycles = 500;
    assert!(pool.limit_size(&callbacks, None).is_none());
    assert_eq!(
        (pool.pool_map.total_tx_size, pool.pool_map.total_tx_cycles),
        (0, 0)
    );
    assert!(rejected.try_recv().is_err());

    // A new entry can be admitted after the empty-pool totals are repaired.
    let tx = build_tx(vec![], 1);
    let id = tx.proposal_short_id();
    let entry = TxEntry::dummy_resolve(tx, 700, Capacity::shannons(10), 80);
    assert!(pool.pool_map.add_entry(entry, Status::Pending).unwrap().0);
    pool.pool_map.total_tx_size += 101;
    pool.pool_map.total_tx_cycles += 500;

    assert!(matches!(
        pool.limit_size(&callbacks, Some(&id)),
        Some(Reject::Full(_))
    ));
    assert_eq!(rejected.try_recv().unwrap(), id);
    assert!(rejected.try_recv().is_err());
    assert!(pool.pool_map.entries.is_empty());
    assert_eq!(
        (pool.pool_map.total_tx_size, pool.pool_map.total_tx_cycles),
        (0, 0)
    );
}

fn network(consensus: &Consensus) -> ckb_network::NetworkController {
    let handle = new_background_runtime();
    let tmp_dir = TempDir::new().expect("create temp dir");
    let config = NetworkConfig {
        max_peers: 19,
        max_outbound_peers: 5,
        path: tmp_dir.path().to_path_buf(),
        ping_interval_secs: 15,
        ping_timeout_secs: 20,
        connect_outbound_interval_secs: 1,
        discovery_local_address: true,
        bootnode_mode: true,
        reuse_port_on_linux: true,
        ..Default::default()
    };
    let network_state =
        Arc::new(NetworkState::from_config(config).expect("init test network state"));
    NetworkService::new(
        network_state,
        vec![],
        vec![],
        (consensus.identify_name(), "test".to_string(), Flags::all()),
        TransportType::Tcp,
    )
    .start(&handle)
    .expect("start test network service")
}

fn service() -> TxPoolService {
    service_with_relay_receiver().0
}

fn service_with_relay_receiver() -> (TxPoolService, ckb_channel::Receiver<TxVerificationResult>) {
    let consensus = Arc::new(ConsensusBuilder::default().build());
    let snapshot = snapshot(Arc::clone(&consensus));
    let config = tx_pool_config();
    let (tx_relay_sender, tx_relay_receiver) = ckb_channel::bounded(16);
    let (block_assembler_sender, _) = mpsc::channel(1);

    (
        TxPoolService {
            tx_pool: Arc::new(RwLock::new(TxPool::new(config.clone(), snapshot))),
            orphan: Arc::new(RwLock::new(OrphanPool::new())),
            consensus: Arc::clone(&consensus),
            tx_pool_config: Arc::new(config.clone()),
            block_assembler: None,
            txs_verify_cache: Arc::new(RwLock::new(init_cache())),
            callbacks: Arc::new(Callbacks::new()),
            network: network(&consensus),
            tx_relay_sender,
            verify_queue: Arc::new(RwLock::new(VerifyQueue::new(config.max_tx_verify_cycles))),
            block_assembler_sender,
            fee_estimator: FeeEstimator::new_dummy(),
        },
        tx_relay_receiver,
    )
}

// A spinning select! can exhaust Tokio's cooperative budget and return Pending
// while scheduling another poll. Check for that self-wake as well.
async fn assert_manager_idle(mut run: std::pin::Pin<&mut impl Future<Output = ()>>) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Wake, Waker};

    struct WakeFlag(AtomicBool);
    impl Wake for WakeFlag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }

    let flag = Arc::new(WakeFlag(AtomicBool::new(false)));
    let waker = Waker::from(Arc::clone(&flag));
    let mut cx = Context::from_waker(&waker);
    assert!(run.as_mut().poll(&mut cx).is_pending());
    // Tokio defers budget-related wakes until control returns to the runtime.
    tokio::task::yield_now().await;
    assert!(!flag.0.load(Ordering::Acquire));
}

#[tokio::test]
async fn closed_command_channel_does_not_repeat_the_last_worker_command() {
    let (commands, receiver) = watch::channel(ChunkCommand::Resume);
    let stop = CancellationToken::new();
    let mut manager = VerifyMgr::new(service(), receiver, stop.clone());
    let mut worker = manager.worker_commands(0);
    let run = manager.run();
    tokio::pin!(run);

    commands.send(ChunkCommand::Suspend).unwrap();
    assert!(futures_util::poll!(&mut run).is_pending());
    assert_eq!(*worker.borrow_and_update(), ChunkCommand::Suspend);

    drop(commands);
    assert!(futures_util::poll!(&mut run).is_pending());
    assert!(!worker.has_changed().unwrap());

    stop.cancel();
    run.await;
}

#[tokio::test]
async fn closed_command_channel_forwards_only_the_latest_unread_command_once() {
    let (commands, receiver) = watch::channel(ChunkCommand::Resume);
    let stop = CancellationToken::new();
    let mut manager = VerifyMgr::new(service(), receiver, stop.clone());
    let mut worker = manager.worker_commands(0);

    commands.send(ChunkCommand::Suspend).unwrap();
    commands.send(ChunkCommand::Resume).unwrap();
    drop(commands);

    {
        let mut run = std::pin::pin!(manager.run());
        assert_manager_idle(run.as_mut()).await;
        // Resume is also the initial value, so check for an actual send.
        assert!(worker.has_changed().unwrap());
        assert_eq!(*worker.borrow_and_update(), ChunkCommand::Resume);
        assert_manager_idle(run.as_mut()).await;
        assert!(!worker.has_changed().unwrap());

        stop.cancel();
        run.await;
    }
    assert_eq!(*worker.borrow(), ChunkCommand::Stop);
    assert_eq!(manager.command_broadcasts, 2); // Resume and Stop
}

#[tokio::test]
async fn closing_without_a_command_stays_idle_until_shutdown() {
    for worker_count in [0, 1] {
        for close_before_start in [false, true] {
            let mut service = service();
            Arc::make_mut(&mut service.tx_pool_config).max_tx_verify_workers = worker_count;
            let (commands, receiver) = watch::channel(ChunkCommand::Resume);
            let stop = CancellationToken::new();
            let mut manager = VerifyMgr::new(service, receiver, stop.clone());
            {
                let mut run = std::pin::pin!(manager.run());
                if !close_before_start {
                    assert_manager_idle(run.as_mut()).await;
                }
                drop(commands);
                assert_manager_idle(run.as_mut()).await;
                stop.cancel();
                run.await;
            }
            assert_eq!(manager.command_broadcasts, 1); // Stop only
        }
    }
}

#[tokio::test]
async fn all_workers_receive_commands_and_stop_after_controller_closes() {
    let mut service = service();
    Arc::make_mut(&mut service.tx_pool_config).max_tx_verify_workers = 2;
    let (commands, receiver) = watch::channel(ChunkCommand::Resume);
    let stop = CancellationToken::new();
    let mut manager = VerifyMgr::new(service, receiver, stop.clone());
    let mut workers = [manager.worker_commands(0), manager.worker_commands(1)];
    let mut run = std::pin::pin!(manager.run());

    for command in [ChunkCommand::Suspend, ChunkCommand::Resume] {
        commands.send(command.clone()).unwrap();
        assert_manager_idle(run.as_mut()).await;
        for worker in &mut workers {
            assert_eq!(*worker.borrow_and_update(), command);
        }
    }

    drop(commands);
    assert_manager_idle(run.as_mut()).await;
    for worker in &workers {
        assert!(!worker.has_changed().unwrap());
    }

    stop.cancel();
    run.await;
    for worker in &workers {
        assert_eq!(*worker.borrow(), ChunkCommand::Stop);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn submit_entry_notifies_assembler_when_gap_becomes_proposed() {
    use crate::{
        TxEntry, block_assembler::BlockAssembler, process::TxStatus, service::BlockAssemblerMessage,
    };
    use ckb_app_config::BlockAssemblerConfig;
    use ckb_types::core::Capacity;

    let tmp_dir = TempDir::new().unwrap();
    let mut service = service();
    let tx = build_tx(vec![], 1);
    let id = tx.proposal_short_id();
    let entry = TxEntry::dummy_resolve(tx, 700, Capacity::shannons(10), 80);

    // The assembler needs the genesis block and epoch in the snapshot store.
    let store = ChainDB::new(
        RocksDB::open_in(&tmp_dir, ckb_db_schema::COLUMNS),
        Default::default(),
    );
    let consensus = Arc::clone(&service.consensus);
    store.init(&consensus).unwrap();
    let snapshot = Arc::new(Snapshot::new(
        consensus.genesis_block().header(),
        consensus.genesis_block().difficulty(),
        consensus.genesis_epoch_ext().clone(),
        store.get_snapshot(),
        ProposalView::new(Default::default(), [id.clone()].into()),
        consensus,
    ));
    let config = BlockAssemblerConfig {
        code_hash: H256::default(),
        args: Default::default(),
        hash_type: ckb_jsonrpc_types::ScriptHashType::Data,
        message: Default::default(),
        use_binary_version_as_message_prefix: false,
        binary_version: String::new(),
        update_interval_millis: 0,
        notify: vec![],
        notify_scripts: vec![],
        notify_timeout_millis: 800,
        notify_auth_token: None,
    };
    service.block_assembler = Some(BlockAssembler::new(config, Arc::clone(&snapshot)).unwrap());
    service.tx_pool.write().await.snapshot = snapshot;
    let (sender, mut receiver) = mpsc::channel(2);
    service.block_assembler_sender = sender;

    // Verification began at a different tip, when the transaction was still in the gap.
    let old_tip = H256([1; 32]).into();
    let (result, _) = service.submit_entry(old_tip, entry, TxStatus::Gap).await;
    result.unwrap();
    assert!(service.tx_pool.read().await.pool_map.has_proposed(&id));
    assert_eq!(
        receiver.try_recv().unwrap(),
        BlockAssemblerMessage::Proposed
    );
    assert!(receiver.is_empty());
}

#[tokio::test]
async fn process_orphan_tx_keeps_high_cycle_orphan_when_verify_queue_is_full() {
    let service = service();
    let parent = build_tx(vec![], 1);
    let orphan = build_tx(vec![(&parent.hash(), 0)], 1);
    let orphan_id = orphan.proposal_short_id();

    service
        .add_orphan(orphan.clone(), 1.into(), MAX_TX_VERIFY_CYCLES + 1)
        .await;
    service
        .verify_queue
        .write()
        .await
        .set_total_tx_size_for_test(256_000_000 - 1);

    let service_clone = service.clone();
    let handle = tokio::spawn(async move {
        service_clone.process_orphan_tx(&parent).await;
    });
    assert!(
        handle.await.is_ok(),
        "full verify queue should not panic while requeueing a high-cycle orphan"
    );

    assert!(service.orphan.read().await.contains_key(&orphan_id));
    assert!(!service.verify_queue.read().await.contains_key(&orphan_id));
}

#[tokio::test]
async fn submit_remote_tx_notifies_relayer_when_verify_queue_is_full() {
    let (service, tx_relay_receiver) = service_with_relay_receiver();
    let tx = build_tx(vec![(&H256([1; 32]).into(), 0)], 1);
    let tx_hash = tx.hash();

    service
        .verify_queue
        .write()
        .await
        .set_total_tx_size_for_test(256_000_000 - 1);

    let ret = service
        .submit_remote_tx(tx, MAX_TX_VERIFY_CYCLES, 1.into())
        .await;

    assert!(matches!(ret, Err(crate::error::Reject::Full(_))));
    match tx_relay_receiver
        .try_recv()
        .expect("expected reject notification")
    {
        TxVerificationResult::Reject { tx_hash: rejected } => {
            assert_eq!(rejected, tx_hash);
        }
        _ => panic!("expected reject notification"),
    }
}

#[tokio::test]
async fn notify_tx_notifies_relayer_when_verify_queue_is_full() {
    let (service, tx_relay_receiver) = service_with_relay_receiver();
    let tx = build_tx(vec![(&H256([1; 32]).into(), 0)], 1);
    let tx_hash = tx.hash();

    service
        .verify_queue
        .write()
        .await
        .set_total_tx_size_for_test(256_000_000 - 1);

    let ret = service.notify_tx(tx).await;

    assert!(matches!(ret, Err(crate::error::Reject::Full(_))));
    match tx_relay_receiver
        .try_recv()
        .expect("expected reject notification")
    {
        TxVerificationResult::Reject { tx_hash: rejected } => {
            assert_eq!(rejected, tx_hash);
        }
        _ => panic!("expected reject notification"),
    }
}
