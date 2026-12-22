use super::*;
use crate::authority::{
    chain::ClearScope,
    ingress, jobs,
    model::{Phase, RecoveryTriggers, Source, hash_key},
    queue::{WorkSelection, WorkStage},
    ranks,
    state::OwnerEdit,
    store::Captured,
    tests::common::*,
};
use ckb_proposal_table::ProposalView;
use ckb_types::{
    bytes::Bytes,
    core::{Capacity, TransactionBuilder},
    packed::CellOutput,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, atomic::Ordering},
};

impl Store {
    pub(in crate::authority) fn ranked_detail(
        &self,
        hash: &Byte32,
        limit: usize,
    ) -> Result<PoolTxDetailInfo, Error> {
        if let Some(info) = self.try_detail_without_rebuild(hash, limit)? {
            return Ok(info);
        }
        crate::util::block_offload(|| self.rebuild_detail_permitted(hash, limit))
    }
}

#[test]
fn input_snapshot_tracks_membership_and_chain_changes_without_retaining_owners() {
    let s = store();
    let cache = InputSnapshotCache::default();
    let mut accepted = std::collections::HashSet::new();
    for (i, status) in [Status::Pending, Status::Gap, Status::Proposed]
        .into_iter()
        .enumerate()
    {
        let pt = out(&tx(6800 + i as u32).hash());
        s.accept_fee(
            spend(6810 + i as u32, std::slice::from_ref(&pt), &[]),
            1000,
            status,
        );
        accepted.insert(pt);
    }
    let before = cache.capture(&s).unwrap();
    assert!(*before.inputs == accepted && before.tip_hash == s.snapshot().1.tip_hash());

    let unresolved = entry(&s, spend(6820, &[OutPoint::default()], &[]), Source::Local);
    insert(&s, Arc::clone(&unresolved));
    let waiting = replace(&s, unresolved, Phase::Waiting(BTreeSet::new()));
    replace(
        &s,
        waiting,
        Phase::Replaced(RecoveryTriggers::RetryInputs(BTreeSet::new())),
    );
    assert!(Arc::ptr_eq(
        &before.inputs,
        &cache.capture(&s).unwrap().inputs
    ));

    let owner = s.capture_accepted().owners.pop().unwrap();
    let retained = Arc::downgrade(&owner);
    let removed: Vec<_> = owner.transaction.input_pts_iter().collect();
    delete(&s, owner).unwrap();
    let after = cache.capture(&s).unwrap();
    for pt in removed {
        accepted.remove(&pt);
    }
    assert!(*after.inputs == accepted && retained.upgrade().is_none() && before.inputs.len() == 3);

    // Chain-only update refreshes tip_hash while preserving inputs.
    let Captured { snapshot: base, .. } = s.capture_accepted();
    let next = snapshot_with(
        &base,
        base.tip_header().as_advanced_builder().nonce(1u128).build(),
        ProposalView::default(),
    );
    let next_tip = next.tip_hash();
    install_snapshot(&s, next, Vec::new()).unwrap();
    let after_tip = cache.capture(&s).unwrap();
    assert!(
        after_tip.tip_hash == next_tip
            && after_tip.tip_hash != before.tip_hash
            && after_tip.inputs == after.inputs
    );

    super::super::chain::commit_clear(&s, ClearScope::All).unwrap();
    assert!(cache.capture(&s).unwrap().inputs.is_empty());
}

#[test]
fn detail_ranks_track_shared_ancestors_proposal_windows_ties_and_cold_hot_counters() {
    // 1. Shared-ancestor fee replacement updates downstream ranks and releases old owner.
    {
        let s = store();
        let priced = |t: TransactionView, rate: u64| {
            s.accept_fee(
                t.clone(),
                get_transaction_weight(t.data().serialized_size_in_block(), 1) * rate,
                Status::Pending,
            )
        };
        let root = priced(output_tx(6550), 0);
        let pt = out(&root);
        let left = priced(spend(6551, &[], std::slice::from_ref(&pt)), 11);
        let right = priced(spend(6552, &[], &[pt]), 11);
        let join = priced(spend_dep(6553, &[&left, &right]), 11);
        let probe = priced(output_tx(6554), 10);
        let before = detail(&s, &probe, &config()).unwrap();
        assert!(
            detail(
                &s,
                &probe,
                &TxPoolConfig {
                    max_ancestors_count: 3,
                    ..config()
                }
            )
            .is_err()
        );
        assert_eq!(
            (
                before.rank_in_pending,
                detail(&s, &root, &config()).unwrap().descendants_count
            ),
            (1, 3)
        );
        let old = s.must_owner(&root);
        let weak = Arc::downgrade(&old);
        let root_key = hash_key(&root);
        let prune = |h: &Byte32| {
            let entry = s.must_owner(h);
            let mut parents = entry.accepted().unwrap().parents.clone();
            assert!(parents.remove(&root_key));
            OwnerEdit::update_accepted_parents(entry, parents).unwrap()
        };
        commit_edits(
            &s,
            vec![
                OwnerEdit::remove(root_key, old),
                prune(&left),
                prune(&right),
            ],
            Vec::new(),
        )
        .unwrap();
        assert!(weak.upgrade().is_none());
        let after = detail(&s, &probe, &config()).unwrap();
        assert_eq!(
            (after.rank_in_pending, after.pending_count),
            (4, before.pending_count - 1)
        );
        let merged = detail(&s, &join, &config()).unwrap();
        assert_eq!((merged.ancestors_count, merged.descendants_count), (2, 0));
        let expected_fee = [&left, &right, &join]
            .into_iter()
            .map(|h| s.must_owner(h).accepted().unwrap().fee.as_u64())
            .sum::<u64>();
        assert_eq!(merged.score_sortkey.ancestors_fee.as_u64(), expected_fee);
    }

    // 2. Proposed detail checks ancestor limit without building unused pending ranks.
    {
        let s = store();
        let proposed = s.accept_proposed(tx(6555));
        let root = s.accept_pending(output_tx(6556));
        s.accept_pending(spend(6557, &[OutPoint::new(root, 0)], &[]));
        assert!(s.ranked_detail(&proposed, 1).is_err());
        assert_eq!(s.ranked_detail(&proposed, 2).unwrap().rank_in_pending, 0);
        assert!(s.state_read().unproposed_ranks(2).is_none());
    }

    // 3. Proposal-window promotions, removals, and forced status share one lazy rank cache.
    {
        let s = store();
        let high = accept_unforced(&s, tx(6560), 10_000, 1);
        let high_owner = s.must_owner(&high);
        let forced = s.accept_fee(tx(6571), 10, Status::Pending);
        let forced_owner = s.must_owner(&forced);
        let target = s.accept_pending(tx(6572));
        assert!(s.state_read().unproposed_ranks(usize::MAX).is_none());
        assert_eq!(detail(&s, &target, &config()).unwrap().rank_in_pending, 3);
        assert!(s.state_read().unproposed_ranks(usize::MAX).is_some());

        install_proposals(
            &s,
            ProposalView::new([], [high_owner.proposal(), forced_owner.proposal()]),
        );
        assert!(Arc::ptr_eq(&s.must_owner(&high), &high_owner));
        assert_eq!(detail(&s, &target, &config()).unwrap().rank_in_pending, 2);
        install_proposals(&s, ProposalView::default());
        assert_eq!(detail(&s, &target, &config()).unwrap().rank_in_pending, 3);

        install_proposals(
            &s,
            ProposalView::new([], [high_owner.proposal(), forced_owner.proposal()]),
        );
        delete(&s, high_owner).unwrap();
        s.accept_fee(tx(6573), 100, Status::Pending);
        let obs = detail(&s, &target, &config()).unwrap();
        assert_eq!(
            (obs.rank_in_pending, obs.pending_count, obs.proposed_count),
            (3, 3, 0)
        );
        let f = detail(&s, &forced, &config()).unwrap();
        assert_eq!((f.entry_status.as_str(), f.rank_in_pending), ("pending", 2));
    }

    // 4. Score ties break by arrival then hash; Proposed has rank 0; unknown returns unknown.
    {
        let s = store();
        let mut children: Vec<_> = [
            (6400, 0, 200, Status::Pending),
            (6410, 10, 190, Status::Gap),
        ]
        .into_iter()
        .map(|(n, pf, cf, st)| {
            let p = s.accept_fee(output_tx(n), pf, Status::Pending);
            s.accept_fee(spend(n + 1, &[OutPoint::new(p, 0)], &[]), cf, st)
        })
        .collect();
        let proposed = s.accept_fee(output_tx(6420), 10000, Status::Proposed);
        children.sort_unstable_by(|a, b| b.cmp(a));
        // Re-insert children with explicit arrival order so score ties prove
        // arrival precedes hash, and equal arrivals fall back to hash order.
        let set_arrival = |h: &Byte32, arr: u64| {
            let old = s.must_owner(h);
            let after = Entry::try_new(
                Arc::clone(&old.transaction),
                arr,
                old.source,
                old.phase.clone(),
            )
            .unwrap();
            commit_edits(
                &s,
                vec![OwnerEdit::remove(old.hash_bytes(), old)],
                Vec::new(),
            )
            .unwrap();
            commit_edits(
                &s,
                vec![OwnerEdit::insert(after.hash_bytes(), after)],
                Vec::new(),
            )
            .unwrap();
        };
        for (arr, h) in children.iter().enumerate() {
            set_arrival(h, arr as u64);
        }
        let members: BTreeMap<_, _> = s
            .capture_accepted()
            .owners
            .into_iter()
            .map(|e| (e.hash(), e))
            .collect();
        let totals =
            membership::aggregates(members.values(), config().max_ancestors_count).unwrap();
        let keys: Vec<_> = children
            .iter()
            .map(|h| {
                ranks::score(
                    members[h].accepted().unwrap(),
                    totals[&hash_key(h)].ancestors,
                )
                .unwrap()
            })
            .collect();
        assert!(keys[0] != keys[1] && keys[0].cmp(&keys[1]) == std::cmp::Ordering::Equal);
        for (i, h) in children.iter().enumerate() {
            let info = detail(&s, h, &config()).unwrap();
            assert_eq!(
                (
                    info.rank_in_pending,
                    info.pending_count,
                    info.proposed_count
                ),
                (i + 1, 4, 1)
            );
        }
        for h in &children {
            set_arrival(h, 100);
        }
        children.sort_unstable();
        for (i, h) in children.iter().enumerate() {
            assert_eq!(detail(&s, h, &config()).unwrap().rank_in_pending, i + 1);
        }
        let p_info = detail(&s, &proposed, &config()).unwrap();
        assert_eq!(
            (
                p_info.rank_in_pending,
                p_info.pending_count,
                p_info.proposed_count
            ),
            (0, 4, 1)
        );
        assert_eq!(
            detail(&s, &tx(6421).hash(), &config())
                .unwrap()
                .entry_status,
            "unknown"
        );
    }

    // 5. Cold/hot Pending & parent-free Proposed detail perform zero read-lock ancestor_sum calls.
    {
        let s = store();
        let limit = config().max_ancestors_count;
        let a = accept(&s, output_tx(9_400), 1_000, 10, Status::Pending);
        let b = accept(
            &s,
            spend(9_401, &[OutPoint::new(a, 0)], &[]),
            2_000,
            10,
            Status::Pending,
        );
        let c = accept(
            &s,
            spend(9_402, &[OutPoint::new(b, 0)], &[]),
            3_000,
            10,
            Status::Pending,
        );
        let p = accept(&s, output_tx(9_403), 4_000, 10, Status::Proposed);
        let reset = || s.state_read().ancestor_sum_calls.swap(0, Ordering::SeqCst);
        let _ = reset();
        let cold = s.ranked_detail(&c, limit).unwrap();
        assert_eq!(
            (cold.ancestors_count, cold.pending_count, reset()),
            (2, 3, 0)
        );
        let hot = s.ranked_detail(&c, limit).unwrap();
        assert_eq!(
            (hot.ancestors_count, hot.rank_in_pending, reset()),
            (2, cold.rank_in_pending, 0)
        );
        let prop = s.ranked_detail(&p, limit).unwrap();
        assert_eq!(
            (prop.entry_status.as_str(), prop.ancestors_count, reset()),
            ("proposed", 0, 0)
        );
    }
}

#[test]
fn replacement_fee_queries_handle_overflow_saturation_fanout_and_recapture() {
    // 1. u64::MAX fee keeps transaction visible with min_replace_fee = None.
    let s = store();
    let h = accept(&s, tx(6000), u64::MAX, 7, Status::Pending);
    let found = transaction(&s, &h, &rbf_config()).unwrap().unwrap();
    assert_eq!(
        transaction_status(&s, &h),
        Some((TxStatus::Pending, Some(7)))
    );
    assert_eq!(
        (
            found.fee,
            found.min_replace_fee,
            detail(&s, &h, &rbf_config()).unwrap().descendants_count
        ),
        (Some(Capacity::shannons(u64::MAX)), None, 0)
    );

    // 2. Descendant fee saturation recovers exactly after removing one reader.
    let s = store();
    let parent = output_tx(6001);
    let pt = out(&parent.hash());
    let readers = [
        spend(6002, &[], std::slice::from_ref(&pt)),
        spend(6003, &[], &[pt]),
    ];
    let ph = s.accept_fee(parent.clone(), 1000, Status::Pending);
    let rfee = u64::MAX / 2 + 1000;
    for r in &readers {
        s.accept_fee(r.clone(), rfee, Status::Pending);
    }
    let cfg = rbf_config();
    let zero_inc = TxPoolConfig {
        min_rbf_rate: FeeRate::from_u64(1),
        ..config()
    };
    assert_eq!(
        zero_inc
            .min_rbf_rate
            .fee(parent.data().serialized_size_in_block() as u64),
        Capacity::zero()
    );
    assert_eq!(
        transaction(&s, &ph, &cfg).unwrap().unwrap().min_replace_fee,
        None
    );
    assert_eq!(
        transaction(&s, &ph, &zero_inc)
            .unwrap()
            .unwrap()
            .min_replace_fee,
        None
    );
    assert_eq!(detail(&s, &ph, &cfg).unwrap().descendants_count, 2);
    delete(&s, s.must_owner(&readers[1].hash())).unwrap();
    let expected = Capacity::shannons(1000 + rfee)
        .safe_add(
            cfg.min_rbf_rate
                .fee(parent.data().serialized_size_in_block() as u64),
        )
        .unwrap();
    assert_eq!(
        transaction(&s, &ph, &cfg).unwrap().unwrap().min_replace_fee,
        Some(expected)
    );
    assert_eq!(detail(&s, &ph, &cfg).unwrap().descendants_count, 1);
    assert_eq!(
        entry_info(&s, &cfg).unwrap().pending[&ph].descendants_size,
        (parent.data().serialized_size_in_block() + readers[0].data().serialized_size_in_block())
            as u64
    );

    // 3. Returning target to Resolve hides it immediately from live transaction/status queries.
    let s = store();
    let h = accept(&s, tx(6012), 1000, 17, Status::Pending);
    let old = s.must_owner(&h);
    assert_eq!(transaction(&s, &h, &cfg).unwrap().unwrap().cycles, Some(17));
    replace(&s, old, Phase::Resolve);
    assert!(
        transaction(&s, &h, &cfg).unwrap().is_none()
            && transaction_status(&s, &h).is_none()
            && summary(&s, &config()).unwrap().verify_queue_size == 1
    );

    // 4. Descendant lookup counts shared diamond fanout once without walking unrelated ancestors.
    let s = store();
    let parent = output_tx(6020);
    let ph = s.accept_fee(parent.clone(), 10, Status::Pending);
    let pt = out(&ph);
    let readers: Vec<_> = (0..(crate::constants::MAX_POOL_MUTATION_CANDIDATES - 2))
        .map(|n| {
            let r = spend(6100 + n as u32, &[], std::slice::from_ref(&pt));
            s.accept_pending(r.clone());
            r
        })
        .collect();
    s.accept_fee(
        spend(
            6300,
            &[],
            &[
                OutPoint::new(readers[0].hash(), 0),
                OutPoint::new(readers[1].hash(), 0),
            ],
        ),
        7,
        Status::Pending,
    );
    s.accept_fee(output_tx(6301), u64::MAX, Status::Pending);
    let narrow = TxPoolConfig {
        max_ancestors_count: 1,
        ..rbf_config()
    };
    let desc = s.state_read().descendant_aggregate(&hash_key(&ph)).unwrap();
    assert_eq!(
        (s.must_owner(&ph).hash(), desc.count, desc.fee),
        (
            ph.clone(),
            readers.len() + 2,
            10 + readers.len() as u128 + 7
        )
    );
    assert_eq!(
        s.state_read()
            .descendant_aggregate(&hash_key(&output_tx(6301).hash()))
            .unwrap()
            .count,
        1
    );
    let exp = Capacity::shannons(
        10 + readers.len() as u64
            + 7
            + narrow
                .min_rbf_rate
                .fee(parent.data().serialized_size_in_block() as u64)
                .as_u64(),
    );
    assert_eq!(
        transaction(&s, &ph, &narrow)
            .unwrap()
            .unwrap()
            .min_replace_fee,
        Some(exp)
    );
}

#[test]
fn visibility_proposals_live_cells_compact_lookup_and_orphans_preserve_phase_boundaries() {
    // 1. Replaced/Resolve hidden from live queries, exposed in conflicted & fresh_proposals across all phases.
    let s = store();
    let mut present = Vec::new();
    for (i, st) in [Status::Pending, Status::Gap, Status::Proposed]
        .into_iter()
        .enumerate()
    {
        present.push(ProposalShortId::from_tx_hash(
            &s.accept_status(tx(6600 + i as u32), st),
        ));
    }
    let resolving = entry(&s, tx(6603), Source::Local);
    let verifying_base = entry(&s, tx(6604), Source::Local);
    let verifying = verifying_base.with_phase(Phase::Verify(Arc::clone(
        verification_fixture(&s, &verifying_base, 1, 1, Status::Pending).resolved(),
    )));
    let waiting = entry(&s, tx(6605), Source::Local)
        .with_phase(Phase::Waiting([out(&tx(6606).hash())].into()));
    let replaced = entry(&s, tx(6607), Source::Local).with_phase(Phase::Replaced(
        RecoveryTriggers::BlockedDependencies(BTreeSet::new()),
    ));
    for o in [&resolving, &verifying, &waiting, &replaced] {
        present.push(o.proposal());
        insert(&s, Arc::clone(o));
    }
    for h in [replaced.hash(), resolving.hash(), tx(6007).hash()] {
        assert!(
            transaction(&s, &h, &config()).unwrap().is_none()
                && detail(&s, &h, &config()).unwrap() == PoolTxDetailInfo::with_unknown()
        );
    }
    assert!(
        transaction_status(&s, &replaced.hash()).is_none()
            && entry_info(&s, &config()).unwrap().conflicted == vec![replaced.hash()]
    );
    let unknown = [tx(6608).proposal_short_id(), tx(6609).proposal_short_id()];
    let mut query_ids = vec![unknown[1].clone(), present[0].clone(), unknown[0].clone()];
    query_ids.extend(present);
    query_ids.push(unknown[1].clone());
    assert_eq!(
        s.filter_fresh_proposals(query_ids),
        vec![unknown[1].clone(), unknown[0].clone(), unknown[1].clone()]
    );
    assert!(s.filter_fresh_proposals(Vec::new()).is_empty());

    // 2. Live cell overlay, compact payloads, and raw-hash vs short-ID collision isolation.
    let s = store();
    let parent = TransactionBuilder::default()
        .version(6008u32)
        .output(CellOutput::default())
        .output_data(Bytes::from_static(b"spent").pack())
        .output(CellOutput::default())
        .output_data(Bytes::from_static(b"live").pack())
        .build();
    let hash = accept(&s, parent.clone(), 1, 17, Status::Pending);
    s.accept_pending(spend_in(6009, &[&hash]));
    let pending = entry(&s, output_tx(6010), Source::Local);
    insert(&s, Arc::clone(&pending));
    assert!(live_cell(&s, &out(&hash), true).is_unknown());
    let CellStatus::Live(cell) = live_cell(&s, &OutPoint::new(hash.clone(), 1), true) else {
        panic!()
    };
    let CellStatus::Live(no_data) = live_cell(&s, &OutPoint::new(hash.clone(), 1), false) else {
        panic!()
    };
    assert!(
        no_data.cell_output == cell.cell_output
            && no_data.data_bytes == 4
            && no_data.mem_cell_data.is_none()
            && no_data.mem_cell_data_hash.is_none()
    );
    assert!(
        cell.mem_cell_data.unwrap().as_ref() == b"live"
            && cell.mem_cell_data_hash == Some(CellOutput::calc_data_hash(b"live"))
    );
    assert!(live_cell(&s, &out(&pending.hash()), true).is_unknown());
    let compact = compact_transactions(&s, &[parent.proposal_short_id(), pending.proposal()]);
    assert!(compact.len() == 2 && compact[&pending.proposal()] == *pending.transaction);
    let mut alt = hash.as_slice().to_vec();
    alt[31] ^= 1;
    let alt = Byte32::from_slice(&alt).unwrap();
    assert_eq!(
        ProposalShortId::from_tx_hash(&alt),
        parent.proposal_short_id()
    );
    assert!(
        transaction(&s, &alt, &config()).unwrap().is_none()
            && live_cell(&s, &OutPoint::new(alt.clone(), 1), true).is_unknown()
            && accepted_with_cycles(&s, &[alt]).is_empty()
    );
    assert_eq!(accepted_with_cycles(&s, &[hash]), vec![(parent, 17)]);

    // 3. Queued/popped Verify owner stays hidden until acceptance even when proposed.
    let base = crate::test_support::genesis_snapshot();
    let t = tx(6011);
    let snap = snapshot_with(
        &base,
        base.tip_header().clone(),
        ProposalView::new([], [t.proposal_short_id()]),
    );
    let s = Store::new(snap, &config()).unwrap();
    let cand = entry(&s, t, ingress::remote_source(5.into(), 42).unwrap());
    let cand = cand.with_phase(Phase::Verify(Arc::clone(
        verification_fixture(&s, &cand, 1, 42, Status::Proposed).resolved(),
    )));
    insert(&s, Arc::clone(&cand));
    assert_eq!(summary(&s, &config()).unwrap().verify_queue_size, 1);
    let mut popped = s
        .pop(WorkStage::Verify, WorkSelection::Any)
        .unwrap()
        .unwrap();
    assert!(
        summary(&s, &config()).unwrap().verify_queue_size == 0
            && transaction_status(&s, &cand.hash()).is_none()
            && transaction(&s, &cand.hash(), &config()).unwrap().is_none()
    );
    assert!(
        commit_admission(&s, &cand, 1, 42, Status::Proposed, &config())
            .unwrap()
            .1
            .is_none()
    );
    popped.mark_handled();
    assert_eq!(
        transaction_status(&s, &cand.hash()),
        Some((TxStatus::Proposed, Some(42)))
    );
    assert_eq!(
        transaction(&s, &cand.hash(), &config())
            .unwrap()
            .unwrap()
            .tx_status,
        TxStatus::Proposed
    );
    assert_eq!(
        (
            summary(&s, &config()).unwrap().proposed_size,
            summary(&s, &config()).unwrap().verify_queue_size
        ),
        (1, 0)
    );

    // 4. Waiting dependencies remain RPC orphans across all proposal windows.
    let (_, base) = chain_store(Arc::new(ckb_test_chain_utils::always_success_consensus()));
    let t = funded_tx(out(&tx(6012).hash()), 19_999_999_000);
    let prop = t.proposal_short_id();
    for props in [
        ProposalView::default(),
        ProposalView::new([prop.clone()], []),
        ProposalView::new([], [prop]),
    ] {
        let s = Store::new(
            snapshot_with(&base, base.tip_header().clone(), props),
            &config(),
        )
        .unwrap();
        let cand = entry(&s, t.clone(), ingress::remote_source(5.into(), 42).unwrap());
        let (_, jobs::Resolution::Waiting(keys, premises)) =
            jobs::resolve(&s, &cand, &config(), None).unwrap()
        else {
            panic!()
        };
        s.check_premises(s.snapshot().0, &premises).unwrap();
        insert(&s, cand.with_phase(Phase::Waiting(keys)));
        let info = summary(&s, &config()).unwrap();
        assert_eq!(
            (info.pending_size, info.proposed_size, info.orphan_size),
            (0, 0, 1)
        );
        assert!(
            detail(&s, &cand.hash(), &config()).unwrap().entry_status == "unknown"
                && transaction_status(&s, &cand.hash()).is_none()
                && ids(&s).pending.is_empty()
                && ids(&s).proposed.is_empty()
        );
    }
}

#[test]
fn fee_samples_estimates_and_canonical_storage_fallback_enforce_boundaries() {
    let s = Store::new(chain_snapshot(), &config()).unwrap();
    assert!(
        live_cell(
            &s,
            &ckb_test_chain_utils::create_always_success_out_point(),
            true
        )
        .is_live()
    );
    assert!(estimate_fee(&s, &config(), crate::constants::MIN_ESTIMATE_TARGET - 1).is_err());
    assert!(estimate_fee(&s, &config(), crate::constants::MAX_ESTIMATE_TARGET + 1).is_err());
    assert_eq!(
        estimate_fee(&s, &config(), crate::constants::MIN_ESTIMATE_TARGET).unwrap(),
        FeeRate::zero()
    );

    // Fee samples match accepted RPC entries.
    let s = store();
    for (i, st) in [Status::Pending, Status::Gap, Status::Proposed]
        .into_iter()
        .enumerate()
    {
        accept(&s, tx(7200 + i as u32), 1000 + i as u64, 9, st);
    }
    insert(&s, entry(&s, tx(7210), Source::Local));
    let proj = entry_info(&s, &config()).unwrap();
    let mut expected: Vec<_> = proj
        .pending
        .into_values()
        .chain(proj.proposed.into_values())
        .map(|v| FeeSample::new(v.size as usize, v.cycles, v.fee))
        .collect();
    expected.sort_unstable();
    let mut actual = fee_samples(&s);
    actual.sort_unstable();
    assert_eq!(actual, expected);

    // Fee estimation across byte/cycle limits, target blocks, and minimum rate floor.
    let size = tx(0).data().serialized_size_in_block();
    let cycles = 1_000;
    let cfg = TxPoolConfig {
        min_fee_rate: FeeRate::from_u64(42),
        ..config()
    };
    for (block_bytes, block_cycles, blocks, threshold_fee) in [
        (10_000, 10_000_000, 1, None),
        (3 * size, 10_000_000, 1, Some(4_000)),
        (3 * size + 1, 10_000_000, 1, Some(3_000)),
        (3 * size, 10_000_000, 2, Some(2_000)),
        (3 * size, 10_000_000, 3, None),
        (10_000, 3 * cycles, 1, Some(4_000)),
        (10_000, 3 * cycles + 1, 1, Some(3_000)),
        (10_000, 3 * cycles, 2, Some(2_000)),
        (5 * size, 3 * cycles, 1, Some(4_000)),
        (3 * size, 5 * cycles, 1, Some(4_000)),
    ] {
        let consensus = ckb_chain_spec::consensus::ConsensusBuilder::default()
            .max_block_bytes(block_bytes as u64)
            .max_block_cycles(block_cycles)
            .build();
        let target = consensus.tx_proposal_window().closest() + blocks;
        let s = Store::new(chain_store(Arc::new(consensus)).1, &cfg).unwrap();
        for rank in 1..=6 {
            accept(
                &s,
                tx(rank),
                u64::from(rank) * 1_000,
                cycles,
                Status::Pending,
            );
        }
        let expected = threshold_fee.map_or(cfg.min_fee_rate, |fee| {
            FeeRate::calculate(
                Capacity::shannons(fee),
                get_transaction_weight(size, cycles),
            )
        });
        assert_eq!(estimate_fee(&s, &cfg, target).unwrap(), expected);
    }
}

#[test]
fn summary_and_entry_info_track_phase_snapshot_and_dag_aggregates() {
    // 1. Summary tracks phase, timestamp maximum release, and ClearScope::All.
    let s = store();
    let a = accept_unforced(&s, tx(6490), 1, 7);
    let a = {
        let o = s.must_owner(&a);
        let mut acc = o.accepted().unwrap().clone();
        acc.timestamp = 77;
        replace(&s, o, Phase::Accepted(acc))
    };
    let b = accept(&s, tx(6491), 1, 11, Status::Proposed);
    let b = {
        let o = s.must_owner(&b);
        let mut acc = o.accepted().unwrap().clone();
        acc.timestamp = 88;
        replace(&s, o, Phase::Accepted(acc))
    };
    let waiting = entry(&s, tx(6492), Source::Local)
        .with_phase(Phase::Waiting([out(&tx(6493).hash())].into()));
    insert(&s, Arc::clone(&waiting));
    let bytes = a.accepted().unwrap().size + b.accepted().unwrap().size;
    let info = summary(&s, &config()).unwrap();
    assert_eq!(
        (
            info.pending_size,
            info.proposed_size,
            info.orphan_size,
            info.total_tx_size,
            info.total_tx_cycles,
            info.last_txs_updated_at
        ),
        (1, 1, 1, bytes, 18, 88)
    );

    install_proposals(&s, ProposalView::new([], [a.proposal()]));
    assert!(Arc::ptr_eq(&s.must_owner(&a.hash()), &a));
    let info = summary(&s, &config()).unwrap();
    assert_eq!(
        (
            info.pending_size,
            info.proposed_size,
            info.orphan_size,
            info.total_tx_size,
            info.total_tx_cycles,
            info.last_txs_updated_at
        ),
        (0, 2, 1, bytes, 18, 88)
    );

    replace(&s, waiting, Phase::Resolve);
    delete(&s, Arc::clone(&b)).unwrap();
    let info = summary(&s, &config()).unwrap();
    assert_eq!(
        (
            info.pending_size,
            info.proposed_size,
            info.orphan_size,
            info.verify_queue_size,
            info.total_tx_size,
            info.total_tx_cycles,
            info.last_txs_updated_at
        ),
        (0, 1, 0, 1, a.accepted().unwrap().size, 7, 77)
    );
    assert!(matches!(delete(&s, b), Err(Error::Stale)));
    super::super::chain::commit_clear(&s, ClearScope::All).unwrap();
    let info = summary(&s, &config()).unwrap();
    assert_eq!(
        (
            info.pending_size,
            info.proposed_size,
            info.orphan_size,
            info.verify_queue_size,
            info.total_tx_size,
            info.total_tx_cycles,
            info.last_txs_updated_at
        ),
        (0, 0, 0, 0, 0, 0, 0)
    );

    // 2. entry_info matches aggregates map across direct, filtered mixed-phase, and zero-limit paths.
    let cfg = config();
    let s = store();
    let indep = accept(&s, output_tx(9_500), 1_000, 10, Status::Proposed);
    let r = accept(&s, output_tx(9_501), 2_000, 20, Status::Proposed);
    let l = accept(&s, spend_in(9_502, &[&r]), 3_000, 30, Status::Gap);
    let m = accept(
        &s,
        spend(9_503, &[], &[OutPoint::new(r, 0)]),
        4_000,
        40,
        Status::Pending,
    );
    let j = accept(
        &s,
        spend(9_504, &[OutPoint::new(l, 0), OutPoint::new(m, 0)], &[]),
        5_000,
        50,
        Status::Pending,
    );

    let check = |label: &str| {
        let info = entry_info(&s, &cfg).unwrap();
        let captured = s.capture_all();
        let acc: Vec<_> = captured
            .owners
            .iter()
            .filter(|e| e.accepted().is_some())
            .collect();
        let expected =
            membership::aggregates(acc.iter().copied(), cfg.max_ancestors_count).unwrap();
        assert_eq!(
            info.pending.len() + info.proposed.len(),
            acc.len(),
            "{label}"
        );
        for owner in acc {
            let (h, v) = (owner.hash(), owner.accepted().unwrap());
            let act = info
                .proposed
                .get(&h)
                .or_else(|| info.pending.get(&h))
                .unwrap();
            let t = expected[&hash_key(&h)];
            assert_eq!(
                (act.cycles, act.size, act.fee),
                (v.scripts.cycles(), v.size as u64, v.fee),
                "{label}"
            );
            assert_eq!(
                (
                    act.ancestors_size,
                    act.ancestors_cycles,
                    act.ancestors_count
                ),
                (
                    t.ancestors.bytes as u64,
                    t.ancestors.cycles,
                    t.ancestors.count as u64
                ),
                "{label}"
            );
            assert_eq!(
                (act.descendants_size, act.descendants_cycles),
                (t.descendants.bytes as u64, t.descendants.cycles),
                "{label}"
            );
        }
        info
    };
    let all = check("all accepted");
    assert!(
        all.proposed.len() == 2
            && all.pending.len() == 3
            && all.proposed.contains_key(&indep)
            && all.pending.contains_key(&j)
    );
    let w = entry(&s, output_tx(9_510), Source::Local);
    insert(&s, Arc::clone(&w));
    replace(&s, w, Phase::Waiting(BTreeSet::new()));
    let rep = entry(&s, output_tx(9_511), Source::Local);
    let rep_h = rep.hash();
    insert(&s, Arc::clone(&rep));
    replace(
        &s,
        rep,
        Phase::Replaced(RecoveryTriggers::RetryInputs(BTreeSet::new())),
    );
    assert_eq!(check("mixed phases").conflicted, vec![rep_h]);
    assert!(matches!(
        entry_info(
            &s,
            &TxPoolConfig {
                max_ancestors_count: 0,
                ..cfg
            }
        ),
        Err(Error::Rejected(
            crate::error::Reject::ExceededMaximumAncestorsCount
        ))
    ));
}
