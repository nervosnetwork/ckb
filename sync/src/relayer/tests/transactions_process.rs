use super::helper::{self, MockProtocolContext};
use crate::Relayer;
use crate::relayer::transaction_hashes_process::TransactionHashesProcess;
use crate::relayer::transactions_process::TransactionsProcess;
use crate::types::UnknownTxHashPriority;
use ckb_constant::sync::RETRY_ASK_TX_TIMEOUT_INCREASE;
use ckb_network::{CKBProtocolContext, SupportProtocols};
use ckb_shared::SharedBuilder;
use ckb_store::ChainStore;
use ckb_types::{
    core::{TransactionBuilder, TransactionView, tx_pool::TxStatus},
    packed::{self, Byte32, CellInput},
    prelude::*,
};
use std::collections::HashSet;
use std::sync::{Arc, Barrier, mpsc};
use std::time::{Duration, Instant};

const POOL_CAPACITY: usize = 512;

fn fill_slots(relayer: &Relayer, count: usize) {
    let controller = relayer.shared().shared().tx_pool_controller();
    for _ in 0..count {
        controller.notify_txs(vec![]).unwrap();
    }
}

fn assert_full(relayer: &Relayer) {
    let controller = relayer.shared().shared().tx_pool_controller();
    let error = controller.notify_txs(vec![]).unwrap_err();
    assert!(
        error.to_string().contains("no available capacity"),
        "{error}"
    );
}

fn announce(relayer: &Relayer, txs: &[&TransactionView]) -> HashSet<Byte32> {
    let peer = 1.into();
    let state = relayer.shared().state();
    state.peers().relay_connected(peer);
    let announcement = packed::RelayTransactionHashes::new_builder()
        .tx_hashes(txs.iter().map(|tx| tx.hash()).collect::<Vec<_>>())
        .build();
    assert!(
        TransactionHashesProcess::new(announcement.as_reader(), relayer, peer)
            .execute()
            .is_ok()
    );
    // Requests become due strictly after their registration timestamp.
    let registered = Instant::now();
    wait_until("request clock tick", || Instant::now() > registered);
    state
        .pop_ask_for_txs()
        .remove(&peer)
        .unwrap_or_default()
        .into_iter()
        .collect()
}

fn reply(relayer: &Relayer, txs: &[(&TransactionView, u64)]) {
    let message = packed::RelayTransactions::new_builder()
        .transactions(
            txs.iter()
                .map(|(tx, cycles)| {
                    packed::RelayTransaction::new_builder()
                        .transaction(tx.data())
                        .cycles(*cycles)
                        .build()
                })
                .collect::<Vec<_>>(),
        )
        .build();
    let context = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    assert!(
        TransactionsProcess::new(message.as_reader(), relayer, context, 1.into())
            .execute()
            .is_ok()
    );
}

fn wait_until(description: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {description}"
        );
        std::thread::yield_now();
    }
}

fn tx(index: u32) -> TransactionView {
    TransactionBuilder::default().version(index).build()
}

#[test]
fn relay_requests_tx_again_after_closed_pool_submission() {
    let (_chain, relayer, _, ()) = helper::build_chain_with_pool(0, |_, _| ());
    let tx = tx(1);
    let state = relayer.shared().state();
    let controller = relayer.shared().shared().tx_pool_controller();
    assert!(
        controller
            .notify_txs(vec![])
            .unwrap_err()
            .to_string()
            .contains("closed")
    );
    assert_eq!(announce(&relayer, &[&tx]), HashSet::from([tx.hash()]));
    reply(&relayer, &[(&tx, 0)]);
    wait_until("closed submission", || {
        state.unknown_tx_hashes().get_priority(&tx.hash()).is_none()
    });
    assert!(!state.already_known_tx(&tx.hash()));
    assert_eq!(announce(&relayer, &[&tx]), HashSet::from([tx.hash()]));
}

#[test]
fn lost_acknowledgement_keeps_admitted_tx_known_and_continues_batch() {
    let (_chain, relayer, _, pool) = helper::build_chain_with_pool(0, |pool, _| pool);
    fill_slots(&relayer, POOL_CAPACITY - 1);
    let state = relayer.shared().state();
    let (first, second, other) = (tx(1), tx(2), tx(3));
    assert_eq!(
        announce(&relayer, &[&first, &second]),
        HashSet::from([first.hash(), second.hash()])
    );
    reply(&relayer, &[(&first, 0), (&second, 0)]);
    // The pool cannot acknowledge the first transaction. Both admission
    // locks must be free for an unrelated announcement before we drop it.
    let (done, result) = mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            wait_until("last slot occupied", || {
                state.already_known_tx(&first.hash())
            });
            assert_full(&relayer);
            assert!(
                state
                    .unknown_tx_hashes()
                    .get_priority(&second.hash())
                    .is_some()
            );
            done.send(announce(&relayer, &[&other])).unwrap();
        });
        let requests = result.recv_timeout(Duration::from_secs(10));
        drop(pool);
        assert_eq!(requests.unwrap(), HashSet::from([other.hash()]));
    });
    wait_until("second submission", || {
        state
            .unknown_tx_hashes()
            .get_priority(&second.hash())
            .is_none()
    });
    assert!(state.already_known_tx(&first.hash()));
    assert!(!state.already_known_tx(&second.hash()));
    assert_eq!(
        announce(&relayer, &[&first, &second]),
        HashSet::from([second.hash()])
    );
}

#[test]
fn relay_requests_tx_again_after_full_pool_submission() {
    let (_chain, relayer, dep, pool) = helper::build_chain_with_pool(2, |pool, _| pool);
    let shared = relayer.shared().shared();
    let controller = shared.tx_pool_controller();
    let state = relayer.shared().state();
    // Spend distinct cellbases so both transactions can be pending together.
    let first = helper::new_transaction(&relayer, 1, &dep);
    let store = shared.store();
    let block = store.get_block(&store.get_block_hash(1).unwrap()).unwrap();
    let input = block.transactions()[0].output_pts()[0].clone();
    let second = helper::new_transaction(&relayer, 2, &dep)
        .as_advanced_builder()
        .set_inputs(vec![CellInput::new(input, 0)])
        .build();
    let hashes = HashSet::from([first.hash(), second.hash()]);
    fill_slots(&relayer, POOL_CAPACITY);
    assert_full(&relayer);
    assert_eq!(announce(&relayer, &[&first, &second]), hashes);
    reply(&relayer, &[(&first, 0), (&second, 0)]);
    wait_until("full batch consumed", || {
        state.unknown_tx_hashes().is_empty()
    });
    assert!(hashes.iter().all(|hash| !state.already_known_tx(hash)));

    pool.start(helper::dummy_network(shared));
    // The two blocks were built before the service started receiving chain updates.
    controller
        .update_tx_pool_for_reorg(
            Default::default(),
            Default::default(),
            Default::default(),
            shared.cloned_snapshot(),
        )
        .unwrap();
    wait_until("pool caught up", || {
        controller
            .get_tx_pool_info()
            .is_ok_and(|info| info.tip_number == 2)
    });
    let cycles = |tx: &TransactionView| {
        controller
            .test_accept_tx(tx.clone())
            .unwrap()
            .unwrap()
            .cycles
    };
    let batch = [(&first, cycles(&first)), (&second, cycles(&second))];
    assert_eq!(announce(&relayer, &[&first, &second]), hashes);
    reply(&relayer, &batch);
    for (tx, expected) in batch {
        wait_until("retransmission pending", || {
            controller.get_tx_status(tx.hash()).unwrap().unwrap()
                == (TxStatus::Pending, Some(expected))
        });
        assert!(state.already_known_tx(&tx.hash()));
    }
}

// Queue replies without polling their spawned tasks until the test changes request state.
fn deferred_pool() -> (
    tokio::runtime::Runtime,
    ckb_chain::ChainServiceScope,
    Relayer,
    ckb_tx_pool::TxPoolServiceBuilder,
) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let handle = ckb_async_runtime::Handle::new(runtime.handle().clone(), None);
    let builder = SharedBuilder::with_temp_db().async_handle(handle);
    let (chain, relayer, _, pool) = helper::build_chain_with_builder(0, builder, |pool, _| pool);
    (runtime, chain, relayer, pool)
}

fn drive_until(runtime: &tokio::runtime::Runtime, ready: impl Fn() -> bool) {
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !ready() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("submission did not make progress");
    });
}

#[test]
fn concurrent_replies_admit_a_duplicate_only_once() {
    let (runtime, _chain, relayer, _pool) = deferred_pool();
    let (duplicate, a, b) = (tx(1), tx(2), tx(3));
    assert_eq!(announce(&relayer, &[&duplicate, &a, &b]).len(), 3);
    // Both batches pass the initial filter. The winner waits on the duplicate's
    // receipt. Only the other batch can reach its second transaction.
    reply(&relayer, &[(&duplicate, 0), (&a, 0)]);
    reply(&relayer, &[(&duplicate, 0), (&b, 0)]);
    let state = relayer.shared().state();
    drive_until(&runtime, || {
        state.already_known_tx(&a.hash()) || state.already_known_tx(&b.hash())
    });
    assert!(state.already_known_tx(&duplicate.hash()));
    assert_ne!(
        state.already_known_tx(&a.hash()),
        state.already_known_tx(&b.hash())
    );
    fill_slots(&relayer, POOL_CAPACITY - 2);
    assert_full(&relayer);
}

#[test]
fn deferred_reply_rechecks_request_owner_expiration_and_known_state() {
    let (runtime, _chain, relayer, _pool) = deferred_pool();
    let (rotated, expired, known, live) = (tx(1), tx(2), tx(3), tx(4));
    assert_eq!(
        announce(&relayer, &[&rotated, &expired, &known, &live]).len(),
        4
    );
    reply(
        &relayer,
        &[(&rotated, 0), (&expired, 0), (&known, 0), (&live, 0)],
    );
    let state = relayer.shared().state();
    let old = Instant::now() - RETRY_ASK_TX_TIMEOUT_INCREASE - Duration::from_secs(1);
    let mut priority = UnknownTxHashPriority::for_test(1.into(), old, true);
    priority.push_peer(2.into());
    state.unknown_tx_hashes().push(rotated.hash(), priority);
    state.unknown_tx_hashes().push(
        expired.hash(),
        UnknownTxHashPriority::for_test(1.into(), old, true),
    );
    assert_eq!(
        state.pop_ask_for_txs().get(&2.into()),
        Some(&vec![rotated.hash()])
    );
    // Keep the request in place so the known guard is tested independently.
    state.tx_filter().insert(known.hash());
    drive_until(&runtime, || state.already_known_tx(&live.hash()));
    assert_eq!(
        state
            .unknown_tx_hashes()
            .get_priority(&rotated.hash())
            .unwrap()
            .requesting_peer(),
        Some(2.into())
    );
    assert!(
        state
            .unknown_tx_hashes()
            .get_priority(&expired.hash())
            .is_none()
    );
    assert!(!state.already_known_tx(&rotated.hash()));
    assert!(!state.already_known_tx(&expired.hash()));
    assert!(state.already_known_tx(&known.hash()));
    fill_slots(&relayer, POOL_CAPACITY - 1);
    assert_full(&relayer);
}

#[test]
fn rejected_cycles_allow_reannouncement_with_correct_cycles() {
    let (_chain, relayer, dep) = helper::build_chain(2);
    let tx = helper::new_transaction(&relayer, 1, &dep);
    let state = relayer.shared().state();
    let shared = relayer.shared().shared();
    let controller = shared.tx_pool_controller();
    wait_until("pool caught up", || {
        controller
            .get_tx_pool_info()
            .is_ok_and(|info| info.tip_number == 2)
    });
    let cycles = controller
        .test_accept_tx(tx.clone())
        .unwrap()
        .unwrap()
        .cycles;
    let mut context = MockProtocolContext::new(SupportProtocols::RelayV3);
    context.relay_peers.push(1.into());
    let context: Arc<dyn CKBProtocolContext + Sync> = Arc::new(context);
    assert_eq!(announce(&relayer, &[&tx]), HashSet::from([tx.hash()]));
    reply(&relayer, &[(&tx, cycles + 1)]);
    wait_until("wrong-cycle submission", || {
        state.already_known_tx(&tx.hash())
    });
    wait_until("reject clears known flag", || {
        shared
            .async_handle()
            .block_on(relayer.send_bulk_of_tx_hashes(&context));
        !state.already_known_tx(&tx.hash())
    });
    assert_eq!(announce(&relayer, &[&tx]), HashSet::from([tx.hash()]));
    reply(&relayer, &[(&tx, cycles)]);
    wait_until("corrected submission pending", || {
        controller.get_tx_status(tx.hash()).unwrap().unwrap() == (TxStatus::Pending, Some(cycles))
    });
    assert!(state.already_known_tx(&tx.hash()));
}

#[test]
fn concurrent_reply_filtering_and_known_updates_make_progress() {
    // A stuck worker must not keep a live chain controller open during teardown.
    let (shared, _) = crate::tests::util::build_chain(0);
    let relayer = Arc::new(Relayer::new(
        ckb_chain::ChainController::faux(),
        Arc::new(shared),
    ));
    let start = Arc::new(Barrier::new(3));
    let (done, completed) = mpsc::channel();
    let mut threads = Vec::new();
    for operation in 0..3 {
        let relayer = Arc::clone(&relayer);
        let start = Arc::clone(&start);
        let done = done.clone();
        threads.push(std::thread::spawn(move || {
            let tx = tx(1);
            let state = relayer.shared().state();
            start.wait();
            for _ in 0..500 {
                match operation {
                    0 => reply(&relayer, &[(&tx, 0)]),
                    1 => {
                        state.mark_as_known_txs(std::iter::once(tx.hash()));
                        state.remove_from_known_txs(&tx.hash());
                    }
                    _ => {
                        state.pop_ask_for_txs();
                    }
                }
            }
            done.send(()).unwrap();
        }));
    }
    drop(done);
    for _ in &threads {
        completed
            .recv_timeout(Duration::from_secs(10))
            .expect("possible relay lock-order deadlock");
    }
    for thread in threads {
        thread.join().unwrap();
    }
}
