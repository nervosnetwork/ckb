use super::super::graph_tests::{closure, dag, fixture, reference_order};
use super::*;

#[test]
fn residual_packages_preserve_full_closure_order_and_failed_ancestors() {
    let snapshot = crate::test_support::genesis_snapshot();
    for mask in 0..(1 << 6) {
        let parents = dag(4, mask);
        let owners = fixture(&parents, |index, _| {
            ([1, 100_000, 60_000, 1_000_000][index], 1, index as u64)
        });
        let selection = Selection::new(&owners, &snapshot, 4).unwrap();
        let ordered = reference_order(&owners, &parents);
        for selected in 0..(1 << 4) {
            // Production selection is ancestor-closed. Include Failed states:
            // a previously non-fitting ancestor can still be pulled by a child.
            if (0..4).any(|index| {
                selected & (1 << index) != 0
                    && parents[index]
                        .iter()
                        .any(|parent| selected & (1 << parent) == 0)
            }) {
                continue;
            }
            let states: Vec<_> = (0..4)
                .map(|index| {
                    if selected & (1 << index) != 0 {
                        CandidatePackingState::Selected
                    } else if index % 2 == 0 {
                        CandidatePackingState::Failed
                    } else {
                        CandidatePackingState::Original
                    }
                })
                .collect();
            let limits = TemplatePackingLimits::new(usize::MAX, u64::MAX);
            let order = selection.causal_order(selection.dag().unwrap()).unwrap();
            let mut run = PackingRun::new(&selection, &order, limits)
                .unwrap()
                .unwrap();
            run.states.clone_from(&states);
            for index in 0..4 {
                if states[index] == CandidatePackingState::Selected {
                    continue;
                }
                let actual = run.collect_package(index, limits).unwrap().unwrap();
                let required = closure(index, &parents);
                let expected: Vec<_> = ordered
                    .iter()
                    .copied()
                    .filter(|member| {
                        required.contains(member)
                            && states[*member] != CandidatePackingState::Selected
                    })
                    .collect();
                assert_eq!(
                    run.package, expected,
                    "mask={mask} selected={selected} index={index}"
                );
                assert_eq!(actual.entries, expected.len());
            }
        }
    }
}

#[test]
fn residual_chain_omits_a_large_selected_shared_prefix() {
    let mut parents = vec![vec![]];
    for index in 1..500 {
        parents.push(vec![index - 1]);
    }
    for _ in 0..8 {
        parents.push(vec![499]);
        parents.push(vec![parents.len() - 1]);
    }
    let owners = fixture(&parents, |index, _| (index as u64 + 1, 1, index as u64));
    let snapshot = crate::test_support::genesis_snapshot();
    let selection = Selection::new(&owners, &snapshot, 1000).unwrap();
    let limits = TemplatePackingLimits::new(usize::MAX, u64::MAX);
    let order = selection.causal_order(selection.dag().unwrap()).unwrap();
    let mut run = PackingRun::new(&selection, &order, limits)
        .unwrap()
        .unwrap();
    run.states = vec![CandidatePackingState::Selected; 500];
    run.states
        .resize(owners.len(), CandidatePackingState::Original);
    for index in (501..owners.len()).step_by(2) {
        let aggregate = run.collect_package(index, limits).unwrap().unwrap();
        assert_eq!(aggregate.entries, 2);
        assert_eq!(run.package, [index - 1, index]);
    }
}

#[test]
fn retired_child_counts_match_fresh_reachability_in_every_four_node_dag() {
    let mut orders = Vec::new();
    for a in 0..4 {
        for b in 0..4 {
            for c in 0..4 {
                for d in 0..4 {
                    if BTreeSet::from([a, b, c, d]).len() == 4 {
                        orders.push([a, b, c, d]);
                    }
                }
            }
        }
    }
    for mask in 0..(1 << 6) {
        let parents = dag(4, mask);
        let links = Links::from_lists(parents.clone()).unwrap();
        let children: Vec<Vec<usize>> = (0..4)
            .map(|parent| {
                (0..4)
                    .filter(|child| parents[*child].contains(&parent))
                    .collect()
            })
            .collect();
        let reference = |states: &[CandidatePackingState]| -> Vec<usize> {
            children
                .iter()
                .map(|children_of_parent| {
                    children_of_parent
                        .iter()
                        .filter(|child| {
                            closure(**child, &children).iter().any(|index| {
                                matches!(
                                    states[*index],
                                    CandidatePackingState::Original
                                        | CandidatePackingState::Modified
                                )
                            })
                        })
                        .count()
                })
                .collect()
        };
        for queued in 0..16 {
            for order in &orders {
                let mut states: Vec<_> = (0..4)
                    .map(|index| {
                        if queued & (1 << index) == 0 {
                            CandidatePackingState::Ineligible
                        } else if index % 2 == 0 {
                            CandidatePackingState::Original
                        } else {
                            CandidatePackingState::Modified
                        }
                    })
                    .collect();
                let mut live = reference(&states);
                let mut stack = Vec::new();
                for &index in order {
                    if queued & (1 << index) != 0 {
                        states[index] = if index % 2 == 0 {
                            CandidatePackingState::Selected
                        } else {
                            CandidatePackingState::Failed
                        };
                        retire_candidate(index, &states, &mut live, &links, &mut stack).unwrap();
                        assert_eq!(
                            live,
                            reference(&states),
                            "mask={mask} queued={queued} order={order:?} index={index}"
                        );
                    }
                }
                assert_eq!(live, vec![0; 4]);
            }
        }
    }
}

#[test]
fn residual_aggregate_guard_matches_reference_packing_across_five_node_dags() {
    fn pack_reference(
        selection: &Selection<'_>,
        order: &CausalOrder,
        limits: TemplatePackingLimits,
        max_failures: usize,
    ) -> PackOutcome {
        let Some(mut run) = PackingRun::new(selection, order, limits).unwrap() else {
            return PackOutcome {
                selected: Vec::new(),
                completeness: PackingCompleteness::ExactLimitsOnly,
            };
        };
        let eligible_count = run.order.eligible.len();
        let mut selected = Vec::with_capacity(eligible_count);
        let mut budget = PackingBudget::new(run.limits, run.minimum_bytes, max_failures);
        while let Some((index, aggregate)) = run.next_candidate().unwrap() {
            let remaining = budget.remaining().unwrap();
            budget.check_projected(aggregate).unwrap();
            let Some(actual) = run.collect_package(index, remaining).unwrap() else {
                run.finish_candidate(index, CandidatePackingState::Failed)
                    .unwrap();
                run.package.clear();
                if budget.record_failure().unwrap() {
                    break;
                }
                continue;
            };
            for position in (0..run.package.len()).rev() {
                run.finish_candidate(run.package[position], CandidatePackingState::Selected)
                    .unwrap();
            }
            selected.extend_from_slice(&run.package);
            budget.record_selected(actual).unwrap();
            if budget.is_full_for_minimum() {
                break;
            }
            run.reprice_descendants().unwrap();
        }
        PackOutcome {
            completeness: budget.completeness(selected.len(), eligible_count),
            selected,
        }
    }

    let snapshot = crate::test_support::genesis_snapshot();
    // Exhaustive over all 2^10 = 1,024 five-node DAGs across tight byte, cycle, and failure bounds.
    for mask in 0..(1 << 10) {
        let parents = dag(5, mask);
        let owners = fixture(&parents, |index, _| {
            (
                [500, 10_000, 1_500, 50_000, 2_500][index],
                [10, 40, 25, 15, 35][index],
                index as u64,
            )
        });
        let selection = Selection::new(&owners, &snapshot, 5).unwrap();
        let order = selection.causal_order(selection.dag().unwrap()).unwrap();
        let tx_size = owners[0].accepted().unwrap().size;
        for (limits, max_failures) in [
            (TemplatePackingLimits::new(tx_size * 2 + 10, 80), 4_000),
            (TemplatePackingLimits::new(tx_size * 3 + 10, 65), 1),
            (TemplatePackingLimits::new(usize::MAX, u64::MAX), 4_000),
        ] {
            let actual = PackingRun::new(&selection, &order, limits).unwrap().map_or(
                PackOutcome {
                    selected: Vec::new(),
                    completeness: PackingCompleteness::ExactLimitsOnly,
                },
                |run| run.pack(max_failures).unwrap(),
            );
            let expected = pack_reference(&selection, &order, limits, max_failures);
            assert_eq!(
                actual.selected, expected.selected,
                "mask={mask} limits={limits:?}"
            );
            assert_eq!(
                actual.completeness, expected.completeness,
                "mask={mask} limits={limits:?}"
            );
        }
    }
}

#[test]
fn dense_complete_dag_bounds_traversal_stack_and_matches_oracle() {
    const N: usize = 64;
    let parents: Vec<Vec<usize>> = (0..N).map(|index| (0..index).collect()).collect();
    // Monotonically descending fee rates select nodes one by one from root 0
    // upward, triggering `reprice_descendants` across all remaining edges.
    let forward_owners = fixture(&parents, |index, size| {
        ((N - index) as u64 * size as u64 * 100, 10, index as u64)
    });
    // Reversing candidate storage order puts the root at index N-1 and sink at
    // index 0. Under pop-time deduplication, `reprice_descendants` on this
    // reversed 64-node complete DAG peaks at 1,954 stack items; push-time
    // deduplication keeps `peak_stack < N` (63).
    let mut reversed_owners = forward_owners.clone();
    reversed_owners.reverse();

    let snapshot = crate::test_support::genesis_snapshot();
    let limits = TemplatePackingLimits::new(usize::MAX, u64::MAX);

    for (label, owners, deepest_idx, expected_order) in [
        ("forward", forward_owners, N - 1, (0..N).collect::<Vec<_>>()),
        (
            "reversed",
            reversed_owners,
            0,
            (0..N).rev().collect::<Vec<_>>(),
        ),
    ] {
        let selection = Selection::new(&owners, &snapshot, N).unwrap();
        let dag = selection.dag().unwrap();
        let order = selection.causal_order(dag).unwrap();

        let mut collect_run = PackingRun::new(&selection, &order, limits)
            .unwrap()
            .unwrap();
        let full = collect_run
            .collect_package(deepest_idx, limits)
            .unwrap()
            .unwrap();
        assert_eq!(full.entries, N, "{label}");
        assert_eq!(collect_run.package, expected_order, "{label}");
        assert!(
            collect_run.traversal.peak_stack < N,
            "{label} collect_package peak stack must be < {N}, got {}",
            collect_run.traversal.peak_stack
        );

        let mut run = PackingRun::new(&selection, &order, limits)
            .unwrap()
            .unwrap();
        let mut selected = Vec::with_capacity(N);
        while let Some((index, aggregate)) = run.next_candidate().unwrap() {
            let actual = run.collect_package(index, limits).unwrap().unwrap();
            assert_eq!(actual, aggregate, "{label}");
            for position in (0..run.package.len()).rev() {
                run.finish_candidate(run.package[position], CandidatePackingState::Selected)
                    .unwrap();
            }
            selected.extend_from_slice(&run.package);
            run.reprice_descendants().unwrap();
        }
        assert_eq!(selected, expected_order, "{label}");
        assert!(
            run.traversal.peak_stack < N,
            "{label} reprice_descendants peak stack must be < {N} (pop-time hits 1,954 on reversed), got {}",
            run.traversal.peak_stack
        );
    }
}
