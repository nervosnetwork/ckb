//! Shared pure-math DAG generators, closure helpers, and invariant oracles used
//! across authority graph, aggregate, eviction, ranking, and packing tests.
use super::super::{
    eviction::EvictionKey,
    model::{
        Accepted, Aggregate, Entry, NeighborhoodTotals, Phase, Source, Status, VerifiedScripts,
    },
    residency::AcceptedResolution,
    store::Store,
};
use super::common::spend;
use crate::util::FastHashMap;
use ckb_types::{
    bytes::Bytes,
    core::{Capacity, TransactionBuilder, cell::ResolvedTransaction},
    packed::{Byte32, CellDep, CellInput, CellOutput, OutPoint},
    prelude::*,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

/// Decode bitmask `mask` into a forward-acyclic parent list on `0..len`.
pub(in crate::authority) fn dag(len: usize, mask: usize) -> Vec<Vec<usize>> {
    let mut bit = 0;
    (0..len)
        .map(|child| {
            (0..child)
                .filter(|_| {
                    let present = mask & (1 << bit) != 0;
                    bit += 1;
                    present
                })
                .collect()
        })
        .collect()
}

/// Reachable closure starting from `index` following directed adjacency lists `edges`.
pub(in crate::authority) fn closure(index: usize, edges: &[Vec<usize>]) -> BTreeSet<usize> {
    let (mut seen, mut stack) = (BTreeSet::new(), vec![index]);
    while let Some(node) = stack.pop() {
        if seen.insert(node) {
            stack.extend(&edges[node]);
        }
    }
    seen
}

/// Build synthetic accepted `Entry` fixtures matching `parents` DAG topology.
/// When `mixed_edges` is true, parent edges alternate between input and cell_dep
/// links (with `len` outputs per node); otherwise edges are pure cell_deps.
pub(in crate::authority) fn dag_entries(
    parents: &[Vec<usize>],
    mixed_edges: bool,
    metrics: impl Fn(usize, usize) -> (u64, u64, u64),
) -> Vec<Arc<Entry>> {
    let mut owners: Vec<Arc<Entry>> = Vec::with_capacity(parents.len());
    for (index, incoming) in parents.iter().enumerate() {
        let tx = if mixed_edges {
            let mut builder = TransactionBuilder::default().version(index as u32);
            for &parent in incoming {
                let pt = OutPoint::new(owners[parent].hash(), index as u32);
                builder = if (index + parent) % 2 == 0 {
                    builder.input(CellInput::new(pt, 0))
                } else {
                    builder.cell_dep(CellDep::new_builder().out_point(pt).build())
                };
            }
            for _ in parents {
                builder = builder
                    .output(CellOutput::default())
                    .output_data(Bytes::new().pack());
            }
            Arc::new(builder.build())
        } else {
            let deps: Vec<_> = incoming
                .iter()
                .map(|&parent| OutPoint::new(owners[parent].hash(), 0))
                .collect();
            Arc::new(spend(index as u32, &[], &deps))
        };
        let size = tx.data().serialized_size_in_block();
        let (fee, cycles, arrival) = metrics(index, size);
        let accepted = Accepted {
            resolution: AcceptedResolution::from_resolved(&ResolvedTransaction::dummy_resolve(
                tx.as_ref().clone(),
            )),
            scripts: VerifiedScripts::Fixture(cycles),
            fee: Capacity::shannons(fee),
            size,
            timestamp: index as u64,
            parents: incoming.iter().map(|&p| owners[p].hash_bytes()).collect(),
            context_sensitive: false,
            forced_status: Some(Status::Proposed),
        };
        owners.push(Entry::try_new(tx, arrival, Source::Local, Phase::Accepted(accepted)).unwrap());
    }
    owners
}

/// Independent brute-force ancestor/descendant neighborhood totals oracle over
/// arbitrary accepted owners without calling production parent/aggregate logic.
///
/// Reconstructs pool parent edges directly from each transaction's inputs and
/// cell deps (plus resolved dep-group members) intersected with the accepted
/// member set, verifies stored `accepted.parents` agrees, and sums `(count,
/// bytes, cycles, fee)` with plain Rust checked arithmetic.
pub(in crate::authority) fn reference_totals_iter<'a>(
    entries: impl IntoIterator<Item = &'a Arc<Entry>>,
    max_ancestors: usize,
) -> FastHashMap<[u8; 32], NeighborhoodTotals> {
    let members: BTreeMap<[u8; 32], (&'a Entry, &'a Accepted)> = entries
        .into_iter()
        .map(|entry| {
            (
                entry.hash_bytes(),
                (entry.as_ref(), entry.accepted().unwrap()),
            )
        })
        .collect();
    let mut parents: BTreeMap<[u8; 32], BTreeSet<[u8; 32]>> = BTreeMap::new();
    let mut children: BTreeMap<[u8; 32], Vec<[u8; 32]>> = BTreeMap::new();
    for (&hash, &(entry, accepted)) in &members {
        let mut derived = BTreeSet::new();
        for pt in entry.transaction.input_pts_iter() {
            let mut tx_hash = [0u8; 32];
            tx_hash.copy_from_slice(pt.tx_hash().as_slice());
            if tx_hash != hash && members.contains_key(&tx_hash) {
                derived.insert(tx_hash);
            }
        }
        for dep in entry.transaction.cell_deps_iter() {
            let mut tx_hash = [0u8; 32];
            tx_hash.copy_from_slice(dep.out_point().tx_hash().as_slice());
            if tx_hash != hash && members.contains_key(&tx_hash) {
                derived.insert(tx_hash);
            }
        }
        for key in accepted.dep_keys() {
            let tx_hash = *key.tx_hash();
            if tx_hash != hash && members.contains_key(&tx_hash) {
                derived.insert(tx_hash);
            }
        }
        let stored: BTreeSet<[u8; 32]> = accepted.parents.iter().copied().collect();
        assert_eq!(
            stored, derived,
            "stored accepted.parents diverged from raw transaction dependencies"
        );
        for &parent in &derived {
            children.entry(parent).or_default().push(hash);
        }
        parents.insert(hash, derived);
    }
    let sum = |set: &BTreeSet<[u8; 32]>| -> Aggregate {
        let (mut count, mut bytes, mut cycles, mut fee) = (0usize, 0usize, 0u64, 0u128);
        for hash in set {
            let (_, acc) = members[hash];
            count = count.checked_add(1).unwrap();
            bytes = bytes.checked_add(acc.size).unwrap();
            cycles = cycles.checked_add(acc.scripts.cycles()).unwrap();
            fee = fee.checked_add(u128::from(acc.fee.as_u64())).unwrap();
        }
        Aggregate {
            count,
            bytes,
            cycles,
            fee,
        }
    };
    members
        .keys()
        .map(|&hash| {
            let (mut anc, mut stack) = (BTreeSet::new(), vec![hash]);
            while let Some(cur) = stack.pop() {
                if anc.insert(cur) {
                    assert!(anc.len() <= max_ancestors);
                    stack.extend(parents[&cur].iter().copied());
                }
            }
            let (mut desc, mut stack) = (BTreeSet::new(), vec![hash]);
            while let Some(cur) = stack.pop() {
                if desc.insert(cur)
                    && let Some(kids) = children.get(&cur)
                {
                    stack.extend(kids.iter().copied());
                }
            }
            (
                hash,
                NeighborhoodTotals {
                    ancestors: sum(&anc),
                    descendants: sum(&desc),
                },
            )
        })
        .collect()
}

/// Independent brute-force ancestor/descendant neighborhood totals oracle.
pub(in crate::authority) fn reference_totals(
    members: &BTreeMap<Byte32, Arc<Entry>>,
    max_ancestors: usize,
) -> FastHashMap<[u8; 32], NeighborhoodTotals> {
    reference_totals_iter(members.values(), max_ancestors)
}

/// Verify every accepted owner's stored descendant aggregate agrees with the
/// pure set-based independent oracle.
pub(in crate::authority) fn assert_descendants_oracle(
    store: &Store,
    max_ancestors: usize,
    label: &str,
) {
    let state = store.state_read();
    let accepted: Vec<&Arc<Entry>> = state
        .owners
        .values()
        .filter(|entry| entry.accepted().is_some())
        .collect();
    let expected = reference_totals_iter(accepted.iter().copied(), max_ancestors);
    for entry in accepted {
        let hash = entry.hash_bytes();
        assert_eq!(
            state.descendant_aggregate_for(&hash, entry.accepted().unwrap()),
            expected[&hash].descendants,
            "{label}"
        );
    }
}

/// Verify all core `AuthorityState` derived indexes (proposals, eviction bounds,
/// band counts, `spent_deps_count`, and descendant aggregates) against pure
/// independent set computations.
pub(in crate::authority) fn assert_store_invariants(
    store: &Store,
    max_ancestors: usize,
    label: &str,
) {
    let state = store.state_read();
    assert_eq!(
        state.owners.len(),
        state.proposals.len(),
        "{label}: owners/proposals mismatch"
    );
    let accepted: Vec<&Arc<Entry>> = state
        .owners
        .values()
        .filter(|e| e.accepted().is_some())
        .collect();
    assert_eq!(state.usage.accepted.items, accepted.len(), "{label}");
    assert_eq!(state.eviction_bounds.len(), accepted.len(), "{label}");
    let (mut gap, mut proposed) = (0usize, 0usize);
    for entry in &accepted {
        let acc = entry.accepted().unwrap();
        assert!(
            state.eviction_bounds.contains(&EvictionKey::new(
                acc,
                entry.arrival,
                entry.hash_bytes()
            )),
            "{label}: missing eviction bound"
        );
        let status = acc.status(&entry.transaction, &state.snapshot);
        gap += usize::from(status == Status::Gap);
        proposed += usize::from(status == Status::Proposed);
    }
    assert_eq!(
        (state.gap_count, state.proposed_count),
        (gap, proposed),
        "{label}: band counts"
    );
    let expected_spent = state
        .cell_deps
        .keys()
        .filter(|k| state.spenders.contains_key(*k))
        .count();
    assert_eq!(
        state.spent_deps_count, expected_spent,
        "{label}: spent_deps_count"
    );
    let expected = reference_totals_iter(accepted.iter().copied(), max_ancestors);
    for (hash, totals) in &expected {
        assert_eq!(
            state.descendant_aggregate(hash).unwrap(),
            totals.descendants,
            "{label}: descendant aggregate"
        );
        assert_eq!(
            state.descendants.contains_key(hash),
            totals.descendants.count > 1,
            "{label}: sparse leaf omission"
        );
    }
    assert_eq!(
        state.descendants.len(),
        expected
            .values()
            .filter(|t| t.descendants.count > 1)
            .count(),
        "{label}: descendants table size"
    );
}
