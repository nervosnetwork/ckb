use super::common::{policy::*, store::*, txs::*};
use crate::{
    callback::CallbackEvent,
    core::{
        entry::{Phase, Premises, RecoveryTriggers, Source, Status, hash_key},
        store::Store,
    },
    error::Reject,
    policy::membership,
};
use ckb_app_config::TxPoolConfig;
use ckb_types::{
    core::{Capacity, FeeRate, error::OutPointError, tx_pool::get_transaction_weight},
    packed::{Byte32, OutPoint},
};
use std::collections::BTreeSet;

fn point(byte: u8) -> OutPoint {
    fake_out(byte)
}

fn hashes(store: &Store) -> BTreeSet<Byte32> {
    accepted_hashes(store)
}

fn rbf() -> TxPoolConfig {
    rbf_config()
}

fn assert_parents_match_transactions(store: &Store) {
    let owners = store.capture_accepted().owners;
    let present: BTreeSet<[u8; 32]> = owners.iter().map(|o| o.hash_bytes()).collect();
    for owner in owners {
        let expected: BTreeSet<[u8; 32]> = owner
            .transaction
            .input_pts_iter()
            .chain(owner.transaction.cell_deps_iter().map(|d| d.out_point()))
            .map(|p| hash_key(&p.tx_hash()))
            .filter(|h| present.contains(h))
            .collect();
        assert_eq!(owner.accepted().unwrap().parents, expected);
    }
}

fn dep_or_input(nonce: u32, pt: &[OutPoint], dep: bool) -> ckb_types::core::TransactionView {
    if dep {
        spend(nonce, &[], pt)
    } else {
        spend(nonce, pt, &[])
    }
}

#[test]
fn late_input_and_cell_dep_readers_become_parents_on_producer_admission() {
    for dep in [false, true] {
        let s = store();
        let producer = entry(&s, output_tx(90_000), Source::Local);
        let child = s.accept_pending(dep_or_input(90_001, &[out(&producer.hash())], dep));
        assert_eq!(hashes(&s), BTreeSet::from([child.clone()]));
        assert_parents_match_transactions(&s);
        assert!(
            commit_admission(&s, &producer, 1, 1, Status::Pending, &config())
                .unwrap()
                .1
                .is_none()
        );
        assert_eq!(hashes(&s), BTreeSet::from([producer.hash(), child]));
        assert_parents_match_transactions(&s);
    }
}

#[test]
fn replacement_removes_the_complete_descendant_set_with_exact_ordered_effects() {
    for dep in [false, true] {
        let s = store();
        let input = point(201);
        let victim = s.accept_pending(spend(90_002, std::slice::from_ref(&input), &[]));
        let cand = entry(&s, spend(90_003, &[input], &[]), Source::Local);
        let child = s.accept_pending(dep_or_input(90_004, &[out(&victim)], dep));
        assert!(hashes(&s) == BTreeSet::from([victim.clone(), child.clone()]));
        assert!(
            s.outbox.pending_reject(&victim).is_none() && s.outbox.pending_reject(&child).is_none()
        );
        let (batch, reject) =
            commit_admission(&s, &cand, 1_000_000, 1, Status::Pending, &rbf()).unwrap();
        assert!(reject.is_none());
        let callbacks: Vec<_> = batch
            .unwrap()
            .effects()
            .iter()
            .filter_map(|e| e.callback())
            .map(|ev| match ev {
                CallbackEvent::Reject(e, _) => (e.transaction.hash(), false),
                CallbackEvent::Pending(e) => (e.transaction.hash(), true),
                CallbackEvent::Proposed(_) => panic!("pending admission must stay pending"),
            })
            .collect();
        assert_eq!(
            callbacks,
            vec![(child, false), (victim, false), (cand.hash(), true)]
        );
        assert_eq!(hashes(&s), BTreeSet::from([cand.hash()]));
        assert_parents_match_transactions(&s);
    }
}

#[test]
fn replacement_counts_shared_descendants_once_and_accepts_the_exact_fee_boundary() {
    let (s, cfg) = (store(), rbf());
    let (x, y) = (point(2), point(3));
    let (a, b) = (
        spend(3, std::slice::from_ref(&x), &[]),
        spend(4, std::slice::from_ref(&y), &[]),
    );
    let (ah, bh) = (
        s.accept_fee(a.clone(), 1000, Status::Pending),
        s.accept_fee(b.clone(), 2000, Status::Pending),
    );
    let ch = s.accept_fee(spend_in(5, &[&a.hash(), &b.hash()]), 3000, Status::Pending);
    let cand = entry(&s, spend(6, &[x, y], &[]), Source::Local);
    let fee = 6000 + cand.transaction.data().serialized_size_in_block() as u64;
    assert!(matches!(
        commit_admission(&s, &cand, fee - 1, 1, Status::Pending, &cfg)
            .unwrap()
            .1,
        Some(Reject::RBFRejected(_))
    ));
    assert!(hashes(&s) == BTreeSet::from([ah.clone(), bh.clone(), ch.clone()]) && !s.is_faulted());
    assert!(
        commit_admission(&s, &cand, fee, 1, Status::Pending, &cfg)
            .unwrap()
            .1
            .is_none()
    );
    assert_eq!(hashes(&s), BTreeSet::from([cand.hash()]));
    assert!(
        [ah, bh, ch]
            .iter()
            .all(|h| s.owner_of(h).is_none_or(|e| e.accepted().is_none()))
            && !s.is_faulted()
    );
}

#[test]
fn replacement_checks_late_descendant_limits_after_removing_overlapping_victims() {
    for parent_count in [2, 3] {
        let s = store();
        let cfg = TxPoolConfig {
            max_ancestors_count: 4,
            ..rbf()
        };
        let roots: Vec<_> = (90_400..90_404)
            .map(|n| s.accept_pending(output_tx(n)))
            .collect();
        let input = point(206);
        let parents: Vec<_> = roots[1..=parent_count].iter().map(out).collect();
        let cand = entry(
            &s,
            spend(90_404, std::slice::from_ref(&input), &parents),
            Source::Local,
        );
        let victim = s.accept_pending(spend(
            90_405,
            &[input],
            &[OutPoint::new(roots[0].clone(), 0)],
        ));
        let child = s.accept_pending(spend_dep(90_406, &[&cand.hash()]));
        let desc = s.accept_pending(spend_dep(90_407, &[&victim, &child]));
        let (before, charged) = (s.capture_accepted().owners, s.accepted_usage());
        assert_parents_match_transactions(&s);
        let (_, reject) = commit_admission(&s, &cand, 1_000_000, 1, Status::Pending, &cfg).unwrap();
        if parent_count == 2 {
            assert!(reject.is_none());
            assert_eq!(
                hashes(&s),
                roots
                    .into_iter()
                    .chain([cand.hash(), child.clone()])
                    .collect()
            );
            assert!(
                s.outbox.pending_reject(&victim).is_some()
                    && s.outbox.pending_reject(&desc).is_some()
            );
            let captured = s.capture_accepted();
            let totals = super::oracle::reference_totals_iter(
                captured.owners.iter(),
                cfg.max_ancestors_count,
            );
            assert_eq!(
                (
                    totals[&cand.hash_bytes()].ancestors.count,
                    totals[&hash_key(&child)].ancestors.count
                ),
                (3, 4)
            );
        } else {
            assert!(matches!(
                reject,
                Some(Reject::ExceededMaximumAncestorsCount)
            ));
            assert_eq!(hashes(&s), before.iter().map(|o| o.hash()).collect());
            assert!(
                s.accepted_usage() == charged
                    && s.outbox.pending_reject(&victim).is_none()
                    && s.outbox.pending_reject(&desc).is_none()
            );
            assert!(
                before
                    .iter()
                    .all(|o| std::sync::Arc::ptr_eq(o, &s.must_owner(&o.hash())))
            );
        }
        assert_parents_match_transactions(&s);
    }
}

#[test]
fn replacement_forbids_unrelated_unconfirmed_input_and_succeeds_after_incumbent_removal() {
    // 1. Cannot add an unrelated unconfirmed input during RBF.
    let s = store();
    let input = point(4);
    let parent = output_tx(7);
    s.accept_pending(parent.clone());
    let old = s.accept_pending(spend(8, std::slice::from_ref(&input), &[]));
    let before = hashes(&s);
    let cand = entry(
        &s,
        spend(9, &[input, out(&parent.hash())], &[]),
        Source::Local,
    );
    assert!(matches!(
        commit_admission(&s, &cand, 1_000_000, 1, Status::Pending, &rbf())
            .unwrap()
            .1,
        Some(Reject::RBFRejected(_))
    ));
    assert!(hashes(&s) == before && hashes(&s).contains(&old));

    // 2. Succeeds cleanly once conflicting incumbent is removed.
    let s = store();
    let input = point(5);
    let old = s.accept_fee(
        spend(10, std::slice::from_ref(&input), &[]),
        10_000,
        Status::Pending,
    );
    let cand = entry(&s, spend(11, &[input], &[]), Source::Local);
    assert!(
        commit_admission(&s, &cand, 1, 1, Status::Pending, &rbf())
            .unwrap()
            .1
            .is_some()
    );
    membership::commit_removal(&s, &s.must_owner(&old), &config(), None).unwrap();
    assert!(
        commit_admission(&s, &cand, 1, 1, Status::Pending, &rbf())
            .unwrap()
            .1
            .is_none()
    );
    assert_eq!(hashes(&s), BTreeSet::from([cand.hash()]));
}

#[test]
fn virtual_capacity_counts_replaced_hash_once_and_pressure_evicts_by_fee_policy() {
    // 1. Re-admitting an already-accepted hash rejects as Duplicated without changing usage,
    //    while a same-size RBF replacement counts its replaced incumbent once under a full pool.
    let shared_in = fake_out(0x90);
    let t = spend(90_020, std::slice::from_ref(&shared_in), &[]);
    let t_rbf = spend(90_021, &[shared_in], &[]);
    assert_eq!(
        t.data().serialized_size_in_block(),
        t_rbf.data().serialized_size_in_block()
    );
    let cfg = TxPoolConfig {
        max_tx_pool_size: t.data().serialized_size_in_block(),
        min_rbf_rate: FeeRate::from_u64(1_000),
        ..config()
    };
    let s = store_with_config(&cfg);
    let h = s.accept_fee(t.clone(), 1000, Status::Pending);
    let before = s.accepted_usage();
    assert!(matches!(
        commit_admission(
            &s,
            &entry(&s, t, Source::Local),
            1000,
            1,
            Status::Pending,
            &cfg
        )
        .unwrap()
        .1,
        Some(Reject::Duplicated(ref dup)) if *dup == h
    ));
    assert!(hashes(&s) == BTreeSet::from([h]) && s.accepted_usage() == before);
    assert!(
        commit_admission(
            &s,
            &entry(&s, t_rbf.clone(), Source::Local),
            10_000,
            1,
            Status::Pending,
            &cfg
        )
        .unwrap()
        .1
        .is_none()
    );
    assert!(hashes(&s) == BTreeSet::from([t_rbf.hash()]) && s.accepted_usage() == before);

    // 2. Capacity pressure evicts lower fee or rejects atomically.
    for (incumbent_fee, cand_fee, evicts) in [(1000, 1, false), (1, 1000, true)] {
        let incumbent = tx(12);
        let cfg = TxPoolConfig {
            max_tx_pool_size: incumbent.data().serialized_size_in_block(),
            ..config()
        };
        let s = store_with_config(&cfg);
        let old = s.accept_fee(incumbent, incumbent_fee, Status::Pending);
        let cand = entry(&s, tx(13), Source::Local);
        let (_, reject) = commit_admission(&s, &cand, cand_fee, 1, Status::Pending, &cfg).unwrap();
        assert!(s.accepted_usage().items == 1 && !s.is_faulted());
        if evicts {
            assert!(reject.is_none() && hashes(&s) == BTreeSet::from([cand.hash()]));
        } else {
            assert!(
                matches!(reject, Some(Reject::Full(_)))
                    && hashes(&s) == BTreeSet::from([old.clone()])
            );
            delete(&s, s.must_owner(&old)).unwrap();
            assert!(
                commit_admission(&s, &cand, cand_fee, 1, Status::Pending, &cfg)
                    .unwrap()
                    .1
                    .is_none()
            );
        }
    }
}

#[test]
fn capacity_trim_preserves_candidate_ancestry_and_reports_its_late_descendants() {
    let parent = output_tx(10700);
    let t = spend_dep(10701, &[&parent.hash()]);
    let child = spend_dep(10702, &[&t.hash()]);
    let victim = spend(10703, &[], &[point(224)]);
    let (ps, cs, ks) = (
        parent.data().serialized_size_in_block(),
        t.data().serialized_size_in_block(),
        child.data().serialized_size_in_block(),
    );
    assert_eq!(victim.data().serialized_size_in_block(), cs);
    let cfg = TxPoolConfig {
        max_tx_pool_size: ps + ks + cs,
        ..config()
    };
    let s = store_with_config(&cfg);
    let (p_h, c_h) = (
        accept(&s, parent, 11, 3, Status::Pending),
        accept(&s, child, 2000, 5, Status::Pending),
    );
    accept(&s, victim, 1, 7, Status::Pending);
    let cand = entry(&s, t, Source::Local);
    let (batch, reject) = commit_admission(&s, &cand, 1000, 13, Status::Pending, &cfg).unwrap();
    assert!(reject.is_none());
    let batch = batch.unwrap();
    let acc = batch
        .effects()
        .iter()
        .find_map(|e| match e.callback() {
            Some(CallbackEvent::Pending(v)) if v.transaction.hash() == cand.hash() => Some(v),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        (
            acc.ancestors_count,
            acc.ancestors_size,
            acc.ancestors_cycles,
            acc.ancestors_fee.as_u64()
        ),
        (2, ps + cs, 16, 1011)
    );
    assert_eq!(
        (
            acc.descendants_count,
            acc.descendants_size,
            acc.descendants_cycles,
            acc.descendants_fee.as_u64()
        ),
        (2, cs + ks, 18, 3000)
    );
    assert_eq!(hashes(&s), BTreeSet::from([p_h, c_h, cand.hash()]));
    assert_parents_match_transactions(&s);
}

#[test]
fn capacity_skips_a_low_rank_family_too_large_for_one_mutation() {
    let parent = output_tx(90_100);
    let parent_pt = out(&parent.hash());
    let children: Vec<_> = (0..99)
        .map(|i| {
            spend(
                90_101 + i,
                &[point(i as u8)],
                std::slice::from_ref(&parent_pt),
            )
        })
        .collect();
    let pinning = spend(90_200, &[point(199)], std::slice::from_ref(&parent_pt));
    let rbf_in = point(200);
    let rbf_victim = spend(90_201, std::slice::from_ref(&rbf_in), &[]);
    let victim = spend(90_202, &[point(201)], &[point(202)]);
    let cand_tx = spend(90_203, &[rbf_in, point(203)], &[point(204)]);
    let cfg = TxPoolConfig {
        min_rbf_rate: FeeRate::from_u64(1),
        max_tx_pool_size: parent.data().serialized_size_in_block()
            + children
                .iter()
                .map(|c| c.data().serialized_size_in_block())
                .sum::<usize>()
            + rbf_victim.data().serialized_size_in_block()
            + victim.data().serialized_size_in_block(),
        ..config()
    };
    let s = store_with_config(&cfg);
    let parent_h = s.accept_pending(parent.clone());
    let child_fee = 1_000_000;
    let child_hashes: BTreeSet<_> = children
        .iter()
        .cloned()
        .map(|c| s.accept_fee(c, child_fee, Status::Pending))
        .collect();
    assert!(matches!(
        commit_admission(
            &s,
            &entry(&s, pinning, Source::Local),
            child_fee,
            1,
            Status::Pending,
            &cfg
        )
        .unwrap()
        .1,
        Some(Reject::Full(_))
    ));

    let fam_w = get_transaction_weight(parent.data().serialized_size_in_block(), 1)
        + children
            .iter()
            .map(|c| get_transaction_weight(c.data().serialized_size_in_block(), 1))
            .sum::<u64>();
    let fam_rate = FeeRate::calculate(Capacity::shannons(1 + child_fee * 99), fam_w);
    let vic_w = get_transaction_weight(victim.data().serialized_size_in_block(), 1);
    let vic_fee = fam_rate.fee(vic_w).as_u64() + vic_w.div_ceil(1000) + 1;
    let vic_rate = FeeRate::calculate(Capacity::shannons(vic_fee), vic_w);
    assert!(
        vic_rate > fam_rate
            && vic_rate
                < FeeRate::calculate(
                    Capacity::shannons(child_fee),
                    get_transaction_weight(children[0].data().serialized_size_in_block(), 1)
                )
    );
    let (rbf_v_h, vic_h) = (
        s.accept_fee(rbf_victim, 10, Status::Pending),
        s.accept_fee(victim, vic_fee, Status::Pending),
    );

    let cand = entry(&s, cand_tx, Source::Local);
    assert!(
        commit_admission(&s, &cand, child_fee * 2, 1, Status::Pending, &cfg)
            .unwrap()
            .1
            .is_none()
    );
    let accepted = hashes(&s);
    assert!(
        accepted.contains(&parent_h)
            && child_hashes.is_subset(&accepted)
            && !accepted.contains(&rbf_v_h)
            && !accepted.contains(&vic_h)
            && accepted.contains(&cand.hash())
    );
}

#[test]
fn admission_shares_one_mutation_budget_and_counts_overlapping_families_once() {
    use ckb_types::{bytes::Bytes, prelude::*};

    for (reader_count, family_is_late, fits) in
        [(97, false, true), (98, false, false), (97, true, true)]
    {
        let input = point(205);
        let victim = spend(90_300, std::slice::from_ref(&input), &[]);
        let cand_base = spend(90_301, &[input], &[]);
        let cand_out = out(&cand_base.hash());
        let cap_parent = if family_is_late {
            spend(90_302, &[], std::slice::from_ref(&cand_out))
        } else {
            output_tx(90_302)
        };
        let cap_child = spend_dep(90_303, &[&cap_parent.hash()]);
        let cand_tx = cand_base
            .as_advanced_builder()
            .witness(Bytes::from(vec![0; cap_child.data().serialized_size_in_block()]).pack())
            .build();
        let readers: Vec<_> = (0..reader_count)
            .map(|i| spend(90_304 + i, &[], std::slice::from_ref(&cand_out)))
            .collect();
        let cfg = TxPoolConfig {
            max_tx_pool_size: victim.data().serialized_size_in_block()
                + cap_parent.data().serialized_size_in_block()
                + cap_child.data().serialized_size_in_block()
                + readers
                    .iter()
                    .map(|r| r.data().serialized_size_in_block())
                    .sum::<usize>(),
            ..rbf()
        };
        let growth =
            cand_tx.data().serialized_size_in_block() - victim.data().serialized_size_in_block();
        assert!(
            growth > cap_child.data().serialized_size_in_block()
                && growth
                    <= cap_parent.data().serialized_size_in_block()
                        + cap_child.data().serialized_size_in_block()
        );
        let s = store_with_config(&cfg);
        s.accept_pending(victim);
        s.accept_fee(cap_parent, 0, Status::Pending);
        s.accept_pending(cap_child);
        let readers: BTreeSet<_> = readers
            .into_iter()
            .map(|r| s.accept_fee(r, 10_000_000, Status::Pending))
            .collect();
        let (before, charged) = (hashes(&s), s.accepted_usage());
        let cand = entry(&s, cand_tx, Source::Local);
        let (_, reject) = commit_admission(&s, &cand, 1_000_000, 1, Status::Pending, &cfg).unwrap();
        if fits {
            assert!(reject.is_none());
            let mut exp = readers;
            exp.insert(cand.hash());
            assert_eq!(hashes(&s), exp);
        } else {
            assert!(
                matches!(reject, Some(Reject::Full(_)))
                    && hashes(&s) == before
                    && s.accepted_usage() == charged
            );
        }
        assert_parents_match_transactions(&s);
    }
}

#[test]
fn replacement_and_capacity_eviction_keep_distinct_rejection_reasons() {
    let input = point(202);
    let victim = spend(90_005, std::slice::from_ref(&input), &[]);
    let unrelated = spend(90_006, &[point(203)], &[]);
    let replacement = spend(90_007, &[input, point(204)], &[]);
    let cfg = TxPoolConfig {
        max_tx_pool_size: victim.data().serialized_size_in_block()
            + unrelated.data().serialized_size_in_block(),
        ..rbf()
    };
    let s = store_with_config(&cfg);
    let (v_h, u_h) = (
        s.accept_fee(victim, 1000, Status::Pending),
        s.accept_pending(unrelated),
    );
    let cand = entry(&s, replacement, Source::Local);
    let (batch, reject) = commit_admission(&s, &cand, 1_000_000, 1, Status::Pending, &cfg).unwrap();
    assert!(reject.is_none());
    let batch = batch.unwrap();
    let rejections: Vec<_> = batch
        .effects()
        .iter()
        .filter_map(|e| match e.callback() {
            Some(CallbackEvent::Reject(entry, reason)) => Some((entry, reason)),
            _ => None,
        })
        .collect();
    assert_eq!(rejections.len(), 2);
    for (e, reason) in rejections {
        if e.transaction.hash() == v_h {
            assert!(
                matches!(reason, Reject::RBFRejected(m) if m == &format!("replaced by tx {}", cand.hash()))
            );
        } else {
            assert_eq!(e.transaction.hash(), u_h);
            let rate = FeeRate::calculate(e.fee, get_transaction_weight(e.size, e.cycles));
            assert!(
                matches!(reason, Reject::Full(m) if m == &format!("the fee_rate for this transaction is: {rate}"))
            );
        }
    }
    assert_eq!(hashes(&s), BTreeSet::from([cand.hash()]));
    for (h, kind) in [(&v_h, "RBFRejected"), (&u_h, "Full")] {
        let v: serde_json::Value =
            serde_json::from_str(&s.outbox.pending_reject(h).unwrap()).unwrap();
        assert_eq!(v["type"], kind);
    }
}

#[test]
fn parent_and_late_ancestor_limits_keep_precedence_and_existing_ancestors() {
    // 1. Self-counted ancestor limit at 0 and 2.
    for (chain_len, limit) in [(0usize, 0usize), (2, 2)] {
        let s = store();
        let mut prev: Option<Byte32> = None;
        for step in 0..chain_len {
            let t = match &prev {
                None => output_tx(16 + step as u32),
                Some(p) => spend_in(16 + step as u32, &[p]),
            };
            prev = Some(s.accept_pending(t));
        }
        let before = hashes(&s);
        let next = match prev {
            None => output_tx(10_710),
            Some(p) => spend(18, &[OutPoint::new(p, 0)], &[]),
        };
        let cfg = TxPoolConfig {
            max_ancestors_count: limit,
            ..config()
        };
        assert!(matches!(
            commit_admission(
                &s,
                &entry(&s, next, Source::Local),
                1000,
                1,
                Status::Pending,
                &cfg
            )
            .unwrap()
            .1,
            Some(Reject::ExceededMaximumAncestorsCount)
        ));
        assert_eq!(hashes(&s), before);
    }

    // 2. Late ancestor limit precedes snapshot fee overflow.
    let s = store();
    let parent = s.accept_fee(output_tx(10711), u64::MAX, Status::Pending);
    let t = spend_dep(10712, &[&parent]).fake_hash(Byte32::new([1; 32]));
    let child = s.accept_fee(
        spend_dep(10713, &[&t.hash()]).fake_hash(Byte32::new([2; 32])),
        0,
        Status::Pending,
    );
    let cfg = TxPoolConfig {
        max_ancestors_count: 2,
        ..config()
    };
    assert!(matches!(
        commit_admission(
            &s,
            &entry(&s, t, Source::Local),
            1,
            1,
            Status::Pending,
            &cfg
        )
        .unwrap()
        .1,
        Some(Reject::ExceededMaximumAncestorsCount)
    ));
    assert_eq!(hashes(&s), BTreeSet::from([parent, child]));
    assert_parents_match_transactions(&s);

    // 3. Ancestors limit (-1105) takes precedence over removable family cap (-1106) when both trigger.
    let s = store();
    let mut prev = output_tx(94_000);
    accept(&s, prev.clone(), 10_000, 100, Status::Pending);
    for step in 1..crate::constants::MAX_POOL_MUTATION_CANDIDATES {
        let next = spend_in(94_000 + step as u32, &[&prev.hash()]);
        accept(&s, next.clone(), 10_000, 100, Status::Pending);
        prev = next;
    }
    let cand = entry(&s, spend_in(94_500, &[&prev.hash()]), Source::Local);
    let tight = TxPoolConfig {
        max_ancestors_count: crate::constants::MAX_POOL_MUTATION_CANDIDATES,
        ..config()
    };
    assert!(matches!(
        commit_admission(&s, &cand, 10_000, 100, Status::Pending, &tight)
            .unwrap()
            .1,
        Some(Reject::ExceededMaximumAncestorsCount)
    ));
    let wide = TxPoolConfig {
        max_ancestors_count: 1_000,
        ..config()
    };
    assert!(matches!(
        commit_admission(&s, &cand, 10_000, 100, Status::Pending, &wide)
            .unwrap()
            .1,
        Some(Reject::Full(_))
    ));
}

#[test]
fn preview_and_plug_leave_pool_and_outbox_intact_while_commit_evicts() {
    // 1. Empty store preview has zero side effects.
    let tight = TxPoolConfig {
        max_tx_pool_size: tx(7200).data().serialized_size_in_block(),
        ..config()
    };
    let s = store_with_config(&tight);
    let probe = entry(&s, tx(7200), Source::Local);
    assert!(
        preview_admission(&s, &probe, 100, 1, Status::Pending, &tight)
            .unwrap()
            .is_none()
    );
    assert!(
        s.accepted_usage() == Default::default()
            && s.capture_all().owners.is_empty()
            && s.compact_lookup(&[probe.proposal()]).live.is_empty()
    );
    s.outbox.close();
    assert!(s.outbox.drained() && !s.is_faulted());

    // 2. Full store: Preview ok without mutating, Plug rejects Full, Commit evicts.
    let cfg = TxPoolConfig {
        max_tx_pool_size: tx(10700).data().serialized_size_in_block(),
        ..config()
    };
    let s = store_with_config(&cfg);
    let old = s.accept_fee(tx(10700), 10, Status::Pending);
    let cand = entry(&s, tx(10701), Source::Local);
    let verified = verification_fixture(&s, &cand, 1000, 1, Status::Pending);
    let admit = |mode| commit_verified(&s, &cand, None, &verified, &cfg, mode).unwrap();
    assert!(
        matches!(admit(Admission::Preview), (None, None)) && hashes(&s) == [old.clone()].into()
    );
    assert!(
        matches!(admit(Admission::Plug), (None, Some(Reject::Full(_))))
            && hashes(&s) == [old].into()
    );
    assert!(
        matches!(admit(Admission::Commit), (Some(_), None)) && hashes(&s) == [cand.hash()].into()
    );

    // 3. RBF preview leaves incumbent & usage untouched.
    let s = store();
    let input = point(11);
    let old = s.accept_pending(spend(30, std::slice::from_ref(&input), &[]));
    let before = s.accepted_usage();
    let cand = entry(&s, spend(31, &[input], &[]), Source::Local);
    assert!(
        preview_admission(&s, &cand, 1000, 1, Status::Pending, &rbf())
            .unwrap()
            .is_none()
    );
    assert!(
        hashes(&s) == BTreeSet::from([old])
            && s.accepted_usage() == before
            && s.compact_lookup(&[cand.proposal()]).live.is_empty()
            && !s.is_faulted()
    );
}

#[test]
fn conditional_read_dependencies_stay_non_causal_and_reject_unexecutable_cycles() {
    // 1. Reader is not a causal ancestor of later spender; removing one reader preserves another.
    let s = store();
    let shared = point(6);
    let r1 = s.accept_pending(spend(19, &[point(7)], std::slice::from_ref(&shared)));
    let r2 = s.accept_pending(spend(33, &[point(14)], std::slice::from_ref(&shared)));
    let spender = s.accept_pending(spend(20, std::slice::from_ref(&shared), &[]));
    assert!(parents_of(&s, &spender).is_empty());
    membership::commit_removal(&s, &s.must_owner(&r1), &config(), None).unwrap();
    assert_eq!(hashes(&s), BTreeSet::from([r2, spender.clone()]));
    membership::commit_removal(&s, &s.must_owner(&spender), &config(), None).unwrap();
    assert!(
        s.spender(&shared, &mut Premises::default())
            .unwrap()
            .is_none()
    );

    // 2. Independently verified admissions sharing a read dependency both commit.
    let s = store();
    let parent = output_tx(21);
    s.accept_pending(parent.clone());
    let shared = out(&parent.hash());
    let (f, sec) = (
        entry(
            &s,
            spend(22, &[point(8)], std::slice::from_ref(&shared)),
            Source::Local,
        ),
        entry(&s, spend(23, &[point(9)], &[shared]), Source::Local),
    );
    let (vf, vs) = (
        verification_fixture(&s, &f, 1, 1, Status::Pending),
        verification_fixture(&s, &sec, 1, 1, Status::Pending),
    );
    assert!(
        commit_verified(&s, &f, None, &vf, &config(), Admission::Commit)
            .unwrap()
            .1
            .is_none()
    );
    assert!(
        commit_verified(&s, &sec, None, &vs, &config(), Admission::Commit)
            .unwrap()
            .1
            .is_none()
    );
    assert_eq!(hashes(&s).len(), 3);

    // 3. Late producer spending cell read by its causal child rejects Dead; non-descendant reader admits cleanly.
    let s = store();
    let input = point(10);
    let parent = spend(28, std::slice::from_ref(&input), &[]);
    s.accept_pending(spend(29, &[], &[out(&parent.hash()), input.clone()]));
    assert!(
        matches!(commit_admission(&s, &entry(&s, parent, Source::Local), 1000, 1, Status::Pending, &config()).unwrap().1, Some(Reject::Resolve(OutPointError::Dead(d))) if d == input)
    );

    let s = store();
    let input = point(12);
    let parent = spend(30, std::slice::from_ref(&input), &[]);
    let reader_h = s.accept_pending(spend(31, &[], &[input]));
    let child_h = s.accept_pending(spend_dep(32, &[&parent.hash()]));
    let cand = entry(&s, parent, Source::Local);
    assert!(
        commit_admission(&s, &cand, 1000, 1, Status::Pending, &config())
            .unwrap()
            .1
            .is_none()
    );
    assert_eq!(
        hashes(&s),
        BTreeSet::from([reader_h, child_h.clone(), cand.hash()])
    );
    assert!(
        parents_of(&s, &child_h) == BTreeSet::from([cand.hash()])
            && parents_of(&s, &cand.hash()).is_empty()
    );

    // 4. Transitive late producer bridge A -> B -> C with C <_r3 A rejects Dead(cell_x).
    let s = store();
    let cell_x = point(113);
    let hash_a = s.accept_fee(
        spend(91_010, std::slice::from_ref(&cell_x), &[]),
        1_000,
        Status::Pending,
    );
    let tx_b = spend_in(91_011, &[&hash_a]);
    let hash_c = s.accept_fee(
        spend(91_012, &[], &[out(&tx_b.hash()), cell_x.clone()]),
        1_000,
        Status::Pending,
    );
    let cand_b = entry(&s, tx_b, Source::Local);
    assert!(
        matches!(preview_admission(&s, &cand_b, 1_000, 1, Status::Pending, &config()).unwrap(), Some(Reject::Resolve(OutPointError::Dead(d))) if d == cell_x)
    );
    assert!(
        matches!(commit_admission(&s, &cand_b, 1_000, 1, Status::Pending, &config()).unwrap().1, Some(Reject::Resolve(OutPointError::Dead(d))) if d == cell_x)
    );
    assert_eq!(hashes(&s), BTreeSet::from([hash_a, hash_c]));

    // 5. Mutual read-spend join (A spends X reads Y, B spends Y reads X, J spends A & B) rejects Invalidated.
    let s = store();
    let (cx, cy) = (point(111), point(112));
    let ha = s.accept_fee(
        spend(91_001, std::slice::from_ref(&cx), std::slice::from_ref(&cy)),
        1_000,
        Status::Pending,
    );
    let hb = s.accept_fee(spend(91_002, &[cy], &[cx]), 1_000, Status::Pending);
    let cand_j = entry(&s, spend_in(91_003, &[&ha, &hb]), Source::Local);
    assert!(matches!(
        preview_admission(&s, &cand_j, 5_000, 1, Status::Pending, &config()).unwrap(),
        Some(Reject::Invalidated(_))
    ));
    assert!(matches!(
        commit_admission(&s, &cand_j, 5_000, 1, Status::Pending, &config())
            .unwrap()
            .1,
        Some(Reject::Invalidated(_))
    ));
    assert_eq!(hashes(&s), BTreeSet::from([ha, hb]));
}

#[test]
fn dependency_reader_fanout_does_not_consume_spender_ancestry_or_mutation_budget() {
    let s = store();
    let shared = point(90);
    for seed in 0..1200 {
        s.accept_pending(spend(9001 + seed, &[], std::slice::from_ref(&shared)));
    }
    let before = hashes(&s);
    let cand = entry(&s, spend(10300, &[shared], &[]), Source::Local);
    let narrow = TxPoolConfig {
        max_ancestors_count: 2,
        ..config()
    };
    assert!(
        commit_admission(&s, &cand, 1, 1, Status::Pending, &narrow)
            .unwrap()
            .1
            .is_none()
    );
    assert!(
        s.must_owner(&cand.hash())
            .accepted()
            .unwrap()
            .parents
            .is_empty()
    );
    assert!(hashes(&s).len() == before.len() + 1 && before.iter().all(|h| s.is_accepted(h)));
}

#[test]
fn batched_removal_totals_match_individual_snapshots_with_shared_ancestors_and_descendants() {
    use ckb_types::{
        bytes::Bytes,
        packed::{CellDep, CellOutput},
        prelude::*,
    };

    let s = store();
    let root = output_tx(10500)
        .as_advanced_builder()
        .cell_dep(
            CellDep::new_builder()
                .out_point(out(&tx(10506).hash()))
                .build(),
        )
        .output(CellOutput::default())
        .output_data(Bytes::new().pack())
        .build();
    let a = accept(&s, root, 11, 2, Status::Pending);
    let b = accept(&s, spend_in(10501, &[&a]), 13, 3, Status::Pending);
    let c = accept(
        &s,
        spend(10502, &[OutPoint::new(a.clone(), 1)], &[]),
        17,
        5,
        Status::Pending,
    );
    let d = accept(&s, spend_in(10503, &[&b, &c]), 19, 7, Status::Pending);
    let all = vec![a, b, c, d];
    let state = s.state_read();
    for sel in [all.as_slice(), &all[1..3]] {
        let keys: Vec<_> = sel.iter().map(hash_key).collect();
        let totals = state
            .live_totals(&keys, config().max_ancestors_count)
            .unwrap();
        for key in &keys {
            let old = state.owner(key).unwrap();
            let ind = state
                .live_totals(&[*key], config().max_ancestors_count)
                .unwrap()[key];
            assert_eq!(
                crate::core::graph::entry_snapshot(old, totals[key]).unwrap(),
                crate::core::graph::entry_snapshot(old, ind).unwrap()
            );
        }
    }
}

#[test]
fn replacement_history_rotates_and_capacity_churn_cannot_displace_recovery() {
    // 1. History rotates under item limit = 1 without removing live owners or admitting partial groups.
    let cfg = rbf();
    let snap = crate::test_support::genesis_snapshot();
    let mut limits = crate::core::limits::Limits::new(&cfg, snap.consensus()).unwrap();
    limits.history.items = 1;
    let s = Store::with_limits(snap, &cfg, limits).unwrap();
    let (mut retained, mut live) = (None, BTreeSet::new());
    for n in 1..=3 {
        let input = point(n);
        let victim = s.accept_pending(spend(90_030, std::slice::from_ref(&input), &[]));
        let cand = entry(&s, spend(90_031, &[input], &[]), Source::Local);
        assert!(
            commit_admission(&s, &cand, 1_000_000, 1, Status::Pending, &cfg)
                .unwrap()
                .1
                .is_none()
        );
        live.insert(cand.hash());
        assert_eq!(hashes(&s), live);
        if let Some(old) = retained {
            assert!(s.owner_of(&old).is_none());
        }
        assert!(matches!(s.must_owner(&victim).phase, Phase::Replaced(_)));
        retained = Some(victim);
        assert_eq!(
            (
                s.state_read().usage.history.items,
                s.state_read().waiters.len()
            ),
            (1, 1)
        );
    }
    let input = point(4);
    let victim = s.accept_pending(spend(90_032, std::slice::from_ref(&input), &[]));
    let child = s.accept_pending(spend_in(90_033, &[&victim]));
    let cand = entry(&s, spend(90_034, &[input], &[]), Source::Local);
    assert!(
        commit_admission(&s, &cand, 1_000_000, 1, Status::Pending, &cfg)
            .unwrap()
            .1
            .is_none()
    );
    live.insert(cand.hash());
    assert!(
        hashes(&s) == live
            && s.owner_of(&victim).is_none()
            && s.owner_of(&child).is_none()
            && s.owner_of(&retained.unwrap()).is_some()
            && s.state_read().usage.history.items == 1
    );

    // 2. Capacity churn cannot displace the only recovery record.
    let low = spend(90_035, &[point(10)], &[]);
    let mut cfg = rbf();
    cfg.max_tx_pool_size = low.data().serialized_size_in_block();
    let snap = crate::test_support::genesis_snapshot();
    let mut limits = crate::core::limits::Limits::new(&cfg, snap.consensus()).unwrap();
    limits.history.items = 1;
    let s = Store::with_limits(snap, &cfg, limits).unwrap();
    let submit = |n, inp, fee| {
        let e = entry(&s, spend(n, &[inp], &[]), Source::Local);
        assert!(
            commit_admission(&s, &e, fee, 1, Status::Pending, &cfg)
                .unwrap()
                .1
                .is_none()
        );
        assert_eq!(hashes(&s), BTreeSet::from([e.hash()]));
        e.hash()
    };
    let first = s.accept_pending(low);
    let second = submit(90_036, point(11), 1_000);
    assert!(matches!(
        s.must_owner(&first).phase,
        Phase::Replaced(RecoveryTriggers::RetryInputs(_))
    ));
    let third = submit(90_037, point(12), 2_000);
    assert!(s.owner_of(&first).is_some() && s.owner_of(&second).is_none());
    let fourth = submit(90_038, point(12), 100_000);
    assert!(s.owner_of(&first).is_none());
    let blocked = s.must_owner(&third);
    assert!(matches!(
        blocked.phase,
        Phase::Replaced(RecoveryTriggers::BlockedDependencies(_))
    ));
    submit(90_039, point(13), 200_000);
    assert!(
        s.is_current(&blocked)
            && s.owner_of(&fourth).is_none()
            && s.state_read().usage.history.items == 1
    );
}

#[test]
fn cycle_aware_pricing_governs_min_fee_rate_rbf_increment_and_replace_quote() {
    use crate::policy::query;

    let cfg = TxPoolConfig {
        min_fee_rate: FeeRate::from_u64(1_000),
        min_rbf_rate: FeeRate::from_u64(1_500),
        ..config()
    };
    let s = store_with_config(&cfg);
    let (heavy_cycles, input) = (2_000_000_000u64, point(114));

    let tx_low = spend(91_020, std::slice::from_ref(&input), &[]);
    let byte_only = cfg
        .min_fee_rate
        .fee(tx_low.data().serialized_size_in_block() as u64)
        .as_u64();
    assert!(matches!(
        commit_admission(
            &s,
            &entry(&s, tx_low, Source::Local),
            byte_only,
            heavy_cycles,
            Status::Pending,
            &cfg
        )
        .unwrap()
        .1,
        Some(Reject::LowFeeRate(_, _, _))
    ));

    let orig_tx = spend(91_021, std::slice::from_ref(&input), &[]);
    let (orig_fee, orig_cycles) = (1_000_000u64, 500u64);
    let orig = entry(&s, orig_tx.clone(), Source::Local);
    assert!(
        commit_admission(&s, &orig, orig_fee, orig_cycles, Status::Pending, &cfg)
            .unwrap()
            .1
            .is_none()
    );
    let quoted = query::transaction(&s, &orig.hash(), &cfg)
        .unwrap()
        .unwrap()
        .min_replace_fee
        .unwrap()
        .as_u64();

    let equal_tx = spend(91_022, std::slice::from_ref(&input), &[]);
    assert_eq!(
        equal_tx.data().serialized_size_in_block(),
        orig_tx.data().serialized_size_in_block()
    );
    assert!(
        preview_admission(
            &s,
            &entry(&s, equal_tx, Source::Local),
            quoted,
            orig_cycles,
            Status::Pending,
            &cfg
        )
        .unwrap()
        .is_none()
    );

    let heavy_tx = spend(91_023, &[input], &[]);
    let required = orig_fee
        + cfg
            .min_rbf_rate
            .fee(get_transaction_weight(
                heavy_tx.data().serialized_size_in_block(),
                heavy_cycles,
            ))
            .as_u64();
    assert!(required > quoted);
    let heavy = entry(&s, heavy_tx, Source::Local);
    for fee in [quoted, required - 1] {
        assert!(matches!(
            preview_admission(&s, &heavy, fee, heavy_cycles, Status::Pending, &cfg).unwrap(),
            Some(Reject::RBFRejected(_))
        ));
    }
    assert!(
        preview_admission(&s, &heavy, required, heavy_cycles, Status::Pending, &cfg)
            .unwrap()
            .is_none()
    );
    assert!(
        commit_admission(&s, &heavy, required, heavy_cycles, Status::Pending, &cfg)
            .unwrap()
            .1
            .is_none()
    );
    assert_eq!(hashes(&s), BTreeSet::from([heavy.hash()]));
}
