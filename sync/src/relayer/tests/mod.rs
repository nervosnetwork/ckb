mod block_proposal_process;
mod block_transactions_process;
mod block_transactions_verifier;
mod block_uncles_verifier;
mod compact_block;
mod compact_block_process;
mod compact_block_verifier;
mod get_block_proposal_process;
mod get_block_transactions_process;
mod get_transactions_process;
pub(crate) mod helper;
mod reconstruct_block;

#[test]
fn relay_known_after_closed_pool_submission() {
    use super::transaction_hashes_process::TransactionHashesProcess;
    use super::transactions_process::TransactionsProcess;
    use ckb_network::SupportProtocols;
    use ckb_types::{core::TransactionBuilder, packed, prelude::*};
    use std::sync::Arc;

    let (_chain, relayer, _) = helper::build_chain_with_pool(0, false);
    let tx = TransactionBuilder::default().build();
    let hash = tx.hash();
    let peer = 1.into();
    let shared = relayer.shared().shared();
    let error = shared
        .async_handle()
        .block_on(
            shared
                .tx_pool_controller()
                .submit_remote_tx(tx.clone(), 0, peer),
        )
        .expect_err("pool ingress is closed");
    assert!(error.to_string().contains("closed"), "{error}");
    let state = relayer.shared().state();
    state.peers().relay_connected(peer);
    let announcement = packed::RelayTransactionHashes::new_builder()
        .tx_hashes(vec![hash.clone()])
        .build();
    let announce =
        || TransactionHashesProcess::new(announcement.as_reader(), &relayer, peer).execute();
    assert!(announce().is_ok());
    assert_eq!(
        state.pop_ask_for_txs().get(&peer),
        Some(&vec![hash.clone()])
    );
    let reply = packed::RelayTransactions::new_builder()
        .transactions(vec![
            packed::RelayTransaction::new_builder()
                .transaction(tx.data())
                .cycles(0u64)
                .build(),
        ])
        .build();
    let context = Arc::new(helper::MockProtocolContext::new(SupportProtocols::RelayV3));
    assert!(
        TransactionsProcess::new(reply.as_reader(), &relayer, context, peer)
            .execute()
            .is_ok()
    );
    assert!(state.already_known_tx(&hash));
    assert!(announce().is_ok());
    assert!(state.unknown_tx_hashes().get_priority(&hash).is_none());
    state.remove_from_known_txs(&hash);
    assert!(announce().is_ok());
    assert!(state.unknown_tx_hashes().get_priority(&hash).is_some());
}
