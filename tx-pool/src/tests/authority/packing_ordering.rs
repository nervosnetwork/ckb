use super::*;
use crate::{
    core::{
        capture::{Captured, DependencyFacts},
        entry::{OutPointKey, Status},
    },
    tests::common,
};
use ckb_snapshot::Snapshot;
use ckb_types::packed::{Byte32, OutPoint};
use std::{collections::BTreeSet, sync::Arc};

impl Selection<'_> {
    fn read_before_spend(&self) -> Result<Vec<(usize, usize)>, PackingError> {
        if self.no_spent_deps {
            return Ok(Vec::new());
        }
        conditional_edges(
            self.candidates
                .iter()
                .enumerate()
                .map(|(index, candidate)| Ok((index, candidate.accepted))),
        )
    }
}

fn strongly_connected_drop_roots(
    active: &[bool],
    children: &Links,
    parents: &Links,
    round: usize,
) -> Result<Vec<usize>, PackingError> {
    let nodes: Vec<usize> = active
        .iter()
        .enumerate()
        .filter_map(|(i, &a)| a.then_some(i))
        .collect();
    let mut in_search = active.to_vec();
    let mut breaker = CycleBreaker::new(children.len(), nodes.len());
    if !breaker.find_drop_roots(
        &mut in_search,
        &nodes,
        children,
        parents,
        round > MAX_CONDITIONAL_CYCLE_ROUNDS,
    )? {
        return Err(PackingError::Projection);
    }
    Ok(breaker.dropped)
}

fn drop_package_descendants(
    active: &mut [bool],
    roots: Vec<usize>,
    package_children: &Links,
) -> Result<(), PackingError> {
    if active.len() != package_children.len() {
        return Err(PackingError::Projection);
    }
    let mut breaker = CycleBreaker::new(0, 0);
    breaker.dropped = roots;
    breaker.drop_descendants(active, None, |node| &package_children[node])
}

/// Synthetic mixed causal + read-before-spend algorithm graph (`verification_fixture_spec`
/// intentionally omits cell-dep spender checks so arbitrary mixed edge topologies can be
/// fed directly into the cycle-breaker). Real-admission reachability is verified separately
/// in `tests/authority/packing.rs::reachable_mixed_scc_cycle_breaks_and_cascades_causal_descendants`.
fn mixed_owners(
    status: Status,
) -> (
    Vec<Arc<crate::core::entry::Entry>>,
    Arc<Snapshot>,
    Vec<Byte32>,
) {
    let store = common::store::store();
    let pts: Vec<_> = (31..35)
        .map(|s| OutPoint::new(Byte32::new([s; 32]), 0))
        .collect();
    let a = common::policy::accept(
        &store,
        common::txs::spend(6700, &pts[..1], &pts[1..2]),
        1,
        1,
        status,
    );
    let b = common::policy::accept(
        &store,
        common::txs::spend(
            6701,
            &pts[1..2],
            &[pts[0].clone(), OutPoint::new(a.clone(), 0)],
        ),
        2,
        1,
        status,
    );
    let c = common::policy::accept(
        &store,
        common::txs::spend(6702, &pts[2..3], &pts[3..4]),
        3,
        1,
        status,
    );
    let d = common::policy::accept(
        &store,
        common::txs::spend(6703, &pts[3..4], &pts[2..3]),
        4,
        1,
        status,
    );
    let e = common::policy::accept(
        &store,
        common::txs::spend(6704, &[], &[OutPoint::new(b.clone(), 0)]),
        5,
        1,
        status,
    );
    let f = common::policy::accept(&store, common::txs::output_tx(6705), 6, 1, status);
    let Captured {
        snapshot, owners, ..
    } = store.capture_accepted();
    (owners, snapshot, vec![a, b, c, d, e, f])
}

fn test_execution_graph(selection: &Selection<'_>) -> Links {
    let mut edges = selection.read_before_spend().unwrap();
    if let Some(dag) = selection.dag() {
        for (p, kids) in dag.children.iter().enumerate() {
            edges.extend(kids.iter().map(|&c| (p, c)));
        }
    }
    edges.sort_unstable();
    edges.dedup();
    Links::from_edges(selection.candidates.len(), &edges).unwrap()
}

/// Independent Floyd-Warshall transitive-closure SCCs over active vertices.
fn transitive_sccs(
    active: &[bool],
    mut has_edge: impl FnMut(usize, usize) -> bool,
) -> Vec<Vec<usize>> {
    let n = active.len();
    let mut reach = vec![vec![false; n]; n];
    for i in 0..n {
        if active[i] {
            reach[i][i] = true;
            for j in 0..n {
                if active[j] && has_edge(i, j) {
                    reach[i][j] = true;
                }
            }
        }
    }
    for k in 0..n {
        if !active[k] {
            continue;
        }
        let row_k = reach[k].clone();
        for row in &mut reach {
            if row[k] {
                for (cell, &via_k) in row.iter_mut().zip(&row_k) {
                    *cell |= via_k;
                }
            }
        }
    }
    let (mut assigned, mut comps) = (vec![false; n], Vec::new());
    for s in 0..n {
        if !active[s] || assigned[s] {
            continue;
        }
        let comp: Vec<usize> = (s..n)
            .filter(|&to| active[to] && reach[s][to] && reach[to][s])
            .collect();
        for &m in &comp {
            assigned[m] = true;
        }
        comps.push(comp);
    }
    comps
}

fn oracle_sccs(active: &[bool], graph: &Links) -> Vec<Vec<usize>> {
    transitive_sccs(active, |i, j| graph[i].contains(&j))
}

fn pack_hashes(sel: &Selection<'_>, limits: super::super::TemplatePackingLimits) -> Vec<Byte32> {
    sel.pack_transactions(limits)
        .unwrap()
        .into_iter()
        .map(|e| e.transaction().hash())
        .collect()
}

#[test]
fn precedence_subsets_sccs_proposals_and_replay_preserve_graph_contracts() {
    // 1. Every subset mask matches transaction input/dep relationships.
    let (owners, snapshot, hashes) = mixed_owners(Status::Proposed);
    let sel = Selection::new(
        &owners,
        &snapshot,
        common::txs::config().max_ancestors_count,
    )
    .unwrap();
    let n = sel.candidates.len();
    let orig = test_execution_graph(&sel);
    for mask in 0..(1usize << n) {
        let active: Vec<_> = (0..n).map(|i| mask & (1 << i) != 0).collect();
        for p in 0..n {
            let induced: Vec<_> = orig[p]
                .iter()
                .copied()
                .filter(|&c| active[p] && active[c])
                .collect();
            let reader = owners[p].accepted().unwrap();
            let expected: Vec<_> = (0..n)
                .filter(|&c| {
                    if !active[p] || !active[c] || p == c {
                        return false;
                    }
                    let cons = owners[c].accepted().unwrap();
                    let causal = owners[c]
                        .transaction
                        .input_pts_iter()
                        .map(|pt| OutPointKey::from_out_point(&pt))
                        .chain(cons.dep_keys())
                        .any(|k| *k.tx_hash() == owners[p].hash_bytes());
                    let rbs = reader.dep_keys().any(|d| {
                        owners[c]
                            .transaction
                            .input_pts_iter()
                            .any(|i| OutPointKey::from_out_point(&i) == d)
                    });
                    causal || rbs
                })
                .collect();
            assert_eq!(induced, expected, "mask={mask} p={p}");
        }
    }

    // 2. Reused graph drops multiple SCCs and complete causal packages (A, D, F survive).
    let actual: BTreeSet<_> = pack_hashes(
        &sel,
        super::super::TemplatePackingLimits::new(usize::MAX, u64::MAX),
    )
    .into_iter()
    .collect();
    assert_eq!(
        actual,
        BTreeSet::from([hashes[0].clone(), hashes[3].clone(), hashes[5].clone()])
    );

    // 3. Proposal IDs do not commit to same-block execution order.
    let (p_owners, p_snap, p_hashes) = mixed_owners(Status::Pending);
    let p_sel = Selection::new(
        &p_owners,
        &p_snap,
        common::txs::config().max_ancestors_count,
    )
    .unwrap();
    let expected: BTreeSet<_> = p_hashes
        .iter()
        .map(ckb_types::packed::ProposalShortId::from_tx_hash)
        .collect();
    assert_eq!(
        p_sel
            .proposal_short_ids(u64::MAX)
            .into_iter()
            .collect::<BTreeSet<_>>(),
        expected
    );
    assert!(
        p_sel
            .pack_transactions(super::super::TemplatePackingLimits::new(
                usize::MAX,
                u64::MAX
            ))
            .unwrap()
            .is_empty()
    );

    // 4. Replay retains conditional cycles in causal order across every phase.
    for phase in [Status::Pending, Status::Gap, Status::Proposed] {
        let (owners, _, hashes) = mixed_owners(phase);
        let replay =
            super::super::replay_transactions(&owners, DependencyFacts::default()).unwrap();
        assert!(
            replay.len() == owners.len()
                && owners
                    .iter()
                    .all(|o| replay.contains(o.transaction.as_ref()))
        );
        let pos = |h: &Byte32| replay.iter().position(|t| t.hash() == *h).unwrap();
        assert!(pos(&hashes[0]) < pos(&hashes[1]) && pos(&hashes[1]) < pos(&hashes[4]));
    }
}

#[test]
fn cycle_round_boundary_and_unproposed_prerequisites_and_outside_cycles() {
    // 1. Round boundary drops last selected per SCC up to MAX, then keeps only first.
    let graph = Links::from_edges(6, &[(1, 3), (3, 1), (0, 2), (2, 4), (4, 0)]).unwrap();
    let parents = graph.reversed().unwrap();
    let active = [true; 6];
    for round in [1, MAX_CONDITIONAL_CYCLE_ROUNDS] {
        let mut d = strongly_connected_drop_roots(&active, &graph, &parents, round).unwrap();
        d.sort_unstable();
        assert_eq!(d, vec![3, 4]);
    }
    let mut d =
        strongly_connected_drop_roots(&active, &graph, &parents, MAX_CONDITIONAL_CYCLE_ROUNDS + 1)
            .unwrap();
    d.sort_unstable();
    assert_eq!(d, vec![2, 3, 4]);

    // 2. Unproposed prerequisites block descendants in causal_order.
    let store = common::store::store();
    let t0 = common::policy::accept(
        &store,
        common::txs::output_tx(6750),
        800,
        10,
        Status::Proposed,
    );
    let t1 = common::policy::accept(
        &store,
        common::txs::output_tx(6751),
        700,
        10,
        Status::Pending,
    );
    let t2 = common::policy::accept(
        &store,
        common::txs::spend(6752, &[OutPoint::new(t0.clone(), 0)], &[]),
        600,
        10,
        Status::Proposed,
    );
    let t3 = common::policy::accept(
        &store,
        common::txs::spend(6753, &[OutPoint::new(t1, 0)], &[]),
        500,
        10,
        Status::Proposed,
    );
    let t4 = common::policy::accept(
        &store,
        common::txs::spend(
            6754,
            &[OutPoint::new(t2.clone(), 0), OutPoint::new(t3, 0)],
            &[],
        ),
        400,
        10,
        Status::Proposed,
    );
    common::policy::accept(
        &store,
        common::txs::spend(6755, &[OutPoint::new(t4, 0)], &[]),
        300,
        10,
        Status::Proposed,
    );
    let t6 = common::policy::accept(
        &store,
        common::txs::output_tx(6756),
        200,
        10,
        Status::Proposed,
    );
    let t7 = common::policy::accept(
        &store,
        common::txs::spend(6757, &[OutPoint::new(t6.clone(), 0)], &[]),
        100,
        10,
        Status::Proposed,
    );
    let cap = store.capture_accepted();
    let sel = Selection::new(&cap.owners, &cap.snapshot, 64).unwrap();
    let eligible: BTreeSet<_> = sel
        .causal_order(sel.dag().unwrap())
        .unwrap()
        .eligible
        .iter()
        .map(|&i| sel.candidates[i].hash().clone())
        .collect();
    assert_eq!(eligible, BTreeSet::from([t0, t2, t6, t7]));

    // 3. Cycle outside selection cannot remove a fitting member.
    let store = common::store::store();
    let (x, y) = (
        OutPoint::new(Byte32::new([101; 32]), 0),
        OutPoint::new(Byte32::new([102; 32]), 0),
    );
    let first = common::policy::accept(
        &store,
        common::txs::spend(6790, std::slice::from_ref(&x), std::slice::from_ref(&y)),
        100_000,
        2,
        Status::Proposed,
    );
    let second = common::policy::accept(
        &store,
        common::txs::spend(6791, &[y], &[x]),
        10,
        1,
        Status::Proposed,
    );
    let cap = store.capture_accepted();
    let sel = Selection::new(&cap.owners, &cap.snapshot, 4).unwrap();
    for (cycles, expected) in [(1, second), (2, first.clone()), (3, first)] {
        assert_eq!(
            pack_hashes(
                &sel,
                super::super::TemplatePackingLimits::new(usize::MAX, cycles)
            ),
            vec![expected]
        );
    }
}

#[test]
fn active_graph_and_links_construction_validate_endpoints_masks_and_edges() {
    let active = [true, false, true];
    let prio = |i| Reverse([1, 2, 0][i]);
    let children = Links::from_lists([vec![1, 2], vec![2], Vec::new()]).unwrap();
    let parents = children.reversed().unwrap();
    assert_eq!(
        parents.iter().collect::<Vec<_>>(),
        vec![&[][..], &[0][..], &[0, 1][..]]
    );
    assert_eq!(
        TopologicalOrder::from_active(active.len(), |i| active[i], &children, prio)
            .unwrap()
            .ordered,
        vec![0, 2]
    );
    let cyc = Links::from_lists([vec![1, 2], vec![2], vec![0]]).unwrap();
    assert_eq!(
        strongly_connected_drop_roots(&active, &cyc, &cyc.reversed().unwrap(), 1).unwrap(),
        vec![2]
    );
    let mut rem = active;
    drop_package_descendants(
        &mut rem,
        vec![0],
        &Links::from_lists([vec![1], vec![2], Vec::new()]).unwrap(),
    )
    .unwrap();
    assert_eq!(rem, [false, false, true]);

    let short = Links::from_edges(2, &[]).unwrap();
    assert!(matches!(
        TopologicalOrder::from_active(2, |i| active[i], &children, prio),
        Err(PackingError::Projection)
    ));
    assert!(matches!(
        TopologicalOrder::from_indegree(|i| active[i], &children, None, vec![0; 2], 2, prio),
        Err(PackingError::Projection)
    ));
    assert!(matches!(
        TopologicalOrder::from_indegree(
            |i| active[i],
            &children,
            Some(&short),
            vec![0; 3],
            2,
            prio
        ),
        Err(PackingError::Projection)
    ));
    assert_eq!(
        strongly_connected_drop_roots(&active[..2], &children, &parents, 1),
        Err(PackingError::Projection)
    );
    assert_eq!(
        strongly_connected_drop_roots(&active, &children, &short, 1),
        Err(PackingError::Projection)
    );
    assert_eq!(
        strongly_connected_drop_roots(&active, &children, &parents, 1),
        Err(PackingError::Projection)
    );
    for roots in [vec![], vec![0, 1], vec![0, 3], vec![0, usize::MAX]] {
        let mut r = active;
        assert_eq!(
            drop_package_descendants(&mut r, roots, &children),
            Err(PackingError::Projection)
        );
        assert_eq!(r, active);
    }
    let mut r = active[..2].to_vec();
    assert_eq!(
        drop_package_descendants(&mut r, vec![0], &children),
        Err(PackingError::Projection)
    );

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
    assert!(empty.is_empty() && empty.iter().count() == 0 && empty.reversed().unwrap().is_empty());
    let links = Links::from_edges(3, &[(2, 1), (0, 0), (2, 1), (0, 2)]).unwrap();
    assert_eq!(
        links.iter().collect::<Vec<_>>(),
        vec![&[0, 2][..], &[][..], &[1, 1][..]]
    );
    assert_eq!(
        links.reversed().unwrap().iter().collect::<Vec<_>>(),
        vec![&[0][..], &[2, 2][..], &[0][..]]
    );
}

#[test]
fn small_graphs_match_reachability_and_ready_node_oracles() {
    const N: usize = 3;
    for edge_bits in 0..1 << (N * N) {
        let edges: Vec<_> = (0..N)
            .flat_map(|f| (0..N).map(move |t| (f, t)))
            .filter(|&(f, t)| edge_bits & (1 << (f * N + t)) != 0)
            .collect();
        let graph = Links::from_edges(N, &edges).unwrap();
        let parents = graph.reversed().unwrap();
        for to in 0..N {
            assert_eq!(
                parents[to],
                (0..N)
                    .filter(|f| edges.contains(&(*f, to)))
                    .collect::<Vec<_>>()
            );
        }
        for mask in 0..1 << N {
            let active: [bool; N] = std::array::from_fn(|i| mask & (1 << i) != 0);
            let mut reach = [[false; N]; N];
            for i in 0..N {
                reach[i][i] = active[i];
            }
            for &(f, t) in &edges {
                reach[f][t] = active[f] && active[t];
            }
            for v in 0..N {
                for f in 0..N {
                    for t in 0..N {
                        reach[f][t] |= reach[f][v] && reach[v][t];
                    }
                }
            }

            let (mut rem, mut exp_ord) = (active, Vec::new());
            while let Some(next) =
                (0..N).find(|to| rem[*to] && edges.iter().all(|(f, e)| e != to || !rem[*f]))
            {
                rem[next] = false;
                exp_ord.push(next);
            }
            let ord = TopologicalOrder::from_active(N, |i| active[i], &graph, Reverse).unwrap();
            assert_eq!(
                (ord.complete, ord.ordered),
                (
                    exp_ord.len() == active.iter().filter(|a| **a).count(),
                    exp_ord
                )
            );

            let comps = oracle_sccs(&active, &graph);
            let mut exp_single: Vec<_> = comps
                .iter()
                .filter(|c| c.len() > 1)
                .map(|c| *c.iter().max().unwrap())
                .collect();
            exp_single.sort_unstable();
            let mut exp_bulk: Vec<_> = comps
                .iter()
                .filter(|c| c.len() > 1)
                .flat_map(|c| {
                    let min = *c.iter().min().unwrap();
                    c.iter().copied().filter(move |&n| n != min)
                })
                .collect();
            exp_bulk.sort_unstable();
            if exp_single.is_empty() {
                assert_eq!(
                    strongly_connected_drop_roots(&active, &graph, &parents, 1),
                    Err(PackingError::Projection)
                );
                assert_eq!(
                    strongly_connected_drop_roots(
                        &active,
                        &graph,
                        &parents,
                        MAX_CONDITIONAL_CYCLE_ROUNDS + 1
                    ),
                    Err(PackingError::Projection)
                );
            } else {
                let mut act_s =
                    strongly_connected_drop_roots(&active, &graph, &parents, 1).unwrap();
                let mut act_b = strongly_connected_drop_roots(
                    &active,
                    &graph,
                    &parents,
                    MAX_CONDITIONAL_CYCLE_ROUNDS + 1,
                )
                .unwrap();
                act_s.sort_unstable();
                act_b.sort_unstable();
                assert_eq!((act_s, act_b), (exp_single, exp_bulk));
            }
            for roots_mask in 1..1 << N {
                if roots_mask & mask != roots_mask {
                    continue;
                }
                let roots: Vec<_> = (0..N).filter(|r| roots_mask & (1 << r) != 0).collect();
                let expected: [bool; N] = std::array::from_fn(|node| {
                    active[node] && roots.iter().all(|r| !reach[*r][node])
                });
                let mut rem = active;
                drop_package_descendants(&mut rem, roots, &graph).unwrap();
                assert_eq!(rem, expected);
            }
        }
    }
}

#[test]
fn independent_leaves_and_shared_deps_fast_paths_match_general_precedence_and_packing() {
    use super::super::{Cache, TemplatePackingLimits};

    // 1. Independent leaves fast path matches general selection across all limits.
    let store = common::store::store();
    let shared_dep = OutPoint::new(Byte32::new([0xAA; 32]), 0);
    for i in 0..24u8 {
        let tx = common::txs::spend(
            8100 + u32::from(i),
            &[OutPoint::new(Byte32::new([i + 1; 32]), 0)],
            std::slice::from_ref(&shared_dep),
        );
        let status = [Status::Proposed, Status::Gap, Status::Pending][(i % 3) as usize];
        common::policy::accept(
            &store,
            tx,
            100 + u64::from(i) * 37,
            1_000 + u64::from(i) * 13,
            status,
        );
    }
    let cap = store.capture_accepted();
    assert!(cap.dependencies.no_pool_parents && cap.dependencies.no_spent_deps);
    let mut cache = Cache::default();
    let fast_session = cache
        .begin(&cap, common::txs::config().max_ancestors_count)
        .unwrap();
    let fast = fast_session.selection();
    let general = Selection::new(
        &cap.owners,
        &cap.snapshot,
        common::txs::config().max_ancestors_count,
    )
    .unwrap();
    assert_eq!(
        fast.read_before_spend().unwrap(),
        general.read_before_spend().unwrap()
    );
    for limit in [0, 1, 2, 4, 8, 100] {
        let fast_ids: Vec<_> = fast
            .proposals(limit)
            .into_iter()
            .map(|owner| owner.hash_bytes())
            .collect();
        let general_ids: Vec<_> = general
            .proposals(limit)
            .into_iter()
            .map(|owner| owner.hash_bytes())
            .collect();
        assert_eq!(fast_ids, general_ids);
    }
    for byte_limit in [0, 200, 600, 2_000, usize::MAX] {
        for cycle_limit in [0, 1_500, 5_000, 100_000, u64::MAX] {
            let limits = TemplatePackingLimits::new(byte_limit, cycle_limit);
            assert_eq!(pack_hashes(fast, limits), pack_hashes(&general, limits));
        }
    }
    common::policy::accept(
        &store,
        common::txs::spend(8200, &[shared_dep], &[]),
        500,
        1_000,
        Status::Proposed,
    );
    let cap = store.capture_accepted();
    assert!(cap.dependencies.no_pool_parents && !cap.dependencies.no_spent_deps);
    assert_eq!(
        cache
            .begin(&cap, common::txs::config().max_ancestors_count)
            .unwrap()
            .selection()
            .read_before_spend()
            .unwrap()
            .len(),
        24
    );

    // 2. Shared deps with causal children need no extra order until spender arrives.
    let store = common::store::store();
    let dep = OutPoint::new(Byte32::new([0xbb; 32]), 0);
    let root = common::policy::accept(
        &store,
        common::txs::output_tx(8240),
        100,
        1,
        Status::Proposed,
    );
    let child = common::policy::accept(
        &store,
        common::txs::spend(
            8241,
            &[OutPoint::new(root.clone(), 0)],
            std::slice::from_ref(&dep),
        ),
        200,
        1,
        Status::Proposed,
    );
    let mut cache = Cache::default();
    let order = |cache: &mut Cache, unspent| {
        let cap = store.capture_accepted();
        assert!(!cap.dependencies.no_pool_parents && cap.dependencies.no_spent_deps == unspent);
        let session = cache.begin(&cap, 8).unwrap();
        let sel = session.selection();
        let gen_sel = Selection::new(&cap.owners, &cap.snapshot, 8).unwrap();
        assert_eq!(
            sel.read_before_spend().unwrap(),
            gen_sel.read_before_spend().unwrap()
        );
        super::super::replay_transactions(&cap.owners, cap.dependencies)
            .unwrap()
            .into_iter()
            .map(|t| t.hash())
            .collect::<Vec<_>>()
    };
    assert_eq!(order(&mut cache, true), vec![root.clone(), child.clone()]);
    let spender = common::policy::accept(
        &store,
        common::txs::spend(8242, &[dep], &[]),
        5_000,
        1,
        Status::Proposed,
    );
    assert_eq!(order(&mut cache, false), vec![root, child, spender]);
}

#[test]
fn lazy_selected_conditional_ordering_matches_full_pool_oracle_across_limits() {
    let store = common::store::store();
    let (sa, sb, sc) = (
        OutPoint::new(Byte32::new([0xc1; 32]), 0),
        OutPoint::new(Byte32::new([0xc2; 32]), 0),
        OutPoint::new(Byte32::new([0xc3; 32]), 0),
    );
    let spender_a = common::policy::accept(
        &store,
        common::txs::spend(8300, std::slice::from_ref(&sa), &[]),
        20_000,
        10,
        Status::Proposed,
    );
    let reader_a = common::policy::accept(
        &store,
        common::txs::spend(8301, &[], std::slice::from_ref(&sa)),
        15_000,
        10,
        Status::Proposed,
    );
    let cyc_1 = common::policy::accept(
        &store,
        common::txs::spend(8302, std::slice::from_ref(&sb), std::slice::from_ref(&sc)),
        12_000,
        10,
        Status::Proposed,
    );
    let cyc_2 = common::policy::accept(
        &store,
        common::txs::spend(8303, &[sc], &[sb]),
        11_000,
        10,
        Status::Proposed,
    );
    let cyc_2_child = common::policy::accept(
        &store,
        common::txs::spend(8304, &[OutPoint::new(cyc_2.clone(), 0)], &[]),
        10_500,
        10,
        Status::Proposed,
    );
    for i in 0..32u32 {
        let cell = OutPoint::new(Byte32::new([0xd0 + i as u8; 32]), 0);
        common::policy::accept(
            &store,
            common::txs::spend(8400 + i * 2, std::slice::from_ref(&cell), &[]),
            2_000 + u64::from(i),
            10,
            Status::Proposed,
        );
        common::policy::accept(
            &store,
            common::txs::spend(8401 + i * 2, &[], &[cell]),
            1_000 + u64::from(i),
            10,
            Status::Proposed,
        );
    }
    let cap = store.capture_accepted();
    assert!(!cap.dependencies.no_spent_deps);
    let sel = Selection::new(&cap.owners, &cap.snapshot, 64).unwrap();
    let full_graph = test_execution_graph(&sel);

    for cycle_limit in [0, 10, 20, 30, 40, 50, 100, 1_000] {
        let limits = super::super::TemplatePackingLimits::new(usize::MAX, cycle_limit);
        let actual = pack_hashes(&sel, limits);
        let order = sel.causal_order(sel.dag().unwrap()).unwrap();
        let selected = super::super::PackingRun::new(&sel, &order, limits)
            .unwrap()
            .map(|r| r.pack(4_000).unwrap().selected)
            .unwrap_or_default();
        let mut positions = vec![usize::MAX; sel.candidates.len()];
        for (pos, &idx) in selected.iter().enumerate() {
            positions[idx] = pos;
        }
        let mut active: Vec<bool> = positions.iter().map(|&p| p != usize::MAX).collect();
        let expected_indices = loop {
            // Standalone priority-Kahn oracle independent of production `TopologicalOrder`.
            let n = active.len();
            let mut indeg = vec![0usize; n];
            let mut active_count = 0usize;
            for u in 0..n {
                if !active[u] {
                    continue;
                }
                active_count += 1;
                for &v in &full_graph[u] {
                    if active[v] {
                        indeg[v] += 1;
                    }
                }
            }
            let mut ready: std::collections::BinaryHeap<(Reverse<usize>, usize)> = (0..n)
                .filter(|&u| active[u] && indeg[u] == 0)
                .map(|u| (Reverse(positions[u]), u))
                .collect();
            let mut ordered = Vec::with_capacity(active_count);
            while let Some((_, u)) = ready.pop() {
                ordered.push(u);
                for &v in &full_graph[u] {
                    if active[v] {
                        indeg[v] -= 1;
                        if indeg[v] == 0 {
                            ready.push((Reverse(positions[v]), v));
                        }
                    }
                }
            }
            if ordered.len() == active_count {
                break ordered;
            }
            let mut drop_stack: Vec<_> = oracle_sccs(&active, &full_graph)
                .into_iter()
                .filter(|m| m.len() > 1)
                .map(|c| c.into_iter().max_by_key(|&i| positions[i]).unwrap())
                .collect();
            let causal = &sel.dag().unwrap().children;
            while let Some(u) = drop_stack.pop() {
                if active[u] {
                    active[u] = false;
                    drop_stack.extend(causal[u].iter().copied());
                }
            }
        };
        let expected: Vec<Byte32> = expected_indices
            .into_iter()
            .map(|i| sel.candidates[i].hash().clone())
            .collect();
        assert_eq!(actual, expected, "cycle_limit={cycle_limit}");
        if cycle_limit >= 50 {
            let pos = |h: &Byte32| actual.iter().position(|x| x == h).unwrap();
            assert!(
                pos(&reader_a) < pos(&spender_a)
                    && actual.contains(&cyc_1)
                    && !actual.contains(&cyc_2)
                    && !actual.contains(&cyc_2_child)
            );
        }
    }
}

#[test]
fn mixed_replay_preserves_conditional_priority_and_rejects_causal_cycles() {
    use crate::core::capture::DependencyFacts;

    let store = common::store::store();
    let (shared_dep, overlap_dep) = (
        OutPoint::new(Byte32::new([0xf1; 32]), 0),
        OutPoint::new(Byte32::new([0xf2; 32]), 0),
    );
    let earlier =
        common::policy::accept(&store, common::txs::output_tx(8289), 50, 1, Status::Pending);
    let spender = common::policy::accept(
        &store,
        common::txs::spend(8293, std::slice::from_ref(&shared_dep), &[]),
        300,
        1,
        Status::Pending,
    );
    let reader = common::policy::accept(
        &store,
        common::txs::spend(8292, &[], &[shared_dep]),
        150,
        1,
        Status::Pending,
    );
    let a = common::policy::accept(
        &store,
        common::txs::spend(8290, &[], std::slice::from_ref(&overlap_dep)),
        100,
        1,
        Status::Pending,
    );
    let b = common::policy::accept(
        &store,
        common::txs::spend(8291, &[OutPoint::new(a.clone(), 0), overlap_dep], &[]),
        200,
        1,
        Status::Pending,
    );
    let acyclic = store.capture_accepted();
    assert!(!acyclic.dependencies.no_pool_parents && !acyclic.dependencies.no_spent_deps);
    let ordered: Vec<_> = super::super::replay_transactions(&acyclic.owners, acyclic.dependencies)
        .unwrap()
        .into_iter()
        .map(|t| t.hash())
        .collect();
    let pos = |h: &Byte32| ordered.iter().position(|x| x == h).unwrap();
    assert!(pos(&reader) < pos(&spender) && pos(&earlier) < pos(&reader) && pos(&a) < pos(&b));

    // Inject synthetic causal cycle `a <-> b` while retaining real conditional edge `reader -> spender`.
    let mut owners = acyclic.owners;
    let a_pos = owners.iter().position(|e| e.hash() == a).unwrap();
    let mut a_acc = owners[a_pos].accepted().unwrap().clone();
    a_acc.parents.insert(crate::core::entry::hash_key(&b));
    owners[a_pos] = owners[a_pos].with_phase(crate::core::entry::Phase::Accepted(a_acc));
    let cands = super::super::Candidate::capture_with(&owners, |_| Status::Pending);
    assert!(
        !conditional_edges(cands.iter().enumerate().map(|(i, c)| Ok((i, c.accepted))))
            .unwrap()
            .is_empty()
    );
    let (_, children, indegree) = Graph::build_links(&cands).unwrap();
    let members: Vec<_> = cands.iter().map(|c| (c.owner(), c.accepted)).collect();
    assert_eq!(
        crate::core::graph::replay_order(&members, Some((&children, indegree.clone())), true),
        Err(PackingError::CausalCycle)
    );
    assert_eq!(
        crate::core::graph::replay_order(&members, Some((&children, indegree)), false),
        Err(PackingError::CausalCycle)
    );
    for no_spent_deps in [true, false] {
        assert!(matches!(
            super::super::replay_transactions(
                &owners,
                DependencyFacts {
                    no_pool_parents: false,
                    no_spent_deps
                }
            ),
            Err(crate::core::entry::Error::Fault("template graph"))
        ));
    }
}

#[test]
fn split_links_and_residual_cycle_breaker_match_independent_oracle() {
    // Completely independent reference model: transitive-closure SCCs,
    // independent causal reachability, and independent min-index topological
    // sort — zero production cycle-breaking helpers are called.
    fn independent_cycle_oracle(
        count: usize,
        conditional: &[(usize, usize)],
        causal: &[(usize, usize)],
        max_single_drop_rounds: usize,
    ) -> (Vec<Vec<usize>>, Vec<usize>) {
        let mut mixed_adj = vec![vec![false; count]; count];
        for &(from, to) in conditional.iter().chain(causal.iter()) {
            mixed_adj[from][to] = true;
        }
        let mut causal_adj = vec![vec![false; count]; count];
        for &(from, to) in causal {
            causal_adj[from][to] = true;
        }
        let (mut active, mut per_round_drops) = (vec![true; count], Vec::new());

        for round in 1..=max_single_drop_rounds + 2 {
            let (mut roots, keep_root_only) = (Vec::new(), round > max_single_drop_rounds);
            for comp in transitive_sccs(&active, |i, j| mixed_adj[i][j]) {
                if comp.len() > 1 {
                    if keep_root_only {
                        roots.extend_from_slice(&comp[1..]);
                    } else {
                        roots.push(*comp.last().unwrap());
                    }
                }
            }
            if roots.is_empty() {
                break;
            }
            let (mut dropped, mut queue) = (Vec::new(), roots);
            while let Some(node) = queue.pop() {
                if !active[node] {
                    continue;
                }
                active[node] = false;
                dropped.push(node);
                for child in 0..count {
                    if active[child] && causal_adj[node][child] {
                        queue.push(child);
                    }
                }
            }
            dropped.sort_unstable();
            per_round_drops.push(dropped);
        }

        let (mut emitted, mut order, total) = (
            vec![false; count],
            Vec::new(),
            active.iter().filter(|&&a| a).count(),
        );
        while order.len() < total {
            let next = (0..count)
                .find(|&n| {
                    active[n]
                        && !emitted[n]
                        && !(0..count).any(|p| active[p] && !emitted[p] && mixed_adj[p][n])
                })
                .expect("independent oracle must terminate acyclic");
            emitted[next] = true;
            order.push(next);
        }
        (per_round_drops, order)
    }

    fn run_breaker(
        count: usize,
        conditional: &[(usize, usize)],
        causal: &[(usize, usize)],
        limit: usize,
    ) -> (Vec<Vec<usize>>, Vec<usize>) {
        let graph = SplitLinks::from_parts(count, conditional, causal).unwrap();
        let mut active = vec![true; count];
        let ord =
            TopologicalOrder::from_active(active.len(), |i| active[i], graph.links(), Reverse)
                .unwrap();
        let mut rounds = Vec::new();
        let order = if ord.complete {
            ord.ordered
        } else {
            CycleBreaker::break_cycles_inner(
                &graph,
                &mut active,
                &ord.ordered,
                limit,
                Some(&mut rounds),
            )
            .unwrap()
        };
        (rounds, order)
    }

    // 1. Exhaustive 4-node ordered mixed graphs: compare BOTH per-round drops AND final order.
    let cond_pairs: Vec<_> = (0..4)
        .flat_map(|f| (0..4).filter(move |&t| t != f).map(move |t| (f, t)))
        .collect();
    let causal_pairs: Vec<_> = (0..4)
        .flat_map(|f| ((f + 1)..4).map(move |t| (f, t)))
        .collect();
    let (mut cond_edges, mut causal_edges) = (Vec::with_capacity(12), Vec::with_capacity(6));
    for causal_mask in 0usize..(1 << causal_pairs.len()) {
        causal_edges.clear();
        causal_edges.extend(
            causal_pairs
                .iter()
                .enumerate()
                .filter_map(|(b, &e)| (causal_mask & (1 << b) != 0).then_some(e)),
        );
        let step = if matches!(causal_mask, 0 | 1 | 3 | 7 | 21 | 37 | 47 | 63) {
            1
        } else {
            13
        };
        for cond_mask in (0usize..(1 << cond_pairs.len())).step_by(step) {
            cond_edges.clear();
            cond_edges.extend(
                cond_pairs
                    .iter()
                    .enumerate()
                    .filter_map(|(b, &e)| (cond_mask & (1 << b) != 0).then_some(e)),
            );
            for limit in [1, 2, MAX_CONDITIONAL_CYCLE_ROUNDS] {
                if limit != MAX_CONDITIONAL_CYCLE_ROUNDS && cond_mask % 17 != 0 {
                    continue;
                }
                let (exp_rounds, exp_order) =
                    independent_cycle_oracle(4, &cond_edges, &causal_edges, limit);
                let (act_rounds, act_order) = run_breaker(4, &cond_edges, &causal_edges, limit);
                assert_eq!(
                    (act_rounds, act_order),
                    (exp_rounds, exp_order),
                    "causal={causal_mask} cond={cond_mask} limit={limit}"
                );
            }
        }
    }

    // 2. Targeted multi-round, cross-SCC causal closure, priority-unlock, singleton/2-node pruning, and fallback switch.
    type TargetedCase<'a> = (
        &'a str,
        usize,
        &'a [(usize, usize)],
        &'a [(usize, usize)],
        usize,
    );
    let targeted: &[TargetedCase<'_>] = &[
        (
            "priority unlock",
            4,
            &[(3, 1), (0, 3), (3, 0)],
            &[],
            MAX_CONDITIONAL_CYCLE_ROUNDS,
        ),
        (
            "nested cycles & cross-SCC causal",
            8,
            &[
                (0, 1),
                (1, 0),
                (2, 3),
                (3, 4),
                (4, 2),
                (3, 2),
                (4, 6),
                (5, 7),
                (7, 5),
            ],
            &[(0, 1), (1, 5), (2, 7)],
            MAX_CONDITIONAL_CYCLE_ROUNDS,
        ),
        (
            "pruned singleton dropped via causal closure",
            5,
            &[(0, 1), (1, 0), (1, 3), (3, 1), (1, 2), (2, 4)],
            &[(1, 2), (2, 4)],
            MAX_CONDITIONAL_CYCLE_ROUNDS,
        ),
        (
            "2-node SCC survivor still dropped by another root's causal closure",
            5,
            &[(0, 1), (1, 0), (2, 3), (3, 2)],
            &[(3, 0), (0, 4)],
            MAX_CONDITIONAL_CYCLE_ROUNDS,
        ),
        (
            "small simulated round limit fallback",
            6,
            &[
                (0, 1),
                (1, 2),
                (2, 3),
                (3, 4),
                (4, 0),
                (0, 2),
                (2, 0),
                (1, 3),
                (3, 1),
                (0, 3),
                (3, 0),
            ],
            &[(2, 5)],
            2,
        ),
    ];
    for &(label, count, cond, causal, limit) in targeted {
        let graph = SplitLinks::from_parts(count, cond, causal).unwrap();
        for node in 0..count {
            let mut exp: Vec<_> = causal
                .iter()
                .filter_map(|&(f, t)| (f == node).then_some(t))
                .collect();
            let mut act = graph.causal_children(node).to_vec();
            exp.sort_unstable();
            act.sort_unstable();
            assert_eq!(act, exp, "{label}: node {node}");
        }
        let (exp_rounds, exp_order) = independent_cycle_oracle(count, cond, causal, limit);
        let (act_rounds, act_order) = run_breaker(count, cond, causal, limit);
        assert!(
            !exp_rounds.is_empty() && act_rounds == exp_rounds && act_order == exp_order,
            "{label}"
        );
    }

    // 3. 750 disjoint 2-node cycles (1,500 nodes): resolves in exactly 1 SCC round.
    let two_cycles: Vec<_> = (0..750)
        .flat_map(|i| [(2 * i, 2 * i + 1), (2 * i + 1, 2 * i)])
        .collect();
    let (rounds_2c, order_2c) = run_breaker(1_500, &two_cycles, &[], MAX_CONDITIONAL_CYCLE_ROUNDS);
    assert_eq!(
        rounds_2c,
        vec![(0..750).map(|i| 2 * i + 1).collect::<Vec<_>>()]
    );
    assert_eq!(order_2c, (0..750).map(|i| 2 * i).collect::<Vec<_>>());

    // 4. Real 64-round boundary: 70-node clique switches to bulk fallback on round 65.
    const CLIQUE: usize = MAX_CONDITIONAL_CYCLE_ROUNDS + 6;
    let clique_cond: Vec<_> = (0..CLIQUE)
        .flat_map(|f| (0..CLIQUE).filter(move |&t| f != t).map(move |t| (f, t)))
        .collect();
    let (clique_rounds, clique_order) = run_breaker(
        CLIQUE + 2,
        &clique_cond,
        &[(0, CLIQUE), (1, CLIQUE + 1)],
        MAX_CONDITIONAL_CYCLE_ROUNDS,
    );
    assert_eq!(clique_rounds.len(), MAX_CONDITIONAL_CYCLE_ROUNDS + 1);
    assert_eq!(clique_order, vec![0, CLIQUE]);

    // 5. Large block (1,500 selected txs) with 8-tx nested cyclic subgraph and unlocked targets.
    //    Nodes 1480 -> 1481 remain valid after 1482..=1491 drop across 6 rounds (1,490 survivors).
    const LARGE: usize = 1_500;
    let mut large_cond: Vec<_> = (1480..1488)
        .flat_map(|a| {
            (1480..1488)
                .filter(move |&b| a != b && (a + b) % 3 != 0)
                .map(move |b| (a, b))
        })
        .collect();
    large_cond.extend([(1487, 100), (1486, 200)]);
    large_cond.sort_unstable();
    large_cond.dedup();
    let mut large_causal: Vec<_> = (0..740).map(|i| (2 * i, 2 * i + 1)).collect();
    large_causal.extend([
        (1480, 1481),
        (1485, 1488),
        (1488, 1489),
        (1486, 1490),
        (1490, 1491),
    ]);
    let sub_cond: Vec<_> = large_cond
        .iter()
        .copied()
        .filter(|&(u, v)| u >= 1480 && v >= 1480)
        .map(|(u, v)| (u - 1480, v - 1480))
        .collect();
    let sub_causal: Vec<_> = large_causal
        .iter()
        .copied()
        .filter(|&(u, v)| u >= 1480 && v >= 1480)
        .map(|(u, v)| (u - 1480, v - 1480))
        .collect();
    let (sub_rounds, sub_expected) =
        independent_cycle_oracle(12, &sub_cond, &sub_causal, MAX_CONDITIONAL_CYCLE_ROUNDS);
    let expected_rounds: Vec<Vec<usize>> = sub_rounds
        .into_iter()
        .map(|r| r.into_iter().map(|n| n + 1480).collect())
        .collect();
    assert_eq!(
        expected_rounds,
        vec![
            vec![1487],
            vec![1486, 1490, 1491],
            vec![1485, 1488, 1489],
            vec![1484],
            vec![1483],
            vec![1482]
        ]
    );
    let expected_order: Vec<usize> = (0..1480)
        .chain(sub_expected.into_iter().map(|n| n + 1480))
        .chain(1492..LARGE)
        .collect();
    let (actual_rounds, actual_order) = run_breaker(
        LARGE,
        &large_cond,
        &large_causal,
        MAX_CONDITIONAL_CYCLE_ROUNDS,
    );
    assert_eq!(actual_rounds, expected_rounds);
    assert_eq!(actual_order, expected_order);
    assert_eq!(actual_order.len(), 1_490);
    assert!(actual_order.contains(&1480) && actual_order.contains(&1481));
}
