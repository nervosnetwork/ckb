use super::*;
use crate::authority::chain::ClearScope;
use crate::authority::store::Captured;
use crate::authority::{
    model::{Phase, RecoveryTriggers, Source, hash_key},
    queue::{WorkSelection, WorkStage},
    ranks,
    state::OwnerEdit,
    tests::common::*,
};
use ckb_types::{
    bytes::Bytes,
    core::{Capacity, TransactionBuilder},
    packed::CellOutput,
};
use std::{collections::BTreeSet, sync::Arc};

#[test]
fn input_snapshot_reconstructs_membership_without_notifications_or_owner_retention() {
    let store = store();
    let cache = InputSnapshotCache::default();
    let mut accepted = std::collections::HashSet::new();
    for (index, status) in [Status::Pending, Status::Gap, Status::Proposed]
        .into_iter()
        .enumerate()
    {
        let point = OutPoint::new(tx(6800 + index as u32).hash(), 0);
        let transaction = spend(6810 + index as u32, std::slice::from_ref(&point), &[]);
        accept(&store, transaction, 1000, 1, status);
        accepted.insert(point);
    }
    let before = cache.capture(&store).unwrap();
    assert_eq!(*before.inputs, accepted);
    assert_eq!(before.tip_hash, store.snapshot().1.tip_hash());

    let unresolved = entry(
        &store,
        spend(6820, &[OutPoint::default()], &[]),
        Source::Local,
    );
    insert(&store, Arc::clone(&unresolved));
    let waiting = replace(&store, unresolved, Phase::Waiting(BTreeSet::new()));
    replace(
        &store,
        waiting,
        Phase::Replaced(RecoveryTriggers::RetryInputs(BTreeSet::new())),
    );
    let unchanged = cache.capture(&store).unwrap();
    assert!(Arc::ptr_eq(&before.inputs, &unchanged.inputs));

    let owner = store.capture_accepted().owners.pop().unwrap();
    let retained = Arc::downgrade(&owner);
    let removed: Vec<_> = owner.transaction.input_pts_iter().collect();
    delete(&store, owner).unwrap();
    let after = cache.capture(&store).unwrap();
    for point in removed {
        accepted.remove(&point);
    }
    assert_eq!(*after.inputs, accepted);
    assert!(
        retained.upgrade().is_none(),
        "snapshots retain no owner or VM state"
    );
    assert_eq!(
        before.inputs.len(),
        3,
        "published snapshots remain immutable"
    );

    super::super::chain::commit_clear(&store, ClearScope::All).unwrap();
    assert!(cache.capture(&store).unwrap().inputs.is_empty());
}

#[test]
fn input_snapshot_tracks_chain_changes_without_membership_changes() {
    let store = store();
    let cache = InputSnapshotCache::default();
    let before = cache.capture(&store).unwrap();
    let Captured { snapshot: base, .. } = store.capture_accepted();
    let next = snapshot_with(
        &base,
        base.tip_header().as_advanced_builder().nonce(1u128).build(),
        ckb_proposal_table::ProposalView::default(),
    );
    let tip_hash = next.tip_hash();
    install_snapshot(&store, next, Vec::new()).unwrap();
    let after = cache.capture(&store).unwrap();
    assert_ne!(before.tip_hash, after.tip_hash);
    assert_eq!(after.tip_hash, tip_hash);
    assert_eq!(before.inputs, after.inputs);
}

#[test]
fn detail_ranks_follow_a_shared_ancestor_replacement_with_unchanged_children() {
    let store = store();
    let priced = |transaction: TransactionView, rate: u64| {
        let fee = get_transaction_weight(transaction.data().serialized_size_in_block(), 1) * rate;
        accept(&store, transaction, fee, 1, Status::Pending)
    };
    let root = priced(output_tx(6550), 0);
    let point = OutPoint::new(root.clone(), 0);
    let left = priced(spend(6551, &[], std::slice::from_ref(&point)), 11);
    let right = priced(spend(6552, &[], &[point]), 11);
    let join = priced(
        spend(
            6553,
            &[],
            &[OutPoint::new(left, 0), OutPoint::new(right, 0)],
        ),
        11,
    );
    let probe = priced(output_tx(6554), 10);
    let before = detail(&store, &probe, &config()).unwrap();
    assert!(
        detail(
            &store,
            &probe,
            &TxPoolConfig {
                max_ancestors_count: 3,
                ..config()
            }
        )
        .is_err(),
        "the shared join still exceeds a tighter query limit"
    );
    assert_eq!(before.rank_in_pending, 1);
    assert_eq!(
        detail(&store, &root, &config()).unwrap().descendants_count,
        3
    );
    let old = store.point(&root).1.unwrap();
    let weak = Arc::downgrade(&old);
    let mut value = old.accepted().unwrap().clone();
    value.fee = Capacity::shannons(1_000_000);
    replace(&store, old, Phase::Accepted(value));
    assert!(
        weak.upgrade().is_none(),
        "a rank projection must release old owners"
    );
    let after = detail(&store, &probe, &config()).unwrap();
    assert_eq!(after.rank_in_pending, 5);
    assert_eq!(after.pending_count, before.pending_count);
    let merged = detail(&store, &join, &config()).unwrap();
    assert_eq!((merged.ancestors_count, merged.descendants_count), (3, 0));
    assert!(merged.score_sortkey.ancestors_fee.as_u64() > 1_000_000);
}

fn install_proposals(
    store: &Store,
    backing: &ckb_test_chain_utils::MockStore,
    proposals: ckb_proposal_table::ProposalView,
) {
    let (_, base) = store.snapshot();
    let next = Arc::new(Snapshot::new(
        base.tip_header().clone(),
        base.total_difficulty().clone(),
        base.epoch_ext().clone(),
        backing.store().get_snapshot(),
        proposals,
        base.cloned_consensus(),
    ));
    install_snapshot(store, next, Vec::new()).unwrap();
}

#[test]
fn proposed_detail_checks_the_limit_without_building_unused_pending_ranks() {
    let store = store();
    let proposed = accept(&store, tx(6555), 1, 1, Status::Proposed);
    let root = accept(&store, output_tx(6556), 1, 1, Status::Pending);
    accept(
        &store,
        spend(6557, &[OutPoint::new(root, 0)], &[]),
        1,
        1,
        Status::Pending,
    );
    assert!(store.ranked_detail(&proposed, 1).is_err());
    assert_eq!(
        store.ranked_detail(&proposed, 2).unwrap().rank_in_pending,
        0
    );
    let state = store.state_read();
    assert!(!state.unproposed_ranks.is_current(state.rank_generation, 2));
}

#[test]
fn pending_ranks_follow_proposal_window_changes_without_owner_edits() {
    let store = store();
    let high = accept(&store, tx(6560), 1000, 1, Status::Pending);
    let original = store.point(&high).1.unwrap();
    let mut value = original.accepted().unwrap().clone();
    value.forced_status = None;
    let owner = replace(&store, original, Phase::Accepted(value));
    let low = accept(&store, tx(6561), 1, 1, Status::Pending);
    // Lazily unbuilt before the first detail query, then installed and maintained.
    {
        let state = store.state_read();
        assert!(
            !state
                .unproposed_ranks
                .is_current(state.rank_generation, usize::MAX)
        );
    }
    assert_eq!(detail(&store, &low, &config()).unwrap().rank_in_pending, 2);
    {
        let state = store.state_read();
        assert!(
            state
                .unproposed_ranks
                .is_current(state.rank_generation, usize::MAX)
        );
    }
    let backing = ckb_test_chain_utils::MockStore::default();
    for (proposals, rank) in [
        (
            ckb_proposal_table::ProposalView::new([], [owner.proposal()]),
            1,
        ),
        (ckb_proposal_table::ProposalView::default(), 2),
    ] {
        install_proposals(&store, &backing, proposals);
        assert!(Arc::ptr_eq(&store.point(&high).1.unwrap(), &owner));
        assert_eq!(
            detail(&store, &low, &config()).unwrap().rank_in_pending,
            rank
        );
    }
}

#[test]
fn promotion_removal_and_forced_status_share_the_same_pending_rank() {
    let store = store();
    let backing = ckb_test_chain_utils::MockStore::default();
    let canonical = accept(&store, tx(6570), 10_000, 1, Status::Pending);
    let before = store.point(&canonical).1.unwrap();
    let mut accepted = before.accepted().unwrap().clone();
    accepted.forced_status = None;
    let canonical = replace(&store, before, Phase::Accepted(accepted));
    let forced = accept(&store, tx(6571), 10, 1, Status::Pending);
    let forced_owner = store.point(&forced).1.unwrap();
    let target = accept(&store, tx(6572), 1, 1, Status::Pending);
    assert_eq!(
        detail(&store, &target, &config()).unwrap().rank_in_pending,
        3
    );
    install_proposals(
        &store,
        &backing,
        ckb_proposal_table::ProposalView::new([], [canonical.proposal(), forced_owner.proposal()]),
    );
    // Remove the promoted owner and add a new pending competitor before the first read.
    delete(&store, canonical).unwrap();
    accept(&store, tx(6573), 100, 1, Status::Pending);
    let observed = detail(&store, &target, &config()).unwrap();
    assert_eq!(
        (
            observed.rank_in_pending,
            observed.pending_count,
            observed.proposed_count
        ),
        (3, 3, 0)
    );
    let forced = detail(&store, &forced, &config()).unwrap();
    assert_eq!(
        (forced.entry_status.as_str(), forced.rank_in_pending),
        ("pending", 2)
    );
}

#[test]
fn optional_replacement_fee_overflow_keeps_transaction_and_status_visible() {
    let store = store();
    let hash = accept(&store, tx(6000), u64::MAX, 7, Status::Pending);
    let found = transaction(&store, &hash, &rbf_config()).unwrap().unwrap();
    assert_eq!(
        transaction_status(&store, &hash),
        Some((TxStatus::Pending, Some(7)))
    );
    assert_eq!(found.fee, Some(Capacity::shannons(u64::MAX)));
    assert_eq!(found.min_replace_fee, None);
    assert_eq!(
        detail(&store, &hash, &rbf_config())
            .unwrap()
            .descendants_count,
        0
    );
}

#[test]
fn descendant_fee_saturation_remains_exact_after_removing_one_reader() {
    let store = store();
    let parent = output_tx(6001);
    let point = OutPoint::new(parent.hash(), 0);
    let readers = [
        spend(6002, &[], std::slice::from_ref(&point)),
        spend(6003, &[], &[point]),
    ];
    let parent_hash = accept(&store, parent.clone(), 1000, 1, Status::Pending);
    let reader_fee = u64::MAX / 2 + 1000;
    for reader in &readers {
        accept(&store, reader.clone(), reader_fee, 1, Status::Pending);
    }
    let config = rbf_config();
    assert_eq!(
        transaction(&store, &parent_hash, &config)
            .unwrap()
            .unwrap()
            .min_replace_fee,
        None
    );
    // Even with a zero RBF increment (`min_rbf_rate = 1`), overflowing
    // `descendants.fee` > u64::MAX must still yield `None` (consistent with `validate_rbf_fee`).
    let zero_inc_cfg = TxPoolConfig {
        min_rbf_rate: FeeRate::from_u64(1),
        ..super::super::tests::common::config()
    };
    assert_eq!(
        zero_inc_cfg
            .min_rbf_rate
            .fee(parent.data().serialized_size_in_block() as u64),
        Capacity::zero()
    );
    assert_eq!(
        transaction(&store, &parent_hash, &zero_inc_cfg)
            .unwrap()
            .unwrap()
            .min_replace_fee,
        None
    );
    assert_eq!(
        detail(&store, &parent_hash, &config)
            .unwrap()
            .descendants_count,
        2
    );
    let before = store.point(&readers[1].hash()).1.unwrap();
    delete(&store, before).unwrap();
    let expected = Capacity::shannons(1000 + reader_fee)
        .safe_add(
            config
                .min_rbf_rate
                .fee(parent.data().serialized_size_in_block() as u64),
        )
        .unwrap();
    assert_eq!(
        transaction(&store, &parent_hash, &config)
            .unwrap()
            .unwrap()
            .min_replace_fee,
        Some(expected)
    );
    assert_eq!(
        detail(&store, &parent_hash, &config)
            .unwrap()
            .descendants_count,
        1
    );
    assert_eq!(
        entry_info(&store, &config).unwrap().pending[&parent_hash].descendants_size,
        (parent.data().serialized_size_in_block() + readers[0].data().serialized_size_in_block())
            as u64
    );
}

#[test]
fn history_is_hidden_from_live_queries_but_exposed_in_conflicted_entries() {
    let store = store();
    let victim = entry(&store, tx(6004), Source::Local);
    let victim = victim.with_phase(Phase::Replaced(RecoveryTriggers::BlockedDependencies(
        BTreeSet::new(),
    )));
    insert(&store, Arc::clone(&victim));
    let pending = entry(&store, tx(6005), Source::Local);
    insert(&store, Arc::clone(&pending));
    let accepted = accept(&store, tx(6006), 1000, 9, Status::Pending);
    assert!(transaction_status(&store, &victim.hash()).is_none());
    assert!(
        transaction(&store, &victim.hash(), &config())
            .unwrap()
            .is_none()
    );
    assert!(
        transaction(&store, &pending.hash(), &config())
            .unwrap()
            .is_none()
    );
    for hash in [victim.hash(), pending.hash(), tx(6007).hash()] {
        assert_eq!(
            detail(&store, &hash, &config()).unwrap(),
            PoolTxDetailInfo::with_unknown()
        );
    }
    assert_eq!(ids(&store).pending, vec![accepted]);
    let info = summary(&store, &config()).unwrap();
    assert_eq!(info.pending_size, 1);
    assert_eq!(info.verify_queue_size, 1);
    assert_eq!(info.orphan_size, 0);
    assert_eq!(
        entry_info(&store, &config()).unwrap().conflicted,
        vec![victim.hash()]
    );
    assert_eq!(
        store.filter_fresh_proposals(vec![
            victim.proposal(),
            pending.proposal(),
            tx(6007).proposal_short_id()
        ]),
        vec![tx(6007).proposal_short_id()]
    );
}

#[test]
fn fresh_proposal_filter_preserves_absent_id_order_and_duplicates_across_all_phases() {
    let store = store();
    let mut present = Vec::new();
    for (index, status) in [Status::Pending, Status::Gap, Status::Proposed]
        .into_iter()
        .enumerate()
    {
        let hash = accept(&store, tx(6600 + index as u32), 1, 1, status);
        present.push(ProposalShortId::from_tx_hash(&hash));
    }
    let resolving = entry(&store, tx(6603), Source::Local);
    let verifying = entry(&store, tx(6604), Source::Local);
    let verifying = verifying.with_phase(Phase::Verify(Arc::clone(
        verification_fixture(&store, &verifying, 1, 1, Status::Pending).resolved(),
    )));
    let waiting =
        entry(&store, tx(6605), Source::Local).with_phase(Phase::Waiting(BTreeSet::from([
            OutPoint::new(tx(6606).hash(), 0),
        ])));
    let replaced = entry(&store, tx(6607), Source::Local).with_phase(Phase::Replaced(
        RecoveryTriggers::BlockedDependencies(BTreeSet::new()),
    ));
    for owner in [resolving, verifying, waiting, replaced] {
        present.push(owner.proposal());
        insert(&store, owner);
    }
    let unknown = [tx(6608).proposal_short_id(), tx(6609).proposal_short_id()];
    let mut ids = vec![unknown[1].clone(), present[0].clone(), unknown[0].clone()];
    ids.extend(present);
    ids.push(unknown[1].clone());
    assert_eq!(
        store.filter_fresh_proposals(ids),
        vec![unknown[1].clone(), unknown[0].clone(), unknown[1].clone()]
    );
    assert!(store.filter_fresh_proposals(Vec::new()).is_empty());
}

#[test]
fn live_overlay_compact_payloads_and_raw_hash_cycle_lookup_keep_their_boundaries() {
    let store = store();
    let parent = TransactionBuilder::default()
        .version(6008u32)
        .output(CellOutput::default())
        .output_data(Bytes::from_static(b"spent").pack())
        .output(CellOutput::default())
        .output_data(Bytes::from_static(b"live").pack())
        .build();
    let hash = accept(&store, parent.clone(), 1, 17, Status::Pending);
    accept(
        &store,
        spend(6009, &[OutPoint::new(hash.clone(), 0)], &[]),
        1,
        1,
        Status::Pending,
    );
    let pending = entry(&store, output_tx(6010), Source::Local);
    insert(&store, Arc::clone(&pending));
    assert!(live_cell(&store, &OutPoint::new(hash.clone(), 0), true).is_unknown());
    let CellStatus::Live(cell) = live_cell(&store, &OutPoint::new(hash.clone(), 1), true) else {
        panic!("unspent output is live")
    };
    let CellStatus::Live(without_data) = live_cell(&store, &OutPoint::new(hash.clone(), 1), false)
    else {
        panic!("unspent output is live without data")
    };
    assert_eq!(without_data.cell_output, cell.cell_output);
    assert_eq!(without_data.data_bytes, cell.data_bytes);
    assert_eq!(without_data.out_point, cell.out_point);
    assert_eq!(cell.out_point, OutPoint::new(hash.clone(), 1));
    assert_eq!(cell.data_bytes, 4);
    assert_eq!(
        cell.mem_cell_data_hash,
        Some(CellOutput::calc_data_hash(b"live"))
    );
    assert!(without_data.mem_cell_data.is_none());
    assert!(without_data.mem_cell_data_hash.is_none());
    assert_eq!(cell.mem_cell_data.unwrap().as_ref(), b"live");
    assert!(live_cell(&store, &OutPoint::new(pending.hash(), 0), true).is_unknown());
    let compact = compact_transactions(&store, &[parent.proposal_short_id(), pending.proposal()]);
    assert_eq!(compact.len(), 2);
    assert_eq!(compact[&pending.proposal()], *pending.transaction);
    let mut alternate = hash.as_slice().to_vec();
    alternate[31] ^= 1;
    let alternate = Byte32::from_slice(&alternate).unwrap();
    assert_eq!(
        ProposalShortId::from_tx_hash(&alternate),
        parent.proposal_short_id()
    );
    assert!(
        transaction(&store, &alternate, &config())
            .unwrap()
            .is_none()
    );
    assert!(live_cell(&store, &OutPoint::new(alternate.clone(), 1), true).is_unknown());
    assert!(accepted_with_cycles(&store, &[alternate]).is_empty());
    assert_eq!(accepted_with_cycles(&store, &[hash]), vec![(parent, 17)]);
}

#[test]
fn verification_owner_and_declared_cycles_are_hidden_until_acceptance() {
    let base = crate::test_support::genesis_snapshot();
    let transaction = tx(6011);
    let backing = ckb_test_chain_utils::MockStore::default();
    let snapshot = Arc::new(Snapshot::new(
        base.tip_header().clone(),
        base.total_difficulty().clone(),
        base.epoch_ext().clone(),
        backing.store().get_snapshot(),
        ckb_proposal_table::ProposalView::new([], [transaction.proposal_short_id()]),
        base.cloned_consensus(),
    ));
    let store = Store::new(snapshot, &config()).unwrap();
    let candidate = entry(
        &store,
        transaction,
        super::super::ingress::remote_source(5.into(), 42).unwrap(),
    );
    let candidate = candidate.with_phase(Phase::Verify(Arc::clone(
        verification_fixture(&store, &candidate, 1, 42, Status::Proposed).resolved(),
    )));
    insert(&store, Arc::clone(&candidate));
    assert_eq!(summary(&store, &config()).unwrap().verify_queue_size, 1);
    let mut selected = store
        .pop(WorkStage::Verify, WorkSelection::Any)
        .unwrap()
        .unwrap();
    assert_eq!(summary(&store, &config()).unwrap().verify_queue_size, 0);
    assert!(transaction_status(&store, &candidate.hash()).is_none());
    assert!(
        super::transaction(&store, &candidate.hash(), &config())
            .unwrap()
            .is_none()
    );
    let (_, reject) =
        commit_admission(&store, &candidate, 1, 42, Status::Proposed, &config()).unwrap();
    assert!(reject.is_none());
    selected.mark_handled();
    assert_eq!(
        transaction_status(&store, &candidate.hash()),
        Some((TxStatus::Proposed, Some(42)))
    );
    assert_eq!(
        super::transaction(&store, &candidate.hash(), &config())
            .unwrap()
            .unwrap()
            .tx_status,
        TxStatus::Proposed
    );
    let info = summary(&store, &config()).unwrap();
    assert_eq!(info.proposed_size, 1);
    assert_eq!(info.verify_queue_size, 0);
}

#[test]
fn waiting_dependencies_remain_rpc_orphans_across_proposal_windows() {
    use crate::authority::{ingress, jobs};
    use ckb_proposal_table::ProposalView;

    let (backing, base) = chain_store(Arc::new(ckb_test_chain_utils::always_success_consensus()));
    let transaction = funded_tx(OutPoint::new(tx(6012).hash(), 0), 19_999_999_000);
    let proposal = transaction.proposal_short_id();
    for proposals in [
        ProposalView::default(),
        ProposalView::new([proposal.clone()], []),
        ProposalView::new([], [proposal]),
    ] {
        let snapshot = Arc::new(Snapshot::new(
            base.tip_header().clone(),
            base.total_difficulty().clone(),
            base.epoch_ext().clone(),
            backing.store().get_snapshot(),
            proposals,
            base.cloned_consensus(),
        ));
        let store = Store::new(snapshot, &config()).unwrap();
        let candidate = entry(
            &store,
            transaction.clone(),
            ingress::remote_source(5.into(), 42).unwrap(),
        );
        let jobs::Resolution::Waiting(keys, premises) =
            jobs::resolve(&store, &candidate, &config()).unwrap()
        else {
            panic!("the missing producer must prevent admission in every proposal window");
        };
        store.check_premises(store.snapshot().0, &premises).unwrap();
        insert(&store, candidate.with_phase(Phase::Waiting(keys)));
        let info = summary(&store, &config()).unwrap();
        assert_eq!(
            (info.pending_size, info.proposed_size, info.orphan_size),
            (0, 0, 1)
        );
        assert_eq!(
            detail(&store, &candidate.hash(), &config())
                .unwrap()
                .entry_status,
            "unknown"
        );
        assert!(transaction_status(&store, &candidate.hash()).is_none());
        assert!(ids(&store).pending.is_empty());
        assert!(ids(&store).proposed.is_empty());
    }
}

#[test]
fn canonical_storage_fallback_and_fee_target_validation_remain_available() {
    let store = Store::new(chain_snapshot(), &config()).unwrap();
    assert!(
        live_cell(
            &store,
            &ckb_test_chain_utils::create_always_success_out_point(),
            true
        )
        .is_live()
    );
    assert!(estimate_fee(&store, &config(), crate::constants::MIN_ESTIMATE_TARGET - 1).is_err());
    assert!(estimate_fee(&store, &config(), crate::constants::MAX_ESTIMATE_TARGET + 1).is_err());
    assert_eq!(
        estimate_fee(&store, &config(), crate::constants::MIN_ESTIMATE_TARGET).unwrap(),
        FeeRate::zero()
    );
}

#[test]
fn fee_samples_match_accepted_rpc_entries() {
    let store = store();
    for (index, status) in [Status::Pending, Status::Gap, Status::Proposed]
        .into_iter()
        .enumerate()
    {
        accept(
            &store,
            tx(7200 + index as u32),
            1000 + index as u64,
            9,
            status,
        );
    }
    insert(&store, entry(&store, tx(7210), Source::Local));
    let projection = entry_info(&store, &config()).unwrap();
    let mut expected: Vec<_> = projection
        .pending
        .into_values()
        .chain(projection.proposed.into_values())
        .map(|value| FeeSample::new(value.size as usize, value.cycles, value.fee))
        .collect();
    expected.sort_unstable();
    let mut actual = fee_samples(&store);
    actual.sort_unstable();
    assert_eq!(actual, expected);
}

#[test]
fn fee_estimate_preserves_capacity_boundaries_block_targets_and_minimum_rate() {
    let size = tx(0).data().serialized_size_in_block();
    let cycles = 1_000;
    let config = TxPoolConfig {
        min_fee_rate: FeeRate::from_u64(42),
        ..config()
    };
    // Six equally sized independent entries have descending fees 6,000..1,000.
    // At an exact three-entry limit, fee 4,000 sets the first threshold and
    // 2,000 the second. With any extra capacity the first threshold is 3,000.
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
        let (_, snapshot) = chain_store(Arc::new(consensus));
        let store = Store::new(snapshot, &config).unwrap();
        for rank in 1..=6 {
            accept(
                &store,
                tx(rank),
                u64::from(rank) * 1_000,
                cycles,
                Status::Pending,
            );
        }
        let expected = threshold_fee.map_or(config.min_fee_rate, |fee| {
            FeeRate::calculate(
                Capacity::shannons(fee),
                get_transaction_weight(size, cycles),
            )
        });
        assert_eq!(
            estimate_fee(&store, &config, target).unwrap(),
            expected,
            "bytes={block_bytes}, cycles={block_cycles}, blocks={blocks}"
        );
    }
}

#[test]
fn replacement_fee_recapture_hides_a_target_returned_to_resolution() {
    let store = store();
    let hash = accept(&store, tx(6012), 1000, 17, Status::Pending);
    let (_, old) = store.point(&hash);
    let old = old.unwrap();
    assert_eq!(
        transaction(&store, &hash, &rbf_config())
            .unwrap()
            .unwrap()
            .cycles,
        Some(17)
    );
    replace(&store, old, Phase::Resolve);
    // The accepted point observation is stale after the target returns to
    // resolution. Retaining its payload does not retain a public acceptance.
    assert!(transaction(&store, &hash, &rbf_config()).unwrap().is_none());
    assert!(transaction_status(&store, &hash).is_none());
    assert_eq!(summary(&store, &config()).unwrap().verify_queue_size, 1);
}

#[test]
fn replacement_fee_walks_only_target_descendants_and_counts_shared_fanout_once() {
    let store = store();
    let parent = output_tx(6020);
    let hash = accept(&store, parent.clone(), 10, 1, Status::Pending);
    let point = OutPoint::new(hash.clone(), 0);
    let mut readers = Vec::new();
    // 1 parent + 98 direct readers + 1 shared diamond grandchild = 100
    // (the full single-mutation removable family budget).
    for nonce in 0..(crate::constants::MAX_POOL_MUTATION_CANDIDATES - 2) {
        let reader = spend(6100 + nonce as u32, &[], std::slice::from_ref(&point));
        accept(&store, reader.clone(), 1, 1, Status::Pending);
        readers.push(reader);
    }
    let shared = spend(
        6300,
        &[],
        &[
            OutPoint::new(readers[0].hash(), 0),
            OutPoint::new(readers[1].hash(), 0),
        ],
    );
    accept(&store, shared, 7, 1, Status::Pending);
    accept(&store, output_tx(6301), u64::MAX, 1, Status::Pending);
    // Deliberately narrow the query's ancestor policy: a full aggregate pass
    // would reject this existing graph. Descendant fee lookup has no such walk.
    let configuration = TxPoolConfig {
        max_ancestors_count: 1,
        ..rbf_config()
    };
    let AcceptedPoint {
        transaction: owner_tx,
        descendants,
        ..
    } = store.accepted_point(&hash, true).unwrap();
    assert_eq!(owner_tx.hash(), hash);
    let descendants = descendants.unwrap();
    assert_eq!(descendants.count, readers.len() + 2);
    assert_eq!(descendants.fee, 10 + readers.len() as u128 + 7);
    assert_eq!(
        store
            .state_read()
            .descendant_aggregate(&hash_key(&output_tx(6301).hash()))
            .unwrap()
            .count,
        1
    );
    let found = transaction(&store, &hash, &configuration).unwrap().unwrap();
    assert_eq!(
        found.min_replace_fee,
        Some(Capacity::shannons(
            10 + readers.len() as u64
                + 7
                + configuration
                    .min_rbf_rate
                    .fee(parent.data().serialized_size_in_block() as u64)
                    .as_u64()
        ))
    );
}

#[test]
fn detail_rank_preserves_ordering_equivalence_arrival_hash_and_status() {
    let store = store();
    let mut children = Vec::new();
    for (nonce, parent_fee, child_fee, status) in [
        (6400, 0, 200, Status::Pending),
        (6410, 10, 190, Status::Gap),
    ] {
        let parent = accept(&store, output_tx(nonce), parent_fee, 1, Status::Pending);
        children.push(accept(
            &store,
            spend(nonce + 1, &[OutPoint::new(parent, 0)], &[]),
            child_fee,
            1,
            status,
        ));
    }
    let proposed = accept(&store, output_tx(6420), 10000, 1, Status::Proposed);
    // Make arrival and hash order disagree, so a hash-only comparator cannot
    // accidentally satisfy the arrival tie-break assertion below.
    children.sort_unstable_by(|a, b| b.cmp(a));
    for (arrival, hash) in children.iter().enumerate() {
        let old = store.point(hash).1.unwrap();
        let after = Entry::try_new(
            Arc::clone(&old.transaction),
            arrival as u64,
            old.source,
            old.phase.clone(),
        )
        .unwrap();
        commit_edits(
            &store,
            vec![OwnerEdit::new(old.hash_bytes(), Some(old), Some(after))],
            Vec::new(),
        )
        .unwrap();
    }
    let owners = store.capture_accepted().owners;
    let members: std::collections::BTreeMap<_, _> = owners
        .into_iter()
        .map(|entry| (entry.hash(), entry))
        .collect();
    let totals = membership::aggregates(members.values(), config().max_ancestors_count).unwrap();
    let keys: Vec<_> = children
        .iter()
        .map(|hash| {
            ranks::score(
                members[hash].accepted().unwrap(),
                totals[&hash_key(hash)].ancestors,
            )
            .unwrap()
        })
        .collect();
    assert_ne!(keys[0], keys[1]);
    assert_eq!(keys[0].cmp(&keys[1]), std::cmp::Ordering::Equal);
    for (index, hash) in children.iter().enumerate() {
        let info = detail(&store, hash, &config()).unwrap();
        assert_eq!(info.rank_in_pending, index + 1, "arrival breaks score ties");
        assert_eq!((info.pending_count, info.proposed_count), (4, 1));
    }
    for hash in &children {
        let old = store.point(hash).1.unwrap();
        let after = Entry::try_new(
            Arc::clone(&old.transaction),
            100,
            old.source,
            old.phase.clone(),
        )
        .unwrap();
        commit_edits(
            &store,
            vec![OwnerEdit::new(old.hash_bytes(), Some(old), Some(after))],
            Vec::new(),
        )
        .unwrap();
    }
    children.sort_unstable();
    for (index, hash) in children.iter().enumerate() {
        assert_eq!(
            detail(&store, hash, &config()).unwrap().rank_in_pending,
            index + 1
        );
    }
    let info = detail(&store, &proposed, &config()).unwrap();
    assert_eq!(info.rank_in_pending, 0);
    assert_eq!((info.pending_count, info.proposed_count), (4, 1));
    assert_eq!(
        detail(&store, &tx(6421).hash(), &config())
            .unwrap()
            .entry_status,
        "unknown"
    );
}

#[test]
fn summary_tracks_phase_and_snapshot_changes_without_retaining_removed_maximum() {
    let store = store();
    let a = accept(&store, tx(6490), 1, 7, Status::Pending);
    let before = store.point(&a).1.unwrap();
    let mut accepted = before.accepted().unwrap().clone();
    accepted.forced_status = None;
    accepted.timestamp = 77;
    let a = replace(&store, before, Phase::Accepted(accepted));
    let b = accept(&store, tx(6491), 1, 11, Status::Proposed);
    let before = store.point(&b).1.unwrap();
    let mut accepted = before.accepted().unwrap().clone();
    accepted.timestamp = 88;
    let b = replace(&store, before, Phase::Accepted(accepted));
    let waiting = entry(&store, tx(6492), Source::Local)
        .with_phase(Phase::Waiting([OutPoint::new(tx(6493).hash(), 0)].into()));
    insert(&store, Arc::clone(&waiting));
    let bytes = a.accepted().unwrap().size + b.accepted().unwrap().size;
    let info = summary(&store, &config()).unwrap();
    assert_eq!(
        (info.pending_size, info.proposed_size, info.orphan_size),
        (1, 1, 1)
    );
    assert_eq!(
        (
            info.total_tx_size,
            info.total_tx_cycles,
            info.last_txs_updated_at
        ),
        (bytes, 18, 88)
    );

    // The accepted Arc is unchanged by this snapshot-only publication.
    let Captured { snapshot: base, .. } = store.capture_all();
    let backing = ckb_test_chain_utils::MockStore::default();
    let next = Arc::new(Snapshot::new(
        base.tip_header().clone(),
        base.total_difficulty().clone(),
        base.epoch_ext().clone(),
        backing.store().get_snapshot(),
        ckb_proposal_table::ProposalView::new([], [a.proposal()]),
        base.cloned_consensus(),
    ));
    install_snapshot(&store, next, Vec::new()).unwrap();
    assert!(Arc::ptr_eq(&store.point(&a.hash()).1.unwrap(), &a));
    let info = summary(&store, &config()).unwrap();
    assert_eq!(
        (info.pending_size, info.proposed_size, info.orphan_size),
        (0, 2, 1)
    );
    assert_eq!(
        (
            info.total_tx_size,
            info.total_tx_cycles,
            info.last_txs_updated_at
        ),
        (bytes, 18, 88)
    );

    replace(&store, waiting, Phase::Resolve);
    delete(&store, Arc::clone(&b)).unwrap();
    let info = summary(&store, &config()).unwrap();
    assert_eq!(
        (
            info.pending_size,
            info.proposed_size,
            info.orphan_size,
            info.verify_queue_size
        ),
        (0, 1, 0, 1)
    );
    assert_eq!(
        (
            info.total_tx_size,
            info.total_tx_cycles,
            info.last_txs_updated_at
        ),
        (a.accepted().unwrap().size, 7, 77)
    );

    assert!(matches!(delete(&store, b), Err(Error::Stale)));
    assert_eq!(summary(&store, &config()).unwrap().proposed_size, 1);
    super::super::chain::commit_clear(&store, ClearScope::All).unwrap();
    let info = summary(&store, &config()).unwrap();
    assert_eq!(
        (
            info.pending_size,
            info.proposed_size,
            info.orphan_size,
            info.verify_queue_size
        ),
        (0, 0, 0, 0)
    );
    assert_eq!(
        (
            info.total_tx_size,
            info.total_tx_cycles,
            info.last_txs_updated_at
        ),
        (0, 0, 0)
    );
}

#[test]
fn cold_detail_runs_ancestor_sum_once_and_hot_pending_skips_recomputation() {
    use std::sync::atomic::Ordering;

    let store = store();
    let limit = config().max_ancestors_count;
    let a = accept(&store, output_tx(9_400), 1_000, 10, Status::Pending);
    let b = accept(
        &store,
        spend(9_401, &[OutPoint::new(a, 0)], &[]),
        2_000,
        10,
        Status::Pending,
    );
    let c = accept(
        &store,
        spend(9_402, &[OutPoint::new(b, 0)], &[]),
        3_000,
        10,
        Status::Pending,
    );
    let p = accept(&store, output_tx(9_403), 4_000, 10, Status::Proposed);

    let reset_calls = || {
        store
            .state_read()
            .ancestor_sum_calls
            .swap(0, Ordering::SeqCst)
    };

    // Cold Pending query must not run `state.ancestor_sum` either in
    // `try_detail_without_rebuild` or under `rebuild_detail_permitted`'s read
    // lock; `RankedPriorities::rebuild` computes the target aggregate off-lock
    // inside the same single traversal.
    let _ = reset_calls();
    let cold = store.ranked_detail(&c, limit).unwrap();
    assert_eq!(cold.ancestors_count, 2);
    assert_eq!(cold.pending_count, 3);
    assert_eq!(
        reset_calls(),
        0,
        "cold detail query must derive target ancestors inside RankedPriorities::rebuild with zero read-lock ancestor_sum calls"
    );

    // Hot inline Pending query hits `unproposed_ranks` with zero `ancestor_sum` calls.
    let hot = store.ranked_detail(&c, limit).unwrap();
    assert_eq!(hot.ancestors_count, 2);
    assert_eq!(hot.rank_in_pending, cold.rank_in_pending);
    assert_eq!(
        reset_calls(),
        0,
        "hot inline detail query must skip ancestor_sum"
    );

    // Parent-free certified Proposed entry succeeds inline without rebuilding ranks or walking ancestors.
    let prop = store.ranked_detail(&p, limit).unwrap();
    assert_eq!(prop.entry_status, "proposed");
    assert_eq!(prop.ancestors_count, 0);
    assert_eq!(
        reset_calls(),
        0,
        "parent-free certified Proposed query must finish inline with zero ancestor_sum calls"
    );
}

#[test]
fn entry_info_matches_aggregates_map_across_mixed_phases_and_dag() {
    let cfg = config();
    let store = store();
    // Build an independent tx, a diamond DAG, and mixed Pending/Gap/Proposed/Waiting/Replaced phases.
    let indep = accept(&store, output_tx(9_500), 1_000, 10, Status::Proposed);
    let r = accept(&store, output_tx(9_501), 2_000, 20, Status::Proposed);
    let l = accept(
        &store,
        spend(9_502, &[OutPoint::new(r.clone(), 0)], &[]),
        3_000,
        30,
        Status::Gap,
    );
    let m = accept(
        &store,
        spend(9_503, &[], &[OutPoint::new(r.clone(), 0)]),
        4_000,
        40,
        Status::Pending,
    );
    let j = accept(
        &store,
        spend(
            9_504,
            &[OutPoint::new(l.clone(), 0), OutPoint::new(m.clone(), 0)],
            &[],
        ),
        5_000,
        50,
        Status::Pending,
    );

    let check_against_map = |label: &str| {
        let info = entry_info(&store, &cfg).unwrap();
        let captured = store.capture_all();
        let accepted: Vec<_> = captured
            .owners
            .iter()
            .filter(|e| e.accepted().is_some())
            .collect();
        let expected_totals =
            membership::aggregates(accepted.iter().copied(), cfg.max_ancestors_count).unwrap();
        assert_eq!(
            info.pending.len() + info.proposed.len(),
            accepted.len(),
            "{label}"
        );
        for owner in accepted {
            let hash = owner.hash();
            let val = owner.accepted().unwrap();
            let actual = info
                .proposed
                .get(&hash)
                .or_else(|| info.pending.get(&hash))
                .expect("accepted owner must appear in entry_info");
            let totals = expected_totals[&hash_key(&hash)];
            assert_eq!(actual.cycles, val.scripts.cycles(), "{label}");
            assert_eq!(actual.size, val.size as u64, "{label}");
            assert_eq!(actual.fee, val.fee, "{label}");
            assert_eq!(
                actual.ancestors_size, totals.ancestors.bytes as u64,
                "{label}"
            );
            assert_eq!(actual.ancestors_cycles, totals.ancestors.cycles, "{label}");
            assert_eq!(
                actual.ancestors_count, totals.ancestors.count as u64,
                "{label}"
            );
            assert_eq!(
                actual.descendants_size, totals.descendants.bytes as u64,
                "{label}"
            );
            assert_eq!(
                actual.descendants_cycles, totals.descendants.cycles,
                "{label}"
            );
        }
        info
    };

    // Case 1: owners.len() == accepted_count (direct slice path).
    let info_all_accepted = check_against_map("all accepted");
    assert_eq!(info_all_accepted.proposed.len(), 2);
    assert_eq!(info_all_accepted.pending.len(), 3);
    assert!(info_all_accepted.proposed.contains_key(&indep));
    assert!(info_all_accepted.pending.contains_key(&j));

    // Case 2: owners.len() > accepted_count (filtered slice path with Waiting & Replaced).
    let waiting = entry(&store, output_tx(9_510), Source::Local);
    insert(&store, Arc::clone(&waiting));
    let _ = replace(&store, waiting, Phase::Waiting(BTreeSet::new()));
    let replaced = entry(&store, output_tx(9_511), Source::Local);
    let replaced_hash = replaced.hash();
    insert(&store, Arc::clone(&replaced));
    let _ = replace(
        &store,
        replaced,
        Phase::Replaced(RecoveryTriggers::RetryInputs(BTreeSet::new())),
    );
    let info_mixed = check_against_map("mixed phases");
    assert_eq!(info_mixed.conflicted, vec![replaced_hash]);

    // Case 3: max_ancestors_count == 0 rejects non-empty pool.
    let zero_cfg = ckb_app_config::TxPoolConfig {
        max_ancestors_count: 0,
        ..cfg
    };
    assert!(matches!(
        entry_info(&store, &zero_cfg),
        Err(Error::Rejected(
            crate::error::Reject::ExceededMaximumAncestorsCount
        ))
    ));
}
