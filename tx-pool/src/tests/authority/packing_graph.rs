//! Independent graph, greedy-policy and lifetime checks for compiled packing.
use super::*;
use crate::authority::model::{Entry, Phase, Source, VerifiedScripts};
use crate::authority::tests::{common::snapshot_with, oracle};
use crate::error::Reject;
use ckb_proposal_table::ProposalView;
use ckb_types::{
    bytes::Bytes,
    core::{
        FeeRate, TransactionBuilder, cell::ResolvedTransaction, tx_pool::get_transaction_weight,
    },
    packed::{Byte32, CellDep, CellInput, CellOutput, OutPoint},
    prelude::*,
};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
};

pub(super) use oracle::{closure, dag};

impl Links {
    pub(in crate::authority::packing) fn from_lists(
        lists: impl IntoIterator<Item = Vec<usize>>,
    ) -> Result<Self, PackingError> {
        let lists: Vec<_> = lists.into_iter().collect();
        let edges: Vec<_> = lists
            .iter()
            .enumerate()
            .flat_map(|(from, next)| next.iter().map(move |to| (from, *to)))
            .collect();
        Self::from_edges(lists.len(), &edges)
    }
}

pub(super) fn fixture(
    parents: &[Vec<usize>],
    metrics: impl Fn(usize, usize) -> (u64, u64, u64),
) -> Vec<Arc<Entry>> {
    oracle::dag_entries(parents, true, metrics)
}

pub(super) fn change(owners: &mut [Arc<Entry>], index: usize, update: impl FnOnce(&mut Accepted)) {
    let mut v = owners[index].accepted().unwrap().clone();
    update(&mut v);
    owners[index] = owners[index].with_phase(crate::authority::model::Phase::Accepted(v));
}

fn semantic_parents(owners: &[Arc<Entry>]) -> Vec<Vec<usize>> {
    let indices: BTreeMap<_, _> = owners
        .iter()
        .enumerate()
        .map(|(i, o)| (o.hash(), i))
        .collect();
    owners
        .iter()
        .map(|o| {
            o.transaction
                .input_pts_iter()
                .map(|pt| crate::util::OutPointKey::from_out_point(&pt))
                .chain(o.accepted().unwrap().dep_keys())
                .filter_map(|k| indices.get(&Byte32::from(k.tx_hash())).copied())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect()
        })
        .collect()
}

fn totals(owners: &[Arc<Entry>], package: &BTreeSet<usize>) -> (usize, u64, u64) {
    package.iter().fold((0, 0, 0), |(b, c, f), i| {
        let v = owners[*i].accepted().unwrap();
        (b + v.size, c + v.scripts.cycles(), f + v.fee.as_u64())
    })
}

fn fits((b, c, _): (usize, u64, u64), limits: TemplatePackingLimits) -> bool {
    b <= limits.serialized_bytes && c <= limits.cycles
}

fn preference(
    owners: &[Arc<Entry>],
    left: (usize, &BTreeSet<usize>),
    right: (usize, &BTreeSet<usize>),
) -> Ordering {
    let score = |(i, pkg): (usize, &BTreeSet<usize>)| {
        let own = owners[i].accepted().unwrap();
        let (b, c, f) = totals(owners, pkg);
        let (pw, ow, of) = (
            get_transaction_weight(b, c),
            get_transaction_weight(own.size, own.scripts.cycles()),
            own.fee.as_u64(),
        );
        let (fee, weight) = if u128::from(of) * u128::from(pw) < u128::from(f) * u128::from(ow) {
            (of, ow)
        } else {
            (f, pw)
        };
        (u128::from(fee), u128::from(weight), pw)
    };
    let ((lf, lw, lpw), (rf, rw, rpw)) = (score(left), score(right));
    (lf * rw)
        .cmp(&(rf * lw))
        .then_with(|| lpw.cmp(&rpw))
        .then_with(|| owners[right.0].arrival.cmp(&owners[left.0].arrival))
        .then_with(|| owners[right.0].hash().cmp(&owners[left.0].hash()))
}

pub(super) fn reference_order(owners: &[Arc<Entry>], parents: &[Vec<usize>]) -> Vec<usize> {
    let (mut ordered, mut visited) = (Vec::new(), BTreeSet::new());
    while visited.len() < owners.len() {
        let next = (0..owners.len())
            .filter(|i| !visited.contains(i) && parents[*i].iter().all(|p| visited.contains(p)))
            .max_by(|l, r| {
                preference(
                    owners,
                    (*l, &closure(*l, parents)),
                    (*r, &closure(*r, parents)),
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
    bound: usize,
) -> Vec<Byte32> {
    let parents = semantic_parents(owners);
    let ordered = reference_order(owners, &parents);
    let mut queued: BTreeSet<_> = (0..owners.len())
        .filter(|i| {
            let pkg = closure(*i, &parents);
            pkg.iter()
                .all(|m| owners[*m].accepted().unwrap().forced_status == Some(Status::Proposed))
                && fits(totals(owners, &pkg), limits)
        })
        .collect();
    let (mut selected, mut output, mut failures) = (BTreeSet::new(), Vec::new(), 0);
    while !queued.is_empty() {
        let remaining = |i| {
            closure(i, &parents)
                .difference(&selected)
                .copied()
                .collect()
        };
        let idx = *queued
            .iter()
            .max_by(|l, r| preference(owners, (**l, &remaining(**l)), (**r, &remaining(**r))))
            .unwrap();
        queued.remove(&idx);
        let pkg: BTreeSet<_> = remaining(idx);
        if !fits(
            totals(owners, &selected.union(&pkg).copied().collect()),
            limits,
        ) {
            failures += 1;
            if failures > bound {
                break;
            }
            continue;
        }
        for &m in &ordered {
            if pkg.contains(&m) {
                output.push(owners[m].hash());
                selected.insert(m);
                queued.remove(&m);
            }
        }
        failures = 0;
    }
    output
}

fn packed(sel: &Selection<'_>, limits: TemplatePackingLimits, bound: usize) -> Vec<Byte32> {
    sel.pack_transactions_with_failure_bound(limits, bound)
        .unwrap()
        .iter()
        .map(|e| e.transaction().hash())
        .collect()
}

fn assert_graph(owners: &[Arc<Entry>], sel: &Selection<'_>) {
    let graph = sel.dag().expect("Dag graph");
    let parents = semantic_parents(owners);
    for (i, inc) in parents.iter().enumerate() {
        let mut ord = inc.clone();
        ord.sort_unstable_by_key(|p| owners[*p].hash());
        assert_eq!(&graph.parents[i], ord.as_slice());
        let kids: Vec<_> = parents
            .iter()
            .enumerate()
            .filter_map(|(c, inc)| inc.contains(&i).then_some(c))
            .collect();
        assert_eq!(&graph.children[i], kids.as_slice());
        let exp = closure(i, &parents);
        let (b, c, f) = totals(owners, &exp);
        let act = graph.ancestors[i];
        assert_eq!(
            (
                act.entries,
                act.serialized_bytes,
                act.cycles,
                act.fee.as_u64()
            ),
            (exp.len(), b, c, f)
        );
    }
}

#[test]
fn compiled_packing_matches_stateless_policy_on_every_five_node_dag() {
    let snap = crate::test_support::genesis_snapshot();
    for mask in 0..(1 << 10) {
        for pattern in 0..3 {
            let owners = fixture(&dag(5, mask), |i, size| match pattern {
                0 => (size as u64 * 17, size as u64 * 100, 0),
                1 => (
                    [1, 10_000, 1, 100_000_000, 20_000][i],
                    (i as u64 % 3) + 1,
                    i as u64,
                ),
                _ => (
                    (i as u64 * 17 % 7 + 1) * 1000,
                    (i as u64 + 1) * 10_000_000,
                    i as u64 % 2,
                ),
            });
            let sel = Selection::new(&owners, &snap, 5).unwrap();
            assert_graph(&owners, &sel);
            let mut rev = owners.clone();
            rev.reverse();
            let rev_sel = Selection::new(&rev, &snap, 5).unwrap();
            assert_graph(&rev, &rev_sel);
            let (tb, tc, _) = totals(&owners, &(0..5).collect());
            for (b, c) in [
                (0, 0),
                (tb, tc),
                (tb - 1, tc),
                (usize::MAX, tc / 2),
                (tb / 2, u64::MAX),
                (tb * 3 / 5, tc * 3 / 5),
            ] {
                let limits = TemplatePackingLimits::new(b, c);
                for bound in [0, 1, MAX_CONSECUTIVE_PACKING_FAILURES] {
                    let exp = reference_pack(&owners, limits, bound);
                    assert_eq!(
                        packed(&sel, limits, bound),
                        exp,
                        "mask={mask} pat={pattern} lim={limits:?} b={bound}"
                    );
                    assert_eq!(packed(&rev_sel, limits, bound), exp);
                    if pattern == 1 && bound == MAX_CONSECUTIVE_PACKING_FAILURES {
                        let order = sel.causal_order(sel.dag().unwrap()).unwrap();
                        if let Some(run) = PackingRun::new(&sel, &order, limits).unwrap() {
                            let res = run.pack(bound).unwrap();
                            assert_eq!(
                                matches!(
                                    res.completeness,
                                    PackingCompleteness::AllEligiblePacked { .. }
                                ),
                                res.selected.len() == order.eligible.len()
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn mixed_proposal_phases_preserve_global_package_priority_in_every_four_vertex_dag() {
    let snap = crate::test_support::genesis_snapshot();
    for mask in 0..(1 << 6) {
        for equal_fees in [false, true] {
            let owners = fixture(&dag(4, mask), |i, size| {
                (
                    if equal_fees {
                        size as u64 * 17
                    } else {
                        [1, 100_000, 60_000, 1_000_000][i]
                    },
                    1,
                    i as u64,
                )
            });
            for encoding in 0..81 {
                let mut digits = encoding;
                let mut phased: Vec<_> = owners
                    .iter()
                    .map(|o| {
                        let mut a = o.accepted().unwrap().clone();
                        a.forced_status =
                            Some([Status::Pending, Status::Gap, Status::Proposed][digits % 3]);
                        digits /= 3;
                        o.with_phase(Phase::Accepted(a))
                    })
                    .collect();
                for reverse in [false, true] {
                    if reverse {
                        phased.reverse();
                    }
                    let sel = Selection::new(&phased, &snap, 4).unwrap();
                    for cycles in [1, 3, u64::MAX] {
                        let limits = TemplatePackingLimits::new(usize::MAX, cycles);
                        assert_eq!(
                            packed(&sel, limits, MAX_CONSECUTIVE_PACKING_FAILURES),
                            reference_pack(&phased, limits, MAX_CONSECUTIVE_PACKING_FAILURES)
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn targeted_package_order_and_budget_exhaustion_edge_cases() {
    let snap = crate::test_support::genesis_snapshot();

    // 1. Already-selected ancestors still determine local package order.
    let owners = fixture(&[vec![], vec![], vec![1], vec![0, 2], vec![1]], |i, _| {
        (
            [60_000, 1, 100_000_000, 800_000_000, 1_000_000_000][i],
            1,
            i as u64,
        )
    });
    let lim = TemplatePackingLimits::new(usize::MAX, u64::MAX);
    let exp: Vec<_> = [1, 4, 0, 2, 3].map(|i| owners[i].hash()).into();
    assert_eq!(reference_pack(&owners, lim, 4000), exp);
    assert_eq!(
        packed(&Selection::new(&owners, &snap, 5).unwrap(), lim, 4000),
        exp
    );

    // 2. Descendant updates cross selected intermediates with live consumers.
    let owners = fixture(&[vec![], vec![0], vec![1], vec![1], vec![]], |i, _| {
        ([1, 1, 1_000_000, 100_000, 60_000][i], 1, i as u64)
    });
    let lim = TemplatePackingLimits::new(usize::MAX, 4);
    let exp: Vec<_> = [0, 1, 2, 3].map(|i| owners[i].hash()).into();
    assert_eq!(reference_pack(&owners, lim, 4000), exp);
    assert_eq!(
        packed(&Selection::new(&owners, &snap, 5).unwrap(), lim, 4000),
        exp
    );

    // 3. Budget exhaustion keeps small child after large parent is selected.
    let mut owners = fixture(&[vec![], vec![0], vec![]], |i, _| {
        ([1_000_000, 100, 1][i], 1, i as u64)
    });
    for (idx, w_sz) in [(0, 4096), (2, 1024)] {
        let o = &owners[idx];
        let t = Arc::new(
            o.transaction
                .as_ref()
                .clone()
                .as_advanced_builder()
                .witness(Bytes::from(vec![0xaa; w_sz]).pack())
                .build(),
        );
        assert_eq!(t.hash(), o.hash());
        let mut v = o.accepted().unwrap().clone();
        v.size = t.data().serialized_size_in_block();
        v.resolution = crate::authority::residency::AcceptedResolution::from_resolved(
            &ResolvedTransaction::dummy_resolve(t.as_ref().clone()),
        );
        owners[idx] = Entry::try_new(t, o.arrival, o.source, Phase::Accepted(v)).unwrap();
    }
    let lim = TemplatePackingLimits::new(
        owners[0].accepted().unwrap().size + owners[1].accepted().unwrap().size,
        10,
    );
    let exp = vec![owners[0].hash(), owners[1].hash()];
    assert_eq!(reference_pack(&owners, lim, 4000), exp);
    for _ in 0..2 {
        assert_eq!(
            packed(&Selection::new(&owners, &snap, 3).unwrap(), lim, 4000),
            exp
        );
        owners.reverse();
    }

    // 4. Late parent package uses complete ancestry under block limits.
    let owners = fixture(&[vec![], vec![0], vec![1]], |i, _| {
        ([1, 1, 1_000_000][i], 100, i as u64)
    });
    let bytes: usize = owners[1..].iter().map(|o| o.accepted().unwrap().size).sum();
    let exp: Vec<_> = owners[..2].iter().map(|o| o.hash()).collect();
    for order in [owners.clone(), owners.into_iter().rev().collect()] {
        let sel = Selection::new(&order, &snap, 3).unwrap();
        for (b, c) in [(bytes, u64::MAX), (usize::MAX, 200), (bytes, 200)] {
            let p = sel
                .pack_transactions(TemplatePackingLimits::new(b, c))
                .unwrap();
            assert!(
                p.iter().map(|e| e.size).sum::<usize>() <= b
                    && p.iter().map(|e| e.cycles).sum::<u64>() <= c
            );
            assert_eq!(
                p.iter().map(|e| e.transaction().hash()).collect::<Vec<_>>(),
                exp
            );
        }
    }

    // 5. Projected arithmetic overflow rejects cleanly.
    for by_bytes in [true, false] {
        let mut owners = fixture(&[vec![], vec![]], |_, _| (1, 1, 0));
        for i in 0..2 {
            change(&mut owners, i, |v| {
                v.size = if by_bytes { usize::MAX / 2 + 1 } else { 1 };
                v.scripts = VerifiedScripts::Fixture(if by_bytes { 1 } else { u64::MAX / 2 + 1 });
            });
        }
        let lim = TemplatePackingLimits::new(if by_bytes { usize::MAX } else { 1 }, u64::MAX);
        assert_eq!(
            Selection::new(&owners, &snap, 2)
                .unwrap()
                .pack_transactions(lim),
            Err(PackingError::Arithmetic)
        );
    }
}

#[test]
fn overlapping_ancestor_closures_preserve_the_thousand_entry_boundary() {
    let mut owners: Vec<Arc<Entry>> = Vec::with_capacity(1001);
    for i in 0..1001usize {
        let mut t = TransactionBuilder::default()
            .version(i as u32)
            .input(CellInput::new(
                OutPoint::new(Byte32::new([0xee; 32]), i as u32),
                0,
            ))
            .output(CellOutput::default())
            .output_data(Bytes::new().pack());
        for p in owners.iter().rev().take(2) {
            t = t.cell_dep(
                CellDep::new_builder()
                    .out_point(OutPoint::new(p.hash(), 0))
                    .build(),
            );
        }
        let t = Arc::new(t.build());
        let acc = Accepted {
            resolution: crate::authority::residency::AcceptedResolution::from_resolved(
                &ResolvedTransaction::dummy_resolve(t.as_ref().clone()),
            ),
            scripts: VerifiedScripts::Fixture(i as u64 + 1),
            fee: Capacity::shannons(i as u64 + 1),
            size: t.data().serialized_size_in_block(),
            timestamp: i as u64,
            parents: owners
                .iter()
                .rev()
                .take(2)
                .map(|p| p.hash_bytes())
                .collect(),
            context_sensitive: false,
            forced_status: Some(Status::Proposed),
        };
        owners.push(Entry::try_new(t, i as u64, Source::Local, Phase::Accepted(acc)).unwrap());
    }
    let snap = crate::test_support::genesis_snapshot();
    let exact = &owners[..1000];
    let exp: Vec<_> = exact.iter().map(|o| o.hash()).collect();
    for order in [exact.to_vec(), exact.iter().rev().cloned().collect()] {
        let sel = Selection::new(&order, &snap, 1000).unwrap();
        assert_graph(&order, &sel);
        assert_eq!(
            packed(&sel, TemplatePackingLimits::new(usize::MAX, u64::MAX), 4000),
            exp
        );
    }
    for (slice, limit) in [(exact, 999), (owners.as_slice(), 1000)] {
        assert!(matches!(
            Selection::new(slice, &snap, limit),
            Err(Error::Rejected(Reject::ExceededMaximumAncestorsCount))
        ));
    }
    let gap: Vec<_> = owners
        .iter()
        .map(|o| {
            let mut a = o.accepted().unwrap().clone();
            a.forced_status = Some(Status::Gap);
            o.with_phase(Phase::Accepted(a))
        })
        .collect();
    assert!(matches!(
        Selection::new(&gap, &snap, 1000),
        Err(Error::Rejected(Reject::ExceededMaximumAncestorsCount))
    ));
}

fn live_eviction_ranks(
    owners: &[Arc<Entry>],
    snap: &Arc<Snapshot>,
) -> Result<Vec<crate::authority::eviction::EvictionRank>, Error> {
    use crate::authority::{
        eviction::EvictionRank,
        queue::Queues,
        state::{AuthorityState, CommitOutcome, EditBatch, OwnerEdit},
    };
    let mut state = AuthorityState::new(Arc::clone(snap));
    let edits: Vec<_> = owners
        .iter()
        .map(|o| OwnerEdit::insert(Arc::clone(o)))
        .collect();
    let cfg = crate::authority::tests::common::config();
    let limits = crate::authority::budget::Limits::new(&cfg, snap.consensus())?;
    let usage = state.usage.plan_edits(&edits, &limits)?;
    state.apply_edits(
        EditBatch::many(edits),
        Vec::new(),
        usage,
        &Queues::new(cfg.verify_ordering, cfg.max_tx_verify_cycles),
        &mut CommitOutcome::default(),
    )?;
    owners
        .iter()
        .map(|o| {
            let v = o.accepted().unwrap();
            Ok(EvictionRank::for_accepted(
                v,
                v.status(&o.transaction, snap),
                state.descendant_aggregate(&o.hash_bytes())?,
                o.arrival,
                &o.hash(),
            ))
        })
        .collect()
}

#[test]
fn live_eviction_ranks_match_independent_descendant_sets_and_clamp_overflow() {
    let snap = crate::test_support::genesis_snapshot();
    for mask in 0..(1 << 10) {
        let mut owners = fixture(&dag(5, mask), |i, size| {
            (size as u64 * (i as u64 + 1) * 1000, 100, 4 - i as u64)
        });
        for i in 0..owners.len() {
            change(&mut owners, i, |v| {
                v.forced_status = Some([Status::Pending, Status::Gap, Status::Proposed][i % 3])
            });
        }
        for _ in 0..2 {
            let parents = semantic_parents(&owners);
            let children: Vec<Vec<usize>> = (0..owners.len())
                .map(|p| {
                    (0..owners.len())
                        .filter(|c| parents[*c].contains(&p))
                        .collect()
                })
                .collect();
            let exp: Vec<_> = owners
                .iter()
                .enumerate()
                .map(|(i, o)| {
                    let v = o.accepted().unwrap();
                    let desc = closure(i, &children);
                    let (b, c, f) = totals(&owners, &desc);
                    (
                        v.status(&o.transaction, &snap),
                        FeeRate::calculate(
                            v.fee,
                            get_transaction_weight(v.size, v.scripts.cycles()),
                        )
                        .max(FeeRate::calculate(
                            Capacity::shannons(f),
                            get_transaction_weight(b, c),
                        )),
                        desc.len(),
                        o.arrival,
                        o.hash(),
                    )
                })
                .collect();
            let act: Vec<_> = live_eviction_ranks(&owners, &snap)
                .unwrap()
                .into_iter()
                .map(|r| {
                    (
                        r.status,
                        r.fee,
                        r.descendants,
                        r.arrival,
                        Byte32::from(&r.hash),
                    )
                })
                .collect();
            assert_eq!(act, exp, "mask={mask}");
            owners.reverse();
        }
    }

    // Wide fee clamping & descendant resource overflow.
    let parents = [vec![], vec![0], vec![0]];
    let owners = fixture(&parents, |i, _| {
        (if i == 0 { 1 } else { u64::MAX - 1 }, 1, 0)
    });
    let ranks = live_eviction_ranks(&owners, &snap).unwrap();
    let bytes: usize = owners.iter().map(|o| o.accepted().unwrap().size).sum();
    assert_eq!(
        (ranks[0].fee, ranks[0].descendants),
        (
            FeeRate::calculate(
                Capacity::shannons(u64::MAX),
                get_transaction_weight(bytes, 3)
            ),
            3
        )
    );
    for by_bytes in [true, false] {
        let mut owners = fixture(&parents, |_, _| (1, 1, 0));
        for c in 1..3 {
            change(&mut owners, c, |v| {
                if by_bytes {
                    v.size = usize::MAX / 2
                } else {
                    v.scripts = VerifiedScripts::Fixture(u64::MAX / 2 + 1)
                }
            });
        }
        Selection::new(&owners, &snap, 3).unwrap();
        use crate::authority::model::Aggregate;
        assert!(
            owners
                .iter()
                .try_fold(Aggregate::default(), |t, o| t
                    .checked_add(Aggregate::one(o.accepted().unwrap())))
                .is_none()
        );
    }
}

#[test]
fn compiled_graph_checks_limits_sources_cycles_precedence_and_evaluation_order() {
    let snap = crate::test_support::genesis_snapshot();
    let chain: Vec<_> = (0..64)
        .map(|i| if i == 0 { vec![] } else { vec![i - 1] })
        .collect();
    let owners = fixture(&chain, |_, _| (1, 1, 0));
    assert_graph(&owners, &Selection::new(&owners, &snap, 64).unwrap());
    assert!(matches!(
        Selection::new(&owners, &snap, 63),
        Err(Error::Rejected(Reject::ExceededMaximumAncestorsCount))
    ));
    assert!(Selection::new(&[], &snap, 0).unwrap().candidates.is_empty());
    assert!(matches!(
        Selection::new(&owners[..1], &snap, 0),
        Err(Error::Rejected(Reject::ExceededMaximumAncestorsCount))
    ));
    assert!(matches!(
        Selection::new(&owners[1..], &snap, 64),
        Err(Error::Fault("template graph"))
    ));
    assert!(matches!(
        Selection::new(&[Arc::clone(&owners[0]), Arc::clone(&owners[0])], &snap, 64),
        Err(Error::Fault("template graph"))
    ));
    let mut cycle = owners[..2].to_vec();
    let child = cycle[1].hash_bytes();
    change(&mut cycle, 0, |v| {
        v.parents.insert(child);
    });
    assert!(matches!(
        Selection::new(&cycle, &snap, 64),
        Err(Error::Fault("template graph"))
    ));
    for field in 0..3 {
        let mut ov = owners[..2].to_vec();
        change(&mut ov, 0, |v| match field {
            0 => v.size = usize::MAX,
            1 => v.scripts = VerifiedScripts::Fixture(u64::MAX),
            _ => v.fee = Capacity::shannons(u64::MAX),
        });
        assert!(matches!(
            Selection::new(&ov, &snap, 64),
            Err(Error::Full(_))
        ));
    }

    // Causal evaluation finishes last ready branch first.
    let topo_owners = fixture(
        &[vec![], vec![0], vec![0], vec![], vec![1, 2, 3]],
        |_, _| (1, 1, 0),
    );
    assert_eq!(
        Graph::build_topology(&Candidate::capture(&topo_owners, &snap))
            .unwrap()
            .2,
        vec![3, 0, 2, 1, 4]
    );

    // Graph structure errors precede ancestor limits & amount overflows in other branches.
    let mut struct_err = fixture(&[vec![], vec![0], vec![], vec![2]], |i, _| {
        (if i == 0 { u64::MAX } else { 1 }, 1, 0)
    });
    let c3 = struct_err[3].hash_bytes();
    change(&mut struct_err, 2, |v| {
        v.parents.insert(c3);
    });
    for _ in 0..2 {
        for lim in [0, 1, 4] {
            assert!(matches!(
                Selection::new(&struct_err, &snap, lim),
                Err(Error::Fault("template graph"))
            ));
        }
        struct_err.reverse();
    }

    // Ancestor count precedes arithmetic only when the next member exceeds it.
    for parents in [vec![vec![], vec![0]], vec![vec![], vec![], vec![0, 1]]] {
        let ov = fixture(&parents, |i, _| (if i == 0 { u64::MAX } else { 1 }, 1, 0));
        assert!(matches!(
            Selection::new(&ov, &snap, 1),
            Err(Error::Rejected(Reject::ExceededMaximumAncestorsCount))
        ));
        assert!(matches!(Selection::new(&ov, &snap, 2), Err(Error::Full(_))));
    }
}

#[test]
fn graph_cache_lifecycle_invalidation_proposal_views_and_duplicate_inputs() {
    fn dag_arc<'a>(sel: &'a Selection<'_>) -> &'a Arc<Graph> {
        match &sel.graph {
            SelectionGraph::Dag(g) => g,
            SelectionGraph::Independent => panic!("expected Dag graph"),
        }
    }
    let snap = crate::test_support::genesis_snapshot();

    // 1. Cache reuse, replacement invalidation, reorder, error eviction, empty clear.
    let mut owners = fixture(&[vec![], vec![0], vec![]], |i, _| ([1, 1, 1000][i], 1, 0));
    let mut cache = Cache::default();
    let lim = TemplatePackingLimits::new(usize::MAX, 2);
    let first = cache.selection(&owners, &snap, 3).unwrap();
    let first_g = Arc::clone(dag_arc(&first));
    let old_g = Arc::downgrade(&first_g);
    let second = cache.selection(&owners, &snap, 3).unwrap();
    assert!(Arc::ptr_eq(&first_g, dag_arc(&second)));
    drop((second, first_g));
    let old_res = packed(&first, lim, 4000);
    assert_eq!(old_res, reference_pack(&owners, lim, 4000));
    drop(first);
    change(&mut owners, 1, |v| v.fee = Capacity::shannons(100_000_000));
    let repl = cache.selection(&owners, &snap, 3).unwrap();
    assert!(
        old_g.upgrade().is_none()
            && packed(&repl, lim, 4000) == reference_pack(&owners, lim, 4000)
            && packed(&repl, lim, 4000) != old_res
    );
    drop(repl);
    owners.reverse();
    let reord = cache.selection(&owners, &snap, 3).unwrap();
    assert_eq!(
        packed(&reord, lim, 4000),
        reference_pack(&owners, lim, 4000)
    );
    let g_weak = Arc::downgrade(dag_arc(&reord));
    drop(reord);
    assert!(matches!(
        cache.selection(&owners, &snap, 1),
        Err(Error::Rejected(Reject::ExceededMaximumAncestorsCount))
    ));
    assert!(g_weak.upgrade().is_none() && cache.graph.is_none());
    cache.selection(&owners, &snap, 3).unwrap();
    let g_weak = Arc::downgrade(&cache.graph.as_ref().unwrap().graph);
    cache.selection(&[], &snap, 3).unwrap();
    assert!(g_weak.upgrade().is_none());

    // 2. One-time selection & graph cache retain no retired owner/payload/transaction.
    let owners = fixture(&[vec![], vec![0]], |_, _| (1, 1, 0));
    let sel = Selection::new(&owners, &snap, 2).unwrap();
    assert!(
        owners
            .iter()
            .all(|o| Arc::strong_count(o) == 1 && Arc::weak_count(o) == 0)
    );
    let graph = Arc::clone(dag_arc(&sel));
    let (old_o, old_p, old_t) = (
        Arc::downgrade(&owners[0]),
        Arc::downgrade(&owners[0].accepted().unwrap().resolution),
        Arc::downgrade(&owners[0].transaction),
    );
    drop(sel);
    let mut cache = Cache::default();
    cache.selection(&owners, &snap, 2).unwrap();
    let cached_g = Arc::downgrade(&cache.graph.as_ref().unwrap().graph);
    drop(owners);
    assert!(
        old_o.upgrade().is_none()
            && old_p.upgrade().is_none()
            && old_t.upgrade().is_none()
            && cached_g.upgrade().is_some()
            && graph.parents.len() == 2
    );
    drop((cache, graph));
    assert!(cached_g.upgrade().is_none());

    // 3. Cached graph reuses graph across proposal views with unchanged owners.
    let mut owners = fixture(&[vec![], vec![0]], |_, _| (1, 1, 0));
    for i in 0..owners.len() {
        change(&mut owners, i, |v| v.forced_status = None);
    }
    let (mut cache, mut prev_g) = (Cache::default(), None);
    for status in [
        Status::Pending,
        Status::Gap,
        Status::Proposed,
        Status::Pending,
    ] {
        let ids = || owners.iter().map(|o| o.proposal());
        let pv = match status {
            Status::Pending => ProposalView::default(),
            Status::Gap => ProposalView::new(ids(), []),
            Status::Proposed => ProposalView::new([], ids()),
        };
        let s = snapshot_with(&snap, snap.tip_header().clone(), pv);
        let sel = cache.selection(&owners, &s, 2).unwrap();
        let cur = dag_arc(&sel);
        match &prev_g {
            None => prev_g = Some(Arc::clone(cur)),
            Some(g) => assert!(Arc::ptr_eq(g, cur)),
        }
        assert!(sel.candidates.iter().all(|c| c.status == status));
        assert_eq!(
            sel.proposal_short_ids(2).len(),
            if status == Status::Pending { 2 } else { 0 }
        );
        assert_eq!(
            packed(&sel, TemplatePackingLimits::new(usize::MAX, 2), 4000).len(),
            if status == Status::Proposed { 2 } else { 0 }
        );
    }

    // 4. Duplicate selected inputs rejected even without reordering.
    let mut owners = fixture(&[vec![], vec![]], |_, _| (1, 1, 0));
    let dup = CellInput::new(OutPoint::new(Byte32::new([0xff; 32]), 0), 0);
    for o in &mut owners {
        let t = Arc::new(
            o.transaction
                .as_ref()
                .clone()
                .as_advanced_builder()
                .input(dup.clone())
                .build(),
        );
        let mut v = o.accepted().unwrap().clone();
        v.size = t.data().serialized_size_in_block();
        v.resolution = crate::authority::residency::AcceptedResolution::from_resolved(
            &ResolvedTransaction::dummy_resolve(t.as_ref().clone()),
        );
        *o = Entry::try_new(t, o.arrival, o.source, Phase::Accepted(v)).unwrap();
    }
    for status in [Status::Pending, Status::Gap, Status::Proposed] {
        for i in 0..owners.len() {
            change(&mut owners, i, |v| v.forced_status = Some(status));
        }
        let sel = Selection::new(&owners, &snap, 2).unwrap();
        assert!(matches!(
            super::replay_transactions(
                &owners,
                crate::authority::store::DependencyFacts::default()
            ),
            Err(Error::Fault("template graph"))
        ));
        if status == Status::Proposed {
            assert_eq!(
                sel.pack_transactions(TemplatePackingLimits::new(usize::MAX, 2)),
                Err(PackingError::Projection)
            );
        }
    }
}

#[test]
fn cursor_ancestor_totals_preserve_original_dfs_error_priority() {
    // Deterministic 5-node topology fixing parent adjacency order & topological
    // order `[2, 1, 3, 0, 4]` where reverse-DFS overflows cycles at entries=3
    // before hitting limit=4, distinguishing it from push-time batch marking.
    let parents = vec![vec![], vec![], vec![], vec![1], vec![0, 1, 2, 3]];
    let parent_links = Links::from_lists(parents.clone()).unwrap();
    let topological = [2, 1, 3, 0, 4];
    let ov_cycles = [1, u64::MAX - 1, 1, 1, 1];
    let ov_owners = fixture(&parents, |i, _| (100, ov_cycles[i], i as u64));
    let ov_cands = Candidate::capture_with(&ov_owners, |_| Status::Proposed);
    assert!(matches!(
        graph::ancestor_totals(&ov_cands, &parent_links, &topological, 4),
        Err(Error::Full(_))
    ));
    assert!(matches!(
        graph::ancestor_totals(&ov_cands, &parent_links, &topological, 3),
        Err(Error::Rejected(Reject::ExceededMaximumAncestorsCount))
    ));

    let ok_owners = fixture(&parents, |i, _| (100, 10, i as u64));
    let ok_cands = Candidate::capture_with(&ok_owners, |_| Status::Proposed);
    assert!(matches!(
        graph::ancestor_totals(&ok_cands, &parent_links, &topological, 4),
        Err(Error::Rejected(Reject::ExceededMaximumAncestorsCount))
    ));
    let counts: Vec<_> = graph::ancestor_totals(&ok_cands, &parent_links, &topological, 5)
        .unwrap()
        .iter()
        .map(|t| t.entries)
        .collect();
    assert_eq!(counts, vec![1, 1, 1, 2, 5]);
}

#[test]
fn graph_construction_rejects_invalid_endpoints_and_mismatched_projections() {
    // Empty and isolated graphs construct cleanly and preserve exact row counts.
    let empty = Links::from_edges(0, &[]).unwrap();
    assert_eq!(empty.len(), 0);
    assert!(empty.is_empty());
    assert_eq!(empty.iter().count(), 0);

    let isolated = Links::from_edges(3, &[]).unwrap();
    assert_eq!(isolated.len(), 3);
    assert!(isolated.is_empty());
    assert_eq!(
        isolated.iter().collect::<Vec<_>>(),
        vec![&[] as &[usize]; 3]
    );
    assert!(isolated.kahn_visit(vec![0, 0, 0], |_| {}).unwrap());

    // Out-of-range endpoints must fail at construction instead of silently
    // degrading to empty adjacency.
    assert!(matches!(
        Links::from_edges(3, &[(3, 0)]),
        Err(PackingError::Projection)
    ));
    assert!(matches!(
        Links::from_edges(3, &[(0, 3)]),
        Err(PackingError::Projection)
    ));
    assert!(matches!(
        super::SplitLinks::from_parts(2, &[(0, 2)], &[]),
        Err(PackingError::Projection)
    ));
    assert!(matches!(
        super::SplitLinks::from_parts(2, &[], &[(2, 1)]),
        Err(PackingError::Projection)
    ));

    // Boundary checks on `reversed_subset` and `kahn_visit` reject mismatched
    // slice lengths or out-of-range node indices.
    let dag = Links::from_edges(3, &[(0, 1), (1, 2)]).unwrap();
    assert!(matches!(
        dag.reversed_subset(&[true, true], &[0, 1]),
        Err(PackingError::Projection)
    ));
    assert!(matches!(
        dag.reversed_subset(&[true, true, true], &[0, 3]),
        Err(PackingError::Projection)
    ));
    assert!(matches!(
        dag.kahn_visit(vec![0, 1], |_| {}),
        Err(PackingError::Projection)
    ));

    // Valid SplitLinks preserves distinct conditional and causal slices.
    let split = super::SplitLinks::from_parts(3, &[(0, 1), (0, 2)], &[(0, 2), (1, 2)]).unwrap();
    assert_eq!(&split.links()[0], &[1, 2, 2]);
    assert_eq!(split.causal_children(0), &[2]);
    assert_eq!(split.causal_children(1), &[2]);
    assert!(split.causal_children(2).is_empty());
}
