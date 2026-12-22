//! Full-graph totals agree with independent per-owner closure calculations.
use super::super::{
    membership::{self, NeighborhoodTotals},
    model::{Accepted, Entry, Error, Phase, Source, Status, VerifiedScripts, hash_key},
};
use super::common::spend;
use crate::{error::Reject, util::FastHashMap};
use ckb_types::{
    core::{Capacity, cell::ResolvedTransaction},
    packed::{Byte32, OutPoint},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

type Members = BTreeMap<Byte32, Arc<Entry>>;

fn fixture(parents: &[Vec<usize>]) -> Members {
    let mut owners: Vec<Arc<Entry>> = Vec::with_capacity(parents.len());
    for (index, parents) in parents.iter().enumerate() {
        let points: Vec<_> = parents
            .iter()
            .map(|parent| OutPoint::new(owners[*parent].hash(), 0))
            .collect();
        let transaction = Arc::new(spend(index as u32, &[], &points));
        let value = Accepted {
            resolution: crate::authority::residency::AcceptedResolution::from_resolved(
                &ResolvedTransaction::dummy_resolve(transaction.as_ref().clone()),
            ),
            size: transaction.data().serialized_size_in_block(),
            scripts: VerifiedScripts::Fixture(index as u64 * 17 + 1),
            fee: Capacity::shannons(index as u64 * 23 + 1),
            timestamp: index as u64,
            parents: parents
                .iter()
                .map(|parent| owners[*parent].hash_bytes())
                .collect(),
            context_sensitive: false,
            forced_status: Some(Status::Proposed),
        };
        owners.push(
            Entry::try_new(
                transaction,
                index as u64,
                Source::Local,
                Phase::Accepted(value),
            )
            .unwrap(),
        );
    }
    owners
        .into_iter()
        .map(|owner| (owner.hash(), owner))
        .collect()
}

fn reference(members: &Members, max_ancestors: usize) -> FastHashMap<[u8; 32], NeighborhoodTotals> {
    use super::super::membership::Aggregate;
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
            let mut ancestors = BTreeSet::new();
            let mut stack = vec![hash.clone()];
            while let Some(cur) = stack.pop() {
                if ancestors.insert(cur.clone()) {
                    assert!(ancestors.len() <= max_ancestors);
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
            let mut descendants = BTreeSet::new();
            let mut stack = vec![hash.clone()];
            while let Some(cur) = stack.pop() {
                if descendants.insert(cur.clone())
                    && let Some(kids) = children.get(&cur)
                {
                    stack.extend(kids.iter().cloned());
                }
            }
            (
                hash_key(hash),
                NeighborhoodTotals {
                    ancestors: sum(&ancestors),
                    descendants: sum(&descendants),
                },
            )
        })
        .collect()
}

fn change(members: &mut Members, hash: &Byte32, update: impl FnOnce(&mut Accepted)) {
    let owner = members.get(hash).unwrap();
    let mut accepted = owner.accepted().unwrap().clone();
    update(&mut accepted);
    members.insert(hash.clone(), owner.with_phase(Phase::Accepted(accepted)));
}

#[test]
fn complete_totals_match_every_five_node_dag_and_a_full_ancestor_chain() {
    // Every subset of the ten forward edges includes shared ancestors,
    // diamonds, independent components and multiple paths to the same owner.
    for mask in 0u16..(1 << 10) {
        let mut edge = 0;
        let parents: Vec<Vec<usize>> = (0..5)
            .map(|child| {
                (0..child)
                    .filter(|_| {
                        let present = mask & (1 << edge) != 0;
                        edge += 1;
                        present
                    })
                    .collect()
            })
            .collect();
        let members = fixture(&parents);
        assert_eq!(
            membership::aggregates(members.values(), 5).unwrap(),
            reference(&members, 5)
        );
    }
    let members = fixture(
        &(0..64)
            .map(|index| if index == 0 { vec![] } else { vec![index - 1] })
            .collect::<Vec<_>>(),
    );
    assert_eq!(
        membership::aggregates(members.values(), 64).unwrap(),
        reference(&members, 64)
    );
    assert!(matches!(
        membership::aggregates(members.values(), 63),
        Err(Error::Rejected(Reject::ExceededMaximumAncestorsCount))
    ));
    assert!(
        membership::aggregates(Members::new().values(), 0)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn complete_totals_preserve_zero_limit_missing_parent_phase_and_cycle_rejections() {
    let mut members = fixture(&[vec![]]);
    let hash = members.keys().next().unwrap().clone();
    assert!(matches!(
        membership::aggregates(members.values(), 0),
        Err(Error::Rejected(Reject::ExceededMaximumAncestorsCount))
    ));
    change(&mut members, &hash, |value| {
        value.parents.insert([0xff; 32]);
    });
    assert!(matches!(
        membership::aggregates(members.values(), 1),
        Err(Error::Rejected(Reject::ExceededMaximumAncestorsCount))
    ));
    assert!(matches!(
        membership::aggregates(members.values(), 2),
        Err(Error::Stale)
    ));
    change(&mut members, &hash, |value| {
        value.parents = BTreeSet::from([hash_key(&hash)])
    });
    assert!(matches!(
        membership::aggregates(members.values(), 0),
        Err(Error::Rejected(Reject::Invalidated(_)))
    ));
    assert!(matches!(
        membership::aggregates(members.values(), 2),
        Err(Error::Rejected(Reject::Invalidated(_)))
    ));
    let owner = members.get(&hash).unwrap().with_phase(Phase::Resolve);
    members.insert(hash, owner);
    assert!(matches!(
        membership::aggregates(members.values(), 2),
        Err(Error::Stale)
    ));
}

#[test]
fn complete_totals_keep_wide_fees_and_reject_byte_or_cycle_overflow() {
    let members = fixture(&[vec![], vec![0]]);
    let parent = members
        .values()
        .find(|owner| owner.accepted().unwrap().parents.is_empty())
        .unwrap()
        .hash();
    let mut fees = members.clone();
    let hashes: Vec<_> = fees.keys().cloned().collect();
    for hash in hashes {
        change(&mut fees, &hash, |value| {
            value.fee = Capacity::shannons(u64::MAX)
        });
    }
    let totals = membership::aggregates(fees.values(), 2).unwrap();
    assert_eq!(totals, reference(&fees, 2));
    assert_eq!(
        totals[&hash_key(&parent)].descendants.fee,
        u128::from(u64::MAX) * 2
    );
    assert_eq!(
        totals[&hash_key(&parent)].descendants.fee(),
        Capacity::shannons(u64::MAX)
    );
    let mut bytes = members.clone();
    change(&mut bytes, &parent, |value| value.size = usize::MAX);
    assert!(matches!(
        membership::aggregates(bytes.values(), 2),
        Err(Error::Rejected(Reject::Full(_)))
    ));
    let mut cycles = members;
    change(&mut cycles, &parent, |value| {
        value.scripts = VerifiedScripts::Fixture(u64::MAX)
    });
    assert!(matches!(
        membership::aggregates(cycles.values(), 2),
        Err(Error::Rejected(Reject::Full(_)))
    ));
}

fn reset_strict_ancestor_walks(pool: &super::super::store::Store) -> usize {
    pool.state_read()
        .strict_ancestor_walks
        .swap(0, std::sync::atomic::Ordering::SeqCst)
}

fn assert_descendants_match_oracle(
    pool: &super::super::store::Store,
    max_ancestors_count: usize,
    label: &str,
) {
    let state = pool.state_read();
    let accepted_entries: Vec<&Arc<Entry>> = state
        .owners
        .values()
        .filter(|e| e.accepted().is_some())
        .collect();
    let expected =
        membership::aggregates(accepted_entries.iter().copied(), max_ancestors_count).unwrap();
    for entry in accepted_entries {
        let hash = entry.hash_bytes();
        let actual = state.descendant_aggregate_for(&hash, entry.accepted().unwrap());
        assert_eq!(actual, expected[&hash].descendants, "{label}");
    }
}

#[test]
fn simple_admission_reuses_precomputed_ancestors_without_second_walk() {
    use super::common::{accept, config, entry, output_tx, preview_admission, store};

    let pool = store();
    let cfg = config();

    let reset_walks = || reset_strict_ancestor_walks(&pool);
    let check_oracle = |label: &str| {
        assert_descendants_match_oracle(&pool, cfg.max_ancestors_count, label);
    };

    // Parentless admission, linear chain A -> B, and diamond A -> {B, C} -> D
    // must all skip the second strict-ancestor DFS inside `apply_edits`.
    let _ = reset_walks();
    let a = accept(&pool, output_tx(9_100), 1_000, 100, Status::Pending);
    assert_eq!(reset_walks(), 0, "parentless admission skips ancestor walk");

    let b = accept(
        &pool,
        spend(9_101, &[OutPoint::new(a.clone(), 0)], &[]),
        2_000,
        200,
        Status::Pending,
    );
    assert_eq!(
        reset_walks(),
        0,
        "simple child admission must reuse candidate_ancestors"
    );
    let c = accept(
        &pool,
        spend(9_102, &[], &[OutPoint::new(a.clone(), 0)]),
        3_000,
        300,
        Status::Pending,
    );
    assert_eq!(reset_walks(), 0);

    // Preview does not mutate authoritative descendant aggregates.
    let d_tx = spend(9_103, &[OutPoint::new(b, 0), OutPoint::new(c, 0)], &[]);
    let d_entry = entry(&pool, d_tx.clone(), Source::Local);
    let preview_ok = preview_admission(&pool, &d_entry, 4_000, 400, Status::Pending, &cfg);
    assert!(preview_ok.is_ok());
    assert!(pool.point(&d_tx.hash()).1.is_none());
    check_oracle("after diamond preview");

    // Committing diamond child D counts shared ancestor A exactly once and does 0 extra DFS.
    let _ = reset_walks();
    let d = accept(&pool, d_tx, 4_000, 400, Status::Pending);
    assert_eq!(
        reset_walks(),
        0,
        "diamond admission must reuse candidate_ancestors without second DFS"
    );
    {
        let state = pool.state_read();
        assert_eq!(state.descendant_count_for(&hash_key(&a)), 3);
        assert_eq!(state.descendant_count_for(&hash_key(&d)), 0);
    }
    check_oracle("after diamond commit");
}

#[test]
fn descendants_of_roots_handles_overlap_exclusion_exact_bound_and_fault() {
    use super::common::{accept, output_tx, store};
    use crate::constants::MAX_POOL_MUTATION_CANDIDATES;
    use crate::util::FastHashSet;

    let pool = store();
    let r1 = accept(&pool, output_tx(9_200), 1_000, 10, Status::Pending);
    let r2 = accept(&pool, output_tx(9_201), 1_000, 10, Status::Pending);
    let shared = accept(
        &pool,
        spend(
            9_202,
            &[OutPoint::new(r1.clone(), 0), OutPoint::new(r2.clone(), 0)],
            &[],
        ),
        1_000,
        10,
        Status::Pending,
    );
    let leaf = accept(
        &pool,
        spend(9_203, &[OutPoint::new(shared.clone(), 0)], &[]),
        1_000,
        10,
        Status::Pending,
    );

    let state = pool.state_read();
    // Multi-root overlap deduplicates `shared` and `leaf` in a single set.
    let closure = state
        .descendants_of_roots([hash_key(&r1), hash_key(&r2)], None, 10)
        .unwrap()
        .unwrap();
    assert_eq!(closure.len(), 4);
    assert!(closure.contains(&hash_key(&shared)));
    assert!(closure.contains(&hash_key(&leaf)));

    // Excluding `shared` cuts off traversal to `leaf`.
    let excluded: FastHashSet<[u8; 32]> = [hash_key(&shared)].into_iter().collect();
    let trimmed = state
        .descendants_of_roots([hash_key(&r1), hash_key(&r2)], Some(&excluded), 10)
        .unwrap()
        .unwrap();
    assert_eq!(trimmed.len(), 2);
    assert!(!trimmed.contains(&hash_key(&shared)));
    assert!(!trimmed.contains(&hash_key(&leaf)));

    // Exact bound: 4 allowed, 3 returns None.
    assert!(
        state
            .descendants_of_roots([hash_key(&r1), hash_key(&r2)], None, 4)
            .unwrap()
            .is_some()
    );
    assert!(
        state
            .descendants_of_roots([hash_key(&r1), hash_key(&r2)], None, 3)
            .unwrap()
            .is_none()
    );

    // Structural fault propagates for missing/unaccepted root.
    assert!(matches!(
        state.descendants_of_roots([[0xee; 32]], None, MAX_POOL_MUTATION_CANDIDATES),
        Err(Error::Fault(_))
    ));
}

#[test]
fn accepted_to_accepted_rank_invalidation_preserves_isolated_leaves_and_invalidates_connected() {
    use super::super::ranks::RankedPriorities;
    use super::super::state::OwnerEdit;
    use super::common::{accept, commit_edits, config, output_tx, spend, store};

    let assert_matches_rebuild = |pool: &super::super::store::Store, target: &Byte32, limit| {
        let actual = pool.ranked_detail(target, limit).unwrap();
        let captured = pool.capture_accepted();
        let (rebuilt, expected_anc) = RankedPriorities::rebuild(
            &captured.owners,
            &captured.snapshot,
            0,
            limit,
            captured.owners.len(),
            &hash_key(target),
        )
        .unwrap();
        let owner = pool.point(target).1.unwrap();
        let expected_score =
            super::super::ranks::score(owner.accepted().unwrap(), expected_anc).unwrap();
        assert_eq!(actual.ancestors_count, expected_anc.count - 1);
        assert_eq!(actual.score_sortkey.fee, expected_score.fee);
        assert_eq!(actual.score_sortkey.weight, expected_score.weight);
        assert_eq!(
            actual.score_sortkey.ancestors_fee,
            expected_score.ancestors_fee
        );
        assert_eq!(
            actual.score_sortkey.ancestors_weight,
            expected_score.ancestors_weight
        );
        assert_eq!(
            actual.rank_in_pending,
            rebuilt.rank(hash_key(target), owner.arrival, &expected_score)
        );
    };

    let pool = store();
    let limit = config().max_ancestors_count;

    // 1. Independent Accepted -> Accepted fee update + removal keeps ranks warm.
    let a = accept(&pool, output_tx(9_300), 1_000, 10, Status::Pending);
    let b = accept(&pool, output_tx(9_301), 5_000, 10, Status::Pending);
    let before = pool.ranked_detail(&a, limit).unwrap();
    assert_eq!(before.rank_in_pending, 2);

    let old_a = pool.point(&a).1.unwrap();
    let old_b = pool.point(&b).1.unwrap();
    let mut updated_a = old_a.accepted().unwrap().clone();
    updated_a.fee = Capacity::shannons(9_000);
    let new_a = old_a.with_phase(Phase::Accepted(updated_a));
    commit_edits(
        &pool,
        vec![
            OwnerEdit::new(hash_key(&a), Some(old_a), Some(new_a)),
            OwnerEdit::remove(hash_key(&b), old_b),
        ],
        Vec::new(),
    )
    .unwrap();
    {
        let state = pool.state_read();
        assert!(
            state
                .unproposed_ranks
                .is_current(state.rank_generation, limit),
            "isolated Accepted -> Accepted edit must preserve warm rank cache"
        );
    }
    assert_matches_rebuild(&pool, &a, limit);

    // 2. Parent confirmation D -> E leaving E as an isolated leaf keeps ranks warm.
    let d = accept(&pool, output_tx(9_310), 2_000, 10, Status::Proposed);
    let e = accept(
        &pool,
        spend(9_311, &[OutPoint::new(d.clone(), 0)], &[]),
        12_000,
        10,
        Status::Pending,
    );
    let _ = pool.ranked_detail(&e, limit).unwrap();
    let old_d = pool.point(&d).1.unwrap();
    let old_e = pool.point(&e).1.unwrap();
    let mut new_e_acc = old_e.accepted().unwrap().clone();
    new_e_acc.parents.remove(&hash_key(&d));
    let new_e = old_e.with_phase(Phase::Accepted(new_e_acc));
    commit_edits(
        &pool,
        vec![
            OwnerEdit::remove(hash_key(&d), old_d),
            OwnerEdit::new(hash_key(&e), Some(old_e), Some(new_e)),
        ],
        Vec::new(),
    )
    .unwrap();
    {
        let state = pool.state_read();
        assert!(
            state
                .unproposed_ranks
                .is_current(state.rank_generation, limit),
            "confirming parent D of sole leaf child E must keep rank cache warm"
        );
    }
    assert_matches_rebuild(&pool, &e, limit);
    assert_matches_rebuild(&pool, &a, limit);

    // 3. Parent confirmation P -> M -> F where M still has surviving child F
    // must invalidate the rank cache because F's ancestor score changes.
    let p = accept(&pool, output_tx(9_320), 2_000, 10, Status::Proposed);
    let m = accept(
        &pool,
        spend(9_321, &[OutPoint::new(p.clone(), 0)], &[]),
        4_000,
        10,
        Status::Pending,
    );
    let f = accept(
        &pool,
        spend(9_322, &[OutPoint::new(m.clone(), 0)], &[]),
        6_000,
        10,
        Status::Pending,
    );
    let _ = pool.ranked_detail(&f, limit).unwrap();
    let old_p = pool.point(&p).1.unwrap();
    let old_m = pool.point(&m).1.unwrap();
    let mut new_m_acc = old_m.accepted().unwrap().clone();
    new_m_acc.parents.remove(&hash_key(&p));
    let new_m = old_m.with_phase(Phase::Accepted(new_m_acc));
    commit_edits(
        &pool,
        vec![
            OwnerEdit::remove(hash_key(&p), old_p),
            OwnerEdit::new(hash_key(&m), Some(old_m), Some(new_m)),
        ],
        Vec::new(),
    )
    .unwrap();
    {
        let state = pool.state_read();
        assert!(
            !state
                .unproposed_ranks
                .is_current(state.rank_generation, limit),
            "surviving child F beneath edited M must invalidate rank cache"
        );
    }
    assert_matches_rebuild(&pool, &m, limit);
    assert_matches_rebuild(&pool, &f, limit);

    // 4. Shared-parent confirmation S1, S2 -> J where J still has parent S2
    // must invalidate the rank cache because J is not an isolated leaf.
    let s1 = accept(&pool, output_tx(9_330), 2_000, 10, Status::Proposed);
    let s2 = accept(&pool, output_tx(9_331), 3_000, 10, Status::Pending);
    let j = accept(
        &pool,
        spend(
            9_332,
            &[OutPoint::new(s1.clone(), 0), OutPoint::new(s2, 0)],
            &[],
        ),
        8_000,
        10,
        Status::Pending,
    );
    let _ = pool.ranked_detail(&j, limit).unwrap();
    let old_s1 = pool.point(&s1).1.unwrap();
    let old_j = pool.point(&j).1.unwrap();
    let mut new_j_acc = old_j.accepted().unwrap().clone();
    new_j_acc.parents.remove(&hash_key(&s1));
    let new_j = old_j.with_phase(Phase::Accepted(new_j_acc));
    commit_edits(
        &pool,
        vec![
            OwnerEdit::remove(hash_key(&s1), old_s1),
            OwnerEdit::new(hash_key(&j), Some(old_j), Some(new_j)),
        ],
        Vec::new(),
    )
    .unwrap();
    {
        let state = pool.state_read();
        assert!(
            !state
                .unproposed_ranks
                .is_current(state.rank_generation, limit),
            "partially-confirmed shared-ancestor child J must invalidate rank cache"
        );
    }
    assert_matches_rebuild(&pool, &j, limit);
}

#[test]
fn ancestor_closed_batch_removal_skips_walks_and_matches_oracle_across_topologies() {
    use super::super::state::OwnerEdit;
    use super::common::{accept, commit_edits, config, output_tx, store};

    let cfg = config();
    let pool = store();

    let reset_walks = || reset_strict_ancestor_walks(&pool);
    let check_oracle = |label: &str| {
        assert_descendants_match_oracle(&pool, cfg.max_ancestors_count, label);
    };
    let strip_parents = |hash: &Byte32, dropped: &[[u8; 32]]| {
        let old = pool.point(hash).1.unwrap();
        let mut updated = old.accepted().unwrap().clone();
        updated.parents.retain(|p| !dropped.contains(p));
        let new = old.with_phase(Phase::Accepted(updated));
        OwnerEdit::new(hash_key(hash), Some(old), Some(new))
    };

    // 1. 25-node linear chain.
    let mut chain = Vec::with_capacity(25);
    chain.push(accept(&pool, output_tx(9_500), 1_000, 10, Status::Pending));
    for i in 1..25u32 {
        let prev = chain.last().unwrap().clone();
        chain.push(accept(
            &pool,
            spend(9_500 + i, &[OutPoint::new(prev, 0)], &[]),
            1_000 + u64::from(i),
            10 + u64::from(i),
            Status::Pending,
        ));
    }

    // 2. Diamond DAG: r -> {l, m} -> j.
    let r = accept(&pool, output_tx(9_600), 1_000, 10, Status::Pending);
    let l = accept(
        &pool,
        spend(9_601, &[OutPoint::new(r.clone(), 0)], &[]),
        2_000,
        20,
        Status::Pending,
    );
    let m = accept(
        &pool,
        spend(9_602, &[], &[OutPoint::new(r.clone(), 0)]),
        3_000,
        30,
        Status::Pending,
    );
    let j = accept(
        &pool,
        spend(
            9_603,
            &[OutPoint::new(l.clone(), 0), OutPoint::new(m.clone(), 0)],
            &[],
        ),
        4_000,
        40,
        Status::Pending,
    );

    // 3. Shared-ancestor sub-DAG: s1, s2 -> mid -> leaf.
    let s1 = accept(&pool, output_tx(9_700), 1_000, 10, Status::Pending);
    let s2 = accept(&pool, output_tx(9_701), 1_000, 10, Status::Pending);
    let mid = accept(
        &pool,
        spend(9_702, &[OutPoint::new(s1, 0), OutPoint::new(s2, 0)], &[]),
        2_000,
        20,
        Status::Pending,
    );
    let leaf = accept(
        &pool,
        spend(9_703, &[OutPoint::new(mid.clone(), 0)], &[]),
        3_000,
        30,
        Status::Pending,
    );

    // Ancestor-closed confirmation prefix of the chain (c[0..15]) must do 0 walks.
    let _ = reset_walks();
    let mut edits: Vec<OwnerEdit> = chain[..15]
        .iter()
        .map(|h| OwnerEdit::remove(hash_key(h), pool.point(h).1.unwrap()))
        .collect();
    edits.push(strip_parents(&chain[15], &[hash_key(&chain[14])]));
    commit_edits(&pool, edits, Vec::new()).unwrap();
    assert_eq!(
        reset_walks(),
        0,
        "ancestor-closed chain confirmation must skip ancestor walks"
    );
    check_oracle("after ancestor-closed chain prefix");

    // Ancestor-closed diamond removal {r, l} with surviving children m, j updated -> 0 walks.
    let _ = reset_walks();
    let edits = vec![
        OwnerEdit::remove(hash_key(&r), pool.point(&r).1.unwrap()),
        OwnerEdit::remove(hash_key(&l), pool.point(&l).1.unwrap()),
        strip_parents(&m, &[hash_key(&r)]),
        strip_parents(&j, &[hash_key(&l)]),
    ];
    commit_edits(&pool, edits, Vec::new()).unwrap();
    assert_eq!(
        reset_walks(),
        0,
        "ancestor-closed diamond prefix must skip ancestor walks"
    );
    check_oracle("after ancestor-closed diamond prefix");

    // Non-closed removal {mid, leaf} while s1 & s2 survive MUST walk surviving ancestors.
    let _ = reset_walks();
    let edits = vec![
        OwnerEdit::remove(hash_key(&mid), pool.point(&mid).1.unwrap()),
        OwnerEdit::remove(hash_key(&leaf), pool.point(&leaf).1.unwrap()),
    ];
    commit_edits(&pool, edits, Vec::new()).unwrap();
    assert!(
        reset_walks() > 0,
        "non-closed removal must walk surviving ancestors"
    );
    check_oracle("after non-closed shared-ancestor removal");

    // Remaining chain full ancestor-closed removal -> 0 walks.
    let _ = reset_walks();
    let edits: Vec<OwnerEdit> = chain[15..]
        .iter()
        .map(|h| OwnerEdit::remove(hash_key(h), pool.point(h).1.unwrap()))
        .collect();
    commit_edits(&pool, edits, Vec::new()).unwrap();
    assert_eq!(
        reset_walks(),
        0,
        "full remaining chain removal must skip ancestor walks"
    );
    check_oracle("after remaining chain removal");
}

#[test]
fn multi_edit_admission_reuses_precomputed_ancestors_on_eviction_and_rbf() {
    use super::common::{commit_admission, config, entry, store_with_config};
    use ckb_types::{
        bytes::Bytes,
        core::TransactionBuilder,
        packed::{CellInput, CellOutput},
        prelude::*,
    };

    let parent_tx = TransactionBuilder::default()
        .version(9_800u32)
        .output(CellOutput::default())
        .output_data(Bytes::new().pack())
        .output(CellOutput::default())
        .output_data(Bytes::new().pack())
        .build();
    let victim_tx = TransactionBuilder::default()
        .version(9_801u32)
        .input(CellInput::new(OutPoint::new(Byte32::new([0x44; 32]), 0), 0))
        .output(CellOutput::default())
        .output_data(Bytes::new().pack())
        .build();
    let evict_child_tx = spend(9_802, &[OutPoint::new(parent_tx.hash(), 0)], &[]);
    let rbf_victim_tx = TransactionBuilder::default()
        .version(9_803u32)
        .input(CellInput::new(OutPoint::new(Byte32::new([0x55; 32]), 0), 0))
        .output(CellOutput::default())
        .output_data(Bytes::new().pack())
        .build();
    let rbf_child_tx = spend(
        9_804,
        &[OutPoint::new(Byte32::new([0x55; 32]), 0)],
        &[OutPoint::new(parent_tx.hash(), 1)],
    );

    let parent_sz = parent_tx.data().serialized_size_in_block();
    let victim_sz = victim_tx.data().serialized_size_in_block();
    let rbf_victim_sz = rbf_victim_tx.data().serialized_size_in_block();
    let evict_child_sz = evict_child_tx.data().serialized_size_in_block();
    let rbf_child_sz = rbf_child_tx.data().serialized_size_in_block();
    // Fit parent + victim + rbf_victim (and parent + evict_child + rbf_child),
    // but NOT parent + victim + rbf_victim + evict_child so evict_child must evict victim.
    let max_size =
        (parent_sz + victim_sz + rbf_victim_sz).max(parent_sz + evict_child_sz + rbf_child_sz);
    assert!(max_size < parent_sz + victim_sz + rbf_victim_sz + evict_child_sz);

    let cfg = ckb_app_config::TxPoolConfig {
        max_tx_pool_size: max_size,
        min_fee_rate: ckb_types::core::FeeRate::from_u64(0),
        min_rbf_rate: ckb_types::core::FeeRate::from_u64(1_000),
        ..config()
    };
    let pool = store_with_config(&cfg);

    let reset_walks = || reset_strict_ancestor_walks(&pool);
    let check_oracle = |label: &str| {
        assert_descendants_match_oracle(&pool, cfg.max_ancestors_count, label);
    };

    for (t, fee, status) in [
        (parent_tx.clone(), 20_000, Status::Proposed),
        (victim_tx.clone(), 100, Status::Pending),
        (rbf_victim_tx.clone(), 10_000, Status::Pending),
    ] {
        let cand = entry(&pool, t, Source::Local);
        assert!(
            commit_admission(&pool, &cand, fee, 10, status, &cfg)
                .unwrap()
                .1
                .is_none()
        );
    }

    // 1. Full-pool eviction (EditBatch::Many: remove parentless victim + insert child of parent).
    let _ = reset_walks();
    let evict_cand = entry(&pool, evict_child_tx, Source::Local);
    let (_, reject) =
        commit_admission(&pool, &evict_cand, 50_000, 10, Status::Pending, &cfg).unwrap();
    assert!(reject.is_none());
    assert!(
        pool.point(&victim_tx.hash())
            .1
            .is_none_or(|e| e.accepted().is_none()),
        "victim must be evicted from accepted membership"
    );
    assert_eq!(
        reset_walks(),
        0,
        "full-pool eviction EditBatch::Many must reuse precomputed candidate ancestors"
    );
    check_oracle("after full-pool eviction");

    // 2. RBF replacement (EditBatch::Many: replace parentless rbf_victim + insert child of parent).
    let _ = reset_walks();
    let rbf_cand = entry(&pool, rbf_child_tx, Source::Local);
    let (_, reject) =
        commit_admission(&pool, &rbf_cand, 100_000, 10, Status::Pending, &cfg).unwrap();
    assert!(reject.is_none());
    assert!(
        pool.point(&rbf_victim_tx.hash())
            .1
            .is_none_or(|e| e.accepted().is_none())
    );
    assert_eq!(
        reset_walks(),
        0,
        "RBF EditBatch::Many must reuse precomputed candidate ancestors"
    );
    assert_eq!(
        pool.state_read()
            .descendant_count_for(&hash_key(&parent_tx.hash())),
        2
    );
    check_oracle("after RBF with pooled ancestor");
}

#[test]
fn descendant_closed_eviction_preserves_warm_unproposed_ranks() {
    use super::super::state::OwnerEdit;
    use super::common::{accept, commit_edits, config, output_tx, spend, store};

    let pool = store();
    let limit = config().max_ancestors_count;

    // Two disjoint families: A -> B -> C and D -> E.
    let a = accept(&pool, output_tx(9_500), 1_000, 10, Status::Pending);
    let b = accept(
        &pool,
        spend(9_501, &[OutPoint::new(a.clone(), 0)], &[]),
        2_000,
        10,
        Status::Pending,
    );
    let c = accept(
        &pool,
        spend(9_502, &[OutPoint::new(b.clone(), 0)], &[]),
        3_000,
        10,
        Status::Pending,
    );
    let d = accept(&pool, output_tx(9_503), 4_000, 10, Status::Pending);
    let e = accept(
        &pool,
        spend(9_504, &[OutPoint::new(d.clone(), 0)], &[]),
        5_000,
        10,
        Status::Pending,
    );

    // Warm rank index.
    let before = pool.ranked_detail(&a, limit).unwrap();
    assert_eq!(before.pending_count, 5);
    assert!(
        pool.state_read()
            .unproposed_ranks
            .is_current(pool.state_read().rank_generation, limit)
    );

    // Descendant-closed removal of {B, C} leaves A, D, E's ancestor sets unchanged:
    // `unproposed_ranks` must remain warm via incremental removals.
    let old_b = pool.point(&b).1.unwrap();
    let old_c = pool.point(&c).1.unwrap();
    commit_edits(
        &pool,
        vec![
            OwnerEdit::remove(hash_key(&c), old_c),
            OwnerEdit::remove(hash_key(&b), old_b),
        ],
        Vec::new(),
    )
    .unwrap();
    {
        let state = pool.state_read();
        assert!(
            state
                .unproposed_ranks
                .is_current(state.rank_generation, limit),
            "descendant-closed removal of B -> C must keep unproposed_ranks warm"
        );
    }
    let detail_a = pool.ranked_detail(&a, limit).unwrap();
    let detail_d = pool.ranked_detail(&d, limit).unwrap();
    let detail_e = pool.ranked_detail(&e, limit).unwrap();
    assert_eq!(detail_a.pending_count, 3);
    assert_eq!(detail_a.rank_in_pending, 3);
    // Verify warm incremental ranks match an independent cold rebuild byte-for-byte.
    {
        let mut state = pool.state_write();
        state.unproposed_ranks = super::super::ranks::RankedPriorities::invalid();
    }
    assert_eq!(pool.ranked_detail(&a, limit).unwrap(), detail_a);
    assert_eq!(pool.ranked_detail(&d, limit).unwrap(), detail_d);
    assert_eq!(pool.ranked_detail(&e, limit).unwrap(), detail_e);

    // Confirming parent D while its sole leaf child E survives detaches D from
    // E.parents and turns E into an isolated leaf, so unproposed_ranks stays
    // warm via incremental update and matches an independent cold rebuild.
    let old_d = pool.point(&d).1.unwrap();
    let old_e = pool.point(&e).1.unwrap();
    let mut next_e_acc = old_e.accepted().unwrap().clone();
    assert!(next_e_acc.parents.remove(&hash_key(&d)));
    let next_e = old_e.with_phase(Phase::Accepted(next_e_acc));
    commit_edits(
        &pool,
        vec![
            OwnerEdit::remove(hash_key(&d), old_d),
            OwnerEdit::new(hash_key(&e), Some(old_e), Some(next_e)),
        ],
        Vec::new(),
    )
    .unwrap();
    {
        let state = pool.state_read();
        assert!(
            state
                .unproposed_ranks
                .is_current(state.rank_generation, limit),
            "confirming parent D with sole leaf child E must keep unproposed_ranks warm"
        );
    }
    let detail_e_after = pool.ranked_detail(&e, limit).unwrap();
    assert_eq!(detail_e_after.pending_count, 2);
    assert_eq!(detail_e_after.rank_in_pending, 1);
    {
        let mut state = pool.state_write();
        state.unproposed_ranks = super::super::ranks::RankedPriorities::invalid();
    }
    assert_eq!(pool.ranked_detail(&e, limit).unwrap(), detail_e_after);
    assert_eq!(pool.ranked_detail(&a, limit).unwrap().rank_in_pending, 2);

    // High-fanout shared-parent confirmation: 6 children share parents P1 & P2.
    // Confirming P1 leaves P2 on every child, so `batch_invalidates_ranks`
    // short-circuits on the first surviving edit before allocating any coverage
    // set. Confirming P2 next turns all 6 children (> 4) into isolated leaves,
    // exercising the lazy hash-set coverage check and keeping ranks warm.
    let p1 = accept(&pool, output_tx(7210), 100, 100, Status::Pending);
    let p2 = accept(&pool, output_tx(7211), 200, 100, Status::Pending);
    let mut children = Vec::new();
    for i in 0..6u32 {
        let child = accept(
            &pool,
            spend(
                7220 + i,
                &[OutPoint::new(p1.clone(), i), OutPoint::new(p2.clone(), i)],
                &[],
            ),
            300 + u64::from(i) * 50,
            100,
            Status::Pending,
        );
        children.push(child);
    }
    let _ = pool.ranked_detail(&children[0], limit).unwrap();
    assert!(
        pool.state_read()
            .unproposed_ranks
            .is_current(pool.state_read().rank_generation, limit)
    );

    // Confirm P1: every child still has parent P2 -> ranks must invalidate.
    let old_p1 = pool.point(&p1).1.unwrap();
    let mut p1_edits = vec![OwnerEdit::remove(hash_key(&p1), old_p1)];
    for child in &children {
        let old_child = pool.point(child).1.unwrap();
        let mut next_acc = old_child.accepted().unwrap().clone();
        assert!(next_acc.parents.remove(&hash_key(&p1)));
        let next_child = old_child.with_phase(Phase::Accepted(next_acc));
        p1_edits.push(OwnerEdit::new(
            hash_key(child),
            Some(old_child),
            Some(next_child),
        ));
    }
    commit_edits(&pool, p1_edits, Vec::new()).unwrap();
    {
        let state = pool.state_read();
        assert!(
            !state
                .unproposed_ranks
                .is_current(state.rank_generation, limit),
            "confirming P1 while children still depend on P2 must invalidate ranks"
        );
    }
    // Warm ranks again, then confirm P2 so all 6 children become isolated leaves.
    let _ = pool.ranked_detail(&children[0], limit).unwrap();
    let old_p2 = pool.point(&p2).1.unwrap();
    let mut p2_edits = vec![OwnerEdit::remove(hash_key(&p2), old_p2)];
    for child in &children {
        let old_child = pool.point(child).1.unwrap();
        let mut next_acc = old_child.accepted().unwrap().clone();
        assert!(next_acc.parents.remove(&hash_key(&p2)));
        let next_child = old_child.with_phase(Phase::Accepted(next_acc));
        p2_edits.push(OwnerEdit::new(
            hash_key(child),
            Some(old_child),
            Some(next_child),
        ));
    }
    commit_edits(&pool, p2_edits, Vec::new()).unwrap();
    {
        let state = pool.state_read();
        assert!(
            state
                .unproposed_ranks
                .is_current(state.rank_generation, limit),
            "confirming P2 leaving 6 isolated leaves must keep unproposed_ranks warm"
        );
    }
    let warm_details: Vec<_> = children
        .iter()
        .map(|h| pool.ranked_detail(h, limit).unwrap())
        .collect();
    {
        let mut state = pool.state_write();
        state.unproposed_ranks = super::super::ranks::RankedPriorities::invalid();
    }
    for (child, warm) in children.iter().zip(warm_details) {
        assert_eq!(pool.ranked_detail(child, limit).unwrap(), warm);
    }
}
