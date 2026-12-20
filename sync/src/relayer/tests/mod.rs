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
fn relay_disconnect_releases_inflight_transactions() {
    use crate::types::UnknownTxHashPriority;
    use ckb_network::{CKBProtocolHandler, PeerIndex, SupportProtocols};
    use ckb_types::{packed::Byte32, prelude::*};
    use std::{sync::Arc, time::Instant};

    let (_chain, mut relayer, _) = helper::build_chain(0);
    let shared = Arc::clone(relayer.shared());
    let state = shared.state();
    let old = PeerIndex::from(1);
    let other = PeerIndex::from(2);
    let last = PeerIndex::from(3);
    state.peers().sync_connected(other, false, false, false);
    let single = Byte32::zero();
    let fallback = Byte32::from_slice(&[1; 32]).unwrap();
    let active = Byte32::from_slice(&[2; 32]).unwrap();
    let now = Instant::now() - std::time::Duration::from_secs(1);
    let mut retry = UnknownTxHashPriority::for_test(old, now, true);
    retry.push_peer(other);
    retry.push_peer(last);
    let mut live = UnknownTxHashPriority::for_test(other, now, true);
    live.push_peer(old);
    let deadline = live.next_request_at();
    {
        let mut queue = state.unknown_tx_hashes();
        queue.push(
            single.clone(),
            UnknownTxHashPriority::for_test(old, now, true),
        );
        queue.push(fallback.clone(), retry);
        queue.push(active.clone(), live);
    }

    let nc = Arc::new(helper::MockProtocolContext::new(SupportProtocols::RelayV3));
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    rt.block_on(relayer.disconnected(nc, old));

    {
        let queue = state.unknown_tx_hashes();
        assert!(queue.get_priority(&single).is_none());
        let retry = queue.get_priority(&fallback).unwrap();
        assert_eq!(retry.requesting_peer(), None);
        assert!(retry.should_request(Instant::now()));
        let live = queue.get_priority(&active).unwrap();
        assert_eq!(live.requesting_peer(), Some(other));
        assert_eq!(live.next_request_at(), deadline);
        assert_eq!(live.clone().next_request_peer(), None);
    }
    let requests = state.pop_ask_for_txs();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests.get(&last), Some(&vec![fallback]));
    assert!(state.add_ask_for_txs(other, vec![single.clone()]).is_ok());
    let queue = state.unknown_tx_hashes();
    let fresh = queue.get_priority(&single).unwrap();
    assert_eq!(fresh.requesting_peer(), None);
    assert!(fresh.next_request_at() <= Instant::now());
}
