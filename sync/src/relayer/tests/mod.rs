mod ask_for_txs;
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
mod transactions_process;

#[test]
fn relay_disconnect_releases_inflight_transactions() {
    use crate::types::UnknownTxHashPriority;
    use ckb_network::{CKBProtocolHandler, PeerIndex, SupportProtocols};
    use ckb_types::{packed::Byte32, prelude::*};
    use std::{sync::Arc, time::Instant};

    let (_chain, mut relayer, _) = helper::build_chain(0);
    assert!(relayer.notify_disconnected_when_inactive());
    let shared = Arc::clone(relayer.shared());
    let state = shared.state();
    let old = PeerIndex::from(1);
    let other = PeerIndex::from(2);
    let last = PeerIndex::from(3);
    state.peers().sync_connected(other, false, false, false);
    let single = Byte32::zero();
    let fallback = Byte32::from_slice(&[1; 32]).unwrap();
    let active = Byte32::from_slice(&[2; 32]).unwrap();
    let unrelated = Byte32::from_slice(&[3; 32]).unwrap();
    let now = Instant::now() - std::time::Duration::from_secs(1);
    let mut retry = UnknownTxHashPriority::for_test(old, now, true);
    retry.push_peer(other);
    retry.push_peer(last);
    let mut live = UnknownTxHashPriority::for_test(other, now, true);
    live.push_peer(old);
    let deadline = live.next_request_at();
    let untouched = UnknownTxHashPriority::for_test(last, Instant::now(), true);
    let untouched_deadline = untouched.next_request_at();
    {
        let mut queue = state.unknown_tx_hashes();
        queue.push(
            single.clone(),
            UnknownTxHashPriority::for_test(old, now, true),
        );
        queue.push(fallback.clone(), retry);
        queue.push(active.clone(), live);
        queue.push(unrelated.clone(), untouched);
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
        let untouched = queue.get_priority(&unrelated).unwrap();
        assert_eq!(untouched.requesting_peer(), Some(last));
        assert_eq!(untouched.next_request_at(), untouched_deadline);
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

#[test]
fn relay_disconnect_preserves_unrequested_candidate_order() {
    use crate::types::UnknownTxHashPriority;
    use ckb_network::{CKBProtocolHandler, PeerIndex, SupportProtocols};
    use ckb_types::{packed::Byte32, prelude::*};
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    let (_chain, mut relayer, _) = helper::build_chain(0);
    let shared = Arc::clone(relayer.shared());
    let state = shared.state();
    let [old, second, third] = [1, 2, 3].map(PeerIndex::from);
    let single = Byte32::zero();
    let multiple = Byte32::from_slice(&[1; 32]).unwrap();
    let due = Instant::now() - Duration::from_secs(1);
    let mut candidates = UnknownTxHashPriority::new(old, due);
    candidates.push_peer(second);
    candidates.push_peer(third);
    {
        let mut queue = state.unknown_tx_hashes();
        queue.push(single.clone(), UnknownTxHashPriority::new(old, due));
        queue.push(multiple.clone(), candidates);
    }

    let nc = Arc::new(helper::MockProtocolContext::new(SupportProtocols::RelayV3));
    shared
        .shared()
        .async_handle()
        .block_on(relayer.disconnected(nc, old));
    {
        let queue = state.unknown_tx_hashes();
        assert!(queue.get_priority(&single).is_none());
        let remaining = queue.get_priority(&multiple).unwrap();
        assert_eq!(remaining.requesting_peer(), None);
        assert_eq!(remaining.next_request_at(), due);
    }
    // Before the first sweep, removal must preserve announcement order.
    let requests = state.pop_ask_for_txs();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests.get(&second), Some(&vec![multiple.clone()]));
    let queue = state.unknown_tx_hashes();
    let assigned = queue.get_priority(&multiple).unwrap();
    assert_eq!(assigned.requesting_peer(), Some(second));
    assert_eq!(assigned.clone().next_request_peer(), Some(third));
}

#[test]
fn relay_accepts_fallback_transaction_only_after_reassignment() {
    use crate::types::UnknownTxHashPriority;
    use ckb_network::{CKBProtocolContext, CKBProtocolHandler, PeerIndex, SupportProtocols};
    use ckb_types::prelude::*;
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    let (_chain, mut relayer, out_point) = helper::build_chain(5);
    let shared = Arc::clone(relayer.shared());
    assert!(!shared.active_chain().is_initial_block_download());
    let state = shared.state();
    let [old, fallback] = [1, 2].map(PeerIndex::from);
    let tx = helper::new_transaction(&relayer, 1, &out_point);
    let cycles = shared
        .shared()
        .tx_pool_controller()
        .test_accept_tx(tx.clone())
        .unwrap()
        .unwrap()
        .cycles;
    let message = get_transactions_process::relay_message(&tx, cycles).as_bytes();
    let hash = tx.hash();
    let mut priority =
        UnknownTxHashPriority::for_test(old, Instant::now() - Duration::from_secs(1), true);
    priority.push_peer(fallback);
    state.unknown_tx_hashes().push(hash.clone(), priority);
    let nc: Arc<dyn CKBProtocolContext + Sync> =
        Arc::new(helper::MockProtocolContext::new(SupportProtocols::RelayV3));
    shared.shared().async_handle().block_on(async {
        relayer.disconnected(Arc::clone(&nc), old).await;
        relayer
            .received(Arc::clone(&nc), fallback, message.clone())
            .await;
        assert!(!state.already_known_tx(&hash));
        assert_eq!(
            state
                .unknown_tx_hashes()
                .get_priority(&hash)
                .unwrap()
                .requesting_peer(),
            None
        );

        let requests = state.pop_ask_for_txs();
        assert_eq!(requests.get(&fallback), Some(&vec![hash.clone()]));
        relayer.received(nc, fallback, message).await;
        assert!(state.already_known_tx(&hash));
        assert!(state.unknown_tx_hashes().get_priority(&hash).is_none());
    });
}

#[test]
fn delayed_unknown_parents_after_disconnect() {
    use super::{Relayer, SyncShared, TxVerificationResult};
    use ckb_network::{CKBProtocolContext, CKBProtocolHandler, PeerIndex, SupportProtocols};
    use ckb_types::{packed::Byte32, prelude::*};
    use std::sync::Arc;

    let (shared, mut pack) = ckb_shared::SharedBuilder::with_temp_db().build().unwrap();
    let sender = pack.take_tx_pool_builder().tx_relay_sender();
    let shared = Arc::new(SyncShared::new(
        shared,
        Default::default(),
        pack.take_relay_tx_receiver(),
    ));
    let mut relay = Relayer::new(ckb_chain::ChainController::faux(), Arc::clone(&shared));
    let [gone, live, block_only] = [1, 2, 3].map(PeerIndex::from);
    let mut context = helper::MockProtocolContext::new(SupportProtocols::RelayV3);
    context.set_connected_peers(vec![live, block_only]);
    context.full_relay_peers.push(live);
    let nc: Arc<dyn CKBProtocolContext + Sync> = Arc::new(context);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let stale_parent = Byte32::zero();
    let live_parent = Byte32::from_slice(&[1; 32]).unwrap();
    let block_only_parent = Byte32::from_slice(&[2; 32]).unwrap();
    rt.block_on(async {
        relay.connected(Arc::clone(&nc), gone, "3").await;
        relay.connected(Arc::clone(&nc), live, "3").await;
        relay.connected(Arc::clone(&nc), block_only, "3").await;
        relay.disconnected(Arc::clone(&nc), gone).await;
        for (peer, parent) in [
            (gone, stale_parent.clone()),
            (live, live_parent.clone()),
            (block_only, block_only_parent.clone()),
        ] {
            sender
                .send(TxVerificationResult::UnknownParents {
                    peer,
                    parents: [parent].into(),
                })
                .unwrap();
        }
        relay.send_bulk_of_tx_hashes(&nc).await;
    });
    let state = shared.state();
    assert!(
        state
            .unknown_tx_hashes()
            .get_priority(&block_only_parent)
            .is_none()
    );
    assert!(
        state
            .unknown_tx_hashes()
            .get_priority(&stale_parent)
            .is_none()
    );
    assert!(
        state
            .add_ask_for_txs(live, vec![stale_parent.clone()])
            .is_ok()
    );
    // A sweep in the same clock tick as registration is not due yet.
    // Check the first candidate without depending on the clock advancing.
    let queue = state.unknown_tx_hashes();
    assert_eq!(queue.len(), 2);
    for parent in [stale_parent, live_parent] {
        let mut priority = queue.get_priority(&parent).unwrap().clone();
        assert_eq!(priority.requesting_peer(), None);
        assert!(priority.next_request_at() <= std::time::Instant::now());
        assert_eq!(priority.next_request_peer(), Some(live));
        assert_eq!(priority.next_request_peer(), None);
    }
}
