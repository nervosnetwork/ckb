//! Independent full-graph eviction oracle cross-checking `eviction::select_victims`
//! and `AuthorityState::eviction_bounds`.

use super::*;
use crate::util::{FastHashMap, FastHashSet};
use crate::{
    core::{
        entry::{Phase, Status, hash_key},
        ranks::{EvictionKey, EvictionRank},
    },
    policy::eviction,
    tests::common::{
        self,
        store::{delete, replace, store},
        txs::spend,
    },
};
use ckb_snapshot::Snapshot;
use ckb_types::{
    core::Capacity,
    packed::{Byte32, OutPoint},
    prelude::Pack,
};
use std::collections::{BTreeMap, BTreeSet};

impl EvictionRank {
    pub(crate) fn for_accepted(
        value: &Accepted,
        status: Status,
        descendants: Aggregate,
        arrival: u64,
        hash: &Byte32,
    ) -> Self {
        EvictionKey::new(value, arrival, hash_key(hash))
            .at_status(status)
            .with_descendants(descendants)
    }
}

type Members = BTreeMap<Byte32, Arc<Entry>>;

fn to_byte32_set(set: &FastHashSet<[u8; 32]>) -> BTreeSet<Byte32> {
    set.iter().map(Byte32::from).collect()
}
fn to_key_set(set: &BTreeSet<Byte32>) -> FastHashSet<[u8; 32]> {
    set.iter().map(hash_key).collect()
}
fn fast_key_set<const N: usize>(items: [[u8; 32]; N]) -> FastHashSet<[u8; 32]> {
    items.into_iter().collect()
}
fn items_excess(items: usize) -> Amount {
    Amount {
        items,
        ..Amount::default()
    }
}
fn members_of(pool: &Store) -> Members {
    pool.capture_accepted()
        .owners
        .into_iter()
        .map(|o| (o.hash(), o))
        .collect()
}

fn ranked_member(store: &Store, nonce: u32, fee: u64, parents: &[Byte32]) -> Arc<Entry> {
    let deps: Vec<_> = parents
        .iter()
        .map(|h| OutPoint::new(h.clone(), 0))
        .collect();
    let hash = common::policy::accept_spec(
        store,
        spend(nonce, &[], &deps),
        common::store::AcceptSpec::new(fee, 1)
            .status(Status::Pending)
            .size(100),
    );
    store.must_owner(&hash)
}

fn select_victims_simple(
    pool: &Store,
    candidate: &Arc<Entry>,
    ancestors: &FastHashSet<[u8; 32]>,
    late_descendants: &FastHashSet<[u8; 32]>,
    removed: &mut FastHashSet<[u8; 32]>,
    excess: Amount,
) -> Result<Option<EvictionKey>, Error> {
    let empty_late = FastHashMap::default();
    let state = pool.state_read();
    let acc = candidate.accepted().unwrap();
    eviction::select_victims(
        &state,
        eviction::EvictionCandidate {
            entry: candidate,
            status: acc.status(&candidate.transaction, &state.snapshot),
            own: Aggregate::one(acc),
            ancestors,
        },
        &empty_late,
        late_descendants,
        removed,
        excess,
    )
}

fn select_items(
    pool: &Store,
    candidate: &Arc<Entry>,
    items: usize,
) -> Result<BTreeSet<Byte32>, Error> {
    let mut removed = FastHashSet::default();
    select_victims_simple(
        pool,
        candidate,
        &fast_key_set([candidate.hash_bytes()]),
        &FastHashSet::default(),
        &mut removed,
        items_excess(items),
    )?;
    Ok(to_byte32_set(&removed))
}

/// Independent brute-force eviction oracle ignoring `eviction_bounds` and
/// production `EvictionRank`/`Aggregate` helpers completely.
fn reference_trim(
    virtual_owners: &Members,
    snapshot: &Snapshot,
    candidate: &Entry,
    candidate_ancestors: &BTreeSet<Byte32>,
    late_descendants: &BTreeSet<Byte32>,
    initial_removed: &BTreeSet<Byte32>,
    mut excess: Amount,
) -> Result<BTreeSet<Byte32>, Error> {
    use ckb_types::core::{FeeRate, tx_pool::get_transaction_weight};

    let rate_of = |fee_u128: u128, bytes: usize, cycles: u64| {
        let cap = Capacity::shannons(fee_u128.min(u128::from(u64::MAX)) as u64);
        FeeRate::calculate(cap, get_transaction_weight(bytes, cycles))
    };

    let mut removed = initial_removed.clone();
    let mut remaining: Members = virtual_owners
        .iter()
        .filter(|(h, _)| !removed.contains(*h))
        .map(|(h, o)| (h.clone(), Arc::clone(o)))
        .collect();
    remaining.insert(candidate.hash(), Arc::new(candidate.clone()));
    let cand_acc = candidate.accepted().unwrap();
    let candidate_rate = rate_of(
        u128::from(cand_acc.fee.as_u64()),
        cand_acc.size,
        cand_acc.scripts.cycles(),
    );

    while excess != Amount::default() {
        let mut children: BTreeMap<Byte32, Vec<Byte32>> = BTreeMap::new();
        for (hash, entry) in &remaining {
            for &parent in &entry.accepted().unwrap().parents {
                let p = Byte32::new(parent);
                if remaining.contains_key(&p) {
                    children.entry(p).or_default().push(hash.clone());
                }
            }
        }
        let mut best_rank: Option<(u8, FeeRate, usize, u64, [u8; 32])> = None;
        let mut best_family: Option<Vec<Byte32>> = None;
        for (hash, entry) in &remaining {
            let (mut family, mut seen, mut stack) =
                (Vec::new(), BTreeSet::new(), vec![hash.clone()]);
            while let Some(cur) = stack.pop() {
                if seen.insert(cur.clone()) {
                    family.push(cur.clone());
                    if let Some(kids) = children.get(&cur) {
                        stack.extend(kids.iter().cloned());
                    }
                }
            }
            let protected = candidate_ancestors.contains(hash);
            if !protected {
                let touched: BTreeSet<_> = removed
                    .iter()
                    .chain(late_descendants)
                    .chain(&family)
                    .cloned()
                    .collect();
                if touched.len() > MAX_POOL_MUTATION_CANDIDATES {
                    continue;
                }
            }
            let (mut count, mut bytes, mut cycles, mut fee) = (0usize, 0usize, 0u64, 0u128);
            for m in &family {
                let acc = remaining[m].accepted().unwrap();
                count = count.checked_add(1).unwrap();
                bytes = bytes.checked_add(acc.size).unwrap();
                cycles = cycles.checked_add(acc.scripts.cycles()).unwrap();
                fee = fee.checked_add(u128::from(acc.fee.as_u64())).unwrap();
            }
            let value = accepted(entry)?;
            let status_band = match value.status(&entry.transaction, snapshot) {
                Status::Pending => 0u8,
                Status::Gap => 1u8,
                Status::Proposed => 2u8,
            };
            let own_rate = rate_of(
                u128::from(value.fee.as_u64()),
                value.size,
                value.scripts.cycles(),
            );
            let desc_rate = rate_of(fee, bytes, cycles);
            let rank = (
                status_band,
                own_rate.max(desc_rate),
                count,
                entry.arrival,
                hash_key(hash),
            );
            if best_rank.is_none_or(|best| rank < best) {
                best_rank = Some(rank);
                best_family = (!protected).then_some(family);
            }
        }
        let Some(family) = best_family else {
            return Err(Reject::Full(format!(
                "the fee_rate for this transaction is: {candidate_rate}"
            ))
            .into());
        };
        for hash in family {
            let entry = remaining.remove(&hash).unwrap();
            excess = excess.positive_difference(entry.charge());
            removed.insert(hash);
        }
    }
    Ok(removed)
}

fn candidate_ancestors_in(store: &Store, candidate: &Entry) -> BTreeSet<Byte32> {
    let state = store.state_read();
    let mut seen = BTreeSet::from([candidate.hash()]);
    let mut stack: Vec<_> = candidate
        .accepted()
        .unwrap()
        .parents
        .iter()
        .copied()
        .map(Byte32::new)
        .collect();
    while let Some(cur) = stack.pop() {
        if seen.insert(cur.clone())
            && let Some(acc) = state.owner(&hash_key(&cur)).and_then(|o| o.accepted())
        {
            stack.extend(acc.parents.iter().copied().map(Byte32::new));
        }
    }
    seen
}

#[test]
fn select_victims_evicts_shared_family_skips_proposed_root_and_tracks_bounds() {
    let pool = store();
    let root = common::policy::accept_unforced(&pool, common::txs::output_tx(10630), 0, 1);
    let point = OutPoint::new(root.clone(), 0);
    let left = pool.accept_fee(
        spend(10631, &[], std::slice::from_ref(&point)),
        100,
        Status::Pending,
    );
    let right = pool.accept_fee(spend(10632, &[], &[point]), 100, Status::Pending);
    let join = pool.accept_fee(
        spend(
            10633,
            &[],
            &[
                OutPoint::new(left.clone(), 0),
                OutPoint::new(right.clone(), 0),
            ],
        ),
        100,
        Status::Pending,
    );
    let _indep = pool.accept_fee(common::txs::tx(10634), 10_000, Status::Pending);
    let candidate = ranked_member(&store(), 10635, 100_000, &[]);

    assert_eq!(
        select_items(&pool, &candidate, 4).unwrap(),
        BTreeSet::from([root.clone(), left, right, join])
    );

    // Promoting root via live proposals skips it and matches the brute-force oracle.
    let root_proposal = pool.must_owner(&root).proposal();
    common::store::install_proposals(
        &pool,
        ckb_proposal_table::ProposalView::new([], [root_proposal]),
    );
    let snapshot = pool.snapshot().1;
    let removed = select_items(&pool, &candidate, 4).unwrap();
    let expected = reference_trim(
        &members_of(&pool),
        &snapshot,
        &candidate,
        &BTreeSet::from([candidate.hash()]),
        &BTreeSet::new(),
        &BTreeSet::new(),
        items_excess(4),
    )
    .unwrap();
    assert!(removed == expected && removed.len() == 4 && !removed.contains(&root));

    // Eviction bounds follow repricing and deletion.
    let bpool = store();
    let low = ranked_member(&bpool, 12_100, 10, &[]);
    let high = ranked_member(&bpool, 12_101, 100, &[]);
    let keys = || {
        bpool
            .state_read()
            .eviction_bounds
            .iter()
            .copied()
            .collect::<Vec<_>>()
    };
    let key = |e: &Entry| EvictionKey::new(e.accepted().unwrap(), e.arrival, e.hash_bytes());
    assert_eq!(keys(), [key(&low), key(&high)]);
    let mut repriced = low.accepted().unwrap().clone();
    repriced.fee = Capacity::shannons(200);
    let repriced = replace(&bpool, low, Phase::Accepted(repriced));
    assert_eq!(keys(), [key(&high), key(&repriced)]);
    delete(&bpool, high).unwrap();
    assert_eq!(keys(), [key(&repriced)]);
}

#[test]
fn eviction_accounts_for_replacements_statuses_and_mutation_limits() {
    use Status::{Gap, Pending, Proposed};

    let pool = store();
    let proposed = pool.accept_status(common::txs::output_tx(10650), Proposed);
    let gap = pool.accept_fee(common::txs::output_tx(10651), 10, Gap);
    let pending = pool.accept_fee(common::txs::output_tx(10652), 100, Pending);
    let later = pool.accept_fee(common::txs::output_tx(10653), 200, Pending);
    let select = |status, count, replaced: &[&Byte32]| {
        let scratch = store();
        let hash = scratch.accept_fee(common::txs::output_tx(10654), 1000, status);
        let cand = scratch.must_owner(&hash);
        let mut removed = replaced.iter().map(|h| hash_key(h)).collect();
        let start = select_victims_simple(
            &pool,
            &cand,
            &fast_key_set([cand.hash_bytes()]),
            &FastHashSet::default(),
            &mut removed,
            items_excess(count),
        )?;
        Ok::<_, Error>((to_byte32_set(&removed), start.map(|k| k.hash)))
    };

    let (victims, start) = select(Pending, 1, &[&pending]).unwrap();
    assert_eq!(
        (victims, start),
        (
            [pending.clone(), later.clone()].into(),
            Some(hash_key(&pending))
        )
    );
    assert_eq!(
        select(Proposed, 3, &[]).unwrap().0,
        [pending.clone(), later.clone(), gap.clone()].into()
    );
    assert!(matches!(
        select(Gap, 2, &[&pending, &later]),
        Err(Error::Rejected(Reject::Full(_)))
    ));
    assert!(matches!(
        select(Pending, 1, &[&pending, &later]),
        Err(Error::Rejected(Reject::Full(_)))
    ));
    assert_eq!(
        select(Proposed, 1, &[&pending, &later, &gap]).unwrap().0,
        [pending, later, gap, proposed].into()
    );
    assert_eq!(pool.capture_accepted().owners.len(), 4);

    // Replacement victims share MAX_POOL_MUTATION_CANDIDATES with capacity victims.
    let pool = store();
    let mut removed: FastHashSet<[u8; 32]> = (0..MAX_POOL_MUTATION_CANDIDATES - 1)
        .map(|n| hash_key(&pool.accept_fee(common::txs::tx(11_000 + n as u32), 10_000, Pending)))
        .collect();
    for (n, f) in [(11_200, 1), (11_201, 2)] {
        pool.accept_fee(common::txs::tx(n), f, Pending);
    }
    let cand = ranked_member(&store(), 11_202, 100_000, &[]);
    assert!(matches!(
        select_victims_simple(
            &pool,
            &cand,
            &fast_key_set([cand.hash_bytes()]),
            &FastHashSet::default(),
            &mut removed,
            items_excess(2)
        ),
        Err(Error::Rejected(Reject::Full(_)))
    ));

    // Skipped over-limit root is never reselected after descendant eviction.
    let pool = store();
    let a = ranked_member(&pool, 10700, 50, &[]);
    let b = ranked_member(&pool, 10701, 1, &[a.hash()]);
    let c = ranked_member(&pool, 10702, 2, &[b.hash()]);
    let cand = ranked_member(&store(), 10703, 1000, &[]);
    let mut removed: FastHashSet<[u8; 32]> = (0..MAX_POOL_MUTATION_CANDIDATES - 1)
        .map(|i| {
            let mut k = [0xee; 32];
            k[..8].copy_from_slice(&(i as u64).to_le_bytes());
            k
        })
        .collect();
    select_victims_simple(
        &pool,
        &cand,
        &fast_key_set([cand.hash_bytes()]),
        &FastHashSet::default(),
        &mut removed,
        items_excess(1),
    )
    .unwrap();
    assert!(
        removed.contains(&c.hash_bytes())
            && !removed.contains(&b.hash_bytes())
            && !removed.contains(&a.hash_bytes())
    );
}

#[test]
fn select_victims_matches_reference_oracle_for_shared_ancestors_diamonds_and_fanout() {
    // 1. Leaf with shared-ancestor diamond across fee/replacement/count sweep.
    let pool = store();
    let root = pool.accept_fee(common::txs::output_tx(10640), 0, Status::Pending);
    let ro = OutPoint::new(root.clone(), 0);
    let parents: Vec<_> = [10641, 10642]
        .into_iter()
        .map(|n| {
            OutPoint::new(
                pool.accept_fee(
                    spend(n, &[], std::slice::from_ref(&ro)),
                    100,
                    Status::Pending,
                ),
                0,
            )
        })
        .collect();
    let first = pool.accept_fee(common::txs::tx(10643), 1000, Status::Pending);
    pool.accept_fee(common::txs::tx(10644), 2000, Status::Pending);
    let sibling = pool.accept_fee(spend(10646, &[], &parents), 100_000, Status::Pending);
    let raw = common::store::entry(&pool, spend(10645, &[], &parents), Source::Local);
    let incumbents = members_of(&pool);
    let snapshot = pool.snapshot().1;
    let mut decisions = (0, 0);
    for fee in (0..=100_000).step_by(2500) {
        let verified = common::store::verification_fixture(&pool, &raw, fee, 1, Status::Pending);
        let candidate = raw.with_phase(Phase::Accepted(Accepted {
            resolution: crate::core::entry::AcceptedResolution::from_resolved(
                &verified.resolved().transaction,
            ),
            scripts: verified.scripts(),
            fee: verified.resolved().fee,
            size: verified.serialized_size(),
            timestamp: verified.timestamp(),
            parents: parents.iter().map(|p| hash_key(&p.tx_hash())).collect(),
            context_sensitive: false,
            forced_status: Some(Status::Pending),
        }));
        let ancestors = candidate_ancestors_in(&pool, &candidate);
        assert!(ancestors.len() == 4 && ancestors.contains(&root));
        let ancestors_keys = to_key_set(&ancestors);
        for replaced in [
            BTreeSet::new(),
            BTreeSet::from([first.clone()]),
            BTreeSet::from([sibling.clone()]),
        ] {
            for count in [1, 2] {
                let excess = items_excess(count);
                let mut actual_removed = to_key_set(&replaced);
                let actual = select_victims_simple(
                    &pool,
                    &candidate,
                    &ancestors_keys,
                    &FastHashSet::default(),
                    &mut actual_removed,
                    excess,
                );
                let expected = reference_trim(
                    &incumbents,
                    &snapshot,
                    &candidate,
                    &ancestors,
                    &BTreeSet::new(),
                    &replaced,
                    excess,
                );
                match (actual, expected) {
                    (Ok(_), Ok(exp)) => {
                        let got = to_byte32_set(&actual_removed);
                        assert!(
                            got == exp && got.is_disjoint(&ancestors),
                            "fee={fee} count={count}"
                        );
                        decisions.0 += 1;
                    }
                    (
                        Err(Error::Rejected(Reject::Full(a))),
                        Err(Error::Rejected(Reject::Full(b))),
                    ) => {
                        assert_eq!(a, b);
                        decisions.1 += 1;
                    }
                    other => panic!("fee={fee} count={count}: {other:?}"),
                }
            }
        }
    }
    assert!(decisions.0 > 0 && decisions.1 > 0);

    // 2. Protected diamond + 32-leaf fanout under protected ancestor `root`.
    let pool = store();
    let root = ranked_member(&pool, 11000, 10, &[]);
    let left = ranked_member(&pool, 11001, 20, &[root.hash()]);
    let right = ranked_member(&pool, 11002, 25, &[root.hash()]);
    let join = ranked_member(&pool, 11003, 5, &[left.hash(), right.hash()]);
    for i in 0..32u32 {
        ranked_member(&pool, 11010 + i, 15 + u64::from(i), &[root.hash()]);
    }
    let victim_low = ranked_member(&pool, 11100, 3, &[]);
    let victim_mid = ranked_member(&pool, 11101, 8, &[]);
    let cand = ranked_member(&store(), 11200, 50_000, &[root.hash()]);
    {
        let st = pool.state_read();
        assert_eq!(
            st.descendant_aggregate(&root.hash_bytes()).unwrap().count,
            36
        );
        assert_eq!(
            st.descendant_aggregate(&left.hash_bytes()).unwrap().count,
            2
        );
        assert_eq!(
            st.descendant_aggregate(&right.hash_bytes()).unwrap().count,
            2
        );
        assert_eq!(
            st.descendant_aggregate(&join.hash_bytes()).unwrap().count,
            1
        );
    }
    let mut actual = FastHashSet::default();
    select_victims_simple(
        &pool,
        &cand,
        &fast_key_set([root.hash_bytes()]),
        &FastHashSet::default(),
        &mut actual,
        items_excess(4),
    )
    .unwrap();
    let expected = reference_trim(
        &members_of(&pool),
        &pool.snapshot().1,
        &cand,
        &BTreeSet::from([root.hash()]),
        &BTreeSet::new(),
        &BTreeSet::new(),
        items_excess(4),
    )
    .unwrap();
    assert_eq!(to_byte32_set(&actual), expected);
    assert!(
        actual.contains(&victim_low.hash_bytes())
            && actual.contains(&victim_mid.hash_bytes())
            && actual.contains(&join.hash_bytes())
            && !actual.contains(&root.hash_bytes())
    );
}

#[test]
fn trim_rounds_update_shared_ancestor_cover_all_excess_coordinates_and_reject_cleanly() {
    let pool = store();
    let a = ranked_member(&pool, 10600, 0, &[]);
    let b = ranked_member(&pool, 10601, 1, &[a.hash()]);
    let c = ranked_member(&pool, 10602, 9, &[b.hash()]);
    let _d = ranked_member(&pool, 10603, 100, &[a.hash()]);
    let e = ranked_member(&pool, 10604, 45, &[]);
    let cand = ranked_member(&store(), 10605, 1000, &[]);

    // 1. Removing b+c lifts a's remaining rate above e (45).
    assert_eq!(
        select_items(&pool, &cand, 3).unwrap(),
        BTreeSet::from([b.hash(), c.hash(), e.hash()])
    );

    // 2. Serialized excess beyond b+c continues to e.
    let bc_ser = b.charge().serialized + c.charge().serialized;
    let mut removed = FastHashSet::default();
    select_victims_simple(
        &pool,
        &cand,
        &fast_key_set([cand.hash_bytes()]),
        &FastHashSet::default(),
        &mut removed,
        Amount {
            items: 1,
            serialized: bc_ser + 1,
            ..Amount::default()
        },
    )
    .unwrap();
    assert_eq!(
        to_byte32_set(&removed),
        BTreeSet::from([b.hash(), c.hash(), e.hash()])
    );

    // 3. Impossible excess rejects cleanly without mutating live pool.
    assert!(matches!(
        select_items(&pool, &cand, 6),
        Err(Error::Rejected(Reject::Full(_)))
    ));
    assert_eq!(pool.capture_accepted().owners.len(), 5);
}

#[test]
fn late_parent_eviction_lifts_candidate_rank_and_refunds_projected_child_charge() {
    // 1. Existing high-fee late child lifts candidate's rank above cheaper singleton.
    let pool = store();
    let low = ranked_member(&pool, 10800, 5, &[]);
    let cand = ranked_member(&store(), 10801, 1, &[]);
    let late_child = ranked_member(&pool, 10802, 50_000, &[cand.hash()]);
    let mut removed = FastHashSet::default();
    select_victims_simple(
        &pool,
        &cand,
        &fast_key_set([cand.hash_bytes()]),
        &fast_key_set([late_child.hash_bytes()]),
        &mut removed,
        items_excess(1),
    )
    .unwrap();
    assert_eq!(to_byte32_set(&removed), BTreeSet::from([low.hash()]));

    // 2. Evicting a late child refunds its projected +160B parent-edge charge without over-evicting unrelated tx.
    let cfg = common::txs::config();
    let snapshot = common::txs::chain_snapshot();
    let late_parent_tx = common::txs::output_tx(10900)
        .as_advanced_builder()
        .set_outputs_data(vec![ckb_types::bytes::Bytes::from(vec![0u8; 2048]).pack()])
        .build();
    let late_child_tx = spend(10901, &[], &[OutPoint::new(late_parent_tx.hash(), 0)]);
    let unrelated_tx = common::txs::tx(10902);

    let scratch = store();
    let p_ch = scratch
        .must_owner(&scratch.accept_fee(late_parent_tx.clone(), 10_000, Status::Pending))
        .charge();
    let u_ch = scratch
        .must_owner(&scratch.accept_fee(unrelated_tx.clone(), 500, Status::Pending))
        .charge();
    let c_with_p = scratch
        .must_owner(&scratch.accept_fee(late_child_tx.clone(), 10, Status::Pending))
        .charge();
    let solo = store();
    let c_solo = solo
        .must_owner(&solo.accept_fee(late_child_tx.clone(), 10, Status::Pending))
        .charge();
    assert!(c_with_p.bytes > c_solo.bytes);

    let exact_budget = p_ch.bytes + u_ch.bytes;
    assert!(c_solo.bytes + u_ch.bytes <= exact_budget);
    let mut limits = crate::core::limits::Limits::new(&cfg, snapshot.consensus()).unwrap();
    limits.accepted.bytes = exact_budget;
    let pool = Store::with_limits(snapshot, &cfg, limits).unwrap();
    let child_hash = pool.accept_fee(late_child_tx, 10, Status::Pending);
    let unrelated_hash = pool.accept_fee(unrelated_tx, 500, Status::Pending);
    let parent_cand = common::store::entry(&pool, late_parent_tx, Source::Local);
    let parent_hash = parent_cand.hash();
    assert!(
        common::policy::commit_admission(&pool, &parent_cand, 10_000, 1, Status::Pending, &cfg)
            .unwrap()
            .1
            .is_none()
    );
    assert_eq!(
        common::store::accepted_hashes(&pool),
        BTreeSet::from([parent_hash, unrelated_hash])
    );
    assert!(
        pool.owner_of(&child_hash)
            .is_none_or(|e| e.accepted().is_none())
    );
    assert_eq!(pool.accepted_usage().bytes, exact_budget);
    assert!(!pool.is_faulted());
}

#[test]
fn shared_candidate_family_matches_oracle_across_overlapping_ancestors_rbf_and_late_evictions() {
    // Two discriminating scenarios verifying `family(A) = exclusive(A) + shared`
    // against the independent full-graph `reference_trim` oracle:
    //
    // Scenario 1 (high-fee `overlap_late` + low-fee protected ancestors `a`/`b`):
    //   With `rbf_under_a` removed initially, `shared = {cand(100), overlap_late(170), pure_late(90)}`
    //   has rate 120.0 while `exclusive(a) = {a(10), other_under_a(10)}` has rate 10.0.
    //   True `family(a)` rate = 380/5 = 76.0 (strictly between `u_mid_a(65)` and
    //   `u_mid_b(85)`), whereas omitting `+ shared` yields 10.0 (< 65) and
    //   double-counting `overlap_late` yields 91.7 (> 85). Once `other_under_a`
    //   and `other_under_b` are evicted, `family(a)` climbs to 370/4 = 92.5 (> 85, < 120).
    //
    // Scenario 2 (low-fee `overlap_late(5)` evicted mid-run):
    //   Evicting `overlap_late` subtracts from `shared` in O(1), lifting both
    //   `cand` and protected ancestors `a`/`b` across competing `u_mid` txs.
    for (scenario, overlap_fee, pure_fee, mid_a_fee, mid_b_fee) in [
        (
            "high_overlap_discriminates_shared_and_dedup",
            170,
            90,
            65,
            85,
        ),
        ("low_overlap_evicted_mid_run_updates_shared", 5, 110, 45, 70),
    ] {
        let pool = store();
        let a = ranked_member(&pool, 11_000, 10, &[]);
        let b = ranked_member(&pool, 11_001, 10, &[]);
        let overlap_late = ranked_member(&pool, 11_002, overlap_fee, &[a.hash()]);
        let pure_late = ranked_member(&pool, 11_003, pure_fee, &[]);
        let rbf_under_a = ranked_member(&pool, 11_004, 20, &[a.hash()]);
        let _other_under_a = ranked_member(&pool, 11_005, 10, &[a.hash()]);
        let _other_under_b = ranked_member(&pool, 11_006, 10, &[b.hash()]);
        let _u_low = ranked_member(&pool, 11_007, 4, &[]);
        let _u_mid_a = ranked_member(&pool, 11_008, mid_a_fee, &[]);
        let _u_mid_b = ranked_member(&pool, 11_009, mid_b_fee, &[]);
        let _u_high = ranked_member(&pool, 11_010, 120, &[]);

        // Patch `a` and `b` directly into `cand.accepted().parents` so
        // `reference_trim` sees the exact connected ancestor graph `{a, b} -> cand -> L`.
        let raw_cand = ranked_member(&store(), 11_011, 100, &[a.hash(), b.hash()]);
        let mut cand_acc = raw_cand.accepted().unwrap().clone();
        cand_acc.parents.insert(a.hash_bytes());
        cand_acc.parents.insert(b.hash_bytes());
        let cand = raw_cand.with_phase(Phase::Accepted(cand_acc));
        assert!(cand.accepted().unwrap().parents.contains(&a.hash_bytes()));
        assert!(cand.accepted().unwrap().parents.contains(&b.hash_bytes()));

        let protected = fast_key_set([cand.hash_bytes(), a.hash_bytes(), b.hash_bytes()]);
        let late = fast_key_set([
            overlap_late.hash_bytes(),
            pure_late.hash_bytes(),
            rbf_under_a.hash_bytes(),
        ]);
        let protected_b32 = BTreeSet::from([cand.hash(), a.hash(), b.hash()]);
        let late_b32 = BTreeSet::from([overlap_late.hash(), pure_late.hash(), rbf_under_a.hash()]);

        let captured = pool.capture_accepted();
        let incumbents: Members = captured
            .owners
            .iter()
            .map(|owner| {
                let hash = owner.hash();
                if late_b32.contains(&hash) {
                    let mut acc = owner.accepted().unwrap().clone();
                    acc.parents.insert(cand.hash_bytes());
                    (hash, owner.with_phase(Phase::Accepted(acc)))
                } else {
                    (hash, Arc::clone(owner))
                }
            })
            .collect();
        let snapshot = Arc::clone(&captured.snapshot);

        let mut saw_ok = 0usize;
        let mut saw_err = 0usize;
        let mut saw_overlap_evicted = false;
        for with_rbf in [false, true] {
            for excess_items in 1..=9usize {
                let mut actual_removed = FastHashSet::default();
                let mut oracle_removed = BTreeSet::new();
                if with_rbf {
                    actual_removed.insert(rbf_under_a.hash_bytes());
                    oracle_removed.insert(rbf_under_a.hash());
                }
                let actual = select_victims_simple(
                    &pool,
                    &cand,
                    &protected,
                    &late,
                    &mut actual_removed,
                    items_excess(excess_items),
                )
                .map(|_| to_byte32_set(&actual_removed));
                let expected = reference_trim(
                    &incumbents,
                    &snapshot,
                    &cand,
                    &protected_b32,
                    &late_b32,
                    &oracle_removed,
                    items_excess(excess_items),
                );
                assert_eq!(
                    actual.is_ok(),
                    expected.is_ok(),
                    "{scenario} with_rbf={with_rbf} excess={excess_items}: ok/err mismatch"
                );
                match (actual, expected) {
                    (Ok(got), Ok(want)) => {
                        assert_eq!(
                            got, want,
                            "{scenario} with_rbf={with_rbf} excess={excess_items}: victim set mismatch"
                        );
                        if got.contains(&overlap_late.hash()) {
                            saw_overlap_evicted = true;
                        }
                        saw_ok += 1;
                    }
                    (
                        Err(Error::Rejected(Reject::Full(a_msg))),
                        Err(Error::Rejected(Reject::Full(b_msg))),
                    ) => {
                        assert_eq!(
                            a_msg, b_msg,
                            "{scenario} with_rbf={with_rbf} excess={excess_items}: rejection reason mismatch"
                        );
                        saw_err += 1;
                    }
                    other => panic!(
                        "{scenario} with_rbf={with_rbf} excess={excess_items}: outcome mismatch {other:?}"
                    ),
                }
            }
        }
        assert!(
            saw_ok > 0 && saw_err > 0,
            "{scenario}: sweep must hit both acceptance and rejection boundaries"
        );
        if overlap_fee == 5 {
            assert!(
                saw_overlap_evicted,
                "{scenario}: must exercise mid-run eviction of overlapping late descendant"
            );
        }
    }

    // Minimal 4-node counterexample specifically catching double-counted
    // overlapping late descendants after mid-run eviction of `x`:
    //   a(fee=1) -> x(fee=10), a -> cand(fee=100) -> x, u(fee=45)
    // Evicting 2 items removes `x` first; `family(a)` becomes `{a, cand}`
    // (avg 50.5 > u=45) so `u` is evicted too (wrong double-count gives 37.0 < 45).
    let pool = store();
    let a = ranked_member(&pool, 11_100, 1, &[]);
    let x = ranked_member(&pool, 11_101, 10, &[a.hash()]);
    let u = ranked_member(&pool, 11_102, 45, &[]);
    let raw_c = ranked_member(&store(), 11_103, 100, &[a.hash()]);
    let mut c_acc = raw_c.accepted().unwrap().clone();
    c_acc.parents.insert(a.hash_bytes());
    let c = raw_c.with_phase(Phase::Accepted(c_acc));
    assert!(c.accepted().unwrap().parents.contains(&a.hash_bytes()));

    let mut actual_removed = FastHashSet::default();
    select_victims_simple(
        &pool,
        &c,
        &fast_key_set([c.hash_bytes(), a.hash_bytes()]),
        &fast_key_set([x.hash_bytes()]),
        &mut actual_removed,
        items_excess(2),
    )
    .unwrap();
    let got = to_byte32_set(&actual_removed);
    assert_eq!(got, BTreeSet::from([x.hash(), u.hash()]));

    let captured = pool.capture_accepted();
    let incumbents: Members = captured
        .owners
        .iter()
        .map(|owner| {
            let h = owner.hash();
            if h == x.hash() {
                let mut acc = owner.accepted().unwrap().clone();
                acc.parents.insert(c.hash_bytes());
                (h, owner.with_phase(Phase::Accepted(acc)))
            } else {
                (h, Arc::clone(owner))
            }
        })
        .collect();
    let oracle = reference_trim(
        &incumbents,
        &captured.snapshot,
        &c,
        &BTreeSet::from([c.hash(), a.hash()]),
        &BTreeSet::from([x.hash()]),
        &BTreeSet::new(),
        items_excess(2),
    )
    .unwrap();
    assert_eq!(got, oracle);
}
