use super::*;
use crate::authority::store::Captured;
use crate::authority::{model::Status, tests::common};
use ckb_snapshot::Snapshot;
use ckb_types::packed::Byte32;
use ckb_types::packed::OutPoint;
use std::{collections::BTreeSet, sync::Arc};

fn mixed_owners(
    status: Status,
) -> (
    Vec<Arc<crate::authority::model::Entry>>,
    Arc<Snapshot>,
    Vec<Byte32>,
) {
    let store = common::store();
    let points: Vec<_> = (31..35)
        .map(|seed| OutPoint::new(Byte32::new([seed; 32]), 0))
        .collect();
    let a = common::spend(6700, &points[..1], &points[1..2]);
    let a = common::accept(&store, a, 1, 1, status);
    let b = common::spend(
        6701,
        &points[1..2],
        &[points[0].clone(), OutPoint::new(a.clone(), 0)],
    );
    let b = common::accept(&store, b, 2, 1, status);
    let c = common::spend(6702, &points[2..3], &points[3..4]);
    let c = common::accept(&store, c, 3, 1, status);
    let d = common::spend(6703, &points[3..4], &points[2..3]);
    let d = common::accept(&store, d, 4, 1, status);
    let e = common::spend(6704, &[], &[OutPoint::new(b.clone(), 0)]);
    let e = common::accept(&store, e, 5, 1, status);
    let f = common::accept(&store, common::output_tx(6705), 6, 1, status);
    let Captured {
        snapshot, owners, ..
    } = store.capture_accepted();
    (owners, snapshot, vec![a, b, c, d, e, f])
}

#[test]
fn precedence_subsets_match_transaction_relationships() {
    let (owners, snapshot, _) = mixed_owners(Status::Proposed);
    let selection =
        Selection::new(&owners, &snapshot, common::config().max_ancestors_count).unwrap();
    let count = selection.candidates.len();
    let original = selection
        .execution_graph(selection.read_before_spend().unwrap())
        .unwrap();
    // Every subset, including non-package-closed subsets, checks the stated
    // edge-source invariant independently of the SCC traversal implementation.
    for mask in 0..(1usize << count) {
        let active: Vec<_> = (0..count).map(|index| mask & (1 << index) != 0).collect();
        for parent in 0..count {
            let induced: Vec<_> = original[parent]
                .iter()
                .copied()
                .filter(|child| active[parent] && active[*child])
                .collect();
            let reader = owners[parent].accepted().unwrap();
            let expected: Vec<_> = (0..count)
                .filter(|child| {
                    if !active[parent] || !active[*child] || parent == *child {
                        return false;
                    }
                    let consumer = owners[*child].accepted().unwrap();
                    let causal = owners[*child]
                        .transaction
                        .input_pts_iter()
                        .map(|point| OutPointKey::from_out_point(&point))
                        .chain(consumer.dep_keys())
                        .any(|key| *key.tx_hash() == owners[parent].hash_bytes());
                    let read_before_spend = reader.dep_keys().any(|dependency| {
                        owners[*child]
                            .transaction
                            .input_pts_iter()
                            .any(|input| OutPointKey::from_out_point(&input) == dependency)
                    });
                    causal || read_before_spend
                })
                .collect();
            assert_eq!(induced, expected, "mask={mask} parent={parent}");
        }
    }
}

#[test]
fn reused_graph_drops_multiple_sccs_and_complete_causal_packages() {
    let (owners, snapshot, hashes) = mixed_owners(Status::Proposed);
    let selection =
        Selection::new(&owners, &snapshot, common::config().max_ancestors_count).unwrap();
    let packed = selection
        .for_block()
        .unwrap()
        .pack_transactions(super::super::TemplatePackingLimits::new(
            usize::MAX,
            u64::MAX,
        ))
        .unwrap();
    let actual: BTreeSet<_> = packed
        .iter()
        .map(|entry| entry.transaction().hash())
        .collect();
    // B is the package leaf in A<->B and E depends on B. C loses to D in
    // the independent C<->D SCC. A, D and F remain complete legal packages.
    let expected = BTreeSet::from([hashes[0].clone(), hashes[3].clone(), hashes[5].clone()]);
    assert_eq!(actual, expected);
}

#[test]
fn proposal_ids_do_not_commit_to_a_same_block_execution_order() {
    let (owners, snapshot, hashes) = mixed_owners(Status::Pending);
    let selection =
        Selection::new(&owners, &snapshot, common::config().max_ancestors_count).unwrap();
    let block = selection.for_block().unwrap();
    let expected = BTreeSet::from(
        [0, 1, 2, 3, 4, 5]
            .map(|index| ckb_types::packed::ProposalShortId::from_tx_hash(&hashes[index])),
    );
    assert_eq!(
        block
            .proposal_short_ids(u64::MAX)
            .into_iter()
            .collect::<BTreeSet<_>>(),
        expected
    );
    assert!(
        block
            .pack_transactions(super::super::TemplatePackingLimits::new(
                usize::MAX,
                u64::MAX
            ))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn cycle_round_boundary_drops_last_selected_then_keeps_first_selected() {
    let components = vec![vec![1, 3], vec![0, 2, 4]];
    for round in [1, MAX_CONDITIONAL_CYCLE_ROUNDS] {
        assert_eq!(
            cycle_drop_roots(components.clone(), round).unwrap(),
            vec![3, 4]
        );
    }
    assert_eq!(
        cycle_drop_roots(components, MAX_CONDITIONAL_CYCLE_ROUNDS + 1).unwrap(),
        vec![3, 2, 4]
    );
}

#[test]
fn replay_retains_conditional_cycles_in_causal_order_in_every_phase() {
    for phase in [Status::Pending, Status::Gap, Status::Proposed] {
        let (owners, snapshot, hashes) = mixed_owners(phase);
        let selection =
            Selection::new(&owners, &snapshot, common::config().max_ancestors_count).unwrap();
        let replay = selection.replay_transactions().unwrap();
        assert_eq!(replay.len(), owners.len());
        for owner in &owners {
            assert!(replay.contains(owner.transaction.as_ref()));
        }
        let position = |hash: &Byte32| {
            replay
                .iter()
                .position(|transaction| transaction.hash() == *hash)
                .unwrap()
        };
        // Packing drops B, C and E, but persistence retains both conditional
        // cycles and still orders the complete causal chain A -> B -> E.
        assert!(position(&hashes[0]) < position(&hashes[1]));
        assert!(position(&hashes[1]) < position(&hashes[4]));
    }
}

#[test]
fn unproposed_prerequisites_propagate_without_requesting_priority_keys() {
    let children = Links::from_lists([
        vec![2],
        vec![3],
        vec![4],
        vec![4],
        vec![5],
        Vec::new(),
        vec![7],
        Vec::new(),
    ])
    .unwrap();
    let eligible = [true, false, true, true, true, true, true, true];
    let ranked = std::cell::RefCell::new(Vec::new());
    let ordered = topological_active_order(
        &[true; 8],
        &children,
        |index| eligible[index],
        |index| {
            ranked.borrow_mut().push(index);
            Reverse(index)
        },
    )
    .unwrap();
    let mut ranked = ranked.into_inner();
    ranked.sort_unstable();
    assert_eq!(ranked, vec![0, 2, 6, 7]);
    assert!(ordered.complete, "unproposed owners still take part");
    assert_eq!(ordered.eligible, vec![0, 2, 6, 7]);
}

#[test]
fn active_graph_operations_skip_inactive_nodes_and_reject_mismatched_masks() {
    let active = [true, false, true];
    let priority = |index| Reverse([1, 2, 0][index]);
    let children = Links::from_lists([vec![1, 2], vec![2], Vec::new()]).unwrap();
    assert_eq!(
        children
            .reversed(&active)
            .unwrap()
            .iter()
            .collect::<Vec<_>>(),
        vec![&[][..], &[][..], &[0][..]]
    );
    assert!(matches!(
        children.reversed(&active[..2]),
        Err(PackingError::Projection)
    ));
    assert_eq!(
        topological_active_order(&active, &children, |_| true, priority)
            .unwrap()
            .eligible,
        vec![0, 2]
    );
    let mut components = strongly_connected_active(
        &active,
        &Links::from_lists([vec![1, 2], vec![2], vec![0]]).unwrap(),
    )
    .unwrap();
    components.sort_unstable();
    assert_eq!(components, vec![vec![0, 2]]);
    let mut remaining = active;
    drop_package_descendants(
        &mut remaining,
        vec![0],
        &Links::from_lists([vec![1], vec![2], Vec::new()]).unwrap(),
    )
    .unwrap();
    assert_eq!(remaining, [false, false, true]);

    assert!(matches!(
        topological_active_order(&active[..2], &children, |_| true, priority),
        Err(PackingError::Projection)
    ));
    assert_eq!(
        strongly_connected_active(&active[..2], &children),
        Err(PackingError::Projection)
    );
    for roots in [vec![], vec![0, 1], vec![0, 3], vec![0, usize::MAX]] {
        let mut remaining = active;
        assert_eq!(
            drop_package_descendants(&mut remaining, roots, &children),
            Err(PackingError::Projection)
        );
        assert_eq!(remaining, active, "all roots are validated before mutation");
    }
    let mut remaining = active[..2].to_vec();
    assert_eq!(
        drop_package_descendants(&mut remaining, vec![0], &children),
        Err(PackingError::Projection)
    );
    assert_eq!(remaining, active[..2]);
}

#[test]
fn graph_construction_rejects_invalid_endpoints_and_preserves_valid_edges() {
    for edge in [(3, 0), (0, 3), (usize::MAX, 0), (0, usize::MAX)] {
        assert!(matches!(
            Links::from_edges(3, &[edge]),
            Err(PackingError::Projection)
        ));
    }
    assert!(matches!(
        Links::from_edges(0, &[(0, 0)]),
        Err(PackingError::Projection)
    ));
    assert!(matches!(
        Links::from_lists([vec![3], Vec::new(), Vec::new()]),
        Err(PackingError::Projection)
    ));
    let empty = Links::from_edges(0, &[]).unwrap();
    assert_eq!(empty.len(), 0);
    assert_eq!(empty.iter().count(), 0);
    assert_eq!(empty.reversed(&[]).unwrap().len(), 0);

    // Isolated nodes, parallel edges and self edges are valid adjacency. The
    // causal graph and precedence policy decide whether cycles are acceptable.
    let links = Links::from_edges(3, &[(2, 1), (0, 0), (2, 1), (0, 2)]).unwrap();
    assert_eq!(links.len(), 3);
    assert_eq!(
        links.iter().collect::<Vec<_>>(),
        vec![&[0, 2][..], &[][..], &[1, 1][..]]
    );
    assert_eq!(
        links
            .reversed(&[true; 3])
            .unwrap()
            .iter()
            .collect::<Vec<_>>(),
        vec![&[0][..], &[2, 2][..], &[0][..]]
    );
}

#[test]
fn small_graphs_match_reachability_and_ready_node_oracles() {
    // Enumerate every directed three-node graph and active subset, including
    // cycles, self edges and isolated nodes. The oracles use a reachability
    // matrix and repeated ready-node search, independently of compact adjacency,
    // DFS finishing order and the production indegree heap.
    const N: usize = 3;
    for edge_bits in 0..1 << (N * N) {
        let edges: Vec<_> = (0..N)
            .flat_map(|from| (0..N).map(move |to| (from, to)))
            .filter(|(from, to)| edge_bits & (1 << (from * N + to)) != 0)
            .collect();
        let graph = Links::from_edges(N, &edges).unwrap();
        for mask in 0..1 << N {
            let active: [bool; N] = std::array::from_fn(|index| mask & (1 << index) != 0);
            let mut reachable = [[false; N]; N];
            for index in 0..N {
                reachable[index][index] = active[index];
            }
            for &(from, to) in &edges {
                reachable[from][to] = active[from] && active[to];
            }
            for via in 0..N {
                for from in 0..N {
                    for to in 0..N {
                        reachable[from][to] |= reachable[from][via] && reachable[via][to];
                    }
                }
            }

            let reversed = graph.reversed(&active).unwrap();
            for to in 0..N {
                let expected: Vec<_> = (0..N)
                    .filter(|from| active[*from] && active[to] && edges.contains(&(*from, to)))
                    .collect();
                assert_eq!(reversed[to], expected, "edges={edge_bits} mask={mask}");
            }

            let mut remaining = active;
            let mut expected_order = Vec::new();
            while let Some(next) = (0..N).find(|to| {
                remaining[*to]
                    && edges
                        .iter()
                        .all(|(from, end)| end != to || !remaining[*from])
            }) {
                remaining[next] = false;
                expected_order.push(next);
            }
            assert_eq!(
                topological_active_order(&active, &graph, |_| true, Reverse)
                    .unwrap()
                    .eligible,
                expected_order,
                "edges={edge_bits} mask={mask}"
            );

            for proposed_mask in 0..1 << N {
                let proposed: [bool; N] =
                    std::array::from_fn(|index| proposed_mask & (1 << index) != 0);
                // Reachability gives the complete active prerequisite closure,
                // independently of when the production traversal visits it.
                let selectable: [bool; N] = std::array::from_fn(|index| {
                    active[index]
                        && (0..N).all(|parent| !reachable[parent][index] || proposed[parent])
                });
                let expected: Vec<_> = expected_order
                    .iter()
                    .copied()
                    .filter(|index| selectable[*index])
                    .collect();
                let ordered =
                    topological_active_order(&active, &graph, |index| proposed[index], Reverse)
                        .unwrap();
                assert_eq!(
                    ordered.complete,
                    expected_order.len() == active.iter().filter(|active| **active).count(),
                    "cycles remain observable: edges={edge_bits} active={mask} proposed={proposed_mask}"
                );
                assert_eq!(
                    ordered.eligible, expected,
                    "priority order: edges={edge_bits} active={mask} proposed={proposed_mask}"
                );
            }

            let mut expected_components = Vec::new();
            let mut assigned = [false; N];
            for start in 0..N {
                if !active[start] || assigned[start] {
                    continue;
                }
                let component: Vec<_> = (0..N)
                    .filter(|to| reachable[start][*to] && reachable[*to][start])
                    .collect();
                for &member in &component {
                    assigned[member] = true;
                }
                expected_components.push(component);
            }
            let mut components = strongly_connected_active(&active, &graph).unwrap();
            components.sort_unstable();
            assert_eq!(
                components, expected_components,
                "edges={edge_bits} mask={mask}"
            );

            // Every nonempty active root subset includes overlapping roots,
            // shared descendants, and roots reached through another root.
            for roots_mask in 1..1 << N {
                if roots_mask & mask != roots_mask {
                    continue;
                }
                let roots: Vec<_> = (0..N)
                    .filter(|root| roots_mask & (1 << root) != 0)
                    .collect();
                let expected: [bool; N] = std::array::from_fn(|node| {
                    active[node] && roots.iter().all(|root| !reachable[*root][node])
                });
                let mut remaining = active;
                drop_package_descendants(&mut remaining, roots, &graph).unwrap();
                assert_eq!(
                    remaining, expected,
                    "edges={edge_bits} mask={mask} roots={roots_mask}"
                );
            }
        }
    }
}

#[test]
fn independent_leaves_fast_path_matches_general_precedence_and_packing() {
    use super::super::{Cache, TemplatePackingLimits};

    let store = common::store();
    let shared_dep = OutPoint::new(Byte32::new([0xAA; 32]), 0);
    for i in 0..24u8 {
        let input = OutPoint::new(Byte32::new([i + 1; 32]), 0);
        let tx = common::spend(
            8100 + u32::from(i),
            &[input],
            std::slice::from_ref(&shared_dep),
        );
        let status = match i % 3 {
            0 => Status::Proposed,
            1 => Status::Gap,
            _ => Status::Pending,
        };
        let fee = 100 + u64::from(i) * 37;
        let cycles = 1_000 + u64::from(i) * 13;
        common::accept(&store, tx, fee, cycles, status);
    }

    let captured = store.capture_accepted();
    assert!(captured.dependencies.no_pool_parents);
    assert!(captured.dependencies.no_spent_deps);

    let mut cache = Cache::default();
    let fast = cache
        .selection_captured(&captured, common::config().max_ancestors_count)
        .unwrap();
    let general = Selection::new(
        &captured.owners,
        &captured.snapshot,
        common::config().max_ancestors_count,
    )
    .unwrap();

    assert_eq!(
        fast.read_before_spend().unwrap(),
        general.read_before_spend().unwrap()
    );

    for limit in [0, 1, 2, 4, 8, 100] {
        assert_eq!(
            fast.proposal_short_ids_with_indices(limit),
            general.proposal_short_ids_with_indices(limit),
            "proposal limit={limit}"
        );
    }
    for byte_limit in [0, 200, 600, 2_000, usize::MAX] {
        for cycle_limit in [0, 1_500, 5_000, 100_000, u64::MAX] {
            let limits = TemplatePackingLimits::new(byte_limit, cycle_limit);
            let fast_packed: Vec<_> = fast
                .for_block()
                .unwrap()
                .pack_transactions(limits)
                .unwrap()
                .into_iter()
                .map(|entry| entry.transaction().hash())
                .collect();
            let general_packed: Vec<_> = general
                .for_block()
                .unwrap()
                .pack_transactions(limits)
                .unwrap()
                .into_iter()
                .map(|entry| entry.transaction().hash())
                .collect();
            assert_eq!(fast_packed, general_packed, "limits={limits:?}");
        }
    }

    // Spending a shared dep adds ordering edges without creating parents.
    let dep_spender = common::spend(8200, &[shared_dep], &[]);
    common::accept(&store, dep_spender, 500, 1_000, Status::Proposed);
    let captured = store.capture_accepted();
    assert!(captured.dependencies.no_pool_parents);
    assert!(!captured.dependencies.no_spent_deps);
    let selection = cache
        .selection_captured(&captured, common::config().max_ancestors_count)
        .unwrap();
    assert_eq!(selection.read_before_spend().unwrap().len(), 24);
}

#[test]
fn lazy_selected_conditional_ordering_matches_full_pool_oracle_across_limits() {
    let store = common::store();
    let shared_a = OutPoint::new(Byte32::new([0xc1; 32]), 0);
    let shared_b = OutPoint::new(Byte32::new([0xc2; 32]), 0);
    let shared_c = OutPoint::new(Byte32::new([0xc3; 32]), 0);

    // High-fee block candidates with conditional reordering (reader after spender),
    // mutual read-before-spend cycle, and a causal child of the cycle leaf.
    let spender_a = common::accept(
        &store,
        common::spend(8300, std::slice::from_ref(&shared_a), &[]),
        20_000,
        10,
        Status::Proposed,
    );
    let reader_a = common::accept(
        &store,
        common::spend(8301, &[], std::slice::from_ref(&shared_a)),
        15_000,
        10,
        Status::Proposed,
    );
    let cyc_1 = common::accept(
        &store,
        common::spend(
            8302,
            std::slice::from_ref(&shared_b),
            std::slice::from_ref(&shared_c),
        ),
        12_000,
        10,
        Status::Proposed,
    );
    let cyc_2 = common::accept(
        &store,
        common::spend(8303, &[shared_c], &[shared_b]),
        11_000,
        10,
        Status::Proposed,
    );
    let cyc_2_child = common::accept(
        &store,
        common::spend(8304, &[OutPoint::new(cyc_2.clone(), 0)], &[]),
        10_500,
        10,
        Status::Proposed,
    );

    // Many lower-fee unselected distractors with cross-reading spent deps.
    for i in 0..32u32 {
        let cell = OutPoint::new(Byte32::new([0xd0 + (i as u8); 32]), 0);
        let _ = common::accept(
            &store,
            common::spend(8400 + i * 2, std::slice::from_ref(&cell), &[]),
            2_000 + u64::from(i),
            10,
            Status::Proposed,
        );
        let _ = common::accept(
            &store,
            common::spend(8401 + i * 2, &[], &[cell]),
            1_000 + u64::from(i),
            10,
            Status::Proposed,
        );
    }

    let captured = store.capture_accepted();
    assert!(!captured.dependencies.no_spent_deps);
    let selection = Selection::new(&captured.owners, &captured.snapshot, 64).unwrap();
    let full_edges = selection.read_before_spend().unwrap();
    let full_graph = selection.execution_graph(full_edges).unwrap();

    for cycle_limit in [0, 10, 20, 30, 40, 50, 100, 1_000] {
        let limits = super::super::TemplatePackingLimits::new(usize::MAX, cycle_limit);
        let block = selection.for_block().unwrap();
        let actual: Vec<Byte32> = block
            .pack_transactions(limits)
            .unwrap()
            .into_iter()
            .map(|entry| entry.transaction().hash())
            .collect();

        // Oracle: run greedy selection, then apply full-pool `execution_graph`
        // cycle-breaking and topological ordering over the same `selected` indices.
        let order = selection.causal_order(selection.dag().unwrap()).unwrap();
        let selected = super::super::PackingRun::new(&selection, &order, limits)
            .unwrap()
            .map(|run| run.pack(4_000).unwrap().selected)
            .unwrap_or_default();
        let mut positions = vec![usize::MAX; selection.candidates.len()];
        for (pos, &idx) in selected.iter().enumerate() {
            positions[idx] = pos;
        }
        let mut active: Vec<bool> = positions.iter().map(|&p| p != usize::MAX).collect();
        let expected_indices = loop {
            let ordered = topological_active_order(
                &active,
                &full_graph,
                |_| true,
                |idx| Reverse(positions[idx]),
            )
            .unwrap();
            if ordered.complete {
                break ordered.eligible;
            }
            let components = strongly_connected_active(&active, &full_graph).unwrap();
            let mut roots = Vec::new();
            for comp in components.into_iter().filter(|m| m.len() > 1) {
                roots.push(comp.into_iter().max_by_key(|&i| positions[i]).unwrap());
            }
            drop_package_descendants(&mut active, roots, &selection.dag().unwrap().children)
                .unwrap();
        };
        let expected: Vec<Byte32> = expected_indices
            .into_iter()
            .map(|idx| selection.candidates[idx].hash().clone())
            .collect();
        assert_eq!(actual, expected, "cycle_limit={cycle_limit}");
        if cycle_limit >= 50 {
            let r_pos = actual.iter().position(|h| h == &reader_a).unwrap();
            let s_pos = actual.iter().position(|h| h == &spender_a).unwrap();
            assert!(r_pos < s_pos, "reader must precede spender");
            assert!(actual.contains(&cyc_1));
            assert!(!actual.contains(&cyc_2));
            assert!(!actual.contains(&cyc_2_child));
        }
    }
}

#[test]
fn a_cycle_outside_the_selection_cannot_remove_a_fitting_member() {
    let store = common::store();
    let x = OutPoint::new(Byte32::new([101; 32]), 0);
    let y = OutPoint::new(Byte32::new([102; 32]), 0);
    let expensive = common::spend(6790, std::slice::from_ref(&x), std::slice::from_ref(&y));
    let small = common::spend(6791, &[y], &[x]);
    let first = common::accept(&store, expensive, 100_000, 2, Status::Proposed);
    let second = common::accept(&store, small, 10, 1, Status::Proposed);
    let captured = store.capture_accepted();
    let selection = Selection::new(&captured.owners, &captured.snapshot, 4).unwrap();
    for (cycles, expected) in [(1, second), (2, first.clone()), (3, first)] {
        let packed = selection
            .for_block()
            .unwrap()
            .pack_transactions(super::super::TemplatePackingLimits::new(usize::MAX, cycles))
            .unwrap();
        assert_eq!(packed.len(), 1);
        assert_eq!(packed[0].transaction().hash(), expected);
    }
}

#[test]
fn shared_deps_and_causal_children_need_no_extra_order_until_a_spender_arrives() {
    use super::super::Cache;

    let store = common::store();
    let dep = OutPoint::new(Byte32::new([0xbb; 32]), 0);
    let root = common::accept(&store, common::output_tx(8240), 100, 1, Status::Proposed);
    let reader = common::spend(
        8241,
        &[OutPoint::new(root.clone(), 0)],
        std::slice::from_ref(&dep),
    );
    let child = common::accept(&store, reader, 200, 1, Status::Proposed);
    let mut cache = Cache::default();
    let order = |cache: &mut Cache, unspent| {
        let captured = store.capture_accepted();
        assert!(!captured.dependencies.no_pool_parents);
        assert_eq!(captured.dependencies.no_spent_deps, unspent);
        let selection = cache.selection_captured(&captured, 8).unwrap();
        let general = Selection::new(&captured.owners, &captured.snapshot, 8).unwrap();
        assert_eq!(
            selection.read_before_spend().unwrap(),
            general.read_before_spend().unwrap()
        );
        selection
            .replay_transactions()
            .unwrap()
            .into_iter()
            .map(|tx| tx.hash())
            .collect::<Vec<_>>()
    };
    assert_eq!(order(&mut cache, true), vec![root.clone(), child.clone()]);
    let spender = common::accept(
        &store,
        common::spend(8242, &[dep], &[]),
        5_000,
        1,
        Status::Proposed,
    );
    assert_eq!(order(&mut cache, false), vec![root, child, spender]);
}
