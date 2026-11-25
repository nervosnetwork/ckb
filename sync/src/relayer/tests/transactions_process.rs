use crate::relayer::MAX_RELAY_TXS_NUM_PER_BATCH;
use crate::relayer::Relayer;
use crate::relayer::tests::helper::{MockProtocolContext, build_chain, new_transaction};
use crate::relayer::transaction_hashes_process::TransactionHashesProcess;
use crate::relayer::transactions_process::{TransactionsProcess, dedup_transactions};
use crate::{Status, StatusCode};
use ckb_network::{PeerIndex, SupportProtocols};
use ckb_tx_pool::service::TxVerificationResult;
use ckb_types::{core::TransactionBuilder, packed, prelude::*};
use std::sync::Arc;

fn dummy_tx(nonce: u64) -> ckb_types::core::TransactionView {
    // The transaction hash excludes witnesses, so vary a raw field to get a
    // distinct hash for each body.
    TransactionBuilder::default().version(nonce as u32).build()
}

fn relay_transactions(
    transactions: impl IntoIterator<Item = (ckb_types::core::TransactionView, u64)>,
) -> packed::RelayTransactions {
    let transactions = transactions
        .into_iter()
        .map(|(tx, cycles)| {
            packed::RelayTransaction::new_builder()
                .cycles(cycles)
                .transaction(tx.data())
                .build()
        })
        .collect();
    packed::RelayTransactions::new_builder()
        .transactions(
            packed::RelayTransactionVec::new_builder()
                .set(transactions)
                .build(),
        )
        .build()
}

#[test]
fn dedup_keeps_first_body_per_hash() {
    let tx = dummy_tx(0);
    let other = dummy_tx(1);
    let tx_hash = tx.hash();
    let other_hash = other.hash();
    assert_ne!(tx_hash, other_hash);

    let message = relay_transactions([(tx.clone(), 1), (tx.clone(), 1), (other, 2), (tx, 3)]);
    let deduped = dedup_transactions(message.as_reader().transactions());

    assert_eq!(deduped.len(), 2);
    assert_eq!(deduped[0].0, tx_hash);
    assert_eq!(deduped[0].2, 1);
    assert_eq!(deduped[1].0, other_hash);
    assert_eq!(deduped[1].2, 2);
}

#[test]
fn dedup_preserves_distinct_bodies() {
    let message = relay_transactions((0..8).map(|i| (dummy_tx(i), i)));
    let deduped = dedup_transactions(message.as_reader().transactions());

    assert_eq!(deduped.len(), 8);
}

#[test]
fn duplicate_bodies_are_deduplicated_before_cycle_validation() {
    let (_chain, relayer, always_success_out_point) = build_chain(5);
    let peer: PeerIndex = 1.into();
    let tx = new_transaction(&relayer, 1, &always_success_out_point);
    let tx_hash = tx.hash();

    relayer.shared.state().peers().relay_connected(peer);
    assert!(
        relayer
            .shared
            .state()
            .add_ask_for_txs(peer, vec![tx_hash.clone()])
            .is_ok()
    );
    assert_eq!(
        relayer.shared.state().pop_ask_for_txs().get(&peer),
        Some(&vec![tx_hash.clone()])
    );

    let max_block_cycles = relayer.shared.shared().consensus().max_block_cycles();
    let message = relay_transactions([(tx.clone(), max_block_cycles), (tx, max_block_cycles + 1)]);
    let nc = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    let process = TransactionsProcess::new(
        message.as_reader(),
        &relayer,
        Arc::<MockProtocolContext>::clone(&nc),
        peer,
    );

    assert_eq!(process.execute(), Status::ok());
    assert_eq!(nc.banned_peers_len(), 0);
    assert!(relayer.shared.state().already_known_tx(&tx_hash));
}

#[test]
fn oversized_response_is_rejected_before_processing() {
    let (_chain, relayer, _always_success_out_point) = build_chain(1);
    let peer: PeerIndex = 1.into();
    let relay_tx = packed::RelayTransaction::new_builder()
        .cycles(0u64)
        .transaction(dummy_tx(0).data())
        .build();
    let message = packed::RelayTransactions::new_builder()
        .transactions(
            packed::RelayTransactionVec::new_builder()
                .set(vec![relay_tx; MAX_RELAY_TXS_NUM_PER_BATCH + 1])
                .build(),
        )
        .build();
    let nc = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    let process = TransactionsProcess::new(message.as_reader(), &relayer, nc, peer);

    assert_eq!(
        process.execute().code(),
        StatusCode::ProtocolMessageIsMalformed
    );
}

fn receive_tx_body(relayer: &Relayer, peer: PeerIndex, tx: ckb_types::core::TransactionView) {
    let max_block_cycles = relayer.shared.shared().consensus().max_block_cycles();
    let message = relay_transactions([(tx, max_block_cycles)]);
    let nc = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    let process = TransactionsProcess::new(message.as_reader(), relayer, nc, peer);
    assert_eq!(process.execute(), Status::ok());
}

fn receive_tx_announcement(relayer: &Relayer, peer: PeerIndex, tx_hash: packed::Byte32) {
    let message = packed::RelayTransactionHashes::new_builder()
        .tx_hashes(vec![tx_hash])
        .build();
    let process = TransactionHashesProcess::new(message.as_reader(), relayer, peer);
    assert!(process.execute().is_ok());
}

// The responder's body is received and requested before `announcer` announces the tx
fn receive_body_before_announcement() -> (
    ckb_chain::ChainServiceScope,
    Relayer,
    PeerIndex,
    packed::Byte32,
) {
    let (chain, relayer, always_success_out_point) = build_chain(5);
    let (responder, announcer) = (PeerIndex::new(1), PeerIndex::new(2));
    let tx = new_transaction(&relayer, 1, &always_success_out_point);
    let tx_hash = tx.hash();
    let state = relayer.shared.state();
    state.peers().relay_connected(responder);
    state.peers().relay_connected(announcer);

    assert!(
        state
            .add_ask_for_txs(responder, vec![tx_hash.clone()])
            .is_ok()
    );
    assert_eq!(
        state.pop_ask_for_txs().get(&responder),
        Some(&vec![tx_hash.clone()])
    );
    receive_tx_body(&relayer, responder, tx);
    assert!(state.already_known_tx(&tx_hash));

    // The tx is already known, so the announcement is not queued as a request
    receive_tx_announcement(&relayer, announcer, tx_hash.clone());
    assert!(state.unknown_tx_hashes().get_priority(&tx_hash).is_none());
    (chain, relayer, announcer, tx_hash)
}

#[test]
fn announcement_while_body_is_verified_is_kept_for_refetch() {
    let (_chain, relayer, announcer, tx_hash) = receive_body_before_announcement();
    let state = relayer.shared.state();

    // The responder is banned for a malformed body, also when it was the last connected peer and
    // the announcer connected afterwards
    state.refetch_tx(&tx_hash);
    assert!(!state.already_known_tx(&tx_hash));
    std::thread::sleep(std::time::Duration::from_millis(1));
    assert_eq!(
        state.pop_ask_for_txs().get(&announcer),
        Some(&vec![tx_hash])
    );
}

#[test]
fn verified_tx_is_no_longer_tracked_for_refetch() {
    let (_chain, relayer, announcer, tx_hash) = receive_body_before_announcement();
    let state = relayer.shared.state();

    // The relayer stops tracking the tx when it receives the `Ok` or `Reject` result
    state.remove_tx_fallback_peers(&tx_hash);
    receive_tx_announcement(&relayer, PeerIndex::new(3), tx_hash.clone());
    state.refetch_tx(&tx_hash);
    std::thread::sleep(std::time::Duration::from_millis(1));
    assert!(!state.pop_ask_for_txs().contains_key(&announcer));
}

// The responder's witness variant of the tx is rejected for its fee rate, which depends on the
// witnesses, so the tx is asked from the other announcer, and the responder is not asked again.
#[test]
fn rejected_witness_variant_is_refetched_from_other_announcers() {
    let (_chain, relayer, announcer, tx_hash) = receive_body_before_announcement();
    let state = relayer.shared.state();
    let responder = PeerIndex::new(1);
    let rejected_witness_hash = packed::Byte32::from_slice(&[7; 32]).unwrap();

    state.reject_tx_variant(tx_hash.clone(), rejected_witness_hash.clone(), responder);
    assert!(!state.already_known_tx(&tx_hash));
    assert!(state.has_sent_rejected_tx_variant(&tx_hash, responder));
    assert!(state.is_rejected_tx_variant(&tx_hash, &rejected_witness_hash));
    std::thread::sleep(std::time::Duration::from_millis(1));
    assert_eq!(
        state.pop_ask_for_txs().get(&announcer),
        Some(&vec![tx_hash.clone()])
    );

    // The responder announces the tx again, it is not asked for it
    receive_tx_announcement(&relayer, responder, tx_hash.clone());
    let priority = state.unknown_tx_hashes().get_priority(&tx_hash).cloned();
    assert!(priority.is_some_and(|priority| priority.requesting_peer() == Some(announcer)));
    assert_eq!(
        state
            .unknown_tx_hashes()
            .get_priority(&tx_hash)
            .unwrap()
            .fallback_peers(),
        Vec::<PeerIndex>::new()
    );
}

// A body of a witness variant that was already rejected is not submitted again, the tx is asked
// from the next announcer instead
#[test]
fn known_rejected_witness_variant_is_not_submitted_again() {
    let (_chain, relayer, always_success_out_point) = build_chain(5);
    let tx = new_transaction(&relayer, 1, &always_success_out_point);
    let tx_hash = tx.hash();
    let state = relayer.shared.state();
    let (first, second, third) = (PeerIndex::new(1), PeerIndex::new(2), PeerIndex::new(3));
    for peer in [first, second, third] {
        state.peers().relay_connected(peer);
    }

    // `first` sent this variant before and it was rejected
    state.reject_tx_variant(tx_hash.clone(), tx.witness_hash(), first);
    assert!(state.add_ask_for_txs(second, vec![tx_hash.clone()]).is_ok());
    assert!(state.add_ask_for_txs(third, vec![tx_hash.clone()]).is_ok());
    std::thread::sleep(std::time::Duration::from_millis(1));
    assert_eq!(
        state.pop_ask_for_txs().get(&second),
        Some(&vec![tx_hash.clone()])
    );

    // `second` answers with the same variant
    receive_tx_body(&relayer, second, tx);
    assert!(!state.already_known_tx(&tx_hash));
    assert!(state.has_sent_rejected_tx_variant(&tx_hash, second));
    std::thread::sleep(std::time::Duration::from_millis(1));
    assert_eq!(state.pop_ask_for_txs().get(&third), Some(&vec![tx_hash]));
}

// The tx size limit counts the witnesses, so a remote body over the limit is reported as a
// rejected witness variant, and the tx is asked from the other announcers.
#[test]
fn oversized_witness_variant_is_reported_as_rejected_variant() {
    let (_chain, relayer, always_success_out_point) = build_chain(5);
    let peer = PeerIndex::new(1);
    let tx = new_transaction(&relayer, 1, &always_success_out_point)
        .as_advanced_builder()
        .set_witnesses(vec![
            ckb_types::bytes::Bytes::from(vec![0u8; 520_000]).into(),
        ])
        .build();
    let (tx_hash, witness_hash) = (tx.hash(), tx.witness_hash());
    let shared = relayer.shared.shared();
    shared
        .async_handle()
        .block_on(shared.tx_pool_controller().submit_remote_tx(tx, 0, peer))
        .unwrap();

    let state = relayer.shared.state();
    let now = std::time::Instant::now();
    let result = loop {
        if let Some(result) = state.take_relay_tx_verify_results(1).pop() {
            break result;
        }
        assert!(now.elapsed().as_secs() < 5, "no verify result");
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    match result {
        TxVerificationResult::RejectVariant {
            tx_hash: rejected_tx_hash,
            witness_hash: rejected_witness_hash,
            peer: rejected_peer,
        } => {
            assert_eq!(rejected_tx_hash, tx_hash);
            assert_eq!(rejected_witness_hash, witness_hash);
            assert_eq!(rejected_peer, peer);
        }
        _ => panic!("unexpected result"),
    }
}

#[test]
fn failed_submit_remote_txs_clears_known_and_refetches_from_fallback() {
    let (shared, mut pack) = ckb_shared::SharedBuilder::with_temp_db().build().unwrap();
    // Drop the tx-pool receiver so `submit_remote_txs` fails on `try_send`.
    drop(pack.take_tx_pool_builder());
    let chain = ckb_chain::ChainServiceScope::new(pack.take_chain_services_builder());
    let sync_shared = Arc::new(crate::SyncShared::new(
        shared,
        Default::default(),
        pack.take_relay_tx_receiver(),
    ));
    let relayer = Relayer::new(chain.chain_controller().clone(), sync_shared);

    let (responder, announcer) = (PeerIndex::new(1), PeerIndex::new(2));
    let state = relayer.shared.state();
    state.peers().relay_connected(responder);
    state.peers().relay_connected(announcer);

    let tx = dummy_tx(42);
    let tx_hash = tx.hash();
    assert!(
        state
            .add_ask_for_txs(responder, vec![tx_hash.clone()])
            .is_ok()
    );
    assert!(
        state
            .add_ask_for_txs(announcer, vec![tx_hash.clone()])
            .is_ok()
    );
    std::thread::sleep(std::time::Duration::from_millis(1));
    assert_eq!(
        state.pop_ask_for_txs().get(&responder),
        Some(&vec![tx_hash.clone()])
    );

    receive_tx_body(&relayer, responder, tx);
    assert!(!state.already_known_tx(&tx_hash));
    std::thread::sleep(std::time::Duration::from_millis(1));
    assert_eq!(
        state.pop_ask_for_txs().get(&announcer),
        Some(&vec![tx_hash])
    );
}
