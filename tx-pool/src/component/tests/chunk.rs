use crate::callback::Callbacks;
use crate::component::RemoteTx;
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
use ckb_network::{Flags, NetworkService, NetworkState, PeerIndex};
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

#[test]
fn verify_queue_preserves_proposal_and_relay_origin() {
    let mut queue = VerifyQueue::new(MAX_TX_VERIFY_CYCLES);
    let local = build_tx(vec![(&H256([1; 32]).into(), 0)], 1);
    let proposal = build_tx(vec![(&H256([2; 32]).into(), 0)], 1);
    let relay = build_tx(vec![(&H256([3; 32]).into(), 0)], 1);
    queue.add_tx(local.clone(), false, None).unwrap();
    queue.add_tx(proposal.clone(), true, None).unwrap();
    queue
        .add_tx(relay.clone(), false, Some(RemoteTx::relay(1.into(), 1)))
        .unwrap();

    let proposed = queue.pop_front(false).unwrap();
    assert_eq!(proposed.tx, proposal);
    assert!(proposed.is_proposal);
    assert!(proposed.remote.is_none());
    let local = queue.remove_tx_by_hash(&local.hash()).unwrap();
    assert!(!local.is_proposal);
    assert!(local.remote.is_none());
    let relayed = queue.pop_front(false).unwrap();
    assert_eq!(relayed.tx, relay);
    assert!(!relayed.is_proposal);
    assert_eq!(relayed.remote, Some(RemoteTx::relay(1.into(), 1)));
}

#[tokio::test]
async fn verify_queue_basic() {
    let tx = TransactionBuilder::default().build();
    let entry = Entry {
        is_proposal: false,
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

    let remote = |cycles| Some(RemoteTx::relay(SessionId::default(), cycles));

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
    let remote = |cycles| Some(RemoteTx::relay(SessionId::default(), cycles));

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
        is_proposal: false,
        tx: TransactionBuilder::default()
            .set_outputs_data(vec![Default::default()])
            .build(),
        remote: Some(RemoteTx::relay(SessionId::new(1), 1)),
    };
    let entry1_id = entry1.tx.proposal_short_id();
    eprintln!("entry1_id: {:?}", entry1_id);
    let entry2 = Entry {
        is_proposal: false,
        tx: TransactionBuilder::default()
            .set_cell_deps(vec![Default::default(), Default::default()])
            .build(),
        remote: Some(RemoteTx::relay(SessionId::new(2), 2)),
    };
    let entry2_id = entry2.tx.proposal_short_id();
    eprintln!("entry2_id: {:?}", entry2_id);
    let entry3 = Entry {
        is_proposal: false,
        tx: TransactionBuilder::default().build(),
        remote: None,
    };
    let entry3_id = entry3.tx.proposal_short_id();
    eprintln!("entry3_id: {:?}", entry3_id);

    let entry4 = Entry {
        is_proposal: false,
        tx: TransactionBuilder::default()
            .set_cell_deps(vec![
                Default::default(),
                Default::default(),
                Default::default(),
            ])
            .build(),
        remote: Some(RemoteTx::relay(SessionId::new(1), 4)),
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

    let removed: std::collections::HashSet<_> = queue
        .remove_txs_by_peer(&SessionId::new(1))
        .into_iter()
        .collect();
    assert_eq!(
        removed,
        [entry1.tx.hash(), entry4.tx.hash()].into_iter().collect()
    );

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
        RocksDB::open_in(&tmp_dir, ckb_db_schema::COLUMNS),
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
    pool.limit_size(&callbacks);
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

    pool.limit_size(&callbacks);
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

pub(super) fn service() -> TxPoolService {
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
async fn worker_keeps_queued_transaction_when_manager_drops_during_lock_wait() {
    let service = service();
    let queue = Arc::clone(&service.verify_queue);
    let tx = build_tx(vec![], 1);
    let id = tx.proposal_short_id();
    queue.write().await.add_tx(tx, false, None).unwrap();
    let guard = queue.read().await;
    let (commands, receiver) = watch::channel(ChunkCommand::Resume);
    let mut manager = VerifyMgr::new(service, receiver, CancellationToken::new());
    commands.send(ChunkCommand::Resume).unwrap();
    {
        let mut run = std::pin::pin!(manager.run());
        assert!(futures_util::poll!(&mut run).is_pending());
    }
    // Tokio's fair lock refuses new readers once the worker is waiting to write.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while queue.try_read().is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let worker = manager.take_worker_handle(0);
    drop(manager);
    drop(guard);
    tokio::time::timeout(std::time::Duration::from_secs(5), worker)
        .await
        .unwrap()
        .unwrap();
    assert!(queue.read().await.contains_key(&id));
}

#[tokio::test]
async fn worker_exits_when_manager_is_dropped_without_shutdown() {
    for status in [ChunkCommand::Resume, ChunkCommand::Suspend] {
        let (commands, receiver) = watch::channel(ChunkCommand::Resume);
        let stop = CancellationToken::new();
        let mut manager = VerifyMgr::new(service(), receiver, stop.clone());
        commands.send(status).unwrap();
        {
            let mut run = std::pin::pin!(manager.run());
            assert!(futures_util::poll!(&mut run).is_pending());
        }
        let worker = manager.take_worker_handle(0);
        drop(manager);
        tokio::time::timeout(std::time::Duration::from_secs(5), worker)
            .await
            .expect("worker remained alive after losing its manager")
            .expect("worker panicked");
        assert!(!stop.is_cancelled());
    }
}

#[tokio::test]
async fn controller_update_between_changed_and_read_is_forwarded_once() {
    let (commands, mut receiver) = watch::channel(ChunkCommand::Resume);
    commands.send(ChunkCommand::Resume).unwrap();
    receiver.changed().await.unwrap();
    commands.send(ChunkCommand::Suspend).unwrap();

    let stop = CancellationToken::new();
    let mut manager = VerifyMgr::new(service(), receiver, stop.clone());
    let mut worker = manager.worker_commands(0);
    manager.forward_latest_command();
    assert_eq!(*worker.borrow_and_update(), ChunkCommand::Suspend);
    {
        let mut run = std::pin::pin!(manager.run());
        assert_manager_idle(run.as_mut()).await;
        assert!(!worker.has_changed().unwrap());
        stop.cancel();
        run.await;
    }
    assert_eq!(manager.command_broadcasts, 2); // Suspend and Stop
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
    use crate::{TxEntry, block_assembler::BlockAssembler, service::BlockAssemblerMessage};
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
    let (result, _) = service.submit_entry(old_tip, entry).await;
    result.unwrap();
    assert!(service.tx_pool.read().await.pool_map.has_proposed(&id));
    assert_eq!(
        receiver.try_recv().unwrap(),
        BlockAssemblerMessage::Proposed
    );
    assert!(receiver.is_empty());
}

#[tokio::test]
async fn queue_capacity_wakes_ready_orphans_without_another_parent_notification() {
    for declared_cycles in [None, Some(MAX_TX_VERIFY_CYCLES + 1)] {
        let service = service();
        let parent = build_tx(vec![], 1);
        let child = build_tx(vec![(&parent.hash(), 0)], 1);
        let filler = build_tx(vec![(&H256([42; 32]).into(), 0)], 6);
        let origin = RemoteTx {
            peer: 3.into(),
            declared_cycles,
        };
        service
            .submit_remote_tx(filler.clone(), 1, 5.into())
            .await
            .unwrap();
        service
            .add_orphan(child.clone(), origin, parent.output_pts()[0].clone())
            .await;
        service
            .verify_queue
            .write()
            .await
            .set_total_tx_size_for_test(256_000_000 - 1);
        service.process_orphan_tx(&parent).await;
        let mut queue = service.verify_queue.write().await;
        assert!(queue.orphans.get_by_tx_hash(&child.hash()).is_some());
        assert!(queue.get_tx_by_hash(&child.hash()).is_none());
        assert_eq!(queue.pop_front(false).unwrap().tx, filler);
        let retry = queue.pop_front(false).unwrap();
        assert_eq!(retry.tx, child);
        assert_eq!(retry.remote, Some(origin));
        assert_eq!(retry.is_proposal, declared_cycles.is_none());
        assert_eq!(queue.orphans.len(), 0);
    }
}

#[tokio::test]
async fn clearing_or_banning_discards_ready_orphans_before_refilling() {
    for clear in [false, true] {
        let (service, results) = service_with_relay_receiver();
        let peer = 3.into();
        let parent = build_tx(vec![], 1);
        let missing = parent.output_pts()[0].clone();
        let ready = build_tx(vec![(&parent.hash(), 0)], 1);
        let other = build_tx(vec![(&parent.hash(), 0)], 2);
        let still_missing = build_tx(vec![(&H256([8; 32]).into(), 0)], 1);
        let filler = build_tx(vec![(&H256([7; 32]).into(), 0)], 8);
        let mut queue = service.verify_queue.write().await;
        queue
            .add_tx(filler, false, Some(RemoteTx::relay(peer, 1)))
            .unwrap();
        queue.set_total_tx_size_for_test(256_000_000 - 1);
        for (tx, sender) in [(&ready, peer), (&other, 4.into())] {
            queue
                .orphans
                .add_orphan_tx(tx.clone(), RemoteTx::relay(sender, 1), missing.clone());
            queue.retry_orphan(&tx.proposal_short_id(), &missing, None);
        }
        queue.orphans.add_orphan_tx(
            still_missing.clone(),
            RemoteTx::relay(peer, 1),
            still_missing.input_pts_iter().next().unwrap(),
        );
        if clear {
            queue.clear();
            assert!(queue.is_empty());
            assert_eq!(queue.orphans.len(), 1);
            assert!(
                queue
                    .orphans
                    .get_by_tx_hash(&still_missing.hash())
                    .is_some()
            );
        } else {
            drop(queue);
            let malformed = TransactionBuilder::default().build();
            assert!(
                service
                    .notify_tx(malformed, Some(peer))
                    .await
                    .unwrap_err()
                    .is_malformed_tx()
            );
            let refetched: std::collections::HashSet<_> = results
                .try_iter()
                .filter_map(|result| match result {
                    TxVerificationResult::Refetch { tx_hash } => Some(tx_hash),
                    _ => None,
                })
                .collect();
            assert!(refetched.contains(&ready.hash()));
            assert!(refetched.contains(&still_missing.hash()));
            queue = service.verify_queue.write().await;
            assert_eq!(queue.pop_front(false).unwrap().tx, other);
            assert!(queue.is_empty());
            assert_eq!(queue.orphans.len(), 0);
        }
    }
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

    let ret = service.notify_tx(tx, None).await;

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
async fn interrupted_relay_and_proposal_verification_releases_without_recording() {
    let (service, receiver) = service_with_relay_receiver();
    let snapshot = service.tx_pool.read().await.cloned_snapshot();
    let tx = build_tx(vec![(&H256([1; 32]).into(), 0)], 1);
    let tmp = tempfile::tempdir().unwrap();
    service.tx_pool.write().await.recent_reject =
        Some(crate::component::recent_reject::RecentReject::build(tmp.path(), 1, 10, -1).unwrap());
    for reject in [
        crate::error::Reject::ExcessiveVerifyTime,
        crate::error::Reject::Verification(
            ckb_script::ScriptError::Interrupts.unknown_source().into(),
        ),
    ] {
        for remote in [Some(RemoteTx::relay(1.into(), 1)), None] {
            service
                .after_process(tx.clone(), remote, &snapshot, &Err(reject.clone()))
                .await;
            assert!(matches!(
                receiver
                    .try_recv()
                    .expect("interrupted verification must release the known marker"),
                TxVerificationResult::Reject { tx_hash } if tx_hash == tx.hash()
            ));
        }
    }
    assert!(receiver.try_recv().is_err(), "one completion per attempt");
    let pool = service.tx_pool.read().await;
    let recent = pool.recent_reject.as_ref().unwrap();
    assert!(recent.get(&tx.hash()).unwrap().is_none());
    assert_eq!(recent.get_estimate_total_keys_num(), 0);
}

#[tokio::test]
async fn notify_tx_from_remote_peer_bans_its_malformed_tx_and_drops_its_queued_txs() {
    let (service, _tx_relay_receiver) = service_with_relay_receiver();
    let peer: PeerIndex = 1.into();

    // A tx supplied by `peer` is waiting in the verify queue.
    let queued = build_tx(vec![(&H256([2; 32]).into(), 0)], 1);
    let queued_id = queued.proposal_short_id();
    assert!(
        service
            .submit_remote_tx(queued, MAX_TX_VERIFY_CYCLES, peer)
            .await
            .is_ok()
    );
    assert!(service.verify_queue.read().await.contains_key(&queued_id));

    // A malformed tx supplied by the same peer is attributed to it: the peer
    // is penalized and its queued txs are removed.
    let malformed = TransactionBuilder::default().build();
    let ret = service.notify_tx(malformed, Some(peer)).await;
    assert!(matches!(ret, Err(ref reject) if reject.is_malformed_tx()));
    assert!(!service.verify_queue.read().await.contains_key(&queued_id));
}

#[tokio::test]
async fn worker_attributes_proposal_script_rejection_to_its_sender() {
    use crate::verify_mgr::VerifyMgr;
    use ckb_stop_handler::CancellationToken;
    use ckb_types::{
        core::Capacity,
        packed::{CellInput, CellOutput, OutPoint},
        prelude::*,
    };

    let service = service();
    let peer: PeerIndex = 1.into();
    let output = CellOutput::new_builder()
        .capacity(Capacity::bytes(100).unwrap())
        .build();
    let funding = TransactionBuilder::default()
        .output(output.clone())
        .output_data(ckb_types::bytes::Bytes::new())
        .build();
    service
        .tx_pool
        .write()
        .await
        .add_pending(crate::TxEntry::dummy_resolve(
            funding.clone(),
            0,
            Capacity::zero(),
            1,
        ))
        .unwrap();
    let tx = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::new(funding.hash(), 0), 0))
        .output(output)
        .output_data(ckb_types::bytes::Bytes::new())
        .build();
    // The input resolves, but its lock script has no matching cell dep.
    let reject = service.test_accept_tx(tx.clone()).await.unwrap_err();
    assert!(
        matches!(reject, crate::error::Reject::Verification(ref error) if error.kind() == ckb_error::ErrorKind::Script),
        "{reject:?}"
    );
    assert!(service.notify_tx(tx, Some(peer)).await.unwrap());

    let same_peer = build_tx(vec![(&H256([2; 32]).into(), 0)], 1);
    let other_peer = build_tx(vec![(&H256([3; 32]).into(), 0)], 1);
    service
        .submit_remote_tx(same_peer.clone(), 1, peer)
        .await
        .unwrap();
    service
        .submit_remote_tx(other_peer.clone(), 1, 2.into())
        .await
        .unwrap();

    let stop = CancellationToken::new();
    let (_commands, rx) = watch::channel(ckb_script::ChunkCommand::Resume);
    let mut mgr = VerifyMgr::new(service.clone(), rx, stop.clone());
    let worker = tokio::spawn(async move { mgr.run().await });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while service
            .verify_queue
            .read()
            .await
            .orphans
            .get(&other_peer.proposal_short_id())
            .is_none()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    stop.cancel();
    worker.await.unwrap();
    assert!(
        !service
            .verify_queue
            .read()
            .await
            .contains_key(&same_peer.proposal_short_id())
    );
    assert!(
        service
            .verify_queue
            .read()
            .await
            .orphans
            .get(&same_peer.proposal_short_id())
            .is_none()
    );
}

async fn insert_pending(service: &TxPoolService, tx: ckb_types::core::TransactionView) {
    let entry = crate::TxEntry::dummy_resolve(tx, 0, ckb_types::core::Capacity::zero(), 1);
    service.tx_pool.write().await.add_pending(entry).unwrap();
}

#[tokio::test]
async fn duplicate_notifications_use_the_full_pool_hash() {
    use ckb_types::{packed::Byte32, prelude::*};
    let (service, results) = service_with_relay_receiver();
    let tx = build_tx(vec![(&H256([1; 32]).into(), 0)], 1);
    let mut other_hash = tx.hash().as_slice().to_vec();
    other_hash[31] ^= 1;
    let other = tx
        .clone()
        .fake_hash(Byte32::from_slice(&other_hash).unwrap());
    assert_eq!(tx.proposal_short_id(), other.proposal_short_id());
    let peer = 1.into();
    for orphaned in [false, true] {
        if orphaned {
            service
                .add_orphan(
                    tx.clone(),
                    RemoteTx::relay(peer, 1),
                    tx.input_pts_iter().next().unwrap(),
                )
                .await;
        } else {
            service.notify_tx(tx.clone(), Some(peer)).await.unwrap();
        }
        for candidate in [&tx, &other] {
            assert!(matches!(
                service.notify_tx(candidate.clone(), Some(peer)).await,
                Err(crate::error::Reject::Duplicated(_))
            ));
            if candidate.hash() != tx.hash() {
                assert!(
                    matches!(results.try_recv(), Ok(TxVerificationResult::Reject { tx_hash }) if tx_hash == candidate.hash())
                );
            }
            assert!(results.is_empty());
        }
        assert!(service.remove_tx(tx.hash()).await);
    }
    insert_pending(&service, tx.clone()).await;

    for peer in [None, Some(1.into())] {
        for candidate in [&tx, &other] {
            service.notify_tx(candidate.clone(), peer).await.unwrap();
            let entry = service.verify_queue.write().await.pop_front(false).unwrap();
            let (result, snapshot) = service
                ._process_tx(entry.tx.clone(), None, None, None)
                .await
                .unwrap();
            assert!(matches!(result, Err(crate::error::Reject::Duplicated(_))));
            service
                .after_process(entry.tx, entry.remote, &snapshot, &result)
                .await;
            if candidate.hash() != tx.hash() && peer.is_some() {
                assert!(
                    matches!(results.try_recv(), Ok(TxVerificationResult::Reject { tx_hash }) if tx_hash == candidate.hash())
                );
            } else if candidate.hash() == tx.hash() && peer.is_none() {
                assert!(
                    matches!(results.try_recv(), Ok(TxVerificationResult::Ok { original_peer: None, tx_hash }) if tx_hash == tx.hash())
                );
            }
            assert!(results.is_empty());
        }
    }
}

#[tokio::test]
async fn missing_proposal_retries_when_each_parent_arrives() {
    let (service, results) = service_with_relay_receiver();
    let first = build_tx(vec![], 1);
    let second = build_tx(vec![], 2);
    let child = build_tx(vec![(&first.hash(), 0), (&second.hash(), 0)], 1);
    let peer = 3.into();
    service.notify_tx(child.clone(), Some(peer)).await.unwrap();

    for parent in [&first, &second] {
        let entry = service.verify_queue.write().await.pop_front(false).unwrap();
        let (result, snapshot) = service
            ._process_tx(entry.tx.clone(), None, None, None)
            .await
            .unwrap();
        assert!(
            matches!(&result, Err(crate::error::Reject::Resolve(ckb_types::core::error::OutPointError::Unknown(point))) if point.tx_hash() == parent.hash())
        );
        service
            .after_process(entry.tx, entry.remote, &snapshot, &result)
            .await;
        assert!(
            matches!(results.try_recv(), Ok(TxVerificationResult::UnknownParents { peer: sender, .. }) if sender == peer)
        );
        insert_pending(&service, parent.clone()).await;

        let queue = service.verify_queue.read().await;
        let retry = service.process_orphan_tx(parent);
        tokio::pin!(retry);
        assert!(futures_util::poll!(&mut retry).is_pending());
        assert!(queue.get_tx_by_hash(&child.hash()).is_none());
        drop(queue);
        retry.await;
    }

    let retry = service.verify_queue.write().await.pop_front(false).unwrap();
    assert_eq!(retry.tx, child);
    assert!(retry.is_proposal);
    assert_eq!(
        retry.remote,
        Some(RemoteTx {
            peer,
            declared_cycles: None
        })
    );
    assert_eq!(service.verify_queue.read().await.orphans.len(), 0);
}

#[tokio::test]
async fn parent_accepted_before_orphan_registration_wakes_the_retry() {
    let (service, _) = service_with_relay_receiver();
    let parent = build_tx(vec![], 1);
    let child = build_tx(vec![(&parent.hash(), 0)], 1);
    service
        .notify_tx(child.clone(), Some(3.into()))
        .await
        .unwrap();
    let entry = service.verify_queue.write().await.pop_front(false).unwrap();
    let (result, snapshot) = service
        ._process_tx(entry.tx.clone(), None, None, None)
        .await
        .unwrap();
    assert!(matches!(
        result,
        Err(crate::error::Reject::Resolve(
            ckb_types::core::error::OutPointError::Unknown(_)
        ))
    ));
    insert_pending(&service, parent.clone()).await;
    service.process_orphan_tx(&parent).await;
    service
        .after_process(entry.tx, entry.remote, &snapshot, &result)
        .await;
    assert!(
        service
            .verify_queue
            .read()
            .await
            .get_tx_by_hash(&child.hash())
            .is_some()
    );
    assert_eq!(service.verify_queue.read().await.orphans.len(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proposal_requests_and_resolves_missing_cell_deps() {
    for grouped in [false, true] {
        use ckb_types::core::error::OutPointError;
        use ckb_types::{
            bytes::Bytes,
            core::{Capacity, DepType, ScriptHashType},
            packed::{CellDep, CellInput, CellOutput, OutPoint, OutPointVec, Script},
            prelude::*,
        };
        let (service, results) = service_with_relay_receiver();
        let binary =
            Bytes::from_static(include_bytes!("../../../../script/testdata/always_success"));
        let lock = Script::new_builder()
            .code_hash(CellOutput::calc_data_hash(&binary))
            .hash_type(ScriptHashType::Data)
            .build();
        let spendable = CellOutput::new_builder()
            .capacity(Capacity::bytes(1000).unwrap())
            .lock(lock)
            .build();
        let code_cell = CellOutput::new_builder()
            .capacity(Capacity::bytes(100_000).unwrap())
            .build();
        let source = TransactionBuilder::default()
            .output(spendable.clone())
            .output_data(Bytes::new())
            .build();
        let dep = TransactionBuilder::default()
            .output(code_cell)
            .output_data(binary)
            .build();
        let missing = OutPoint::new(dep.hash(), 0);
        let dependency = if grouped {
            let members = OutPointVec::new_builder()
                .push(missing.clone())
                .build()
                .as_bytes();
            let group = TransactionBuilder::default()
                .output(
                    CellOutput::new_builder()
                        .capacity(Capacity::bytes(500).unwrap())
                        .build(),
                )
                .output_data(members)
                .build();
            let group_point = OutPoint::new(group.hash(), 0);
            insert_pending(&service, group).await;
            CellDep::new_builder()
                .out_point(group_point)
                .dep_type(DepType::DepGroup)
                .build()
        } else {
            CellDep::new_builder().out_point(missing.clone()).build()
        };
        let child = TransactionBuilder::default()
            .input(CellInput::new(OutPoint::new(source.hash(), 0), 0))
            .cell_dep(dependency)
            .output(spendable)
            .output_data(Bytes::new())
            .build();
        let expected_parents = std::collections::HashSet::from([source.hash(), dep.hash()]);
        insert_pending(&service, source).await;
        service
            .notify_tx(child.clone(), Some(3.into()))
            .await
            .unwrap();
        let entry = service.verify_queue.write().await.pop_front(false).unwrap();
        let (result, snapshot) = service
            ._process_tx(entry.tx.clone(), None, None, None)
            .await
            .unwrap();
        assert!(
            matches!(&result, Err(crate::error::Reject::Resolve(OutPointError::Unknown(point))) if point == &missing),
            "{result:?}"
        );
        service
            .after_process(entry.tx, entry.remote, &snapshot, &result)
            .await;
        let TxVerificationResult::UnknownParents { parents, .. } = results.try_recv().unwrap()
        else {
            panic!("expected missing parent notification");
        };
        assert!(
            service
                .verify_queue
                .read()
                .await
                .orphans
                .get_by_tx_hash(&child.hash())
                .is_some()
        );
        insert_pending(&service, dep.clone()).await;
        service.process_orphan_tx(&dep).await;

        assert_eq!(parents, expected_parents);
        let retry = service.verify_queue.write().await.pop_front(false).unwrap();
        assert_eq!(retry.tx, child);
        let (result, snapshot) = service
            ._process_tx(retry.tx.clone(), None, None, None)
            .await
            .unwrap();
        result.as_ref().unwrap();
        service
            .after_process(retry.tx, retry.remote, &snapshot, &result)
            .await;
        assert!(
            service
                .tx_pool
                .read()
                .await
                .pool_map
                .get_by_tx_hash(&child.hash())
                .is_some()
        );
    }
}

#[tokio::test]
async fn remove_transaction_during_orphan_promotion() {
    let service = service();
    let parent = build_tx(vec![], 1);
    let child = build_tx(vec![(&parent.hash(), 0)], 1);
    service
        .add_orphan(
            child.clone(),
            RemoteTx {
                peer: 3.into(),
                declared_cycles: None,
            },
            parent.output_pts()[0].clone(),
        )
        .await;
    let queue = service.verify_queue.read().await;
    let transfer = service.process_orphan_tx(&parent);
    tokio::pin!(transfer);
    assert!(futures_util::poll!(&mut transfer).is_pending());
    let remove = service.remove_tx(child.hash());
    tokio::pin!(remove);
    assert!(futures_util::poll!(&mut remove).is_pending());
    drop(queue);
    transfer.await;
    assert!(remove.await);
    assert!(
        service
            .verify_queue
            .read()
            .await
            .pending_tx(&child.proposal_short_id())
            .is_none()
    );
}

#[tokio::test]
async fn attached_cellbase_wakes_a_waiting_proposal() {
    let service = service();
    let block = service.consensus.genesis_block().clone();
    let cellbase = block.transaction(0).unwrap();
    let child = build_tx(vec![(&cellbase.hash(), 0)], 1);
    service
        .add_orphan(
            child.clone(),
            RemoteTx {
                peer: 1.into(),
                declared_cycles: None,
            },
            cellbase.output_pts()[0].clone(),
        )
        .await;
    let snapshot = service.tx_pool.read().await.cloned_snapshot();
    service
        .update_tx_pool_for_reorg(
            Default::default(),
            [block].into(),
            Default::default(),
            snapshot,
        )
        .await;
    let retry = service.verify_queue.write().await.pop_front(false).unwrap();
    assert_eq!(retry.tx, child);
    assert!(retry.is_proposal);
}

#[tokio::test]
async fn direct_orphan_retry_registers_the_next_missing_input() {
    let (service, results) = service_with_relay_receiver();
    let first = build_tx(vec![], 1);
    let second = build_tx(vec![], 2);
    let child = build_tx(vec![(&first.hash(), 0), (&second.hash(), 0)], 1);
    let remote = RemoteTx::relay(3.into(), 1);
    let parents_to_fetch = std::collections::HashSet::from([first.hash(), second.hash()]);
    let result = service.process_tx(child.clone(), Some(remote)).await;
    assert!(matches!(
        result,
        Err(crate::error::Reject::Resolve(
            ckb_types::core::error::OutPointError::Unknown(_)
        ))
    ));
    assert!(
        matches!(results.try_recv(), Ok(TxVerificationResult::UnknownParents{parents, ..}) if parents == parents_to_fetch)
    );
    insert_pending(&service, first.clone()).await;
    service.process_orphan_tx(&first).await;
    assert!(
        matches!(results.try_recv(), Ok(TxVerificationResult::UnknownParents{parents, ..}) if parents == parents_to_fetch)
    );
    let queue = service.verify_queue.read().await;
    assert!(queue.is_empty());
    assert_eq!(
        queue
            .orphans
            .get_by_tx_hash(&child.hash())
            .unwrap()
            .missing
            .as_ref(),
        Some(&second.output_pts()[0])
    );
}
