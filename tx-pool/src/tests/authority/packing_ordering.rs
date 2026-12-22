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

fn test_execution_graph(selection: &Selection<'_>) -> Links {
    let mut edges = selection.read_before_spend().unwrap();
    if let Some(dag) = selection.dag() {
        for (parent, children) in dag.children.iter().enumerate() {
            edges.extend(children.iter().map(|&child| (parent, child)));
        }
    }
    edges.sort_unstable();
    edges.dedup();
    Links::from_edges(selection.candidates.len(), &edges).unwrap()
}

fn oracle_sccs(active: &[bool], graph: &Links) -> Vec<Vec<usize>> {
    let n = active.len();
    let mut reachable = vec![vec![false; n]; n];
    for i in 0..n {
        if active[i] {
            reachable[i][i] = true;
            for &j in &graph[i] {
                if active[j] {
                    reachable[i][j] = true;
                }
            }
        }
    }
    for k in 0..n {
        let row_k = reachable[k].clone();
        for row_i in &mut reachable {
            if row_i[k] {
                for (cell, &via_k) in row_i.iter_mut().zip(&row_k) {
                    *cell |= via_k;
                }
            }
        }
    }
    let mut assigned = vec![false; n];
    let mut components = Vec::new();
    for start in 0..n {
        if !active[start] || assigned[start] {
            continue;
        }
        let comp: Vec<usize> = (0..n)
            .filter(|&to| reachable[start][to] && reachable[to][start])
            .collect();
        for &m in &comp {
            assigned[m] = true;
        }
        components.push(comp);
    }
    components
}

#[test]
fn precedence_subsets_match_transaction_relationships() {
    let (owners, snapshot, _) = mixed_owners(Status::Proposed);
    let selection =
        Selection::new(&owners, &snapshot, common::config().max_ancestors_count).unwrap();
    let count = selection.candidates.len();
    let original = test_execution_graph(&selection);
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
    // Two disjoint nontrivial SCCs: {1, 3} and {0, 2, 4}, plus isolated 5.
    let graph = Links::from_edges(6, &[(1, 3), (3, 1), (0, 2), (2, 4), (4, 0)]).unwrap();
    let parents = graph.reversed();
    let active = [true; 6];
    for round in [1, MAX_CONDITIONAL_CYCLE_ROUNDS] {
        let mut dropped = strongly_connected_drop_roots(&active, &graph, &parents, round).unwrap();
        dropped.sort_unstable();
        assert_eq!(dropped, vec![3, 4]);
    }
    let mut dropped =
        strongly_connected_drop_roots(&active, &graph, &parents, MAX_CONDITIONAL_CYCLE_ROUNDS + 1)
            .unwrap();
    dropped.sort_unstable();
    assert_eq!(dropped, vec![2, 3, 4]);
}

#[test]
fn replay_retains_conditional_cycles_in_causal_order_in_every_phase() {
    use crate::authority::store::DependencyFacts;

    for phase in [Status::Pending, Status::Gap, Status::Proposed] {
        let (owners, _snapshot, hashes) = mixed_owners(phase);
        let replay =
            super::super::replay_transactions(&owners, DependencyFacts::default()).unwrap();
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
fn unproposed_prerequisites_block_descendants_in_causal_order() {
    // 8-node diamond DAG where root 1 is Pending and every other node is Proposed:
    //   0 -> 2 -> 4 -> 5
    //   1 -> 3 -> 4
    //   6 -> 7
    // Only {0, 2, 6, 7} have a fully Proposed causal ancestor closure.
    let store = common::store();
    let t0 = common::accept(&store, common::output_tx(6750), 800, 10, Status::Proposed);
    let t1 = common::accept(&store, common::output_tx(6751), 700, 10, Status::Pending);
    let t2 = common::accept(
        &store,
        common::spend(6752, &[OutPoint::new(t0.clone(), 0)], &[]),
        600,
        10,
        Status::Proposed,
    );
    let t3 = common::accept(
        &store,
        common::spend(6753, &[OutPoint::new(t1, 0)], &[]),
        500,
        10,
        Status::Proposed,
    );
    let t4 = common::accept(
        &store,
        common::spend(
            6754,
            &[OutPoint::new(t2.clone(), 0), OutPoint::new(t3, 0)],
            &[],
        ),
        400,
        10,
        Status::Proposed,
    );
    let _t5 = common::accept(
        &store,
        common::spend(6755, &[OutPoint::new(t4, 0)], &[]),
        300,
        10,
        Status::Proposed,
    );
    let t6 = common::accept(&store, common::output_tx(6756), 200, 10, Status::Proposed);
    let t7 = common::accept(
        &store,
        common::spend(6757, &[OutPoint::new(t6.clone(), 0)], &[]),
        100,
        10,
        Status::Proposed,
    );
    let captured = store.capture_accepted();
    let selection = Selection::new(&captured.owners, &captured.snapshot, 64).unwrap();
    let order = selection.causal_order(selection.dag().unwrap()).unwrap();
    let eligible_hashes: BTreeSet<_> = order
        .eligible
        .iter()
        .map(|&idx| selection.candidates[idx].hash().clone())
        .collect();
    assert_eq!(eligible_hashes, BTreeSet::from([t0, t2, t6, t7]));
}

#[test]
fn active_graph_operations_skip_inactive_nodes_and_reject_mismatched_masks() {
    let active = [true, false, true];
    let priority = |index| Reverse([1, 2, 0][index]);
    let children = Links::from_lists([vec![1, 2], vec![2], Vec::new()]).unwrap();
    let parents = children.reversed();
    assert_eq!(
        parents.iter().collect::<Vec<_>>(),
        vec![&[][..], &[0][..], &[0, 1][..]]
    );
    assert_eq!(
        TopologicalOrder::from_active(&active, &children, priority)
            .unwrap()
            .ordered,
        vec![0, 2]
    );
    let cycle_graph = Links::from_lists([vec![1, 2], vec![2], vec![0]]).unwrap();
    let cycle_parents = cycle_graph.reversed();
    assert_eq!(
        strongly_connected_drop_roots(&active, &cycle_graph, &cycle_parents, 1).unwrap(),
        vec![2]
    );
    let mut remaining = active;
    drop_package_descendants(
        &mut remaining,
        vec![0],
        &Links::from_lists([vec![1], vec![2], Vec::new()]).unwrap(),
    )
    .unwrap();
    assert_eq!(remaining, [false, false, true]);

    assert!(matches!(
        TopologicalOrder::from_active(&active[..2], &children, priority),
        Err(PackingError::Projection)
    ));
    assert!(matches!(
        TopologicalOrder::from_indegree(&active, &children, None, vec![0; 2], 2, priority),
        Err(PackingError::Projection)
    ));
    let short_extra = Links::from_edges(2, &[]).unwrap();
    assert!(matches!(
        TopologicalOrder::from_indegree(
            &active,
            &children,
            Some(&short_extra),
            vec![0; 3],
            2,
            priority
        ),
        Err(PackingError::Projection)
    ));
    assert_eq!(
        strongly_connected_drop_roots(&active[..2], &children, &parents, 1),
        Err(PackingError::Projection)
    );
    let short_parents = Links::from_edges(2, &[]).unwrap();
    assert_eq!(
        strongly_connected_drop_roots(&active, &children, &short_parents, 1),
        Err(PackingError::Projection)
    );
    assert_eq!(
        strongly_connected_drop_roots(&active, &children, &parents, 1),
        Err(PackingError::Projection),
        "acyclic active graphs have no nontrivial SCC to drop"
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
    assert_eq!(empty.reversed().len(), 0);

    // Isolated nodes, parallel edges and self edges are valid adjacency. The
    // causal graph and precedence policy decide whether cycles are acceptable.
    let links = Links::from_edges(3, &[(2, 1), (0, 0), (2, 1), (0, 2)]).unwrap();
    assert_eq!(links.len(), 3);
    assert_eq!(
        links.iter().collect::<Vec<_>>(),
        vec![&[0, 2][..], &[][..], &[1, 1][..]]
    );
    assert_eq!(
        links.reversed().iter().collect::<Vec<_>>(),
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
        // Reuse one full transpose across every active subset mask, matching
        // multi-round SCC cycle breaking.
        let parents = graph.reversed();
        for to in 0..N {
            let expected: Vec<_> = (0..N).filter(|from| edges.contains(&(*from, to))).collect();
            assert_eq!(parents[to], expected, "edges={edge_bits}");
        }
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
            let ordered = TopologicalOrder::from_active(&active, &graph, Reverse).unwrap();
            assert_eq!(
                ordered.complete,
                expected_order.len() == active.iter().filter(|active| **active).count(),
                "cycles remain observable: edges={edge_bits} active={mask}"
            );
            assert_eq!(
                ordered.ordered, expected_order,
                "edges={edge_bits} mask={mask}"
            );

            let expected_components = oracle_sccs(&active, &graph);
            let mut expected_single_drop: Vec<usize> = expected_components
                .iter()
                .filter(|c| c.len() > 1)
                .map(|c| *c.iter().max().unwrap())
                .collect();
            expected_single_drop.sort_unstable();
            let mut expected_bulk_drop: Vec<usize> = expected_components
                .iter()
                .filter(|c| c.len() > 1)
                .flat_map(|c| {
                    let min = *c.iter().min().unwrap();
                    c.iter().copied().filter(move |&n| n != min)
                })
                .collect();
            expected_bulk_drop.sort_unstable();
            if expected_single_drop.is_empty() {
                assert_eq!(
                    strongly_connected_drop_roots(&active, &graph, &parents, 1),
                    Err(PackingError::Projection),
                    "edges={edge_bits} mask={mask}"
                );
                assert_eq!(
                    strongly_connected_drop_roots(
                        &active,
                        &graph,
                        &parents,
                        MAX_CONDITIONAL_CYCLE_ROUNDS + 1
                    ),
                    Err(PackingError::Projection),
                    "edges={edge_bits} mask={mask}"
                );
            } else {
                let mut actual_single =
                    strongly_connected_drop_roots(&active, &graph, &parents, 1).unwrap();
                actual_single.sort_unstable();
                assert_eq!(
                    actual_single, expected_single_drop,
                    "single-drop edges={edge_bits} mask={mask}"
                );
                let mut actual_bulk = strongly_connected_drop_roots(
                    &active,
                    &graph,
                    &parents,
                    MAX_CONDITIONAL_CYCLE_ROUNDS + 1,
                )
                .unwrap();
                actual_bulk.sort_unstable();
                assert_eq!(
                    actual_bulk, expected_bulk_drop,
                    "bulk-drop edges={edge_bits} mask={mask}"
                );
            }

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
    let full_graph = test_execution_graph(&selection);

    for cycle_limit in [0, 10, 20, 30, 40, 50, 100, 1_000] {
        let limits = super::super::TemplatePackingLimits::new(usize::MAX, cycle_limit);
        let block = selection.for_block().unwrap();
        let actual: Vec<Byte32> = block
            .pack_transactions(limits)
            .unwrap()
            .into_iter()
            .map(|entry| entry.transaction().hash())
            .collect();

        // Oracle: run greedy selection, then apply full-pool execution graph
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
            let ordered =
                TopologicalOrder::from_active(&active, &full_graph, |idx| Reverse(positions[idx]))
                    .unwrap();
            if ordered.complete {
                break ordered.ordered;
            }
            let components = oracle_sccs(&active, &full_graph);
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
        super::super::replay_transactions(&captured.owners, captured.dependencies)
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

#[test]
fn dense_clique_scc_drop_roots_and_replay_cycle_rejection() {
    use crate::authority::store::DependencyFacts;

    // 32-node complete directed clique: verifies O(V) cursor DFS stack and
    // reused transpose produce exact single-drop and bulk-drop root sets.
    const N: usize = 32;
    let mut edges = Vec::with_capacity(N * (N - 1));
    for from in 0..N {
        for to in 0..N {
            if from != to {
                edges.push((from, to));
            }
        }
    }
    let clique = Links::from_edges(N, &edges).unwrap();
    let clique_parents = clique.reversed();
    let active = [true; N];
    assert_eq!(
        strongly_connected_drop_roots(&active, &clique, &clique_parents, 1).unwrap(),
        vec![N - 1]
    );
    let mut bulk = strongly_connected_drop_roots(
        &active,
        &clique,
        &clique_parents,
        MAX_CONDITIONAL_CYCLE_ROUNDS + 1,
    )
    .unwrap();
    bulk.sort_unstable();
    assert_eq!(bulk, (1..N).collect::<Vec<_>>());

    // Multi-round overlapping conditional cycles: verifies reused reversed_graph
    // across sequential drops drops nodes 3 -> 2 -> 1 in order and leaves root 0.
    let store = common::store();
    let shared: Vec<_> = (0..4u8)
        .map(|i| OutPoint::new(Byte32::new([0xe0 + i; 32]), 0))
        .collect();
    // 0 spends s0, reads s1..s3; 1 spends s1, reads s0,s2,s3; etc. (4-clique).
    let mut clique_hashes = Vec::new();
    for i in 0..4usize {
        let deps: Vec<_> = (0..4)
            .filter(|&j| j != i)
            .map(|j| shared[j].clone())
            .collect();
        let hash = common::accept(
            &store,
            common::spend(8280 + i as u32, std::slice::from_ref(&shared[i]), &deps),
            40_000 - (i as u64) * 5_000,
            10,
            Status::Proposed,
        );
        clique_hashes.push(hash);
    }
    let captured = store.capture_accepted();
    let packed = Selection::new(&captured.owners, &captured.snapshot, 8)
        .unwrap()
        .for_block()
        .unwrap()
        .pack_transactions(super::super::TemplatePackingLimits::new(
            usize::MAX,
            u64::MAX,
        ))
        .unwrap();
    assert_eq!(packed.len(), 1);
    assert_eq!(packed[0].transaction().hash(), clique_hashes[0]);

    // Acyclic mixed replay must override arrival order when a spender arrives
    // BEFORE its reader (`spender` before `reader`), while preserving earlier
    // arrival priority for unrelated transactions (`earlier` before `reader`)
    // and handling overlapping causal+conditional edges (`a -> b` via both).
    let store = common::store();
    let shared_dep = OutPoint::new(Byte32::new([0xf1; 32]), 0);
    let overlap_dep = OutPoint::new(Byte32::new([0xf2; 32]), 0);
    let earlier = common::accept(&store, common::output_tx(8289), 50, 1, Status::Pending);
    let spender = common::accept(
        &store,
        common::spend(8293, std::slice::from_ref(&shared_dep), &[]),
        300,
        1,
        Status::Pending,
    );
    let reader = common::accept(
        &store,
        common::spend(8292, &[], &[shared_dep]),
        150,
        1,
        Status::Pending,
    );
    let a = common::accept(
        &store,
        common::spend(8290, &[], std::slice::from_ref(&overlap_dep)),
        100,
        1,
        Status::Pending,
    );
    // `b` both causally depends on `a` (via input) and spends `overlap_dep`
    // read by `a`, creating an identical `(a, b)` edge in both graphs.
    let b = common::accept(
        &store,
        common::spend(8291, &[OutPoint::new(a.clone(), 0), overlap_dep], &[]),
        200,
        1,
        Status::Pending,
    );
    let acyclic = store.capture_accepted();
    assert!(!acyclic.dependencies.no_pool_parents);
    assert!(!acyclic.dependencies.no_spent_deps);
    let ordered: Vec<_> = super::super::replay_transactions(&acyclic.owners, acyclic.dependencies)
        .unwrap()
        .into_iter()
        .map(|tx| tx.hash())
        .collect();
    let pos = |hash: &Byte32| ordered.iter().position(|h| h == hash).unwrap();
    assert!(
        pos(&reader) < pos(&spender),
        "conditional edge must place later-arriving reader ahead of earlier-arriving spender"
    );
    assert!(
        pos(&earlier) < pos(&reader),
        "unrelated earlier transaction must keep its arrival priority"
    );
    assert!(pos(&a) < pos(&b));

    // Inject synthetic causal cycle `a <-> b` while retaining real conditional
    // edge `reader -> spender`.
    let mut owners = acyclic.owners;
    let b_key = crate::authority::model::hash_key(&b);
    let a_pos = owners.iter().position(|e| e.hash() == a).unwrap();
    let mut a_acc = owners[a_pos].accepted().unwrap().clone();
    a_acc.parents.insert(b_key);
    owners[a_pos] = owners[a_pos].with_phase(crate::authority::model::Phase::Accepted(a_acc));

    let candidates = super::super::Candidate::capture_with(&owners, |_| Status::Pending);
    let cond = conditional_edges(
        candidates
            .iter()
            .enumerate()
            .map(|(index, candidate)| (index, candidate.accepted)),
    )
    .unwrap();
    assert!(
        !cond.is_empty(),
        "mixed replay test must exercise non-empty conditional_edges"
    );
    let (_, children, indegree) = Graph::build_links(&candidates).unwrap();
    assert_eq!(
        replay_order(&candidates, Some((&children, indegree.clone())), true),
        Err(PackingError::CausalCycle)
    );
    assert_eq!(
        replay_order(&candidates, Some((&children, indegree)), false),
        Err(PackingError::CausalCycle)
    );
    for no_spent_deps in [true, false] {
        assert!(matches!(
            super::super::replay_transactions(
                &owners,
                DependencyFacts {
                    no_pool_parents: false,
                    no_spent_deps,
                }
            ),
            Err(crate::authority::model::Error::Fault("template graph"))
        ));
    }
}

#[test]
fn split_links_and_residual_cycle_breaker_match_full_recompute_oracle() {
    fn full_recompute_oracle(
        count: usize,
        conditional: &[(usize, usize)],
        causal: &[(usize, usize)],
    ) -> Vec<usize> {
        let mut all_edges = conditional.to_vec();
        all_edges.extend_from_slice(causal);
        let graph = Links::from_edges(count, &all_edges).unwrap();
        let parents = graph.reversed();
        let causal_links = Links::from_edges(count, causal).unwrap();
        let mut active = vec![true; count];
        for round in 1..=MAX_CONDITIONAL_CYCLE_ROUNDS + 2 {
            let ordered = TopologicalOrder::from_active(&active, &graph, Reverse).unwrap();
            if ordered.complete {
                return ordered.ordered;
            }
            let roots = strongly_connected_drop_roots(&active, &graph, &parents, round).unwrap();
            if causal.is_empty() {
                for r in roots {
                    active[r] = false;
                }
            } else {
                drop_package_descendants(&mut active, roots, &causal_links).unwrap();
            }
        }
        panic!("oracle did not converge");
    }

    fn run_residual(
        count: usize,
        conditional: &[(usize, usize)],
        causal: &[(usize, usize)],
    ) -> Vec<usize> {
        let graph = SplitLinks::from_parts(count, conditional, causal).unwrap();
        // Verify SplitLinks preserves overlapping conditional + causal edges
        // separately on every row.
        for node in 0..count {
            let mut expected_causal: Vec<_> = causal
                .iter()
                .filter_map(|&(from, to)| (from == node).then_some(to))
                .collect();
            let mut actual_causal = graph.causal_children(node).to_vec();
            expected_causal.sort_unstable();
            actual_causal.sort_unstable();
            assert_eq!(actual_causal, expected_causal);
        }
        let mut active = vec![true; count];
        let ordered = TopologicalOrder::from_active(&active, graph.links(), Reverse).unwrap();
        if ordered.complete {
            ordered.ordered
        } else {
            CycleBreaker::break_cycles(&graph, &mut active, &ordered.ordered).unwrap()
        }
    }

    // 1. Critical priority-unlock case: node 1 is emitted only after cycle
    //    node 3 is dropped, and has higher priority than already-emitted node 2.
    //    Naive prefix concatenation would emit `[2, 0, 1]` instead of `[0, 1, 2]`.
    let unlock_cond = [(3, 1), (0, 3), (3, 0)];
    let unlock_causal = [];
    assert_eq!(run_residual(4, &unlock_cond, &unlock_causal), vec![0, 1, 2]);
    assert_eq!(
        run_residual(4, &unlock_cond, &unlock_causal),
        full_recompute_oracle(4, &unlock_cond, &unlock_causal)
    );

    // 2. Overlapping conditional + causal edges `(0, 1)`, multiple independent
    //    cycles, nested cycles, and causal descendants.
    let complex_cond = [
        (0, 1), // overlaps with causal (0, 1)
        (1, 0), // cycle {0, 1} -> drops 1 and causal child 5
        (2, 3),
        (3, 4),
        (4, 2), // nested cycle {2, 3, 4} + {2, 3}
        (3, 2),
        (4, 6), // node 6 unlocked after 4 drops; priority precedes node 7
    ];
    let complex_causal = [(0, 1), (1, 5), (2, 7)];
    assert_eq!(
        run_residual(8, &complex_cond, &complex_causal),
        full_recompute_oracle(8, &complex_cond, &complex_causal)
    );

    // 3. Bulk root-retaining fallback (`round > MAX_CONDITIONAL_CYCLE_ROUNDS`):
    //    70-node directed clique requires > 64 single drops, exercising round 65.
    const CLIQUE: usize = MAX_CONDITIONAL_CYCLE_ROUNDS + 6;
    let mut clique_cond = Vec::with_capacity(CLIQUE * (CLIQUE - 1));
    for from in 0..CLIQUE {
        for to in 0..CLIQUE {
            if from != to {
                clique_cond.push((from, to));
            }
        }
    }
    let clique_causal = [(0, CLIQUE), (1, CLIQUE + 1)];
    assert_eq!(
        run_residual(CLIQUE + 2, &clique_cond, &clique_causal),
        vec![0, CLIQUE]
    );
    assert_eq!(
        run_residual(CLIQUE + 2, &clique_cond, &clique_causal),
        full_recompute_oracle(CLIQUE + 2, &clique_cond, &clique_causal)
    );

    // 4. Large block (1,500 selected txs) with a small 12-tx nested cyclic
    //    subgraph + causal descendants + unlocked earlier-priority nodes.
    const LARGE: usize = 1_500;
    let mut large_cond = Vec::new();
    let mut large_causal = Vec::new();
    // Acyclic background chains across 0..1480.
    for i in 0..740usize {
        large_causal.push((2 * i, 2 * i + 1));
    }
    // Nested 8-node cyclic cluster at 1480..1488 + causal descendants 1488..1492
    // + unlocked higher-priority targets 100 and 200.
    for a in 1480..1488usize {
        for b in 1480..1488usize {
            if a != b && (a + b) % 3 != 0 {
                large_cond.push((a, b));
            }
        }
    }
    large_cond.push((1487, 100));
    large_cond.push((1486, 200));
    large_causal.push((1480, 1481));
    large_causal.push((1485, 1488));
    large_causal.push((1488, 1489));
    large_causal.push((1486, 1490));
    large_causal.push((1490, 1491));
    large_cond.sort_unstable();
    large_cond.dedup();

    assert_eq!(
        run_residual(LARGE, &large_cond, &large_causal),
        full_recompute_oracle(LARGE, &large_cond, &large_causal)
    );
}
