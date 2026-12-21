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

#[test]
fn simple_admission_reuses_precomputed_ancestors_without_second_walk() {
    use super::common::{accept, config, entry, output_tx, preview_admission, store};
    use std::sync::atomic::Ordering;

    let pool = store();
    let cfg = config();

    let reset_walks = || {
        pool.state_read()
            .strict_ancestor_walks
            .swap(0, Ordering::SeqCst)
    };
    let check_oracle = |label: &str| {
        let state = pool.state_read();
        let accepted_entries: Vec<&Arc<Entry>> = state
            .owners
            .values()
            .filter(|e| e.accepted().is_some())
            .collect();
        let expected =
            membership::aggregates(accepted_entries.iter().copied(), cfg.max_ancestors_count)
                .unwrap();
        for entry in accepted_entries {
            let hash = entry.hash_bytes();
            let actual = state.descendant_aggregate_for(&hash, entry.accepted().unwrap());
            assert_eq!(actual, expected[&hash].descendants, "{label}");
        }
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
fn accepted_to_accepted_multi_edit_marks_ranks_dirty_and_matches_rebuild() {
    use super::super::state::OwnerEdit;
    use super::common::{accept, commit_edits, config, output_tx, store};

    let pool = store();
    let limit = config().max_ancestors_count;
    let a = accept(&pool, output_tx(9_300), 1_000, 10, Status::Pending);
    let b = accept(&pool, output_tx(9_301), 5_000, 10, Status::Pending);
    // Warm rank cache.
    let before = pool.ranked_detail(&a, limit).unwrap();
    assert_eq!(before.rank_in_pending, 2);

    // Multi-edit batch containing an Accepted -> Accepted update alongside a removal.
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
            !state
                .unproposed_ranks
                .is_current(state.rank_generation, limit),
            "Accepted -> Accepted edit must invalidate incremental rank cache"
        );
    }
    let after = pool.ranked_detail(&a, limit).unwrap();
    assert_eq!(after.pending_count, 1);
    assert_eq!(after.rank_in_pending, 1);
}
