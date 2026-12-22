//! Full-graph totals agree with independent per-owner closure calculations.
use super::super::{
    membership::{self, NeighborhoodTotals},
    model::{Accepted, Entry, Error, Phase, Source, Status, VerifiedScripts, hash_key},
    state::OwnerEdit,
    store::Store,
};
use super::common::{
    accept, commit_admission, commit_edits, config, entry, output_tx, preview_admission, spend,
    store, store_with_config,
};
use super::oracle::{self, assert_descendants_oracle};
use crate::{error::Reject, util::FastHashMap};
use ckb_types::{
    bytes::Bytes,
    core::{Capacity, TransactionBuilder},
    packed::{Byte32, CellInput, CellOutput, OutPoint},
    prelude::*,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, atomic::Ordering},
};

type Members = BTreeMap<Byte32, Arc<Entry>>;

impl crate::authority::state::AuthorityState {
    pub(in crate::authority) fn live_totals(
        &self,
        hashes: &[[u8; 32]],
        max_ancestors: usize,
    ) -> Result<FastHashMap<[u8; 32], NeighborhoodTotals>, Error> {
        let mut totals = crate::util::fast_hash_map(hashes.len());
        let mut seen = crate::util::FastHashSet::default();
        let mut stack = Vec::new();
        for hash in hashes {
            let entry = self
                .owners
                .get(hash)
                .ok_or(Error::Fault("live total owner"))?;
            totals.insert(
                *hash,
                self.live_total_with_scratch(hash, entry, max_ancestors, &mut seen, &mut stack)?,
            );
        }
        Ok(totals)
    }
}

fn fixture(parents: &[Vec<usize>]) -> Members {
    oracle::dag_entries(parents, false, |i, _| {
        (i as u64 * 23 + 1, i as u64 * 17 + 1, i as u64)
    })
    .into_iter()
    .map(|owner| (owner.hash(), owner))
    .collect()
}

fn reference(members: &Members, max_ancestors: usize) -> FastHashMap<[u8; 32], NeighborhoodTotals> {
    oracle::reference_totals(members, max_ancestors)
}

fn change(members: &mut Members, hash: &Byte32, update: impl FnOnce(&mut Accepted)) {
    let owner = &members[hash];
    let mut acc = owner.accepted().unwrap().clone();
    update(&mut acc);
    members.insert(hash.clone(), owner.with_phase(Phase::Accepted(acc)));
}

fn reset_walks(pool: &Store) -> usize {
    pool.state_read()
        .strict_ancestor_walks
        .swap(0, Ordering::SeqCst)
}

fn confirm_parent_for_children(pool: &Store, parent: &Byte32, children: &[Byte32]) {
    let pk = hash_key(parent);
    let mut edits = Vec::with_capacity(1 + children.len());
    edits.push(OwnerEdit::remove(pk, pool.must_owner(parent)));
    for child in children {
        let old = pool.must_owner(child);
        let mut parents = old.accepted().unwrap().parents.clone();
        assert!(parents.remove(&pk));
        edits.push(OwnerEdit::update_accepted_parents(old, parents).unwrap());
    }
    commit_edits(pool, edits, Vec::new()).unwrap();
}

fn assert_ranks_match_cold(pool: &Store, targets: &[&Byte32], limit: usize) {
    let warm: Vec<_> = targets
        .iter()
        .map(|h| pool.ranked_detail(h, limit).unwrap())
        .collect();
    pool.state_write().unproposed_ranks = None;
    for (target, expected) in targets.iter().zip(warm) {
        assert_eq!(pool.ranked_detail(target, limit).unwrap(), expected);
    }
}

#[test]
fn complete_totals_match_five_node_dags_chain_errors_and_overflows() {
    for mask in 0u16..(1 << 10) {
        let mut edge = 0;
        let ps: Vec<Vec<usize>> = (0..5)
            .map(|c| {
                (0..c)
                    .filter(|_| {
                        let p = mask & (1 << edge) != 0;
                        edge += 1;
                        p
                    })
                    .collect()
            })
            .collect();
        let m = fixture(&ps);
        assert_eq!(
            membership::aggregates(m.values(), 5).unwrap(),
            reference(&m, 5)
        );
    }
    let chain = fixture(
        &(0..64)
            .map(|i| if i == 0 { vec![] } else { vec![i - 1] })
            .collect::<Vec<_>>(),
    );
    assert_eq!(
        membership::aggregates(chain.values(), 64).unwrap(),
        reference(&chain, 64)
    );
    assert!(matches!(
        membership::aggregates(chain.values(), 63),
        Err(Error::Rejected(Reject::ExceededMaximumAncestorsCount))
    ));
    assert!(
        membership::aggregates(Members::new().values(), 0)
            .unwrap()
            .is_empty()
    );

    // Zero limit, missing parent, self-cycle, non-accepted phase.
    let mut m = fixture(&[vec![]]);
    let h = m.keys().next().unwrap().clone();
    assert!(matches!(
        membership::aggregates(m.values(), 0),
        Err(Error::Rejected(Reject::ExceededMaximumAncestorsCount))
    ));
    change(&mut m, &h, |v| {
        v.parents.insert([0xff; 32]);
    });
    assert!(matches!(
        membership::aggregates(m.values(), 1),
        Err(Error::Rejected(Reject::ExceededMaximumAncestorsCount))
    ));
    assert!(matches!(
        membership::aggregates(m.values(), 2),
        Err(Error::Stale)
    ));
    change(&mut m, &h, |v| v.parents = BTreeSet::from([hash_key(&h)]));
    assert!(matches!(
        membership::aggregates(m.values(), 0),
        Err(Error::Rejected(Reject::Invalidated(_)))
    ));
    assert!(matches!(
        membership::aggregates(m.values(), 2),
        Err(Error::Rejected(Reject::Invalidated(_)))
    ));
    let non_acc = m[&h].with_phase(Phase::Resolve);
    m.insert(h, non_acc);
    assert!(matches!(
        membership::aggregates(m.values(), 2),
        Err(Error::Stale)
    ));

    // Wide fees clamped; byte/cycle overflow rejected.
    let m = fixture(&[vec![], vec![0]]);
    let parent = m
        .values()
        .find(|o| o.accepted().unwrap().parents.is_empty())
        .unwrap()
        .hash();
    let mut fees = m.clone();
    for h in m.keys() {
        change(&mut fees, h, |v| v.fee = Capacity::shannons(u64::MAX));
    }
    let tot = membership::aggregates(fees.values(), 2).unwrap();
    assert!(
        tot == reference(&fees, 2)
            && tot[&hash_key(&parent)].descendants.fee == u128::from(u64::MAX) * 2
            && tot[&hash_key(&parent)].descendants.fee() == Capacity::shannons(u64::MAX)
    );
    let mut bytes = m.clone();
    change(&mut bytes, &parent, |v| v.size = usize::MAX);
    assert!(matches!(
        membership::aggregates(bytes.values(), 2),
        Err(Error::Rejected(Reject::Full(_)))
    ));
    let mut cycles = m;
    change(&mut cycles, &parent, |v| {
        v.scripts = VerifiedScripts::Fixture(u64::MAX)
    });
    assert!(matches!(
        membership::aggregates(cycles.values(), 2),
        Err(Error::Rejected(Reject::Full(_)))
    ));
}

#[test]
fn simple_admission_and_descendants_of_roots_preserve_bounds_and_skip_walks() {
    use crate::constants::MAX_POOL_MUTATION_CANDIDATES;
    use crate::util::FastHashSet;

    // 1. Simple parentless, chain, diamond preview + commit reuse candidate_ancestors (0 extra DFS).
    let (pool, cfg) = (store(), config());
    let _ = reset_walks(&pool);
    let a = accept(&pool, output_tx(9_100), 1_000, 100, Status::Pending);
    assert_eq!(reset_walks(&pool), 0);
    let b = accept(
        &pool,
        spend(9_101, &[OutPoint::new(a.clone(), 0)], &[]),
        2_000,
        200,
        Status::Pending,
    );
    assert_eq!(reset_walks(&pool), 0);
    let c = accept(
        &pool,
        spend(9_102, &[], &[OutPoint::new(a.clone(), 0)]),
        3_000,
        300,
        Status::Pending,
    );
    assert_eq!(reset_walks(&pool), 0);
    let d_tx = spend(9_103, &[OutPoint::new(b, 0), OutPoint::new(c, 0)], &[]);
    assert!(
        preview_admission(
            &pool,
            &entry(&pool, d_tx.clone(), Source::Local),
            4_000,
            400,
            Status::Pending,
            &cfg
        )
        .is_ok()
            && pool.owner_of(&d_tx.hash()).is_none()
    );
    assert_descendants_oracle(&pool, cfg.max_ancestors_count, "diamond preview");
    let _ = reset_walks(&pool);
    let d = accept(&pool, d_tx, 4_000, 400, Status::Pending);
    assert!(
        reset_walks(&pool) == 0
            && pool.state_read().descendant_count_for(&hash_key(&a)) == 3
            && pool.state_read().descendant_count_for(&hash_key(&d)) == 0
    );
    assert_descendants_oracle(&pool, cfg.max_ancestors_count, "diamond commit");

    // 2. descendants_of_roots overlap, exclusion, exact bound, and fault.
    let pool = store();
    let (r1, r2) = (
        accept(&pool, output_tx(9_200), 1_000, 10, Status::Pending),
        accept(&pool, output_tx(9_201), 1_000, 10, Status::Pending),
    );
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
    let st = pool.state_read();
    let closure = st
        .descendants_of_roots([hash_key(&r1), hash_key(&r2)], None, 10)
        .unwrap()
        .unwrap();
    assert!(
        closure.len() == 4
            && closure.contains(&hash_key(&shared))
            && closure.contains(&hash_key(&leaf))
    );
    let excl: FastHashSet<[u8; 32]> = [hash_key(&shared)].into_iter().collect();
    let trimmed = st
        .descendants_of_roots([hash_key(&r1), hash_key(&r2)], Some(&excl), 10)
        .unwrap()
        .unwrap();
    assert!(
        trimmed.len() == 2
            && !trimmed.contains(&hash_key(&shared))
            && !trimmed.contains(&hash_key(&leaf))
    );
    assert!(
        st.descendants_of_roots([hash_key(&r1), hash_key(&r2)], None, 4)
            .unwrap()
            .is_some()
    );
    assert!(
        st.descendants_of_roots([hash_key(&r1), hash_key(&r2)], None, 3)
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        st.descendants_of_roots([[0xee; 32]], None, MAX_POOL_MUTATION_CANDIDATES),
        Err(Error::Fault(_))
    ));
}

#[test]
fn rank_invalidation_preserves_isolated_and_descendant_closed_edits_and_invalidates_connected() {
    let (pool, limit) = (store(), config().max_ancestors_count);
    let is_warm = || pool.state_read().unproposed_ranks(limit).is_some();

    // 1. Descendant-closed removal of {B, C} from A -> B -> C keeps ranks warm.
    let a = accept(&pool, output_tx(9_300), 1_000, 10, Status::Pending);
    let b = accept(
        &pool,
        spend(9_301, &[OutPoint::new(a.clone(), 0)], &[]),
        2_000,
        10,
        Status::Pending,
    );
    let c = accept(
        &pool,
        spend(9_302, &[OutPoint::new(b.clone(), 0)], &[]),
        3_000,
        10,
        Status::Pending,
    );
    assert!(pool.ranked_detail(&a, limit).unwrap().pending_count == 3 && is_warm());
    commit_edits(
        &pool,
        vec![
            OwnerEdit::remove(hash_key(&c), pool.must_owner(&c)),
            OwnerEdit::remove(hash_key(&b), pool.must_owner(&b)),
        ],
        Vec::new(),
    )
    .unwrap();
    assert!(is_warm());
    assert_ranks_match_cold(&pool, &[&a], limit);

    // 2. Confirming parent D of sole leaf child E + removing unrelated tx keeps ranks warm.
    let other = accept(&pool, output_tx(9_303), 5_000, 10, Status::Pending);
    let d = accept(&pool, output_tx(9_310), 2_000, 10, Status::Proposed);
    let e = accept(
        &pool,
        spend(9_311, &[OutPoint::new(d.clone(), 0)], &[]),
        12_000,
        10,
        Status::Pending,
    );
    let _ = pool.ranked_detail(&e, limit).unwrap();
    let old_e = pool.must_owner(&e);
    let mut e_parents = old_e.accepted().unwrap().parents.clone();
    assert!(e_parents.remove(&hash_key(&d)));
    commit_edits(
        &pool,
        vec![
            OwnerEdit::remove(hash_key(&d), pool.must_owner(&d)),
            OwnerEdit::update_accepted_parents(old_e, e_parents).unwrap(),
            OwnerEdit::remove(hash_key(&other), pool.must_owner(&other)),
        ],
        Vec::new(),
    )
    .unwrap();
    assert!(is_warm());
    assert_ranks_match_cold(&pool, &[&e, &a], limit);

    // 4. Confirming P in P -> M -> F (M still has surviving child F) invalidates ranks.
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
    confirm_parent_for_children(&pool, &p, std::slice::from_ref(&m));
    assert!(!is_warm());
    assert_ranks_match_cold(&pool, &[&m, &f], limit);

    // 5. Partially confirming S1 in {S1, S2} -> J invalidates ranks.
    let (s1, s2) = (
        accept(&pool, output_tx(9_330), 2_000, 10, Status::Proposed),
        accept(&pool, output_tx(9_331), 3_000, 10, Status::Pending),
    );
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
    confirm_parent_for_children(&pool, &s1, std::slice::from_ref(&j));
    assert!(!is_warm());
    assert_ranks_match_cold(&pool, &[&j], limit);
}

#[test]
fn ancestor_closed_batch_removal_and_multi_edit_admission_skip_extra_walks() {
    // 1. Ancestor-closed batch confirmation on chain, diamond, and non-closed shared ancestor.
    let (pool, limit) = (store(), config().max_ancestors_count);
    let strip = |h: &Byte32, dropped: &[[u8; 32]]| {
        let old = pool.must_owner(h);
        let mut parents = old.accepted().unwrap().parents.clone();
        parents.retain(|p| !dropped.contains(p));
        OwnerEdit::update_accepted_parents(old, parents).unwrap()
    };
    let mut chain = vec![accept(&pool, output_tx(9_500), 1_000, 10, Status::Pending)];
    for i in 1..25u32 {
        chain.push(accept(
            &pool,
            spend(
                9_500 + i,
                &[OutPoint::new(chain.last().unwrap().clone(), 0)],
                &[],
            ),
            1_000 + u64::from(i),
            10 + u64::from(i),
            Status::Pending,
        ));
    }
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
    let (s1, s2) = (
        accept(&pool, output_tx(9_700), 1_000, 10, Status::Pending),
        accept(&pool, output_tx(9_701), 1_000, 10, Status::Pending),
    );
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

    let _ = reset_walks(&pool);
    let mut edits: Vec<_> = chain[..15]
        .iter()
        .map(|h| OwnerEdit::remove(hash_key(h), pool.must_owner(h)))
        .collect();
    edits.push(strip(&chain[15], &[hash_key(&chain[14])]));
    commit_edits(&pool, edits, Vec::new()).unwrap();
    assert_eq!(reset_walks(&pool), 0);
    assert_descendants_oracle(&pool, limit, "chain prefix");

    let _ = reset_walks(&pool);
    commit_edits(
        &pool,
        vec![
            OwnerEdit::remove(hash_key(&r), pool.must_owner(&r)),
            OwnerEdit::remove(hash_key(&l), pool.must_owner(&l)),
            strip(&m, &[hash_key(&r)]),
            strip(&j, &[hash_key(&l)]),
        ],
        Vec::new(),
    )
    .unwrap();
    assert_eq!(reset_walks(&pool), 0);
    assert_descendants_oracle(&pool, limit, "diamond prefix");

    let _ = reset_walks(&pool);
    commit_edits(
        &pool,
        vec![
            OwnerEdit::remove(hash_key(&mid), pool.must_owner(&mid)),
            OwnerEdit::remove(hash_key(&leaf), pool.must_owner(&leaf)),
        ],
        Vec::new(),
    )
    .unwrap();
    assert!(reset_walks(&pool) > 0);
    assert_descendants_oracle(&pool, limit, "non-closed removal");

    let _ = reset_walks(&pool);
    commit_edits(
        &pool,
        chain[15..]
            .iter()
            .map(|h| OwnerEdit::remove(hash_key(h), pool.must_owner(h)))
            .collect(),
        Vec::new(),
    )
    .unwrap();
    assert_eq!(reset_walks(&pool), 0);
    assert_descendants_oracle(&pool, limit, "remaining chain");

    // 2. Full-pool eviction & RBF EditBatch::Many reuse precomputed candidate ancestors.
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
    let sz = |t: &ckb_types::core::TransactionView| t.data().serialized_size_in_block();
    let max_size = (sz(&parent_tx) + sz(&victim_tx) + sz(&rbf_victim_tx))
        .max(sz(&parent_tx) + sz(&evict_child_tx) + sz(&rbf_child_tx));
    let cfg = ckb_app_config::TxPoolConfig {
        max_tx_pool_size: max_size,
        min_fee_rate: ckb_types::core::FeeRate::from_u64(0),
        min_rbf_rate: ckb_types::core::FeeRate::from_u64(1_000),
        ..config()
    };
    let pool = store_with_config(&cfg);
    for (t, fee, st) in [
        (parent_tx.clone(), 20_000, Status::Proposed),
        (victim_tx.clone(), 100, Status::Pending),
        (rbf_victim_tx.clone(), 10_000, Status::Pending),
    ] {
        assert!(
            commit_admission(&pool, &entry(&pool, t, Source::Local), fee, 10, st, &cfg)
                .unwrap()
                .1
                .is_none()
        );
    }
    let _ = reset_walks(&pool);
    assert!(
        commit_admission(
            &pool,
            &entry(&pool, evict_child_tx, Source::Local),
            50_000,
            10,
            Status::Pending,
            &cfg
        )
        .unwrap()
        .1
        .is_none()
    );
    assert!(
        pool.owner_of(&victim_tx.hash())
            .is_none_or(|e| e.accepted().is_none())
            && reset_walks(&pool) == 0
    );
    assert_descendants_oracle(&pool, cfg.max_ancestors_count, "eviction");

    let _ = reset_walks(&pool);
    assert!(
        commit_admission(
            &pool,
            &entry(&pool, rbf_child_tx, Source::Local),
            100_000,
            10,
            Status::Pending,
            &cfg
        )
        .unwrap()
        .1
        .is_none()
    );
    assert!(
        pool.owner_of(&rbf_victim_tx.hash())
            .is_none_or(|e| e.accepted().is_none())
            && reset_walks(&pool) == 0
    );
    assert_eq!(
        pool.state_read()
            .descendant_count_for(&hash_key(&parent_tx.hash())),
        2
    );
    assert_descendants_oracle(&pool, cfg.max_ancestors_count, "rbf");
}

#[test]
fn high_fanout_shared_parent_confirmation_invalidates_then_preserves_ranks() {
    let multi_output_tx = |version: u32, outputs: usize| {
        let mut b = TransactionBuilder::default().version(version);
        for _ in 0..outputs {
            b = b
                .output(CellOutput::default())
                .output_data(Bytes::new().pack());
        }
        b.build()
    };
    let (pool, limit) = (store(), config().max_ancestors_count);
    let (p1_tx, p2_tx) = (multi_output_tx(7210, 6), multi_output_tx(7211, 6));
    assert_eq!((p1_tx.outputs().len(), p2_tx.outputs().len()), (6, 6));
    let (p1, p2) = (
        accept(&pool, p1_tx, 100, 100, Status::Pending),
        accept(&pool, p2_tx, 200, 100, Status::Pending),
    );
    let children: Vec<_> = (0..6u32)
        .map(|i| {
            accept(
                &pool,
                spend(
                    7220 + i,
                    &[OutPoint::new(p1.clone(), i), OutPoint::new(p2.clone(), i)],
                    &[],
                ),
                300 + u64::from(i) * 50,
                100,
                Status::Pending,
            )
        })
        .collect();
    let refs: Vec<&Byte32> = children.iter().collect();

    let _ = pool.ranked_detail(&children[0], limit).unwrap();
    confirm_parent_for_children(&pool, &p1, &children);
    assert!(pool.state_read().unproposed_ranks(limit).is_none());
    assert_ranks_match_cold(&pool, &refs, limit);

    let _ = pool.ranked_detail(&children[0], limit).unwrap();
    confirm_parent_for_children(&pool, &p2, &children);
    assert!(pool.state_read().unproposed_ranks(limit).is_some());
    assert_ranks_match_cold(&pool, &refs, limit);
}
