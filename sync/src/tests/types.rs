use ckb_constant::sync::RETRY_ASK_TX_TIMEOUT_INCREASE;
use ckb_network::PeerIndex;
use ckb_shared::types::HeaderIndexView;
use ckb_types::{
    U256,
    core::{BlockNumber, EpochNumberWithFraction, HeaderBuilder},
    packed::Byte32,
};
use rand::{Rng, thread_rng};
use std::{
    collections::{BTreeMap, HashMap},
    sync::atomic::{
        AtomicUsize,
        Ordering::{Acquire, SeqCst},
    },
    time::{Duration, Instant},
};

use crate::{
    tests::util::build_chain,
    types::{ActiveChain, FILTER_TTL, HeadersSyncController, TtlFilter, UnknownTxHashPriority},
};

const SKIPLIST_LENGTH: u64 = 10_000;

#[test]
fn near_tip_without_header_progress_retries_getheaders_periodically() {
    // A request was sent at start, but no newer header arrives.
    let tip_timestamp = 1_000_000;
    let start = tip_timestamp + 1_000;
    let mut controller =
        HeadersSyncController::new(start, tip_timestamp, start, tip_timestamp, false);
    let initial = Instant::now();

    // Some(false) means no retry or eviction; None asks the caller to retry.
    assert_eq!(
        controller.is_timeout_at(tip_timestamp, start, initial),
        Some(false)
    );
    assert_eq!(
        controller.is_timeout_at(
            tip_timestamp,
            start + 59_999,
            initial + Duration::from_millis(59_999)
        ),
        Some(false)
    );
    assert_eq!(
        controller.is_timeout_at(
            tip_timestamp,
            start + 60_000,
            initial + Duration::from_secs(60)
        ),
        None
    );
    assert_eq!(
        controller.is_timeout_at(
            tip_timestamp,
            start + 60_001,
            initial + Duration::from_secs(60)
        ),
        Some(false)
    );
    assert_eq!(
        controller.is_timeout_at(
            tip_timestamp,
            start + 120_000,
            initial + Duration::from_secs(120)
        ),
        None
    );
}

#[test]
fn near_tip_probe_uses_monotonic_time_when_wall_clock_moves_backwards() {
    let tip = 1_000_000;
    let start = tip + 1_000;
    let initial = Instant::now();
    let mut controller = HeadersSyncController::new(start, tip, start, tip, false);
    assert_eq!(controller.is_timeout_at(tip, start, initial), Some(false));
    assert_eq!(
        controller.is_timeout_at(tip, tip - 1, initial + Duration::from_secs(60)),
        None
    );
}

#[test]
fn near_tip_falling_far_behind_keeps_existing_resync_behavior() {
    let tip = 1_000_000;
    let start = tip + 1_000;
    let initial = Instant::now();
    let mut controller = HeadersSyncController::new(start, tip, start, tip, false);
    assert_eq!(controller.is_timeout_at(tip, start, initial), Some(false));
    let boundary = ckb_constant::sync::HEADERS_DOWNLOAD_HEADERS_PER_SECOND
        * ckb_constant::sync::HEADERS_DOWNLOAD_INSPECT_WINDOW
        * ckb_constant::sync::POW_INTERVAL
        / 1_000;
    assert_eq!(
        controller.is_timeout_at(tip, tip + boundary + 1, initial),
        None
    );
    assert!(!controller.is_close_to_the_end);
}

#[test]
fn pop_ask_for_txs_returns_empty_for_empty_queue() {
    let (shared, _chain) = build_chain(0);
    assert!(shared.state().pop_ask_for_txs().is_empty());
}

#[test]
fn pop_ask_for_txs_keeps_not_yet_due_entry() {
    let (shared, _chain) = build_chain(0);
    let state = shared.state();
    let hash = Byte32::zero();
    let now = Instant::now();
    let deadline = now + Duration::from_secs(60);
    state.unknown_tx_hashes().push(
        hash.clone(),
        UnknownTxHashPriority::for_test(PeerIndex::from(0), deadline, false),
    );

    assert!(state.pop_ask_for_txs().is_empty());
    let queue = state.unknown_tx_hashes();
    let priority = queue.get_priority(&hash).expect("entry remains queued");
    assert_eq!(priority.next_request_at(), deadline);
    assert_eq!(priority.requesting_peer(), None);
}

#[test]
fn pop_ask_for_txs_requests_due_entry_and_keeps_it_queued() {
    let (shared, _chain) = build_chain(0);
    let state = shared.state();
    let hash = Byte32::zero();
    let peer = PeerIndex::from(0);
    let now = Instant::now();
    let queued_at = now - Duration::from_secs(1);
    state.unknown_tx_hashes().push(
        hash.clone(),
        UnknownTxHashPriority::for_test(peer, queued_at, false),
    );

    assert_eq!(
        state.pop_ask_for_txs().get(&peer),
        Some(&vec![hash.clone()])
    );
    let queue = state.unknown_tx_hashes();
    let priority = queue.get_priority(&hash).expect("entry awaits a reply");
    assert_eq!(priority.requesting_peer(), Some(peer));
}

#[test]
fn pop_ask_for_txs_groups_due_entries_by_peer() {
    let (shared, _chain) = build_chain(0);
    let state = shared.state();
    let peer = PeerIndex::from(0);
    let first = Byte32::zero();
    let second = Byte32::from([1u8; 32]);
    let now = Instant::now();
    let queued_at = now - Duration::from_secs(1);
    {
        let mut queue = state.unknown_tx_hashes();
        for hash in [&first, &second] {
            queue.push(
                hash.clone(),
                UnknownTxHashPriority::for_test(peer, queued_at, false),
            );
        }
    }

    let requests = state.pop_ask_for_txs();
    assert_eq!(requests.len(), 1);
    let hashes = requests.get(&peer).expect("peer has a request batch");
    assert_eq!(hashes.len(), 2);
    assert!(hashes.contains(&first));
    assert!(hashes.contains(&second));
}

#[test]
fn pop_ask_for_txs_discards_expired_entry_without_another_peer() {
    let (shared, _chain) = build_chain(0);
    let state = shared.state();
    let hash = Byte32::zero();
    let now = Instant::now();
    let requested_at = now - RETRY_ASK_TX_TIMEOUT_INCREASE - Duration::from_secs(1);
    state.unknown_tx_hashes().push(
        hash.clone(),
        UnknownTxHashPriority::for_test(PeerIndex::from(0), requested_at, true),
    );

    assert!(state.pop_ask_for_txs().is_empty());
    assert!(state.unknown_tx_hashes().get_priority(&hash).is_none());
}

#[test]
fn pop_ask_for_txs_retries_with_another_peer() {
    let (shared, _chain) = build_chain(0);
    let state = shared.state();
    let hash = Byte32::zero();
    let first_peer = PeerIndex::from(0);
    let second_peer = PeerIndex::from(1);
    let now = Instant::now();
    let requested_at = now - RETRY_ASK_TX_TIMEOUT_INCREASE - Duration::from_secs(1);
    let mut priority = UnknownTxHashPriority::for_test(first_peer, requested_at, true);
    priority.push_peer(second_peer);
    state.unknown_tx_hashes().push(hash.clone(), priority);

    let requests = state.pop_ask_for_txs();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests.get(&second_peer), Some(&vec![hash.clone()]));
    let queue = state.unknown_tx_hashes();
    let priority = queue.get_priority(&hash).expect("retry awaits a reply");
    assert_eq!(priority.requesting_peer(), Some(second_peer));
}

#[test]
fn unknown_tx_does_not_request_from_disconnected_peer() {
    let (shared, _chain) = build_chain(0);
    let state = shared.state();
    let disconnected = PeerIndex::from(0);
    let connected = PeerIndex::from(1);
    let hash = Byte32::zero();
    state
        .peers()
        .sync_connected(disconnected, false, false, false);
    state.peers().sync_connected(connected, false, false, false);
    state.peers().relay_connected(disconnected);
    state.peers().relay_connected(connected);
    assert!(
        state
            .add_ask_for_txs(disconnected, vec![hash.clone()])
            .is_ok()
    );
    assert!(state.add_ask_for_txs(connected, vec![hash.clone()]).is_ok());

    let requests = state.pop_ask_for_txs_at(
        || Instant::now() + Duration::from_millis(1),
        || Some([connected].into_iter().collect()),
    );
    assert!(
        !requests.contains_key(&disconnected),
        "request selected disconnected peer"
    );
    assert_eq!(requests.get(&connected), Some(&vec![hash]));
}

#[test]
fn unknown_tx_retries_connected_peer_after_requesting_peer_disconnects() {
    let (shared, _chain) = build_chain(0);
    let state = shared.state();
    let first = PeerIndex::from(0);
    let second = PeerIndex::from(1);
    let hash = Byte32::zero();
    state.peers().sync_connected(first, false, false, false);
    state.peers().sync_connected(second, false, false, false);
    state.peers().relay_connected(first);
    state.peers().relay_connected(second);
    assert!(state.add_ask_for_txs(first, vec![hash.clone()]).is_ok());
    assert!(state.add_ask_for_txs(second, vec![hash.clone()]).is_ok());
    assert_eq!(
        state
            .pop_ask_for_txs_at(
                || Instant::now() + Duration::from_millis(1),
                || Some([first, second].into_iter().collect())
            )
            .get(&first),
        Some(&vec![hash.clone()])
    );
    let requests = state.pop_ask_for_txs_at(
        || Instant::now() + Duration::from_secs(31),
        || Some([second].into_iter().collect()),
    );
    assert!(!requests.contains_key(&first));
    assert_eq!(requests.get(&second), Some(&vec![hash.clone()]));
    assert_eq!(
        state
            .unknown_tx_hashes()
            .get_priority(&hash)
            .unwrap()
            .requesting_peer(),
        Some(second)
    );
}

#[test]
fn unknown_tx_keeps_remaining_peers_when_requesting_peer_disconnects() {
    let (shared, _chain) = build_chain(0);
    let state = shared.state();
    let first = PeerIndex::from(0);
    let second = PeerIndex::from(1);
    let third = PeerIndex::from(2);
    let hash = Byte32::zero();
    for peer in [first, second, third] {
        state.peers().sync_connected(peer, false, false, false);
        assert!(state.add_ask_for_txs(peer, vec![hash.clone()]).is_ok());
    }

    let requests = state.pop_ask_for_txs_at(
        || Instant::now() + Duration::from_millis(1),
        || Some([first, second, third].into_iter().collect()),
    );
    assert_eq!(requests.get(&first), Some(&vec![hash.clone()]));

    let requests = state.pop_ask_for_txs_at(
        || Instant::now() + Duration::from_secs(31),
        || Some([second, third].into_iter().collect()),
    );
    assert_eq!(requests.get(&third), Some(&vec![hash.clone()]));

    let requests = state.pop_ask_for_txs_at(
        || Instant::now() + Duration::from_secs(62),
        || Some([second, third].into_iter().collect()),
    );
    assert_eq!(requests.get(&second), Some(&vec![hash]));
}

#[test]
fn unknown_tx_removes_entry_when_all_peers_disconnect() {
    let (shared, _chain) = build_chain(0);
    let state = shared.state();
    let peer = PeerIndex::from(0);
    let hash = Byte32::zero();
    state.peers().sync_connected(peer, false, false, false);
    state.peers().relay_connected(peer);
    assert!(state.add_ask_for_txs(peer, vec![hash.clone()]).is_ok());
    assert!(
        state
            .pop_ask_for_txs_at(
                || Instant::now() + Duration::from_millis(1),
                || Some(Default::default())
            )
            .is_empty()
    );
    assert!(state.unknown_tx_hashes().get_priority(&hash).is_none());
}

#[test]
fn unknown_tx_remains_requestable_when_only_sync_disconnects() {
    let (shared, _chain) = build_chain(0);
    let state = shared.state();
    let peer = PeerIndex::from(0);
    let hash = Byte32::zero();
    state.peers().sync_connected(peer, false, false, false);
    state.peers().relay_connected(peer);
    assert!(state.add_ask_for_txs(peer, vec![hash.clone()]).is_ok());
    state.disconnected(peer);

    let requests = state.pop_ask_for_txs_at(
        || Instant::now() + Duration::from_millis(1),
        || Some([peer].into_iter().collect()),
    );
    assert_eq!(requests.get(&peer), Some(&vec![hash]));
}

#[test]
fn old_unknown_tx_survives_its_first_request() {
    let (shared, _chain) = build_chain(0);
    let state = shared.state();
    let peer = PeerIndex::from(0);
    let hash = Byte32::zero();
    let now = Instant::now();
    let queued_at = now - RETRY_ASK_TX_TIMEOUT_INCREASE - Duration::from_secs(1);
    state
        .unknown_tx_hashes()
        .push(hash.clone(), UnknownTxHashPriority::new(peer, queued_at));

    assert_eq!(
        state.pop_ask_for_txs().get(&peer),
        Some(&vec![hash.clone()])
    );
    let queue = state.unknown_tx_hashes();
    let priority = queue
        .get_priority(&hash)
        .expect("waiting for the first reply");
    assert_eq!(priority.requesting_peer(), Some(peer));
    assert!(priority.next_request_at() >= now + RETRY_ASK_TX_TIMEOUT_INCREASE);
}

#[test]
fn getheaders_pending_request_respects_the_retry_boundary() {
    let initial = Instant::now();
    let key = (PeerIndex::from(0), Byte32::zero());
    let mut pending_get_headers = lru::LruCache::new(1);

    assert!(ActiveChain::try_record_pending_getheaders_request(
        &mut pending_get_headers,
        key.clone(),
        initial,
    ));
    assert!(!ActiveChain::try_record_pending_getheaders_request(
        &mut pending_get_headers,
        key.clone(),
        initial + Duration::from_secs(15) - Duration::from_nanos(1),
    ));
    let retry_at = initial + Duration::from_secs(15);
    assert!(ActiveChain::try_record_pending_getheaders_request(
        &mut pending_get_headers,
        key.clone(),
        retry_at,
    ));

    assert_eq!(pending_get_headers.get(&key), Some(&retry_at));
}

#[test]
fn test_get_ancestor_use_skip_list() {
    let mut header_map: HashMap<Byte32, HeaderIndexView> = HashMap::default();
    let mut hashes: BTreeMap<BlockNumber, Byte32> = BTreeMap::default();

    let mut parent_hash = None;
    for number in 0..SKIPLIST_LENGTH {
        let mut header_builder =
            HeaderBuilder::default()
                .number(number)
                .epoch(EpochNumberWithFraction::new(
                    number / 1000,
                    number % 1000,
                    1000,
                ));
        if let Some(parent_hash) = parent_hash.take() {
            header_builder = header_builder.parent_hash(parent_hash);
        }
        let header = header_builder.build();
        hashes.insert(number, header.hash());
        parent_hash = Some(header.hash());

        let mut view: HeaderIndexView = (header, U256::zero()).into();
        view.build_skip(0, |hash, _| header_map.get(hash).cloned(), |_, _| None);
        header_map.insert(view.hash(), view);
    }

    for (number, hash) in &hashes {
        if *number > 0 {
            let skip_view = header_map
                .get(hash)
                .and_then(|view| header_map.get(view.skip_hash().unwrap()))
                .unwrap();
            assert_eq!(
                Some(skip_view.hash()).as_ref(),
                hashes.get(&skip_view.number())
            );
            assert!(skip_view.number() < *number);
        } else {
            assert!(header_map[hash].skip_hash().is_none());
        }
    }

    let mut rng = thread_rng();
    let a_to_b = |a, b, limit| {
        let count = AtomicUsize::new(0);
        let header = header_map
            .get(&hashes[&a])
            .cloned()
            .unwrap()
            .get_ancestor(
                0,
                b,
                |hash, _| {
                    count.fetch_add(1, SeqCst);
                    header_map.get(hash).cloned()
                },
                |_, _| None,
            )
            .unwrap();

        // Search must finished in <limit> steps
        assert!(count.load(Acquire) <= limit);

        header
    };
    for _ in 0..100 {
        let from: u64 = rng.gen_range(0..SKIPLIST_LENGTH);
        let to: u64 = rng.gen_range(0..=from);
        let view_from = &header_map[&hashes[&from]];
        let view_to = &header_map[&hashes[&to]];
        let view_0 = &header_map[&hashes[&0]];

        let found_from_header = a_to_b(SKIPLIST_LENGTH - 1, from, 120);
        assert_eq!(found_from_header.hash(), view_from.hash());

        let found_to_header = a_to_b(from, to, 120);
        assert_eq!(found_to_header.hash(), view_to.hash());

        let found_0_header = a_to_b(from, 0, 120);
        assert_eq!(found_0_header.hash(), view_0.hash());
    }
}

#[test]
fn ttl_filter() {
    let mut filter = TtlFilter::default();
    let mut _faketime_guard = ckb_systemtime::faketime();
    _faketime_guard.set_faketime(0);
    filter.insert(1);
    let mut _faketime_guard = ckb_systemtime::faketime();
    _faketime_guard.set_faketime(FILTER_TTL * 1000 + 1000);
    filter.insert(2);
    filter.remove_expired();
    assert!(!filter.contains(&1));
    assert!(filter.contains(&2));
}
