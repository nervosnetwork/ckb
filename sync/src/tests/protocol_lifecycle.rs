use super::util::{build_chain, inherit_block};
use crate::synchronizer::BlockFetcher;
use crate::types::{ActiveChain, IBDState, Peers};
use ckb_network::PeerIndex;
use ckb_shared::types::HeaderIndex;
use ckb_types::{BlockNumberAndHash, U256, packed::Byte32};
use ckb_util::RwLockReadGuard;
use std::sync::{Arc, atomic::Ordering::Acquire};
use std::thread;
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
fn stale_fetch_cannot_reinsert_inflight_block_after_disconnect() {
    let (shared, _) = build_chain(0);
    let state = shared.state();
    let [peer, next_peer] = [1, 2].map(PeerIndex::from);
    let block: BlockNumberAndHash = (2, Byte32::from([2; 32])).into();
    state.peers().sync_connected(peer, true, false, true);
    assert!(state.insert_inflight_block(peer, block.clone()));

    // A fetch selected this block before disconnect and resumes after cleanup.
    state.disconnected(peer);
    assert_eq!(state.read_inflight_blocks().total_inflight_count(), 0);
    assert!(!state.insert_inflight_block(peer, block.clone()));

    // A late Relay callback can recreate the peer without a Sync connection.
    state.peers().relay_connected(peer);
    assert!(!state.insert_inflight_block(peer, block.clone()));
    assert_eq!(state.read_inflight_blocks().total_inflight_count(), 0);

    state.peers().sync_connected(next_peer, true, false, true);
    assert!(state.insert_inflight_block(next_peer, block));
}

#[test]
fn block_fetch_rechecks_peer_after_waiting_for_inflight_lock() {
    let (shared, _) = build_chain(0);
    let shared = Arc::new(shared);
    let state = shared.state();
    let peer = PeerIndex::from(1);
    state.peers().sync_connected(peer, true, false, true);
    let block = inherit_block(shared.shared(), &shared.active_chain().tip_header().hash()).build();
    shared.insert_valid_header(peer, &block.header());

    thread::scope(|scope| {
        // Let the fetcher read its budget but stop it at the first write.
        let guard = state.read_inflight_blocks();
        let lock = RwLockReadGuard::rwlock(&guard);
        let fetcher = BlockFetcher::new(Arc::clone(&shared), peer, IBDState::Out);
        let fetch = scope.spawn(move || fetcher.fetch(1));
        let deadline = Instant::now() + Duration::from_secs(10);
        // parking_lot blocks new readers once a writer is waiting.
        while lock.try_read().is_some() {
            assert!(
                !fetch.is_finished(),
                "fetch exited before requesting the write lock"
            );
            assert!(
                Instant::now() < deadline,
                "fetch did not reach inflight insertion"
            );
            thread::yield_now();
        }

        scope.spawn(|| state.disconnected(peer));
        while state.peers().state.contains_key(&peer) {
            assert!(
                Instant::now() < deadline,
                "disconnect did not remove the peer"
            );
            thread::yield_now();
        }
        drop(guard);
        // Cleanup could hide a stale insertion, so check the outgoing batch too.
        assert!(fetch.join().unwrap().unwrap().is_empty());
    });
    assert_eq!(state.read_inflight_blocks().total_inflight_count(), 0);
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
