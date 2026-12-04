use ckb_constant::sync::RETRY_ASK_TX_TIMEOUT_INCREASE;
use ckb_network::PeerIndex;
use ckb_shared::types::HeaderIndexView;
use ckb_types::{
    U256,
    core::{BlockNumber, EpochNumberWithFraction, HeaderBuilder},
    packed::Byte32,
    prelude::Entity,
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
    types::{ActiveChain, FILTER_TTL, TtlFilter, UnknownTxHashPriority},
};

const SKIPLIST_LENGTH: u64 = 10_000;

#[test]
fn unknown_tx_retry_uses_the_callers_clock_snapshot() {
    let initial = Instant::now();
    let now = initial + Duration::from_secs(1);
    let mut priority = UnknownTxHashPriority::new(0.into(), initial);
    priority.push_peer(1.into());
    assert_eq!(priority.next_request_peer(initial), Some(0.into()));

    assert_eq!(priority.next_request_peer(now), Some(1.into()));
    assert_eq!(
        priority.next_request_at(),
        now + RETRY_ASK_TX_TIMEOUT_INCREASE
    );
}

#[test]
fn unknown_tx_batch_entries_share_the_callers_clock_snapshot() {
    let (sync_shared, _chain) = build_chain(0);
    let state = sync_shared.state();
    let now = Instant::now();
    let first = Byte32::from_slice(&[1; 32]).expect("valid transaction hash");
    let second = Byte32::from_slice(&[2; 32]).expect("valid transaction hash");

    let _ = state.add_ask_for_txs_at(PeerIndex::from(0), vec![first.clone(), second.clone()], now);

    let unknown_tx_hashes = state.unknown_tx_hashes();
    assert_eq!(
        unknown_tx_hashes
            .get_priority(&first)
            .expect("first transaction queued")
            .next_request_at(),
        now
    );
    assert_eq!(
        unknown_tx_hashes
            .get_priority(&second)
            .expect("second transaction queued")
            .next_request_at(),
        now
    );
}

#[test]
fn getheaders_pending_entry_uses_the_callers_clock_snapshot() {
    let now = Instant::now();
    let key = (PeerIndex::from(0), Byte32::zero());
    let mut pending_get_headers = lru::LruCache::new(1);

    ActiveChain::record_pending_getheaders_request(&mut pending_get_headers, key.clone(), now);

    assert_eq!(pending_get_headers.get(&key), Some(&now));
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
