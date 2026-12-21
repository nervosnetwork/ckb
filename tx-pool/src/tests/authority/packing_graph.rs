//! Independent graph, greedy-policy and lifetime checks for compiled packing.
use super::*;
use crate::authority::model::{Entry, Phase, Source, VerifiedScripts};
use crate::error::Reject;
use ckb_proposal_table::ProposalView;
use ckb_test_chain_utils::MockStore;
use ckb_types::core::tx_pool::get_transaction_weight;
use ckb_types::{
    bytes::Bytes,
    core::{FeeRate, TransactionBuilder, cell::ResolvedTransaction},
    packed::{CellDep, CellInput, CellOutput, OutPoint},
    prelude::*,
};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
};

pub(super) fn fixture(
    parents: &[Vec<usize>],
    metrics: impl Fn(usize, usize) -> (u64, u64, u64),
) -> Vec<Arc<Entry>> {
    let mut owners: Vec<Arc<Entry>> = Vec::new();
    for (index, incoming) in parents.iter().enumerate() {
        let mut transaction = TransactionBuilder::default().version(index as u32);
        for &parent in incoming {
            // Distinct child outputs avoid introducing read/spend constraints
            // between siblings. Both kinds of causal edge are represented.
            let point = OutPoint::new(owners[parent].hash(), index as u32);
            transaction = if (index + parent) % 2 == 0 {
                transaction.input(CellInput::new(point, 0))
            } else {
                transaction.cell_dep(CellDep::new_builder().out_point(point).build())
            };
        }
        for _ in parents {
            transaction = transaction
                .output(CellOutput::default())
                .output_data(Bytes::new().pack());
        }
        let transaction = Arc::new(transaction.build());
        let size = transaction.data().serialized_size_in_block();
        let (fee, cycles, arrival) = metrics(index, size);
        let accepted = Accepted {
            resolution: crate::authority::residency::AcceptedResolution::from_resolved(
                &ResolvedTransaction::dummy_resolve(transaction.as_ref().clone()),
            ),
            scripts: VerifiedScripts::Fixture(cycles),
            fee: Capacity::shannons(fee),
            size,
            timestamp: index as u64,
            parents: incoming
                .iter()
                .map(|parent| owners[*parent].hash_bytes())
                .collect(),
            context_sensitive: false,
            forced_status: Some(Status::Proposed),
        };
        owners.push(
            Entry::try_new(
                transaction,
                arrival,
                Source::Local,
                Phase::Accepted(accepted),
            )
            .unwrap(),
        );
    }
    owners
}

pub(super) fn dag(len: usize, mask: usize) -> Vec<Vec<usize>> {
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

// The oracle derives edges from transaction inputs and resolved dependencies,
// independently of Accepted.parents and every compiled graph field.
fn semantic_parents(owners: &[Arc<Entry>]) -> Vec<Vec<usize>> {
    let indices: BTreeMap<_, _> = owners
        .iter()
        .enumerate()
        .map(|(index, owner)| (owner.hash(), index))
        .collect();
    owners
        .iter()
        .map(|owner| {
            let accepted = owner.accepted().unwrap();
            owner
                .transaction
                .input_pts_iter()
                .map(|point| crate::util::OutPointKey::from_out_point(&point))
                .chain(accepted.dep_keys())
                .filter_map(|key| indices.get(&Byte32::from(key.tx_hash())).copied())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect()
        })
        .collect()
}

pub(super) fn closure(index: usize, edges: &[Vec<usize>]) -> BTreeSet<usize> {
    let mut seen = BTreeSet::new();
    let mut pending = vec![index];
    while let Some(index) = pending.pop() {
        if seen.insert(index) {
            pending.extend(&edges[index]);
        }
    }
    seen
}

fn totals(owners: &[Arc<Entry>], package: &BTreeSet<usize>) -> (usize, u64, u64) {
    package
        .iter()
        .fold((0, 0, 0), |(bytes, cycles, fee), index| {
            let value = owners[*index].accepted().unwrap();
            (
                bytes + value.size,
                cycles + value.scripts.cycles(),
                fee + value.fee.as_u64(),
            )
        })
}

fn fits((bytes, cycles, _): (usize, u64, u64), limits: TemplatePackingLimits) -> bool {
    bytes <= limits.serialized_bytes && cycles <= limits.cycles
}

// Compare rational rates directly. Do not use PackageOrderKey, the production
// sort key, or cached aggregates to construct expected choices.
fn preference(
    owners: &[Arc<Entry>],
    left: (usize, &BTreeSet<usize>),
    right: (usize, &BTreeSet<usize>),
) -> Ordering {
    let score = |(index, package): (usize, &BTreeSet<usize>)| {
        let own = owners[index].accepted().unwrap();
        let (bytes, cycles, fee) = totals(owners, package);
        let package_weight = get_transaction_weight(bytes, cycles);
        let own_weight = get_transaction_weight(own.size, own.scripts.cycles());
        let own_fee = own.fee.as_u64();
        let (fee, weight) = if u128::from(own_fee) * u128::from(package_weight)
            < u128::from(fee) * u128::from(own_weight)
        {
            (own_fee, own_weight)
        } else {
            (fee, package_weight)
        };
        (u128::from(fee), u128::from(weight), package_weight)
    };
    let (fee, weight, package_weight) = score(left);
    let (other_fee, other_weight, other_package_weight) = score(right);
    (fee * other_weight)
        .cmp(&(other_fee * weight))
        .then_with(|| package_weight.cmp(&other_package_weight))
        .then_with(|| owners[right.0].arrival.cmp(&owners[left.0].arrival))
        .then_with(|| owners[right.0].hash().cmp(&owners[left.0].hash()))
}

pub(super) fn reference_order(owners: &[Arc<Entry>], parents: &[Vec<usize>]) -> Vec<usize> {
    let mut ordered = Vec::new();
    let mut visited = BTreeSet::new();
    while visited.len() < owners.len() {
        // Global preference ordering by rescanning the ready set: no heap,
        // indegree counter, local closure ordering or graph cache.
        let next = (0..owners.len())
            .filter(|index| !visited.contains(index))
            .filter(|index| {
                parents[*index]
                    .iter()
                    .all(|parent| visited.contains(parent))
            })
            .max_by(|left, right| {
                preference(
                    owners,
                    (*left, &closure(*left, parents)),
                    (*right, &closure(*right, parents)),
                )
            })
            .unwrap();
        visited.insert(next);
        ordered.push(next);
    }
    ordered
}

fn reference_pack(
    owners: &[Arc<Entry>],
    limits: TemplatePackingLimits,
    failure_bound: usize,
) -> Vec<Byte32> {
    let parents = semantic_parents(owners);
    let ordered = reference_order(owners, &parents);
    let mut queued: BTreeSet<_> = (0..owners.len())
        .filter(|index| {
            let package = closure(*index, &parents);
            package.iter().all(|member| {
                owners[*member].accepted().unwrap().forced_status == Some(Status::Proposed)
            }) && fits(totals(owners, &package), limits)
        })
        .collect();
    let mut selected = BTreeSet::new();
    let mut output = Vec::new();
    let mut failures = 0;
    while !queued.is_empty() {
        // Recompute every remaining package at each choice. A failed root is
        // terminal, as required by the existing bounded greedy policy.
        let remaining = |index| {
            closure(index, &parents)
                .difference(&selected)
                .copied()
                .collect()
        };
        let index = *queued
            .iter()
            .max_by(|left, right| {
                preference(
                    owners,
                    (**left, &remaining(**left)),
                    (**right, &remaining(**right)),
                )
            })
            .unwrap();
        queued.remove(&index);
        let package: BTreeSet<_> = remaining(index);
        let combined = selected.union(&package).copied().collect();
        if !fits(totals(owners, &combined), limits) {
            failures += 1;
            if failures > failure_bound {
                break;
            }
            continue;
        }
        for &member in &ordered {
            if package.contains(&member) {
                output.push(owners[member].hash());
                selected.insert(member);
                queued.remove(&member);
            }
        }
        failures = 0;
    }
    output
}

fn packed(selection: &Selection<'_>, limits: TemplatePackingLimits, bound: usize) -> Vec<Byte32> {
    selection
        .for_block()
        .unwrap()
        .pack_transactions_with_failure_bound(limits, bound)
        .unwrap()
        .iter()
        .map(|entry| entry.transaction().hash())
        .collect()
}

fn assert_graph(owners: &[Arc<Entry>], selection: &Selection<'_>) {
    let graph = selection.dag().expect("test fixture uses Dag graph");
    let parents = semantic_parents(owners);
    for (index, incoming) in parents.iter().enumerate() {
        let mut ordered_parents = incoming.clone();
        ordered_parents.sort_unstable_by_key(|parent| owners[*parent].hash());
        assert_eq!(&graph.parents[index], ordered_parents.as_slice());
        let children: Vec<_> = parents
            .iter()
            .enumerate()
            .filter_map(|(child, incoming)| incoming.contains(&index).then_some(child))
            .collect();
        assert_eq!(&graph.children[index], children.as_slice());
        let expected = closure(index, &parents);
        let (bytes, cycles, fee) = totals(owners, &expected);
        let actual = graph.ancestors[index];
        assert_eq!(actual.entries, expected.len());
        assert_eq!(
            (actual.serialized_bytes, actual.cycles, actual.fee.as_u64()),
            (bytes, cycles, fee)
        );
    }
}

#[test]
fn compiled_packing_matches_stateless_policy_on_every_five_node_dag() {
    let snapshot = crate::test_support::genesis_snapshot();
    for mask in 0..(1 << 10) {
        for pattern in 0..3 {
            let owners = fixture(&dag(5, mask), |index, size| match pattern {
                0 => (size as u64 * 17, size as u64 * 100, 0),
                1 => (
                    [1, 10_000, 1, 100_000_000, 20_000][index],
                    (index as u64 % 3) + 1,
                    index as u64,
                ),
                _ => (
                    (index as u64 * 17 % 7 + 1) * 1000,
                    (index as u64 + 1) * 10_000_000,
                    index as u64 % 2,
                ),
            });
            let selection = Selection::new(&owners, &snapshot, 5).unwrap();
            assert_graph(&owners, &selection);
            let mut reversed = owners.clone();
            reversed.reverse();
            let reversed_selection = Selection::new(&reversed, &snapshot, 5).unwrap();
            assert_graph(&reversed, &reversed_selection);
            let (bytes, cycles, _) = totals(&owners, &(0..5).collect());
            for (bytes, cycles) in [
                (0, 0),
                (bytes, cycles),
                (bytes - 1, cycles),
                (usize::MAX, cycles / 2),
                (bytes / 2, u64::MAX),
                (bytes * 3 / 5, cycles * 3 / 5),
            ] {
                let limits = TemplatePackingLimits::new(bytes, cycles);
                for bound in [0, 1, MAX_CONSECUTIVE_PACKING_FAILURES] {
                    let expected = reference_pack(&owners, limits, bound);
                    assert_eq!(
                        packed(&selection, limits, bound),
                        expected,
                        "mask={mask} pattern={pattern} limits={limits:?} bound={bound}"
                    );
                    assert_eq!(
                        packed(&reversed_selection, limits, bound),
                        expected,
                        "source order must not change selection"
                    );
                }
            }
        }
    }
}

#[test]
fn mixed_proposal_phases_preserve_global_package_priority_in_every_four_vertex_dag() {
    let snapshot = crate::test_support::genesis_snapshot();
    for mask in 0..(1 << 6) {
        for equal_fees in [false, true] {
            let owners = fixture(&dag(4, mask), |index, size| {
                (
                    if equal_fees {
                        size as u64 * 17
                    } else {
                        [1, 100_000, 60_000, 1_000_000][index]
                    },
                    1,
                    index as u64,
                )
            });
            for encoding in 0..81 {
                let mut digits = encoding;
                let mut phased: Vec<_> = owners
                    .iter()
                    .map(|owner| {
                        let mut accepted = owner.accepted().unwrap().clone();
                        accepted.forced_status =
                            Some([Status::Pending, Status::Gap, Status::Proposed][digits % 3]);
                        digits /= 3;
                        owner.with_phase(Phase::Accepted(accepted))
                    })
                    .collect();
                for reverse in [false, true] {
                    if reverse {
                        phased.reverse();
                    }
                    let selection = Selection::new(&phased, &snapshot, 4).unwrap();
                    for cycles in [1, 3, u64::MAX] {
                        let limits = TemplatePackingLimits::new(usize::MAX, cycles);
                        assert_eq!(
                            packed(&selection, limits, MAX_CONSECUTIVE_PACKING_FAILURES),
                            reference_pack(&phased, limits, MAX_CONSECUTIVE_PACKING_FAILURES),
                            "mask={mask} equal_fees={equal_fees} phases={encoding} reverse={reverse} cycles={cycles}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn already_selected_ancestors_still_determine_local_package_order() {
    let owners = fixture(
        &[vec![], vec![], vec![1], vec![0, 2], vec![1]],
        |index, _| {
            (
                [60_000, 1, 100_000_000, 800_000_000, 1_000_000_000][index],
                1,
                index as u64,
            )
        },
    );
    let snapshot = crate::test_support::genesis_snapshot();
    let selection = Selection::new(&owners, &snapshot, 5).unwrap();
    let limits = TemplatePackingLimits::new(usize::MAX, u64::MAX);
    let expected: Vec<_> = [1, 4, 0, 2, 3].map(|index| owners[index].hash()).into();
    assert_eq!(reference_pack(&owners, limits, 4000), expected);
    assert_eq!(packed(&selection, limits, 4000), expected);
}

#[test]
fn descendant_updates_cross_selected_intermediates_with_live_consumers() {
    let owners = fixture(&[vec![], vec![0], vec![1], vec![1], vec![]], |index, _| {
        ([1, 1, 1_000_000, 100_000, 60_000][index], 1, index as u64)
    });
    let snapshot = crate::test_support::genesis_snapshot();
    let selection = Selection::new(&owners, &snapshot, 5).unwrap();
    let limits = TemplatePackingLimits::new(usize::MAX, 4);
    let expected: Vec<_> = [0, 1, 2, 3].map(|index| owners[index].hash()).into();
    assert_eq!(reference_pack(&owners, limits, 4000), expected);
    assert_eq!(packed(&selection, limits, 4000), expected);
}

#[test]
fn overlapping_ancestor_closures_preserve_the_thousand_entry_boundary() {
    let mut owners: Vec<Arc<Entry>> = Vec::new();
    for index in 0..1001usize {
        let mut transaction = TransactionBuilder::default()
            .version(index as u32)
            .input(CellInput::new(
                OutPoint::new(Byte32::new([0xee; 32]), index as u32),
                0,
            ))
            .output(CellOutput::default())
            .output_data(Bytes::new().pack());
        for parent in owners.iter().rev().take(2) {
            transaction = transaction.cell_dep(
                CellDep::new_builder()
                    .out_point(OutPoint::new(parent.hash(), 0))
                    .build(),
            );
        }
        let transaction = Arc::new(transaction.build());
        let accepted = Accepted {
            resolution: crate::authority::residency::AcceptedResolution::from_resolved(
                &ResolvedTransaction::dummy_resolve(transaction.as_ref().clone()),
            ),
            scripts: VerifiedScripts::Fixture(index as u64 + 1),
            fee: Capacity::shannons(index as u64 + 1),
            size: transaction.data().serialized_size_in_block(),
            timestamp: index as u64,
            parents: owners
                .iter()
                .rev()
                .take(2)
                .map(|parent| parent.hash_bytes())
                .collect(),
            context_sensitive: false,
            forced_status: Some(Status::Proposed),
        };
        owners.push(
            Entry::try_new(
                transaction,
                index as u64,
                Source::Local,
                Phase::Accepted(accepted),
            )
            .unwrap(),
        );
    }
    let snapshot = crate::test_support::genesis_snapshot();
    let exact = &owners[..1000];
    let expected: Vec<_> = exact.iter().map(|owner| owner.hash()).collect();
    let selection = Selection::new(exact, &snapshot, 1000).unwrap();
    assert_graph(exact, &selection);
    assert_eq!(
        packed(
            &selection,
            TemplatePackingLimits::new(usize::MAX, u64::MAX),
            4000
        ),
        expected
    );
    let mut reversed = exact.to_vec();
    reversed.reverse();
    let selection = Selection::new(&reversed, &snapshot, 1000).unwrap();
    assert_graph(&reversed, &selection);
    assert_eq!(
        packed(
            &selection,
            TemplatePackingLimits::new(usize::MAX, u64::MAX),
            4000
        ),
        expected
    );
    for (owners, limit) in [(exact, 999), (owners.as_slice(), 1000)] {
        assert!(matches!(
            Selection::new(owners, &snapshot, limit),
            Err(Error::Rejected(Reject::ExceededMaximumAncestorsCount))
        ));
    }
    let gap: Vec<_> = owners
        .iter()
        .map(|owner| {
            let mut accepted = owner.accepted().unwrap().clone();
            accepted.forced_status = Some(Status::Gap);
            owner.with_phase(Phase::Accepted(accepted))
        })
        .collect();
    assert!(matches!(
        Selection::new(&gap, &snapshot, 1000),
        Err(Error::Rejected(Reject::ExceededMaximumAncestorsCount))
    ));
}

pub(super) fn change(owners: &mut [Arc<Entry>], index: usize, update: impl FnOnce(&mut Accepted)) {
    let mut value = owners[index].accepted().unwrap().clone();
    update(&mut value);
    owners[index] = owners[index].with_phase(Phase::Accepted(value));
}

#[test]
fn budget_exhaustion_keeps_a_small_child_after_its_large_parent_is_selected() {
    let snapshot = crate::test_support::genesis_snapshot();
    let mut owners = fixture(&[vec![], vec![0], vec![]], |index, _| {
        ([1_000_000, 100, 1][index], 1, index as u64)
    });
    for (index, witness_size) in [(0, 4096), (2, 1024)] {
        let owner = &owners[index];
        // Witnesses enlarge the parent without changing its children's out points.
        let transaction = Arc::new(
            owner
                .transaction
                .as_ref()
                .clone()
                .as_advanced_builder()
                .witness(Bytes::from(vec![0xaa; witness_size]).pack())
                .build(),
        );
        assert_eq!(transaction.hash(), owner.hash());
        let mut value = owner.accepted().unwrap().clone();
        value.size = transaction.data().serialized_size_in_block();
        value.resolution = crate::authority::residency::AcceptedResolution::from_resolved(
            &ResolvedTransaction::dummy_resolve(transaction.as_ref().clone()),
        );
        owners[index] = Entry::try_new(
            transaction,
            owner.arrival,
            owner.source,
            Phase::Accepted(value),
        )
        .unwrap();
    }
    let bytes = owners[0].accepted().unwrap().size + owners[1].accepted().unwrap().size;
    let limits = TemplatePackingLimits::new(bytes, 10);
    let expected = vec![owners[0].hash(), owners[1].hash()];
    assert_eq!(reference_pack(&owners, limits, 4000), expected);
    for _ in 0..2 {
        let selection = Selection::new(&owners, &snapshot, 3).unwrap();
        assert_eq!(packed(&selection, limits, 4000), expected);
        owners.reverse();
    }
}

#[test]
fn late_parent_package_uses_complete_ancestry_under_block_limits() {
    let snapshot = crate::test_support::genesis_snapshot();
    // This is the graph left by a reorg when a child was already accepted and
    // two formerly canonical ancestors re-enter the pool in parent-first order.
    let owners = fixture(&[vec![], vec![0], vec![1]], |index, _| {
        ([1, 1, 1_000_000][index], 100, index as u64)
    });
    let bytes: usize = owners[1..]
        .iter()
        .map(|owner| owner.accepted().unwrap().size)
        .sum();
    let actual: usize = owners
        .iter()
        .map(|owner| owner.accepted().unwrap().size)
        .sum();
    assert!(actual > bytes);
    let expected: Vec<_> = owners[..2].iter().map(|owner| owner.hash()).collect();
    for order in [owners.clone(), owners.into_iter().rev().collect()] {
        let selection = Selection::new(&order, &snapshot, 3).unwrap();
        for (bytes, cycles) in [(bytes, u64::MAX), (usize::MAX, 200), (bytes, 200)] {
            let packed = selection
                .for_block()
                .unwrap()
                .pack_transactions(TemplatePackingLimits::new(bytes, cycles))
                .unwrap();
            assert!(packed.iter().map(|entry| entry.size).sum::<usize>() <= bytes);
            assert!(packed.iter().map(|entry| entry.cycles).sum::<u64>() <= cycles);
            assert_eq!(
                packed
                    .iter()
                    .map(|entry| entry.transaction().hash())
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }
}

#[test]
fn budget_exhaustion_preserves_projected_arithmetic_rejection() {
    let snapshot = crate::test_support::genesis_snapshot();
    for bytes in [true, false] {
        let mut owners = fixture(&[vec![], vec![]], |_, _| (1, 1, 0));
        for index in 0..2 {
            change(&mut owners, index, |value| {
                value.size = if bytes { usize::MAX / 2 + 1 } else { 1 };
                value.scripts = VerifiedScripts::Fixture(if bytes { 1 } else { u64::MAX / 2 + 1 });
            });
        }
        let selection = Selection::new(&owners, &snapshot, 2).unwrap();
        let limits = TemplatePackingLimits::new(if bytes { usize::MAX } else { 1 }, u64::MAX);
        assert_eq!(
            selection
                .for_block()
                .and_then(|block| block.pack_transactions(limits)),
            Err(PackingError::Arithmetic)
        );
    }
}

// The live index is the single source of eviction totals. Exercise that
// implementation against the independent full-graph and overflow oracles.
fn live_eviction_ranks(
    owners: &[Arc<Entry>],
    snapshot: &Arc<Snapshot>,
) -> Result<Vec<crate::authority::eviction::EvictionRank>, Error> {
    use crate::authority::{
        eviction::EvictionRank,
        queue::Queues,
        state::{AuthorityState, CommitOutcome, EditBatch, OwnerEdit},
    };
    let mut state = AuthorityState::new(Arc::clone(snapshot));
    let edits: Vec<_> = owners
        .iter()
        .map(|owner| OwnerEdit::insert(owner.hash_bytes(), Arc::clone(owner)))
        .collect();
    let config = crate::authority::tests::common::config();
    let limits = crate::authority::budget::Limits::new(&config, snapshot.consensus())?;
    let usage = state.usage.plan_edits(&edits, &limits)?;
    state.apply_edits(
        EditBatch::many(edits),
        Vec::new(),
        usage,
        &Queues::new(config.verify_ordering, config.max_tx_verify_cycles),
        &mut CommitOutcome::default(),
    )?;
    owners
        .iter()
        .map(|owner| {
            let value = owner.accepted().unwrap();
            Ok(EvictionRank::for_accepted(
                value,
                value.status(&owner.transaction, snapshot),
                state.descendant_aggregate(&owner.hash_bytes())?,
                owner.arrival,
                &owner.hash(),
            ))
        })
        .collect()
}

#[test]
fn live_eviction_ranks_match_independent_descendant_sets() {
    let snapshot = crate::test_support::genesis_snapshot();
    for mask in 0..(1 << 10) {
        let mut owners = fixture(&dag(5, mask), |index, size| {
            (
                size as u64 * (index as u64 + 1) * 1000,
                100,
                4 - index as u64,
            )
        });
        for index in 0..owners.len() {
            change(&mut owners, index, |value| {
                value.forced_status =
                    Some([Status::Pending, Status::Gap, Status::Proposed][index % 3]);
            });
        }
        for _ in 0..2 {
            let parents = semantic_parents(&owners);
            let children: Vec<Vec<usize>> = (0..owners.len())
                .map(|parent| {
                    (0..owners.len())
                        .filter(|child| parents[*child].contains(&parent))
                        .collect()
                })
                .collect();
            let expected: Vec<_> = owners
                .iter()
                .enumerate()
                .map(|(index, owner)| {
                    let value = owner.accepted().unwrap();
                    let descendants = closure(index, &children);
                    let (bytes, cycles, fee) = totals(&owners, &descendants);
                    (
                        value.status(&owner.transaction, &snapshot),
                        FeeRate::calculate(
                            value.fee,
                            get_transaction_weight(value.size, value.scripts.cycles()),
                        )
                        .max(FeeRate::calculate(
                            Capacity::shannons(fee),
                            get_transaction_weight(bytes, cycles),
                        )),
                        descendants.len(),
                        owner.arrival,
                        owner.hash(),
                    )
                })
                .collect();
            assert_eq!(
                live_eviction_ranks(&owners, &snapshot)
                    .unwrap()
                    .into_iter()
                    .map(|rank| {
                        (
                            rank.status,
                            rank.fee,
                            rank.descendants,
                            rank.arrival,
                            Byte32::from(&rank.hash),
                        )
                    })
                    .collect::<Vec<_>>(),
                expected,
                "mask={mask}"
            );
            owners.reverse();
        }
    }
}

#[test]
fn live_eviction_clamps_wide_fees_and_rejects_resource_overflow() {
    let snapshot = crate::test_support::genesis_snapshot();
    let parents = [vec![], vec![0], vec![0]];
    let owners = fixture(&parents, |index, _| {
        (if index == 0 { 1 } else { u64::MAX - 1 }, 1, 0)
    });
    let ranks = live_eviction_ranks(&owners, &snapshot).unwrap();
    let bytes = owners
        .iter()
        .map(|owner| owner.accepted().unwrap().size)
        .sum();
    assert_eq!(
        ranks[0].fee,
        FeeRate::calculate(
            Capacity::shannons(u64::MAX),
            get_transaction_weight(bytes, 3)
        )
    );
    assert_eq!(ranks[0].descendants, 3);
    for bytes in [true, false] {
        let mut owners = fixture(&parents, |_, _| (1, 1, 0));
        for child in 1..3 {
            change(&mut owners, child, |value| {
                if bytes {
                    value.size = usize::MAX / 2;
                } else {
                    value.scripts = VerifiedScripts::Fixture(u64::MAX / 2 + 1);
                }
            });
        }
        // Every ancestor package fits its integer type; only the root's
        // descendant total overflows, so graph construction must succeed.
        Selection::new(&owners, &snapshot, 3).unwrap();
        // These synthetic totals cannot pass the live quota preflight.
        // Exercise the aggregate itself without installing an invalid batch.
        use crate::authority::membership::Aggregate;
        let total = owners
            .iter()
            .try_fold(Aggregate::default(), |total, owner| {
                total.checked_add(Aggregate::one(owner.accepted().unwrap()))
            });
        assert!(total.is_none());
    }
}

#[test]
fn compiled_graph_checks_limits_sources_cycles_and_arithmetic() {
    let snapshot = crate::test_support::genesis_snapshot();
    let chain: Vec<_> = (0..64)
        .map(|index| if index == 0 { vec![] } else { vec![index - 1] })
        .collect();
    let owners = fixture(&chain, |_, _| (1, 1, 0));
    assert_graph(&owners, &Selection::new(&owners, &snapshot, 64).unwrap());
    assert!(matches!(
        Selection::new(&owners, &snapshot, 63),
        Err(Error::Rejected(Reject::ExceededMaximumAncestorsCount))
    ));
    assert!(
        Selection::new(&[], &snapshot, 0)
            .unwrap()
            .candidates
            .is_empty()
    );
    assert!(matches!(
        Selection::new(&owners[..1], &snapshot, 0),
        Err(Error::Rejected(Reject::ExceededMaximumAncestorsCount))
    ));
    assert!(matches!(
        Selection::new(&owners[1..], &snapshot, 64),
        Err(Error::Fault("template graph"))
    ));
    let mut duplicate = owners[..1].to_vec();
    duplicate.push(Arc::clone(&owners[0]));
    assert!(matches!(
        Selection::new(&duplicate, &snapshot, 64),
        Err(Error::Fault("template graph"))
    ));
    let mut cycle = owners[..2].to_vec();
    let child = cycle[1].hash_bytes();
    change(&mut cycle, 0, |value| {
        value.parents.insert(child);
    });
    assert!(matches!(
        Selection::new(&cycle, &snapshot, 64),
        Err(Error::Fault("template graph"))
    ));
    for field in 0..3 {
        let mut overflow = owners[..2].to_vec();
        change(&mut overflow, 0, |value| match field {
            0 => value.size = usize::MAX,
            1 => value.scripts = VerifiedScripts::Fixture(u64::MAX),
            _ => value.fee = Capacity::shannons(u64::MAX),
        });
        assert!(matches!(
            Selection::new(&overflow, &snapshot, 64),
            Err(Error::Full(_))
        ));
    }
}

#[test]
fn causal_evaluation_finishes_the_last_ready_branch_first() {
    let snapshot = crate::test_support::genesis_snapshot();
    let owners = fixture(
        &[vec![], vec![0], vec![0], vec![], vec![1, 2, 3]],
        |_, _| (1, 1, 0),
    );
    let (_, _, topological) =
        Graph::build_topology(&Candidate::capture(&owners, &snapshot)).unwrap();
    // Root 3 precedes root 0; after 0 makes both children ready, child 2
    // precedes child 1. This order also determines cyclic replay's fallback.
    assert_eq!(topological, vec![3, 0, 2, 1, 4]);
}

#[test]
fn graph_structure_errors_precede_ancestor_limits_and_amounts_in_other_branches() {
    let snapshot = crate::test_support::genesis_snapshot();
    let mut owners = fixture(&[vec![], vec![0], vec![], vec![2]], |index, _| {
        (if index == 0 { u64::MAX } else { 1 }, 1, 0)
    });
    let child = owners[3].hash_bytes();
    change(&mut owners, 2, |value| {
        value.parents.insert(child);
    });
    for _ in 0..2 {
        for limit in [0, 1, 4] {
            assert!(matches!(
                Selection::new(&owners, &snapshot, limit),
                Err(Error::Fault("template graph"))
            ));
        }
        owners.reverse();
    }
}

#[test]
fn ancestor_count_precedes_arithmetic_only_when_the_next_member_exceeds_it() {
    let snapshot = crate::test_support::genesis_snapshot();
    for parents in [vec![vec![], vec![0]], vec![vec![], vec![], vec![0, 1]]] {
        let owners = fixture(&parents, |index, _| {
            (if index == 0 { u64::MAX } else { 1 }, 1, 0)
        });
        assert!(matches!(
            Selection::new(&owners, &snapshot, 1),
            Err(Error::Rejected(Reject::ExceededMaximumAncestorsCount))
        ));
        // The merge can still encounter amount overflow before discovering a
        // later distinct ancestor beyond this bound. Preserve that evaluation
        // precedence rather than counting the entire closure in a new pass.
        assert!(matches!(
            Selection::new(&owners, &snapshot, 2),
            Err(Error::Full(_))
        ));
    }
}

#[test]
fn graph_cache_rebuilds_for_replacement_order_limit_and_membership() {
    let snapshot = crate::test_support::genesis_snapshot();
    let mut owners = fixture(&[vec![], vec![0], vec![]], |index, _| {
        ([1, 1, 1000][index], 1, 0)
    });
    let mut cache = Cache::default();
    let limits = TemplatePackingLimits::new(usize::MAX, 2);
    let first = cache.selection(&owners, &snapshot, 3).unwrap();
    assert_eq!(
        packed(&first, limits, 4000),
        reference_pack(&owners, limits, 4000)
    );
    let first_graph = match &first.graph {
        SelectionGraph::Dag(graph) => Arc::clone(graph),
        SelectionGraph::Independent => panic!("expected Dag graph"),
    };
    let old_graph = Arc::downgrade(&first_graph);
    let second = cache.selection(&owners, &snapshot, 3).unwrap();
    let second_graph = match &second.graph {
        SelectionGraph::Dag(graph) => graph,
        SelectionGraph::Independent => panic!("expected Dag graph"),
    };
    assert!(Arc::ptr_eq(&first_graph, second_graph));
    drop((second, first_graph));
    let old_result = packed(&first, limits, 4000);
    drop(first);
    let old_hash = owners[1].hash();
    change(&mut owners, 1, |value| {
        value.fee = Capacity::shannons(100_000_000)
    });
    assert_eq!(owners[1].hash(), old_hash);
    let replacement = cache.selection(&owners, &snapshot, 3).unwrap();
    assert_eq!(
        replacement
            .for_block()
            .unwrap()
            .pack_transactions(limits)
            .map(|entries| entries
                .iter()
                .map(|entry| entry.transaction().hash())
                .collect::<Vec<_>>()),
        Ok(reference_pack(&owners, limits, 4000))
    );
    assert!(old_graph.upgrade().is_none());
    assert_ne!(packed(&replacement, limits, 4000), old_result);
    drop(replacement);
    owners.reverse();
    let reordered = cache.selection(&owners, &snapshot, 3).unwrap();
    assert_eq!(
        packed(&reordered, limits, 4000),
        reference_pack(&owners, limits, 4000)
    );
    let graph = match &reordered.graph {
        SelectionGraph::Dag(graph) => Arc::downgrade(graph),
        SelectionGraph::Independent => panic!("expected Dag graph"),
    };
    drop(reordered);
    assert!(matches!(
        cache.selection(&owners, &snapshot, 1),
        Err(Error::Rejected(Reject::ExceededMaximumAncestorsCount))
    ));
    assert!(graph.upgrade().is_none());
    assert!(cache.graph.is_none());
    cache.selection(&owners, &snapshot, 3).unwrap();
    let graph = Arc::downgrade(&cache.graph.as_ref().unwrap().graph);
    cache.selection(&[], &snapshot, 3).unwrap();
    assert!(graph.upgrade().is_none());
}

#[test]
fn one_time_selection_borrows_owners_without_retaining_source_allocations() {
    let snapshot = crate::test_support::genesis_snapshot();
    let owners = fixture(&[vec![], vec![0]], |_, _| (1, 1, 0));
    let selection = Selection::new(&owners, &snapshot, 2).unwrap();
    for owner in &owners {
        assert_eq!(Arc::strong_count(owner), 1);
        assert_eq!(Arc::weak_count(owner), 0);
    }
    let graph = match &selection.graph {
        SelectionGraph::Dag(graph) => Arc::clone(graph),
        SelectionGraph::Independent => panic!("expected Dag graph"),
    };
    let retired = Arc::downgrade(&owners[0]);
    drop(selection);
    drop(owners);
    assert!(retired.upgrade().is_none());
    assert_eq!(graph.parents.len(), 2);
}

#[test]
fn graph_cache_keeps_no_retired_owner_or_resolved_payload_alive() {
    let snapshot = crate::test_support::genesis_snapshot();
    let owners = fixture(&[vec![], vec![0]], |_, _| (1, 1, 0));
    let old_owner = Arc::downgrade(&owners[0]);
    let old_payload = Arc::downgrade(&owners[0].accepted().unwrap().resolution);
    let old_transaction = Arc::downgrade(&owners[0].transaction);
    let mut cache = Cache::default();
    cache.selection(&owners, &snapshot, 2).unwrap();
    let old_graph = Arc::downgrade(&cache.graph.as_ref().unwrap().graph);
    drop(owners);
    assert!(old_owner.upgrade().is_none());
    assert!(old_payload.upgrade().is_none());
    assert!(old_transaction.upgrade().is_none());
    assert!(old_graph.upgrade().is_some());
    drop(cache);
    assert!(old_graph.upgrade().is_none());
}

#[test]
fn cached_graph_uses_the_current_proposal_view_with_unchanged_owners() {
    let base = crate::test_support::genesis_snapshot();
    let store = MockStore::default();
    let mut owners = fixture(&[vec![], vec![0]], |_, _| (1, 1, 0));
    for index in 0..owners.len() {
        change(&mut owners, index, |value| value.forced_status = None);
    }
    let mut cache = Cache::default();
    let mut graph = None;
    for status in [
        Status::Pending,
        Status::Gap,
        Status::Proposed,
        Status::Pending,
    ] {
        let ids = || owners.iter().map(|owner| owner.proposal());
        let proposals = match status {
            Status::Pending => ProposalView::default(),
            Status::Gap => ProposalView::new(ids(), []),
            Status::Proposed => ProposalView::new([], ids()),
        };
        let snapshot = Snapshot::new(
            base.tip_header().clone(),
            base.total_difficulty().clone(),
            base.epoch_ext().clone(),
            store.store().get_snapshot(),
            proposals,
            base.cloned_consensus(),
        );
        let selection = cache.selection(&owners, &snapshot, 2).unwrap();
        let current_graph = match &selection.graph {
            SelectionGraph::Dag(graph) => graph,
            SelectionGraph::Independent => panic!("expected Dag graph"),
        };
        match &graph {
            None => graph = Some(Arc::clone(current_graph)),
            Some(graph) => assert!(Arc::ptr_eq(graph, current_graph)),
        }
        assert!(
            selection
                .candidates
                .iter()
                .all(|candidate| candidate.status == status)
        );
        assert_eq!(
            selection.for_block().unwrap().proposal_short_ids(2).len(),
            if status == Status::Pending { 2 } else { 0 }
        );
        assert_eq!(
            packed(&selection, TemplatePackingLimits::new(usize::MAX, 2), 4000).len(),
            if status == Status::Proposed { 2 } else { 0 }
        );
    }
}

#[test]
fn duplicate_selected_inputs_are_rejected_even_when_no_reordering_is_needed() {
    let snapshot = crate::test_support::genesis_snapshot();
    let mut owners = fixture(&[vec![], vec![]], |_, _| (1, 1, 0));
    let input = CellInput::new(OutPoint::new(Byte32::new([0xff; 32]), 0), 0);
    for owner in &mut owners {
        let transaction = Arc::new(
            owner
                .transaction
                .as_ref()
                .clone()
                .as_advanced_builder()
                .input(input.clone())
                .build(),
        );
        let mut value = owner.accepted().unwrap().clone();
        value.size = transaction.data().serialized_size_in_block();
        value.resolution = crate::authority::residency::AcceptedResolution::from_resolved(
            &ResolvedTransaction::dummy_resolve(transaction.as_ref().clone()),
        );
        *owner = Entry::try_new(
            transaction,
            owner.arrival,
            owner.source,
            Phase::Accepted(value),
        )
        .unwrap();
    }
    for status in [Status::Pending, Status::Gap, Status::Proposed] {
        for index in 0..owners.len() {
            change(&mut owners, index, |value| {
                value.forced_status = Some(status)
            });
        }
        let selection = Selection::new(&owners, &snapshot, 2).unwrap();
        assert!(matches!(
            super::replay_transactions(
                &owners,
                crate::authority::store::DependencyFacts::default()
            ),
            Err(Error::Fault("template graph"))
        ));
        if status == Status::Proposed {
            assert_eq!(
                selection.for_block().and_then(
                    |block| block.pack_transactions(TemplatePackingLimits::new(usize::MAX, 2))
                ),
                Err(PackingError::Projection)
            );
        }
    }
}

#[test]
fn cached_packed_reuses_exact_prefix_across_limit_changes() {
    use crate::authority::store::{Captured, DependencyFacts};

    let snapshot = crate::test_support::genesis_snapshot();
    let owners = fixture(&[vec![], vec![], vec![]], |index, _| {
        ([3_000, 2_000, 1_000][index], 100, index as u64)
    });
    let sizes: Vec<usize> = owners
        .iter()
        .map(|owner| owner.accepted().unwrap().size)
        .collect();
    let captured = Captured {
        view: 7,
        snapshot: Arc::clone(&snapshot),
        accepted_count: owners.len(),
        proposed_count: owners.len(),
        owners,
        accepted_revision: 1,
        accepted_detach_revision: 1,
        proposed_revision: 3,
        dependencies: DependencyFacts {
            no_pool_parents: true,
            no_spent_deps: true,
        },
    };
    let mut cache = Cache::default();
    let selection = cache.selection_captured(&captured, 100).unwrap();
    assert!(
        cache.graph.is_none(),
        "independent capture skips CachedGraph"
    );

    // Pack only the top two transactions (third does not fit).
    let two_limit = TemplatePackingLimits::new(sizes[0] + sizes[1] + 50, 1_000);
    let (packed_two, _, _) = cache
        .pack_transactions(&selection, &captured, 100, two_limit)
        .unwrap();
    assert_eq!(packed_two.len(), 2);

    // Partial pack (`ExactLimitsOnly`): identical limits hit, any changed
    // limits miss (preserving exact equivalence with entry filtering and
    // consecutive-failure bounds).
    assert!(cache.cached_packed(7, 3, 100, two_limit).is_some());
    let shrunk = TemplatePackingLimits::new(sizes[0] + sizes[1] + 40, 1_000);
    assert!(cache.cached_packed(7, 3, 100, shrunk).is_none());

    // Shrinking below used_bytes -> cache MISS.
    let too_small = TemplatePackingLimits::new(sizes[0] + sizes[1] - 1, 1_000);
    assert!(cache.cached_packed(7, 3, 100, too_small).is_none());

    // Expanding while an eligible Proposed tx remained unpacked -> cache MISS.
    let expanded = TemplatePackingLimits::new(sizes[0] + sizes[1] + sizes[2], 1_000);
    assert!(cache.cached_packed(7, 3, 100, expanded).is_none());

    // After packing ALL eligible Proposed txs (`AllEligiblePacked`), any limit
    // that still fits `(used_bytes, used_cycles)` hits the cache.
    let (packed_all, _, _) = cache
        .pack_transactions(&selection, &captured, 100, expanded)
        .unwrap();
    assert_eq!(packed_all.len(), 3);
    assert!(
        cache
            .cached_packed(
                7,
                3,
                100,
                TemplatePackingLimits::new(sizes[0] + sizes[1] + sizes[2] + 10_000, 10_000)
            )
            .is_some()
    );
    assert!(
        cache
            .cached_packed(
                7,
                3,
                100,
                TemplatePackingLimits::new(sizes[0] + sizes[1] + sizes[2], 300)
            )
            .is_some()
    );
    assert!(cache.cached_packed(7, 3, 100, expanded).is_some());
    assert!(cache.cached_packed(7, 3, 100, two_limit).is_none());
    assert!(
        cache
            .cached_packed(
                7,
                3,
                100,
                TemplatePackingLimits::new(sizes[0] + sizes[1] + sizes[2], 299)
            )
            .is_none()
    );
}

#[test]
fn cursor_ancestor_totals_preserve_original_dfs_error_priority() {
    // Reference pop-stack evaluator matching the original `stack.extend`/`pop`
    // order so any divergence in count-limit vs arithmetic-overflow precedence
    // across shared-ancestor multi-parent merges is caught directly.
    fn reference_error_kind(
        candidates: &[Candidate<'_>],
        parents: &Links,
        topological: &[usize],
        limit: usize,
    ) -> Result<Vec<PackageAggregate>, u8> {
        let len = candidates.len();
        let mut totals = vec![PackageAggregate::default(); len];
        let mut marks = vec![usize::MAX; len];
        let mut cached: Option<usize> = None;
        let mut stack = Vec::new();
        if limit == 0 && !topological.is_empty() {
            return Err(1);
        }
        let include = |total: PackageAggregate, index: usize| -> Result<PackageAggregate, u8> {
            if total.entries >= limit {
                return Err(1);
            }
            total
                .checked_add(PackageAggregate::one(&candidates[index]))
                .ok_or(2)
        };
        for &index in topological {
            totals[index] = match parents[index] {
                [] => {
                    marks[index] = index;
                    cached = Some(index);
                    PackageAggregate::one(&candidates[index])
                }
                [parent] => {
                    let total = include(totals[parent], index)?;
                    if cached == Some(parent) {
                        marks[index] = marks[parent];
                        cached = Some(index);
                    }
                    total
                }
                _ => {
                    let (mut total, generation) =
                        match cached.filter(|tip| parents[index].contains(tip)) {
                            Some(tip) => (include(totals[tip], index)?, marks[tip]),
                            None => (PackageAggregate::one(&candidates[index]), index),
                        };
                    marks[index] = generation;
                    stack.clear();
                    stack.extend(&parents[index]);
                    while let Some(parent) = stack.pop() {
                        if marks[parent] == generation {
                            continue;
                        }
                        total = include(total, parent)?;
                        marks[parent] = generation;
                        stack.extend(&parents[parent]);
                    }
                    cached = Some(index);
                    total
                }
            };
        }
        Ok(totals)
    }

    // 5-node shared-ancestor DAGs where one ancestor has extreme cycles
    // (`u64::MAX - 5`) and another branch pushes entry count past `limit = 3`,
    // creating genuine races between `ExceededMaximumAncestorsCount` and
    // `PackingError::Arithmetic`.
    let extreme_cycles = [
        [1, u64::MAX - 5, 10, 1, 1],
        [u64::MAX - 5, 1, 10, 1, 1],
        [10, 1, u64::MAX - 5, 1, 1],
        [1, 10, 1, u64::MAX - 5, 1],
    ];
    let mut saw_limit_err = 0usize;
    let mut saw_arith_err = 0usize;
    for mask in [
        0b11_1111_1111usize,
        0b10_1101_0111,
        0b11_0110_1011,
        0b11_1001_1101,
    ] {
        let parents = dag(5, mask);
        for cycles in extreme_cycles {
            let owners = fixture(&parents, |index, _| (100, cycles[index], index as u64));
            let candidates = Candidate::capture_with(&owners, |_| Status::Proposed);
            let (parent_links, _, topological) = Graph::build_topology(&candidates).unwrap();
            for limit in [2, 3, 4, 5] {
                let actual = match graph::Graph::new(&candidates, limit) {
                    Ok(g) => Ok(g.ancestors),
                    Err(Error::Rejected(Reject::ExceededMaximumAncestorsCount)) => {
                        saw_limit_err += 1;
                        Err(1u8)
                    }
                    Err(Error::Full(_)) => {
                        saw_arith_err += 1;
                        Err(2u8)
                    }
                    Err(other) => panic!("unexpected error: {other:?}"),
                };
                let expected =
                    reference_error_kind(&candidates, &parent_links, &topological, limit);
                assert_eq!(
                    actual, expected,
                    "mask={mask:#b} cycles={cycles:?} limit={limit}"
                );
            }
        }
    }
    assert!(saw_limit_err > 0 && saw_arith_err > 0);
}
