use crate::callback::Callbacks;
use crate::component::RemoteTx;
use crate::component::orphan::OrphanPool;
use crate::component::tests::util::build_tx;
use crate::component::verify_queue::{Entry, VerifyQueue};
use crate::pool::TxPool;
use crate::service::{TxPoolService, TxVerificationResult};
use ckb_app_config::{NetworkConfig, TxPoolConfig};
use ckb_async_runtime::new_background_runtime;
use ckb_chain_spec::consensus::{Consensus, ConsensusBuilder};
use ckb_db::RocksDB;
use ckb_fee_estimator::FeeEstimator;
use ckb_network::SessionId;
use ckb_network::network::TransportType;
use ckb_network::{Flags, NetworkService, NetworkState, PeerIndex};
use ckb_snapshot::Snapshot;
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

    queue.remove_txs_by_peer(&SessionId::new(1));

    assert!(!queue.contains_key(&entry1_id));
    assert!(!queue.contains_key(&entry4_id));
    assert!(queue.contains_key(&entry2_id));
    assert!(queue.contains_key(&entry3_id));
}

fn tx_pool_config() -> TxPoolConfig {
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

fn snapshot(consensus: Arc<Consensus>) -> Arc<Snapshot> {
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

#[tokio::test]
async fn process_orphan_tx_keeps_high_cycle_orphan_when_verify_queue_is_full() {
    let service = service();
    let parent = build_tx(vec![], 1);
    let orphan = build_tx(vec![(&parent.hash(), 0)], 1);
    let orphan_id = orphan.proposal_short_id();

    service
        .add_orphan(
            orphan.clone(),
            RemoteTx::relay(1.into(), MAX_TX_VERIFY_CYCLES + 1),
        )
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
                receiver.try_recv().expect("interrupted verification must release the known marker"),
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
        while !service
            .orphan
            .read()
            .await
            .contains_key(&other_peer.proposal_short_id())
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
        !service
            .orphan
            .read()
            .await
            .contains_key(&same_peer.proposal_short_id())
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
                .add_orphan(tx.clone(), RemoteTx::relay(peer, 1))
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

        let orphans = service.orphan.read().await;
        let retry = service.process_orphan_tx(parent);
        tokio::pin!(retry);
        assert!(futures_util::poll!(&mut retry).is_pending());
        assert!(
            service
                .verify_queue
                .read()
                .await
                .get_tx_by_hash(&child.hash())
                .is_none()
        );
        drop(orphans);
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
    assert!(service.orphan.read().await.is_empty());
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
    assert!(crate::util::is_missing_input(result.as_ref().unwrap_err()));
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
    assert!(service.orphan.read().await.is_empty());
}
