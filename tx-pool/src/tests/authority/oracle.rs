//! Shared pure-math DAG generators, closure helpers, and invariant oracles used
//! across authority graph, aggregate, eviction, ranking, and packing tests.
use super::super::{
    membership::{self, Aggregate, NeighborhoodTotals},
    model::{Accepted, Entry, Phase, Source, Status, VerifiedScripts, hash_key},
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

/// Independent brute-force ancestor/descendant neighborhood totals oracle.
pub(in crate::authority) fn reference_totals(
    members: &BTreeMap<Byte32, Arc<Entry>>,
    max_ancestors: usize,
) -> FastHashMap<[u8; 32], NeighborhoodTotals> {
    let mut children: BTreeMap<Byte32, Vec<Byte32>> = BTreeMap::new();
    for (hash, entry) in members {
        for &parent in &entry.accepted().unwrap().parents {
            children
                .entry(Byte32::new(parent))
                .or_default()
                .push(hash.clone());
        }
    }
    let sum = |set: &BTreeSet<Byte32>| {
        set.iter().fold(Aggregate::default(), |acc, hash| {
            acc.checked_add(Aggregate::one(members[hash].accepted().unwrap()))
                .unwrap()
        })
    };
    members
        .keys()
        .map(|hash| {
            let (mut anc, mut stack) = (BTreeSet::new(), vec![hash.clone()]);
            while let Some(cur) = stack.pop() {
                if anc.insert(cur.clone()) {
                    assert!(anc.len() <= max_ancestors);
                    stack.extend(
                        members[&cur]
                            .accepted()
                            .unwrap()
                            .parents
                            .iter()
                            .copied()
                            .map(Byte32::new),
                    );
                }
            }
            let (mut desc, mut stack) = (BTreeSet::new(), vec![hash.clone()]);
            while let Some(cur) = stack.pop() {
                if desc.insert(cur.clone())
                    && let Some(kids) = children.get(&cur)
                {
                    stack.extend(kids.iter().cloned());
                }
            }
            (
                hash_key(hash),
                NeighborhoodTotals {
                    ancestors: sum(&anc),
                    descendants: sum(&desc),
                },
            )
        })
        .collect()
}

/// Verify every accepted owner's stored descendant aggregate agrees with full recomputation.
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
    let expected = membership::aggregates(accepted.iter().copied(), max_ancestors).unwrap();
    for entry in accepted {
        let hash = entry.hash_bytes();
        assert_eq!(
            state.descendant_aggregate_for(&hash, entry.accepted().unwrap()),
            expected[&hash].descendants,
            "{label}"
        );
    }
}
