use super::chunk::{snapshot, tx_pool_config};
use super::util::{build_tx, build_tx_with_dep};
use crate::TxEntry;
use crate::callback::Callbacks;
use crate::component::pool_map::Status::{Gap, Pending, Proposed};
use crate::component::pool_map::{PoolMap, Status};
use crate::error::Reject;
use crate::pool::TxPool;
use ckb_chain_spec::consensus::ConsensusBuilder;
use ckb_types::core::{Capacity, TransactionView};
use ckb_types::packed::Byte32;
use std::collections::HashSet;
use std::sync::Arc;

fn entry(tx: TransactionView, fee: u64, size: usize, cycles: u64) -> TxEntry {
    TxEntry::dummy_resolve(tx, cycles, Capacity::shannons(fee), size)
}

fn reference(index: u32, fee: u64) -> TxEntry {
    let hash = Byte32::zero();
    entry(
        build_tx_with_dep(vec![(&hash, index)], vec![(&hash, 0)], 1),
        fee,
        100,
        700,
    )
}

fn consumer(size: usize, cycles: u64) -> TxEntry {
    entry(build_tx(vec![(&Byte32::zero(), 0)], 1), 1, size, cycles)
}

fn insert(pool: &mut PoolMap, tx: &TxEntry, status: Status, evicted: &[&TxEntry]) {
    let (inserted, removed) = pool.add_entry(tx.clone(), status).unwrap();
    assert!(inserted);
    assert_eq!(
        removed
            .iter()
            .map(TxEntry::proposal_short_id)
            .collect::<HashSet<_>>(),
        evicted.iter().map(|tx| tx.proposal_short_id()).collect()
    );
}

// Derive the expected totals from the original fixtures, independently of PoolMap.
fn assert_pool(pool: &PoolMap, expected: &[(&TxEntry, Status)]) {
    assert_eq!(pool.size(), expected.len());
    for (tx, status) in expected {
        assert_eq!(
            pool.get_by_id(&tx.proposal_short_id()).unwrap().status,
            *status
        );
    }
    let count = |status| expected.iter().filter(|(_, s)| *s == status).count();
    assert_eq!(
        (pool.pending_count, pool.gap_count, pool.proposed_count),
        (count(Pending), count(Gap), count(Proposed))
    );
    assert_eq!(
        (pool.total_tx_size, pool.total_tx_cycles),
        (
            expected.iter().map(|(tx, _)| tx.size).sum(),
            expected.iter().map(|(tx, _)| tx.cycles).sum()
        )
    );
}

fn drain(pool: &mut PoolMap, mut remaining: Vec<(&TxEntry, Status)>) {
    while let Some((tx, _)) = remaining.pop() {
        pool.remove_entry(&tx.proposal_short_id()).unwrap();
        assert_pool(pool, &remaining);
    }
}

#[test]
fn ancestor_limit_keeps_unrelated_and_higher_fee_entries() {
    let unrelated = entry(build_tx(vec![(&Byte32::zero(), 9)], 1), 1, 43, 71);
    let parents = [reference(1, 10), reference(2, 20), reference(3, 30)];
    let refs = parents.each_ref();
    let new = consumer(55, 121);
    // Three referencing parents plus the consumer. Equality must not evict.
    for (limit, removed) in [(4, 0), (3, 1), (2, 2)] {
        let mut pool = PoolMap::new(limit);
        insert(&mut pool, &unrelated, Pending, &[]);
        for tx in refs.into_iter().rev() {
            insert(&mut pool, tx, Pending, &[]);
        }
        insert(&mut pool, &new, Pending, &refs[..removed]);
        let mut expected = vec![(&unrelated, Pending), (&new, Pending)];
        expected.extend(parents[removed..].iter().map(|tx| (tx, Pending)));
        assert_pool(&pool, &expected);
        assert_eq!(
            pool.calc_ancestors(&new.proposal_short_id()).len(),
            limit - 1
        );
    }
}

#[test]
fn overlapping_candidates_charge_a_cascaded_child_only_once() {
    let mut pool = PoolMap::new(2);
    let parent = reference(1, 10);
    let child = entry(
        build_tx_with_dep(
            vec![(&parent.transaction().hash(), 0)],
            vec![(&Byte32::zero(), 0)],
            1,
        ),
        20,
        100,
        901,
    );
    let next = reference(2, 30);
    let survivor = reference(3, 40);
    let new = consumer(33, 145);
    for tx in [&parent, &child, &next, &survivor] {
        insert(&mut pool, tx, Pending, &[]);
    }
    // Removing the parent also removes the second candidate. Three entries
    // still count toward the limit, so the loop must pass the stale child.
    assert!(
        pool.calc_descendants(&parent.proposal_short_id())
            .contains(&child.proposal_short_id())
    );
    let order: Vec<_> = pool
        .entries
        .iter_by_evict_key()
        .map(|e| e.id.clone())
        .collect();
    assert_eq!(
        order,
        [&parent, &child, &next, &survivor].map(TxEntry::proposal_short_id)
    );
    insert(&mut pool, &new, Pending, &[&parent, &child, &next]);
    assert_pool(&pool, &[(&survivor, Pending), (&new, Pending)]);
}

#[test]
fn mixed_status_cascade_preserves_counts_until_drained() {
    let root = reference(1, 10);
    let middle = entry(
        build_tx(vec![(&root.transaction().hash(), 0)], 1),
        20,
        51,
        201,
    );
    let tip = entry(
        build_tx_with_dep(
            vec![(&middle.transaction().hash(), 0)],
            vec![(&Byte32::zero(), 2)],
            1,
        ),
        30,
        63,
        305,
    );
    let unrelated = entry(build_tx(vec![(&Byte32::zero(), 9)], 1), 40, 74, 499);
    let new = entry(
        build_tx(vec![(&Byte32::zero(), 0), (&Byte32::zero(), 2)], 1),
        1,
        88,
        613,
    );
    for status in [Pending, Gap, Proposed] {
        let mut pool = PoolMap::new(3);
        let before = [
            (&root, Pending),
            (&middle, Gap),
            (&tip, Proposed),
            (&unrelated, Gap),
        ];
        for (tx, state) in before {
            insert(&mut pool, tx, state, &[]);
        }
        assert_pool(&pool, &before);
        insert(&mut pool, &new, status, &[&root, &middle, &tip]);
        let remaining = vec![(&unrelated, Gap), (&new, status)];
        assert_pool(&pool, &remaining);
        drain(&mut pool, remaining);
    }
}

#[test]
fn limit_size_keeps_the_lowest_fee_consumer_across_eviction_rounds() {
    let mut config = tx_pool_config();
    config.max_ancestors_count = 1;
    config.max_tx_pool_size = 120;
    let mut pool = TxPool::new(
        config,
        snapshot(Arc::new(ConsensusBuilder::default().build())),
    );
    let callbacks = Callbacks::new();
    let hash = Byte32::zero();
    let mut survivors = vec![entry(build_tx(vec![(&hash, 99)], 1), 50, 20, 50)];
    insert(&mut pool.pool_map, &survivors[0], Pending, &[]);
    // Refill to exactly 120 bytes each round. Evictions total 240 bytes.
    for (index, size, fee) in [(1, 100, 3), (2, 80, 2), (3, 60, 1)] {
        let parent = entry(
            build_tx_with_dep(vec![(&hash, index + 10)], vec![(&hash, index)], 1),
            100,
            size,
            700,
        );
        let new = entry(build_tx(vec![(&hash, index)], 1), fee, 20, 101);
        insert(&mut pool.pool_map, &parent, Pending, &[]);
        assert_eq!(pool.pool_map.total_tx_size, pool.config.max_tx_pool_size);
        insert(&mut pool.pool_map, &new, Pending, &[&parent]);
        let id = new.proposal_short_id();
        assert_eq!(
            pool.pool_map
                .next_evict_entry(|entry| entry.status == Pending)
                .map(|entry| entry.id.clone()),
            Some(id)
        );
        survivors.push(new);
        let expected: Vec<_> = survivors.iter().map(|tx| (tx, Pending)).collect();
        pool.limit_size(&callbacks);
        assert_pool(&pool.pool_map, &expected);
    }
    drain(
        &mut pool.pool_map,
        survivors.iter().map(|tx| (tx, Pending)).collect(),
    );
}

fn assert_rejected_without_changes(
    pool: &mut PoolMap,
    tx: TxEntry,
    existing: &[&TxEntry],
) -> Reject {
    let edges = pool.edges.clone();
    let links = pool.links.inner.clone();
    let err = pool.add_entry(tx, Pending).unwrap_err();
    assert_pool(
        pool,
        &existing.iter().map(|tx| (*tx, Pending)).collect::<Vec<_>>(),
    );
    assert_eq!(pool.edges.inputs, edges.inputs);
    assert_eq!(pool.edges.deps, edges.deps);
    assert_eq!(pool.edges.header_deps, edges.header_deps);
    assert_eq!(pool.links.inner.len(), links.len());
    for (id, before) in links {
        assert_eq!(pool.links.inner[&id].parents, before.parents);
        assert_eq!(pool.links.inner[&id].children, before.children);
    }
    err
}

#[test]
fn overflow_rejects_before_eviction_but_exact_max_is_allowed() {
    let parent = reference(1, 10);
    let unrelated = entry(build_tx(vec![(&Byte32::zero(), 9)], 1), 40, 100, 700);
    let mut pool = PoolMap::new(1);
    insert(&mut pool, &parent, Pending, &[]);
    insert(&mut pool, &unrelated, Pending, &[]);
    let size = usize::MAX - unrelated.size;
    let cycles = u64::MAX - unrelated.cycles;
    for tx in [consumer(size + 1, 1), consumer(1, cycles + 1)] {
        assert!(matches!(
            assert_rejected_without_changes(&mut pool, tx, &[&parent, &unrelated]),
            Reject::Full(_)
        ));
    }
    // Same topology and transaction ID, with both post-eviction sums exactly MAX.
    let new = consumer(size, cycles);
    insert(&mut pool, &new, Pending, &[&parent]);
    assert_pool(&pool, &[(&unrelated, Pending), (&new, Pending)]);
}

#[test]
fn too_many_non_evictable_ancestors_leave_references_intact() {
    let mut pool = PoolMap::new(2);
    let parent = reference(1, 10);
    let a = entry(build_tx(vec![(&Byte32::zero(), 2)], 1), 20, 50, 101);
    let b = entry(build_tx(vec![(&Byte32::zero(), 3)], 1), 30, 60, 202);
    let existing = [&parent, &a, &b];
    for tx in existing {
        insert(&mut pool, tx, Pending, &[]);
    }
    let tx = build_tx(
        vec![
            (&Byte32::zero(), 0),
            (&a.transaction().hash(), 0),
            (&b.transaction().hash(), 0),
        ],
        1,
    );
    assert!(matches!(
        assert_rejected_without_changes(&mut pool, entry(tx, 1, 20, 1), &existing),
        Reject::ExceededMaximumAncestorsCount
    ));
}
