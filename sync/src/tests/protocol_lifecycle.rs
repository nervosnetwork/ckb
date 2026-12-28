use super::util::build_chain;
use crate::types::{ActiveChain, Peers};
use ckb_network::PeerIndex;
use ckb_shared::types::HeaderIndex;
use ckb_types::{BlockNumberAndHash, U256, packed::Byte32};
use std::sync::atomic::Ordering::Acquire;
use std::time::{Duration, Instant};

#[test]
fn sync_and_relay_share_one_peer_in_either_connection_order() {
    let peer = PeerIndex::from(1);
    let common: BlockNumberAndHash = (1, Byte32::from([1; 32])).into();
    for relay_first in [false, true] {
        let peers = Peers::default();
        if relay_first {
            peers.relay_connected(peer);
            assert!(!peers.state.get(&peer).unwrap().can_start_sync(0, false));
            // Relay can learn a compact block header before Sync connects.
            let best = HeaderIndex::new(2, Byte32::from([2; 32]), U256::from(2u64));
            peers.may_set_best_known_header(peer, best.clone());
            peers.sync_connected(peer, true, false, true);
            assert_eq!(peers.get_best_known_header(peer), Some(best));
        } else {
            peers.sync_connected(peer, true, false, true);
            peers.set_last_common_header(peer, common.clone());
            peers.relay_connected(peer);
            assert_eq!(peers.get_last_common_header(peer).as_ref(), Some(&common));
        }
        assert_eq!(peers.state.len(), 1);
        assert!(peers.state.get(&peer).unwrap().can_start_sync(0, true));
        assert_eq!(peers.n_protected_outbound_peers.load(Acquire), 1);
        peers.disconnected(peer);
        assert!(peers.state.is_empty());
        assert_eq!(peers.n_protected_outbound_peers.load(Acquire), 0);
    }
}

#[test]
fn disconnect_releases_only_the_departing_peers_downloads() {
    let (shared, _) = build_chain(0);
    let state = shared.state();
    let peers = state.peers();
    let [a, b] = [1, 2].map(PeerIndex::from);
    let first: BlockNumberAndHash = (1, Byte32::from([1; 32])).into();
    let second: BlockNumberAndHash = (2, Byte32::from([2; 32])).into();
    for peer in [a, b] {
        peers.sync_connected(peer, true, false, true);
    }
    assert_eq!(peers.n_protected_outbound_peers.load(Acquire), 2);
    {
        let mut downloads = state.write_inflight_blocks();
        assert!(downloads.insert(a, first.clone()));
        assert!(downloads.insert(b, second.clone()));
    }
    state.disconnected(a);
    {
        let mut downloads = state.write_inflight_blocks();
        assert!(downloads.inflight_state_by_block(&first).is_none());
        assert!(downloads.insert(b, first.clone()));
    }
    // A repeated cleanup must leave both of B's requests intact.
    state.disconnected(a);
    assert_eq!(peers.n_protected_outbound_peers.load(Acquire), 1);
    {
        let downloads = state.read_inflight_blocks();
        assert_eq!(downloads.total_inflight_count(), 2);
        assert_eq!(downloads.peer_inflight_count(a), 0);
        assert_eq!(downloads.peer_inflight_count(b), 2);
        for block in [&first, &second] {
            assert_eq!(downloads.inflight_state_by_block(block).unwrap().peer, b);
        }
    }
    state.disconnected(b);
    assert_eq!(state.read_inflight_blocks().total_inflight_count(), 0);
    assert_eq!(peers.n_protected_outbound_peers.load(Acquire), 0);
}

#[test]
fn getheaders_retries_are_independent_per_peer_and_locator() {
    let mut pending = lru::LruCache::new(3);
    let [a, b] = [1, 2].map(PeerIndex::from);
    let start = Instant::now();
    let mut record = |peer, locator, elapsed| {
        ActiveChain::try_record_pending_getheaders_request(
            &mut pending,
            (peer, Byte32::from([locator; 32])),
            start + Duration::from_secs(elapsed),
        )
    };
    assert!(record(a, 1, 0));
    assert!(record(b, 1, 1));
    assert!(record(a, 2, 2));
    assert!(record(a, 1, 15));
    assert!(!record(b, 1, 15));
    assert!(!record(a, 2, 15));
    assert!(record(b, 1, 16));
    assert!(record(a, 2, 17));
    assert!(!record(a, 1, 29));
    assert!(record(a, 1, 30));
}

#[test]
fn marking_a_transaction_known_twice_preserves_other_pending_work() {
    let (shared, _) = build_chain(0);
    let state = shared.state();
    let peer = PeerIndex::from(1);
    state.peers().relay_connected(peer);
    let known = Byte32::from([1; 32]);
    let pending = Byte32::from([2; 32]);
    assert!(
        state
            .add_ask_for_txs(peer, vec![known.clone(), pending.clone()])
            .is_ok()
    );
    assert_eq!(state.unknown_tx_hashes().len(), 2);

    for _ in 0..2 {
        state.mark_as_known_tx(known.clone());
        assert!(state.already_known_tx(&known));
        assert!(!state.already_known_tx(&pending));
        let queue = state.unknown_tx_hashes();
        assert_eq!(queue.len(), 1);
        assert!(queue.get_priority(&pending).is_some());
    }
}
