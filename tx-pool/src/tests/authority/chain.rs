use super::*;
use crate::authority::{
    ingress,
    model::{Premises, RecoveryTriggers, Resolved, Status},
    tests::common::*,
};
use crate::{callback::CallbackEvent, service::TxVerificationResult};
use ckb_proposal_table::ProposalView;
use ckb_test_chain_utils::MockStore;
use ckb_types::{
    bytes::Bytes,
    core::{
        BlockBuilder, BlockView, Capacity, DepType, EpochNumberWithFraction, TransactionView,
        cell::{CellMeta, ResolvedTransaction},
    },
    packed::{Byte32, CellDep, CellInput, OutPoint, ProposalShortId},
    prelude::*,
};
use std::{
    collections::{HashSet, VecDeque},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use crate::runtime::{
    ParallelPanicGuard, ScopedReorgExecutor, inject_parallel_reorg_worker_panic_for_test,
    parallel_filter_map_with_workers,
};

fn inject_parallel_worker_panic(chunk: usize) -> ParallelPanicGuard {
    inject_parallel_reorg_worker_panic_for_test(chunk)
}

fn snapshot(
    base: &Snapshot,
    tip: &BlockView,
    gap: HashSet<ProposalShortId>,
    proposed: HashSet<ProposalShortId>,
) -> Arc<Snapshot> {
    snapshot_with(base, tip.header(), ProposalView::new(gap, proposed))
}

fn command(store: &Store, transactions: Vec<TransactionView>) -> ChainReorgArgs {
    let base = store.snapshot().1;
    let block = block_with(transactions);
    let snap = snapshot(&base, &block, HashSet::new(), HashSet::new());
    ChainReorgArgs::for_test(VecDeque::new(), [block].into(), snap)
}

fn apply(store: &Store, cmd: &ChainReorgArgs) -> Option<Arc<Batch>> {
    commit_reconcile(store, cmd, &config()).unwrap()
}

fn run_plan(store: &Store, cmd: &ChainReorgArgs, bounded: bool) {
    if bounded {
        commit_recover_bounded(store, cmd).unwrap();
    } else {
        commit_reconcile(store, cmd, &config()).unwrap();
    }
}

fn callbacks_of(batch: &Batch) -> Vec<&CallbackEvent> {
    batch
        .effects()
        .iter()
        .filter_map(Effect::callback)
        .collect()
}

fn rejected_hashes(batch: &Batch) -> BTreeSet<Byte32> {
    callbacks_of(batch)
        .into_iter()
        .filter_map(|cb| match cb {
            CallbackEvent::Reject(entry, _) => Some(entry.transaction.hash()),
            _ => None,
        })
        .collect()
}

#[test]
fn clear_pipeline_replacement_history_and_tip_mismatch_contracts() {
    // 1. ClearScope::Unaccepted preserves accepted membership and bumps view.
    let s = store();
    let accepted = s.accept_pending(output_tx(5003));
    let waiting = entry(&s, tx(5004), Source::Recovery);
    insert(&s, Arc::clone(&waiting));
    let old = s.snapshot().0;
    commit_clear(&s, ClearScope::Unaccepted).unwrap();
    assert!(
        accepted_hashes(&s) == [accepted].into()
            && s.owner_of(&waiting.hash()).is_none()
            && s.snapshot().0 > old
    );

    // 2. Mismatched attached tip faults before mutating pool state.
    let s = store();
    let hash = s.accept_pending(output_tx(5005));
    let bad = ChainReorgArgs::for_test(
        VecDeque::new(),
        [BlockBuilder::default().build()].into(),
        s.snapshot().1,
    );
    assert!(matches!(
        commit_reconcile(&s, &bad, &config()),
        Err(Error::Fault("chain snapshot tip"))
    ));
    assert_eq!(accepted_hashes(&s), [hash].into());

    // 3. Replacement history survives expiry and unrelated chain updates until wake or clear.
    for wake_before_clear in [false, true] {
        let s = store();
        let cfg = rbf_config();
        let parent = s.accept_pending(output_tx(6400));
        let pt = out(&parent);
        let old_h = s.accept_fee(
            spend(6401, std::slice::from_ref(&pt), &[]),
            1000,
            Status::Pending,
        );
        let repl = entry(&s, spend(6402, &[pt], &[]), Source::Local);
        assert!(
            commit_admission(&s, &repl, 10_000, 1, Status::Pending, &cfg)
                .unwrap()
                .1
                .is_none()
        );
        let history = s.must_owner(&old_h);
        assert!(history.source == Source::Recovery && matches!(history.phase, Phase::Replaced(_)));
        let expired = s.expired(
            std::time::Instant::now(),
            u64::MAX,
            32,
            &mut crate::authority::store::ExpiryCursors::default(),
        );
        assert!(
            expired.iter().any(|e| e.hash() == parent)
                && !expired.iter().any(|e| e.hash() == old_h)
        );
        apply(&s, &command(&s, Vec::new()));
        assert!(Arc::ptr_eq(&s.must_owner(&old_h), &history));

        if wake_before_clear {
            let cur = s.must_owner(&repl.hash());
            crate::authority::membership::commit_removal(&s, &cur, &cfg, None).unwrap();
            assert!(commit_wake_sync(&s, &mut None).unwrap());
            let rec = s.must_owner(&old_h);
            assert!(
                rec.source == Source::Recovery
                    && matches!(rec.phase, Phase::Resolve)
                    && rec.accepted().is_none()
            );
        }
        commit_clear(&s, ClearScope::Unaccepted).unwrap();
        assert!(s.owner_of(&old_h).is_none() && s.is_accepted(&parent) && !s.is_faulted());
    }
}

#[test]
fn committed_lookup_handles_parent_commit_colliding_ids_prefix_check_and_clear() {
    // 1. Committed parent unlinks child and populates compact lookup without suppressing fresh proposals.
    let s = store();
    let parent = output_tx(5006);
    let ph = s.accept_pending(parent.clone());
    let ch = s.accept_pending(spend_in(5007, &[&ph]));
    apply(&s, &command(&s, vec![parent.clone()]));
    assert!(
        accepted_hashes(&s) == [ch.clone()].into()
            && s.must_owner(&ch).accepted().unwrap().parents.is_empty()
    );
    let pid = parent.proposal_short_id();
    assert_eq!(
        s.compact_lookup(std::slice::from_ref(&pid)).committed,
        vec![(pid.clone(), ph.unpack())]
    );
    assert_eq!(s.filter_fresh_proposals(vec![pid.clone()]), vec![pid]);

    // 2. Colliding short IDs preserve supplied order (last wins).
    let s = store();
    let first = Byte32::new([9; 32]);
    let mut bytes = [9; 32];
    bytes[31] = 7;
    let id = ProposalShortId::from_tx_hash(&first);
    apply(
        &s,
        &command(
            &s,
            vec![
                output_tx(1).fake_hash(first),
                output_tx(2).fake_hash(Byte32::new(bytes)),
            ],
        ),
    );
    let lookup = s.compact_lookup(&[id.clone(), tx(0).proposal_short_id()]);
    assert!(lookup.live.is_empty() && lookup.committed == vec![(id, bytes)]);

    // 3. Compact query rejects an indexed body that matches only the 10-byte prefix.
    use ckb_store::ChainStore;
    let s = store();
    let base = s.snapshot().1;
    let t = output_tx(5601);
    let (h, id) = (t.hash(), t.proposal_short_id());
    let mut collision: [u8; 32] = h.unpack();
    collision[31] ^= 1;
    let attached = block_with([t]);
    let body =
        block_with([output_tx(5602).fake_hash(Byte32::new(collision))]).fake_hash(attached.hash());
    let db = MockStore::default();
    let w = db.store().begin_transaction();
    w.insert_block(&body).unwrap();
    w.attach_block(&attached).unwrap();
    w.commit().unwrap();
    let next = Arc::new(Snapshot::new(
        attached.header(),
        base.total_difficulty().clone(),
        base.epoch_ext().clone(),
        db.store().get_snapshot(),
        Default::default(),
        base.cloned_consensus(),
    ));
    assert!(
        next.get_transaction(&h).unwrap().0.proposal_short_id() == id
            && next.get_transaction(&h).unwrap().0.hash() != h
    );
    apply(
        &s,
        &ChainReorgArgs::for_test(VecDeque::new(), [attached].into(), next),
    );
    assert!(crate::authority::query::compact_transactions(&s, &[id]).is_empty());

    // 4. Bounded recovery committed lookup survives Unaccepted clear only, cleared by All.
    let s = store();
    let committed_tx = output_tx(5600);
    commit_recover_bounded(&s, &command(&s, vec![committed_tx.clone()])).unwrap();
    let id = committed_tx.proposal_short_id();
    let expected = vec![(id.clone(), committed_tx.hash_ref().unpack())];
    assert_eq!(
        s.compact_lookup(std::slice::from_ref(&id)).committed,
        expected
    );
    commit_clear(&s, ClearScope::Unaccepted).unwrap();
    assert_eq!(
        s.compact_lookup(std::slice::from_ref(&id)).committed,
        expected
    );
    commit_clear(&s, ClearScope::All).unwrap();
    assert!(
        s.compact_lookup(std::slice::from_ref(&id))
            .committed
            .is_empty()
    );
}

#[test]
fn committed_network_work_settles_its_origin_without_repeating_accepted_relay() {
    let s = store();
    let source = remote(81, 1);
    let queued = entry(&s, output_tx(5010), source);
    let proposal = entry(&s, output_tx(5011), source.promote_remote());
    let local = entry(&s, output_tx(5012), Source::Local);
    for o in [&queued, &proposal, &local] {
        insert(&s, Arc::clone(o));
    }
    let accepted = entry(&s, output_tx(5013), source);
    let (acc_batch, reject) =
        commit_admission(&s, &accepted, 1, 1, Status::Pending, &config()).unwrap();
    assert!(reject.is_none());
    assert!(acc_batch.unwrap().effects().iter().any(|e| matches!(
        e.relay_result(),
        Some(TxVerificationResult::Ok { original_peer: Some(p), tx_hash }) if *p == 81.into() && *tx_hash == accepted.hash()
    )));
    let batch = apply(
        &s,
        &command(
            &s,
            [&queued, &proposal, &local, &accepted]
                .map(|o| o.transaction.as_ref().clone())
                .into(),
        ),
    )
    .unwrap();
    let mut relayed: Vec<_> = batch
        .effects()
        .iter()
        .filter_map(Effect::relay_result)
        .map(|r| match r {
            TxVerificationResult::Ok {
                original_peer,
                tx_hash,
            } => (tx_hash.clone(), *original_peer),
            other => panic!("unexpected relay outcome: {other:?}"),
        })
        .collect();
    relayed.sort_unstable();
    let mut expected = vec![
        (queued.hash(), Some(81.into())),
        (proposal.hash(), Some(81.into())),
    ];
    expected.sort_unstable();
    assert_eq!(relayed, expected);
    assert!(
        [&queued, &proposal, &local, &accepted]
            .iter()
            .all(|o| s.owner_of(&o.hash()).is_none())
    );
}

#[test]
fn producer_detach_reattach_and_block_metadata_invalidation_contracts() {
    // 1. Detaching a committed producer invalidates pool-resolved readers (input & dep) and descendants.
    for dependency in [false, true] {
        let s = store();
        let orig_snap = s.snapshot().1;
        let parent = output_tx(6530);
        let ph = s.accept_pending(parent.clone());
        let pt = out(&ph);
        let reader = if dependency {
            spend(6531, &[], &[pt])
        } else {
            spend(6531, &[pt], &[])
        };
        let rh = s.accept_pending(reader);
        let ch = s.accept_pending(spend_in(6532, &[&rh]));
        let unrelated = s.accept_pending(output_tx(6533));
        let attached = command(&s, vec![parent]);
        apply(&s, &attached);
        let acc = s.must_owner(&rh).accepted().unwrap().clone();
        assert!(acc.parents.is_empty() && !acc.context_sensitive);
        assert!(
            acc.resolution
                .inputs
                .iter()
                .all(|c| c.transaction_info.is_none())
                && acc.resolution.deps.iter().all(|d| d.block_hash.is_none())
        );
        apply(
            &s,
            &ChainReorgArgs::for_test(
                attached.into_fork().unwrap().attached_blocks,
                VecDeque::new(),
                orig_snap,
            ),
        );
        for h in [ph, rh, ch] {
            let o = s.must_owner(&h);
            assert!(matches!(o.phase, Phase::Resolve) && o.source == Source::Recovery);
        }
        assert_eq!(accepted_hashes(&s), [unrelated].into());
    }

    // 2. Producer reattached on new chain keeps pool-resolved reader accepted without metadata.
    let s = store();
    let parent = output_tx(6534);
    let ph = s.accept_pending(parent.clone());
    let ch = s.accept_pending(spend_in(6535, &[&ph]));
    let attached = command(&s, vec![parent.clone()]);
    apply(&s, &attached);
    let child = s.must_owner(&ch);
    let repl = BlockBuilder::default()
        .timestamp(1)
        .transaction(tx(0))
        .transaction(parent)
        .build();
    let snap = snapshot(&s.snapshot().1, &repl, HashSet::new(), HashSet::new());
    apply(
        &s,
        &ChainReorgArgs::for_test(
            attached.into_fork().unwrap().attached_blocks,
            [repl].into(),
            snap,
        ),
    );
    assert!(
        s.owner_of(&ph).is_none()
            && Arc::ptr_eq(&s.must_owner(&ch), &child)
            && accepted_hashes(&s) == [ch].into()
    );

    // 3. Reattached producer DOES invalidate readers pinned to detached block metadata.
    let s = store();
    let parent = output_tx(6536);
    let orig = command(&s, vec![parent.clone()]);
    apply(&s, &orig);
    let detached = orig.into_fork().unwrap().attached_blocks;
    let prev = detached.front().unwrap();
    let child = s.accept_pending(spend_in(6537, &[&parent.hash()]));
    let owner = s.must_owner(&child);
    let mut val = owner.accepted().unwrap().clone();
    Arc::make_mut(&mut val.resolution).inputs[0].transaction_info = Some(
        ckb_types::core::TransactionInfo::new(prev.number(), prev.epoch(), prev.hash(), 1),
    );
    replace(&s, owner, Phase::Accepted(val));
    let reader = s.accept_pending(spend_dep(6538, &[&child]));
    let next = BlockBuilder::default()
        .timestamp(7)
        .transaction(tx(0))
        .transaction(parent.clone())
        .build();
    let base = snapshot(&s.snapshot().1, &next, HashSet::new(), HashSet::new());
    apply(&s, &ChainReorgArgs::for_test(detached, [next].into(), base));
    assert!(s.owner_of(parent.hash_ref()).is_none());
    for h in [child, reader] {
        let o = s.must_owner(&h);
        assert!(matches!(o.phase, Phase::Resolve) && o.source == Source::Recovery);
    }
}

#[test]
fn chain_conflicts_cover_preaccepted_order_deps_callbacks_and_large_fanout() {
    // 1. Atomic closure of input conflict + dep reader + descendants.
    let s = store();
    let input = out(&tx(5999).hash());
    let ph = s.accept_pending(spend(5008, std::slice::from_ref(&input), &[]));
    let rh = s.accept_pending(spend(5009, &[], &[OutPoint::new(ph, 0)]));
    s.accept_pending(spend(5010, &[OutPoint::new(rh, 0)], &[]));
    let survivor = s.accept_pending(output_tx(5011));
    apply(&s, &command(&s, vec![spend(5012, &[input], &[])]));
    assert!(accepted_hashes(&s) == [survivor].into() && !s.is_faulted());

    // 2. Declared conflict order wins over expanded dep-group members; live waiter retires while Replaced history stays.
    let mut points = [5980, 5981, 5982, 5983].map(|n| out(&tx(n).hash()));
    points.sort();
    let [expanded, input, group, unrelated] = &points;
    for (spent, expected) in [
        (
            vec![group.clone(), expanded.clone(), input.clone()],
            [Some(input), Some(input), Some(input), None],
        ),
        (
            vec![expanded.clone()],
            [None, Some(expanded), Some(expanded), None],
        ),
        (vec![unrelated.clone()], [None, None, None, None]),
    ] {
        let s = store();
        let make = |nonce| {
            let t = spend(nonce, std::slice::from_ref(input), &[])
                .as_advanced_builder()
                .cell_dep(
                    CellDep::new_builder()
                        .out_point(group.clone())
                        .dep_type(DepType::DepGroup)
                        .build(),
                )
                .build();
            entry(&s, t, Source::Recovery)
        };
        let cell = |p: &OutPoint| CellMeta {
            out_point: p.clone(),
            ..CellMeta::default()
        };
        let resolve = make(5017);
        let verify_base = make(5018);
        let verify_rtx = Arc::new(ResolvedTransaction {
            transaction: verify_base.transaction.as_ref().clone(),
            resolved_inputs: vec![cell(input)],
            resolved_cell_deps: vec![cell(expanded)],
            resolved_dep_groups: vec![cell(group)],
        });
        let verify = verify_base.with_phase(Phase::Verify(
            Resolved::try_new(
                verify_rtx,
                Capacity::shannons(1),
                s.snapshot().0,
                Premises::default(),
                BTreeSet::new(),
                None,
            )
            .unwrap(),
        ));
        let keys = op_keys([expanded.clone()]);
        let waiting = make(5019).with_phase(Phase::Waiting(keys.clone()));
        let history = make(5025).with_phase(Phase::Replaced(RecoveryTriggers::RetryInputs(keys)));
        let owners = [resolve, verify, waiting, history];
        for o in &owners {
            insert(&s, Arc::clone(o));
        }
        let cmd = command(&s, vec![spend(5026, &spent, &[])]);
        let fork = cmd.fork().unwrap();
        let facts =
            PreparedFork::prepare(&s, fork, cmd.snapshot(), &SequentialReorgExecutor).unwrap();
        for (o, exp) in owners.iter().zip(expected) {
            let det = if o.preaccepted() {
                o.first_spent(&facts.spent)
            } else {
                None
            };
            assert_eq!(det.as_ref(), exp);
        }
        apply(&s, &cmd);
        for (o, conflict) in owners.iter().zip(expected) {
            let cur = s.owner_of(&o.hash());
            if conflict.is_some() {
                assert!(cur.is_none());
            } else if matches!(o.phase, Phase::Verify(_)) {
                let c = cur.unwrap();
                assert!(
                    matches!(c.phase, Phase::Resolve)
                        && Arc::ptr_eq(&c.transaction, &o.transaction)
                        && c.arrival == o.arrival
                        && c.source == o.source
                );
            } else {
                assert!(Arc::ptr_eq(&cur.unwrap(), o));
            }
        }
        assert!(!s.is_faulted());
    }

    // 3. First declared input beats resolved dependencies; callbacks preserve old ancestor/descendant totals.
    let pts: Vec<_> = (5991..5995).map(|n| out(&tx(n).hash())).collect();
    for extra in [0, 8] {
        for first in 0..pts.len() {
            let s = store();
            let h = s.accept_fee(spend(5020, &pts[..2], &pts[2..]), 10, Status::Pending);
            let ch = s.accept_fee(spend_in(5021, &[&h]), 20, Status::Pending);
            let survivors: BTreeSet<_> = (5022..5024)
                .map(|n| s.accept_pending(output_tx(n)))
                .collect();
            let mut spent: Vec<_> = pts[first..].iter().rev().cloned().collect();
            spent.extend((0..extra).map(|n| out(&tx(5900 + n).hash())));
            let batch = apply(&s, &command(&s, vec![spend(5024, &spent, &[])])).unwrap();
            let cbs: BTreeMap<_, _> = callbacks_of(&batch)
                .into_iter()
                .filter_map(|cb| match cb {
                    CallbackEvent::Reject(e, r) => {
                        assert!(
                            matches!(r, Reject::Resolve(OutPointError::Dead(p)) if *p == pts[first])
                        );
                        Some((e.transaction.hash(), e))
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                cbs.keys().cloned().collect::<BTreeSet<_>>(),
                [h.clone(), ch.clone()].into()
            );
            assert_eq!(
                (cbs[&h].descendants_count, cbs[&h].descendants_fee.as_u64()),
                (2, 30)
            );
            assert_eq!(
                (cbs[&ch].ancestors_count, cbs[&ch].ancestors_fee.as_u64()),
                (2, 30)
            );
            assert_eq!(accepted_hashes(&s), survivors);
        }
    }

    // 4. Chain conflict removes >100 readers (exceeding ordinary RBF mutation cap).
    let s = store();
    let shared = out(&tx(5996).hash());
    for n in 5100..5250 {
        s.accept_pending(spend(n, &[], std::slice::from_ref(&shared)));
    }
    apply(&s, &command(&s, vec![spend(5251, &[shared], &[])]));
    assert!(accepted_hashes(&s).is_empty() && !s.is_faulted());

    // 5. No-callback chain skips both aggregate passes; real conflict still checks ancestor bound.
    let s = store();
    let p = s.accept_pending(output_tx(6500));
    let c = s.accept_pending(spend_in(6501, &[&p]));
    let tight = TxPoolConfig {
        max_ancestors_count: 1,
        ..config()
    };
    if let Some(batch) = commit_reconcile(&s, &command(&s, Vec::new()), &tight).unwrap() {
        assert!(callbacks_of(&batch).is_empty());
    }
    assert!(matches!(
        commit_reconcile(&s, &command(&s, vec![spend_in(6502, &[&p])]), &tight),
        Err(Error::Rejected(Reject::ExceededMaximumAncestorsCount))
    ));
    assert_eq!(accepted_hashes(&s), [p, c].into());
}

#[test]
fn reorg_survivors_witness_priority_context_header_and_conflict_intersections() {
    // 1. Detached hashes straddling old owners preserve survivors and recover detached bodies.
    let s = store();
    let mut txs: Vec<_> = (6900..6907).map(output_tx).collect();
    txs.sort_by_key(|t| t.hash());
    for i in [1, 3, 5] {
        s.accept_pending(txs[i].clone());
    }
    let survivors = [1, 5].map(|i| s.must_owner(&txs[i].hash()));
    let restored = [0, 2, 4, 6].map(|i| txs[i].clone());
    let detached = block_with(restored.clone());
    let attached = block_with([txs[3].clone()]);
    let next = snapshot(&s.snapshot().1, &attached, HashSet::new(), HashSet::new());
    apply(
        &s,
        &ChainReorgArgs::for_test([detached].into(), [attached].into(), next),
    );
    assert!(s.capture_all().owners.len() == 6 && s.owner_of(&txs[3].hash()).is_none());
    assert!(
        survivors
            .iter()
            .all(|e| Arc::ptr_eq(&s.must_owner(&e.hash()), e))
    );
    assert!(restored.iter().all(|t| {
        let e = s.must_owner(&t.hash());
        e.source == Source::Recovery && matches!(e.phase, Phase::Resolve)
    }));

    // 2. Detached witness wins over existing raw-hash owner and orders parent before child.
    let s = store();
    let parent = output_tx(5015);
    insert(
        &s,
        entry(
            &s,
            parent.clone(),
            ingress::remote_source(51.into(), 123).unwrap(),
        ),
    );
    let changed = parent
        .as_advanced_builder()
        .witness(Bytes::from_static(b"detached").pack())
        .build();
    let child = spend_in(5016, &[&parent.hash()]);
    let det = block_with([child.clone(), changed.clone()]);
    apply(
        &s,
        &ChainReorgArgs::for_test([det].into(), VecDeque::new(), s.snapshot().1),
    );
    let rp = s.must_owner(&parent.hash());
    assert!(
        rp.transaction.witness_hash() == changed.witness_hash()
            && rp.source == Source::Recovery
            && matches!(rp.phase, Phase::Resolve)
    );
    assert!(rp.arrival < s.must_owner(&child.hash()).arrival);

    // 3. Context-sensitive closure stays accepted on normal attach, recovers on detach.
    let s = store();
    let time_locked = output_tx(5017)
        .as_advanced_builder()
        .input(CellInput::new(out(&tx(7017).hash()), 1))
        .build();
    let root = s.accept_pending(time_locked);
    let child = s.accept_pending(spend_in(5018, &[&root]));
    let unrelated = s.accept_pending(output_tx(5019));
    assert!(s.must_owner(&root).accepted().unwrap().context_sensitive);
    assert!(!s.must_owner(&child).accepted().unwrap().context_sensitive);
    apply(&s, &command(&s, Vec::new()));
    assert_eq!(
        accepted_hashes(&s),
        [root.clone(), child.clone(), unrelated.clone()].into()
    );
    apply(
        &s,
        &ChainReorgArgs::for_test([block_with([])].into(), VecDeque::new(), s.snapshot().1),
    );
    for h in [root, child] {
        let o = s.must_owner(&h);
        assert!(matches!(o.source, Source::Recovery) && matches!(o.phase, Phase::Resolve));
    }
    assert_eq!(accepted_hashes(&s), [unrelated].into());

    // 4. Detached header_dep requeues dependent owner + causal children only.
    let s = store();
    let det = BlockBuilder::default()
        .number(7)
        .epoch(EpochNumberWithFraction::new(0, 7, 1000))
        .build();
    let parent = s.accept_pending(
        output_tx(8600)
            .as_advanced_builder()
            .header_dep(det.hash())
            .build(),
    );
    let child = s.accept_pending(spend_in(8601, &[&parent]));
    let unrelated = s.accept_pending(output_tx(8602));
    let stable = s.must_owner(&unrelated);
    let next_blk = BlockBuilder::default()
        .number(8)
        .timestamp(1)
        .epoch(EpochNumberWithFraction::new(0, 8, 1000))
        .build();
    let snap = snapshot(&s.snapshot().1, &next_blk, HashSet::new(), HashSet::new());
    apply(
        &s,
        &ChainReorgArgs::for_test([det].into(), [next_blk].into(), snap),
    );
    for h in [parent, child] {
        let o = s.must_owner(&h);
        assert!(matches!(o.phase, Phase::Resolve) && o.source == Source::Recovery);
    }
    assert!(Arc::ptr_eq(&stable, &s.must_owner(&unrelated)));

    // 5. Conflict wins where recovery and conflict descendants intersect; conflicting detached/preaccepted drops once.
    let s = store();
    let tl = output_tx(8700)
        .as_advanced_builder()
        .input(CellInput::new(out(&tx(8790).hash()), 1))
        .build();
    let rec = s.accept_pending(tl);
    let spent = out(&tx(8791).hash());
    let conf = s.accept_pending(spend(8701, std::slice::from_ref(&spent), &[]));
    let shared = s.accept_pending(spend(8702, &[out(&rec)], &[out(&conf)]));
    let desc = s.accept_pending(spend_in(8703, &[&shared]));
    let unrel = s.accept_pending(output_tx(8704));
    let stable = s.must_owner(&unrel);
    let att = block_with([spend(8705, &[spent], &[])]);
    let snap = snapshot(&s.snapshot().1, &att, HashSet::new(), HashSet::new());
    let batch = apply(
        &s,
        &ChainReorgArgs::for_test([block_with([])].into(), [att].into(), snap),
    )
    .unwrap();
    let removed = [conf, shared, desc];
    assert_eq!(rejected_hashes(&batch), removed.iter().cloned().collect());
    assert!(removed.iter().all(|h| s.owner_of(h).is_none()));
    assert!(
        s.must_owner(&rec).source == Source::Recovery
            && Arc::ptr_eq(&stable, &s.must_owner(&unrel))
    );

    let s = store();
    let shared_in = out(&tx(46_000).hash());
    let tx_t = spend(46_001, std::slice::from_ref(&shared_in), &[]);
    let tx_t2 = spend(46_002, &[shared_in], &[]);
    insert(&s, entry(&s, tx_t.clone(), remote(7, 1)));
    let det = BlockBuilder::default()
        .transaction(tx(46_010))
        .transaction(tx_t.clone())
        .build();
    let att = BlockBuilder::default()
        .transaction(tx(46_011))
        .transaction(tx_t2)
        .build();
    let snap = snapshot(&s.snapshot().1, &att, HashSet::new(), HashSet::new());
    let batch = apply(
        &s,
        &ChainReorgArgs::for_test([det].into(), [att].into(), snap),
    )
    .unwrap();
    assert!(s.owner_of(&tx_t.hash()).is_none() && !s.is_faulted());
    assert_eq!(
        batch.effects().iter().filter(|e| matches!(e.relay_result(), Some(TxVerificationResult::Reject { tx_hash }) if *tx_hash == tx_t.hash())).count(),
        1
    );
}

#[test]
fn recovery_plans_preserve_bounds_proposal_windows_ordering_and_stale_retries() {
    use ckb_types::core::tx_pool::TRANSACTION_SIZE_LIMIT;

    for bounded in [false, true] {
        // 1. Oversized detached tx does not block recovery of valid detached parent->child.
        let s = store();
        let (view, base) = s.snapshot();
        let parent = output_tx(5500);
        let child = spend_in(5501, &[&parent.hash()]);
        let excluded = tx(5502)
            .as_advanced_builder()
            .witness(Bytes::from(vec![0; TRANSACTION_SIZE_LIMIT as usize]).pack())
            .build();
        assert!(BoundedTransaction::try_new(excluded.clone()).is_err());
        let det = block_with([child.clone(), excluded.clone(), parent.clone()]);
        let att = block_with([]);
        let next = snapshot(&base, &att, HashSet::new(), HashSet::new());
        run_plan(
            &s,
            &ChainReorgArgs::for_test([det].into(), [att].into(), Arc::clone(&next)),
            bounded,
        );
        assert!(
            s.snapshot().0 > view
                && Arc::ptr_eq(&s.snapshot().1, &next)
                && s.owner_of(&excluded.hash()).is_none()
        );
        let (pe, ce) = (s.must_owner(&parent.hash()), s.must_owner(&child.hash()));
        assert!(pe.arrival < ce.arrival && s.capture_all().owners.len() == 2 && !s.is_faulted());
        assert!(
            [pe, ce]
                .iter()
                .all(|e| matches!(e.source, Source::Recovery) && matches!(e.phase, Phase::Resolve))
        );

        // 2. Proposal view promotes remote and demotion preserves origin deadline.
        let s = store();
        let source = ingress::remote_source(52.into(), 123).unwrap();
        let owner = entry(&s, tx(5019), source);
        insert(&s, Arc::clone(&owner));
        let base = s.snapshot().1;
        let proposed = snapshot(
            &base,
            base.consensus().genesis_block(),
            HashSet::new(),
            [owner.proposal()].into(),
        );
        run_plan(
            &s,
            &ChainReorgArgs::for_test(VecDeque::new(), VecDeque::new(), proposed),
            bounded,
        );
        let promoted = s.must_owner(&owner.hash());
        assert!(
            matches!(promoted.source, Source::Proposal { remote: Some(_) })
                && promoted.source.residency_peer() == source.residency_peer()
                && promoted.source.deadline() == source.deadline()
        );
        run_plan(
            &s,
            &ChainReorgArgs::for_test(VecDeque::new(), VecDeque::new(), base),
            bounded,
        );
        let demoted = s.must_owner(&owner.hash());
        assert!(
            matches!(demoted.source, Source::Remote { cycles: None, .. })
                && demoted.source.deadline() == source.deadline()
        );

        // 3. Trusted pending proposal survives unchanged window and expires only after leaving proposal window.
        let s = Store::new(chain_snapshot(), &config()).unwrap();
        let t = funded_tx(out(&tx(5024).hash()), 20_000_000_000);
        ingress::commit_ingress(&s, Arc::new(t.clone()), Source::Proposal { remote: None })
            .unwrap();
        let h = t.hash();
        let base = s.snapshot().1;
        run_plan(
            &s,
            &ChainReorgArgs::for_test(VecDeque::new(), VecDeque::new(), Arc::clone(&base)),
            bounded,
        );
        assert!(matches!(
            s.must_owner(&h).source,
            Source::Proposal { remote: None }
        ));
        let gap_snap = snapshot(
            &base,
            base.consensus().genesis_block(),
            [t.proposal_short_id()].into(),
            HashSet::new(),
        );
        run_plan(
            &s,
            &ChainReorgArgs::for_test(VecDeque::new(), VecDeque::new(), gap_snap),
            bounded,
        );
        assert!(s.owner_of(&h).is_some());
        run_plan(
            &s,
            &ChainReorgArgs::for_test(VecDeque::new(), VecDeque::new(), base),
            bounded,
        );
        assert!(s.owner_of(&h).is_none());
    }

    // 4. Over-capacity reorg falls back to bounded parent-first recovery prefix.
    let cfg = config();
    let s = store_with_pipeline_limit(crate::test_support::genesis_snapshot(), &cfg, 24_000);
    let mut parent = s.accept_pending(output_tx(5300));
    let owner = s.must_owner(&parent);
    let mut val = owner.accepted().unwrap().clone();
    val.context_sensitive = true;
    replace(&s, owner, Phase::Accepted(val));
    let mut hashes = vec![parent.clone()];
    for n in 5301..5320 {
        parent = s.accept_pending(spend(n, &[OutPoint::new(parent, 0)], &[]));
        hashes.push(parent.clone());
    }
    let cmd = ChainReorgArgs::for_test([block_with([])].into(), VecDeque::new(), s.snapshot().1);
    assert!(matches!(
        commit_reconcile(&s, &cmd, &cfg),
        Err(Error::Full(_))
    ));
    assert_eq!(accepted_hashes(&s).len(), 20);
    commit_recover_bounded(&s, &cmd).unwrap();
    let restored = s.capture_all().owners;
    assert!(!restored.is_empty() && restored.len() < hashes.len());
    assert_eq!(
        restored.iter().map(|e| e.hash()).collect::<BTreeSet<_>>(),
        hashes.into_iter().take(restored.len()).collect()
    );
    assert!(
        restored
            .iter()
            .all(|e| matches!(e.source, Source::Recovery) && matches!(e.phase, Phase::Resolve))
    );
    assert!(accepted_hashes(&s).is_empty() && !s.is_faulted());

    // 5. Bounded recovery prioritizes Accepted < Detached < Replaced history.
    let s = store();
    let shared = out(&tx(47_000).hash());
    let (loser, winner, det_tx) = (
        spend(47_001, std::slice::from_ref(&shared), &[]),
        spend(47_002, std::slice::from_ref(&shared), &[]),
        tx(47_003),
    );
    insert(
        &s,
        entry(&s, loser.clone(), Source::Recovery).with_phase(Phase::Replaced(
            RecoveryTriggers::RetryInputs(op_keys([shared])),
        )),
    );
    s.accept_fee(winner.clone(), 10_000, Status::Pending);
    let det = BlockBuilder::default()
        .transaction(tx(47_010))
        .transaction(det_tx.clone())
        .build();
    let att = BlockBuilder::default().transaction(tx(47_011)).build();
    let next = snapshot(&s.snapshot().1, &att, HashSet::new(), HashSet::new());
    commit_recover_bounded(
        &s,
        &ChainReorgArgs::for_test([det].into(), [att].into(), next),
    )
    .unwrap();
    let (wa, da, la) = (
        s.must_owner(&winner.hash()).arrival,
        s.must_owner(&det_tx.hash()).arrival,
        s.must_owner(&loser.hash()).arrival,
    );
    assert!(wa < da && da < la);

    // 6. Bounded recovery retries with ReorgGate instead of resurrecting an owner removed mid-plan.
    let s = store();
    let hash = s.accept_fee(output_tx(8798), 10, Status::Pending);
    let survivor = s.accept_fee(output_tx(8799), 10, Status::Pending);
    let cmd = command(&s, vec![]);
    let removed = s.must_owner(&hash);
    let (writer, attempts) = (Arc::clone(&s), Arc::new(AtomicUsize::new(0)));
    let obs = Arc::clone(&attempts);
    *s.before_commit.lock() = Some(Arc::new(move || match obs.fetch_add(1, Ordering::SeqCst) {
        0 => {
            assert!(!writer.reorg_pending());
            writer
                .commit_reorg(|tx| {
                    tx.commit(
                        vec![OwnerEdit::remove(Arc::clone(&removed))],
                        vec![],
                        crate::core::store::CommitNotice::None,
                    )
                })
                .unwrap();
        }
        _ => {
            assert!(writer.reorg_pending());
            writer.before_commit.lock().take();
        }
    }));
    commit_recover_bounded(&s, &cmd).unwrap();
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert!(
        s.owner_of(&hash).is_none()
            && matches!(s.must_owner(&survivor).phase, Phase::Resolve)
            && !s.reorg_pending()
    );
}

#[test]
fn eviction_cursor_and_order_track_insertions_demotions_and_snapshot_changes() {
    use crate::{authority::eviction, core::entry::Amount};

    // 1. Consecutive evictions reconsider earlier insertions & demoted owners.
    for incremental in [true, false] {
        let cfg = config();
        let low_tx = output_tx(5120);
        let id = low_tx.proposal_short_id();
        let block = block_with([]);
        let initial = snapshot(
            &chain_snapshot(),
            &block,
            HashSet::new(),
            HashSet::from([id.clone()]),
        );
        let mut limits = crate::authority::budget::Limits::new(&cfg, initial.consensus()).unwrap();
        limits.accepted.items = 3;
        let pool = Store::with_limits(initial, &cfg, limits).unwrap();
        let low = accept_unforced(&pool, low_tx, 100, 1);
        let gap = pool.accept_fee(output_tx(5121), 100, Status::Gap);
        let init_pending = pool.accept_fee(output_tx(5122), 100, Status::Pending);
        let start = || pool.state_read().pending_eviction_start.map(|k| k.hash);
        let cand = entry(&pool, output_tx(5123), Source::Local);
        assert!(
            preview_admission(&pool, &cand, 200, 1, Status::Pending, &cfg)
                .unwrap()
                .is_none()
                && start().is_none()
        );
        let high = pool.accept_fee(output_tx(5123), 200, Status::Pending);
        assert_eq!(start(), Some(hash_key(&init_pending)));
        assert_eq!(
            accepted_hashes(&pool),
            [low.clone(), gap.clone(), high.clone()].into()
        );
        delete(&pool, pool.must_owner(&high)).unwrap();
        let cheap = pool.accept_fee(output_tx(5124), 5, Status::Pending);
        assert_eq!(start(), Some(hash_key(&cheap)));
        let next_tx = pool.accept_fee(output_tx(5125), 150, Status::Pending);
        let last = pool.accept_fee(output_tx(5126), 250, Status::Pending);
        assert_eq!(start(), Some(hash_key(&next_tx)));
        let after = snapshot(&pool.snapshot().1, &block, HashSet::new(), HashSet::new());
        let changes = if incremental {
            crate::core::state::LifecycleProposals::Raw(vec![(
                id.unpack(),
                Status::Proposed,
                Status::Pending,
            )])
        } else {
            crate::core::state::LifecycleProposals::Owners(vec![(
                hash_key(&high),
                Status::Proposed,
                Status::Pending,
            )])
        };
        pool.commit_reorg(|tx| {
            tx.commit_lifecycle(
                &mut Vec::new(),
                &mut Vec::new(),
                crate::core::store::CommitNotice::None,
                after,
                &changes,
                &[],
            )
        })
        .unwrap();
        assert_eq!(start(), None);
        let fresh = pool.accept_fee(output_tx(5127), 120, Status::Pending);
        assert_eq!(start(), Some(hash_key(&low)));
        assert_eq!(accepted_hashes(&pool), [gap, last, fresh].into());
    }

    // 2. Eviction order follows proposal transitions and full snapshot replacement.
    let scratch = store();
    let cand = scratch.must_owner(&scratch.accept_fee(output_tx(5112), 100_000, Status::Proposed));
    let s = store();
    let hash = accept_unforced(&s, output_tx(5110), 1, 1);
    let id = s.must_owner(&hash).proposal();
    let gap = s.accept_fee(output_tx(5113), 100, Status::Gap);
    let pending = s.accept_fee(output_tx(5111), 10_000, Status::Pending);
    let block = block_with([]);
    for (before, after, incremental) in [
        (Status::Pending, Status::Gap, true),
        (Status::Gap, Status::Proposed, true),
        (Status::Proposed, Status::Pending, false),
        (Status::Pending, Status::Proposed, false),
        (Status::Proposed, Status::Pending, true),
    ] {
        let ids = |st| {
            if after == st {
                HashSet::from([id.clone()])
            } else {
                HashSet::new()
            }
        };
        let next = snapshot(
            &s.snapshot().1,
            &block,
            ids(Status::Gap),
            ids(Status::Proposed),
        );
        let changes = if incremental {
            crate::core::state::LifecycleProposals::Raw(vec![(id.unpack(), before, after)])
        } else {
            crate::core::state::LifecycleProposals::Owners(vec![(hash_key(&hash), before, after)])
        };
        s.commit_reorg(|tx| {
            tx.commit_lifecycle(
                &mut Vec::new(),
                &mut Vec::new(),
                crate::core::store::CommitNotice::None,
                next,
                &changes,
                &[],
            )
        })
        .unwrap();
        let order = match after {
            Status::Pending => [&hash, &pending, &gap],
            Status::Gap => [&pending, &hash, &gap],
            Status::Proposed => [&pending, &gap, &hash],
        };
        let mut expected = crate::util::FastHashSet::default();
        for victim in order {
            expected.insert(hash_key(victim));
            let mut removed = crate::util::FastHashSet::default();
            let ancestors = [cand.hash_bytes()].into_iter().collect();
            let st = s.state_read();
            let ca = cand.accepted().unwrap();
            eviction::select_victims(
                &st,
                eviction::EvictionCandidate {
                    entry: &cand,
                    status: ca.status(&cand.transaction, &st.snapshot),
                    own: crate::authority::model::Aggregate::one(ca),
                    ancestors: &ancestors,
                },
                &crate::util::FastHashMap::default(),
                &crate::util::FastHashSet::default(),
                &mut removed,
                Amount {
                    items: expected.len(),
                    ..Amount::default()
                },
            )
            .unwrap();
            assert_eq!(removed, expected);
        }
    }
}

#[test]
fn script_rule_transition_rechecks_each_phase_only_when_the_next_block_changes_vm() {
    use ckb_chain_spec::consensus::ConsensusBuilder;
    use ckb_types::{U256, core::hardfork::HardForks};
    let hardfork = HardForks::new_mirana();
    let boundaries = [
        hardfork.ckb2021.vm_version_1_and_syscalls_2(),
        hardfork.ckb2023.vm_version_2_and_syscalls_3(),
    ];
    let consensus = Arc::new(
        ConsensusBuilder::default()
            .hardfork_switch(hardfork)
            .build(),
    );
    let mock = MockStore::default();
    let at = |epoch, index| {
        let block = BlockBuilder::default()
            .number(1)
            .epoch(EpochNumberWithFraction::new(epoch, index, 1000))
            .build();
        let snap = Arc::new(Snapshot::new(
            block.header(),
            U256::zero(),
            consensus.genesis_epoch_ext().clone(),
            mock.store().get_snapshot(),
            Default::default(),
            Arc::clone(&consensus),
        ));
        (block, snap)
    };
    for boundary in boundaries {
        for phase in [Status::Pending, Status::Gap, Status::Proposed] {
            for (be, bi, e, i, changed) in [
                (boundary - 1, 998, boundary - 1, 999, true),
                (boundary - 1, 999, boundary, 0, false),
                (boundary, 0, boundary - 1, 998, true),
                (boundary, 0, boundary, 1, false),
            ] {
                let s = Store::new(at(be, bi).1, &config()).unwrap();
                let h = s.accept_status(output_tx(8603), phase);
                let old = s.must_owner(&h);
                let (blk, next) = at(e, i);
                apply(
                    &s,
                    &ChainReorgArgs::for_test(Default::default(), [blk].into(), next),
                );
                let cur = s.must_owner(&h);
                assert!(Arc::ptr_eq(&old.transaction, &cur.transaction));
                assert_eq!(!Arc::ptr_eq(&old, &cur), changed);
                if changed {
                    assert!(matches!(cur.phase, Phase::Resolve) && cur.source == Source::Recovery);
                }
            }
        }
    }
}

#[test]
fn proposal_callbacks_and_phase_counts_follow_reorg_transitions_overrides_and_final_graph() {
    // 1. Reorg publishes proposals only for owners that stay accepted.
    {
        let s = store();
        let (det_tx, surv_tx) = (output_tx(5020), output_tx(5021));
        accept_unforced(&s, det_tx.clone(), 20, 1);
        accept_unforced(&s, surv_tx.clone(), 20, 1);
        let (det, att) = (block_with([det_tx.clone()]), block_with([]));
        let next = snapshot(
            &s.snapshot().1,
            &att,
            HashSet::new(),
            HashSet::from([det_tx.proposal_short_id(), surv_tx.proposal_short_id()]),
        );
        let batch = apply(
            &s,
            &ChainReorgArgs::for_test([det].into(), [att].into(), next),
        )
        .unwrap();
        assert!(
            matches!(callbacks_of(&batch).as_slice(), [CallbackEvent::Proposed(e)] if e.transaction.hash() == surv_tx.hash())
        );
        assert!(
            matches!(s.must_owner(&det_tx.hash()).phase, Phase::Resolve)
                && s.capture_summary().proposed == 1
        );
    }

    // 2. Public Pending <-> Proposed transitions ignore Gap-only transitions (small and 4k proposal windows).
    for unrelated in [0u32, 4_096] {
        let s = store();
        let t = output_tx(6522);
        let h = accept_unforced(&s, t.clone(), 20, 1);
        for (i, (status, expected_cb)) in [
            (Status::Gap, None),
            (Status::Pending, None),
            (Status::Gap, None),
            (Status::Proposed, Some(Status::Proposed)),
            (Status::Proposed, None),
            (Status::Gap, Some(Status::Pending)),
            (Status::Pending, None),
            (Status::Proposed, Some(Status::Proposed)),
        ]
        .into_iter()
        .enumerate()
        {
            let base = s.snapshot().1;
            let height = i as u64 + 1;
            let blk = BlockBuilder::default()
                .number(height)
                .epoch(base.epoch_ext().number_with_fraction(height))
                .transaction(tx(0))
                .build();
            let band = |phase| {
                let mut ids: HashSet<_> = (0..unrelated)
                    .map(|v| {
                        let mut b = [0; 10];
                        b[..4].copy_from_slice(&v.to_be_bytes());
                        ProposalShortId::new(b)
                    })
                    .filter(|id| *id != t.proposal_short_id())
                    .collect();
                if status == phase {
                    ids.insert(t.proposal_short_id());
                }
                ids
            };
            let next = snapshot(&base, &blk, band(Status::Gap), band(Status::Proposed));
            let batch = apply(
                &s,
                &ChainReorgArgs::for_test(VecDeque::new(), [blk].into(), next),
            )
            .unwrap();
            let got: Vec<_> = callbacks_of(&batch)
                .into_iter()
                .map(|cb| match cb {
                    CallbackEvent::Pending(e) => (Status::Pending, e.transaction.hash()),
                    CallbackEvent::Proposed(e) => (Status::Proposed, e.transaction.hash()),
                    CallbackEvent::Reject(..) => panic!("proposal change cannot reject"),
                })
                .collect();
            assert_eq!(
                got,
                expected_cb
                    .map(|st| (st, h.clone()))
                    .into_iter()
                    .collect::<Vec<_>>()
            );
            let cur = s.must_owner(&h);
            assert_eq!(
                cur.accepted()
                    .unwrap()
                    .status(&cur.transaction, &s.snapshot().1),
                status
            );
            let sum = s.capture_summary();
            assert_eq!(
                (sum.proposed, sum.gap),
                (
                    usize::from(status == Status::Proposed),
                    usize::from(status == Status::Gap)
                )
            );
        }
    }

    // 3. Fixture overrides & deterministic full-hash callback order.
    for extra in [0u32, 2] {
        let s = store();
        let (mut canonical, mut ids) = (Vec::new(), HashSet::new());
        for (prefix, forced) in [
            (30, Some(Status::Proposed)),
            (10, Some(Status::Pending)),
            (40, None),
            (20, None),
        ] {
            let t = output_tx(6600 + u32::from(prefix)).fake_hash(Byte32::new([prefix; 32]));
            ids.insert(t.proposal_short_id());
            let h = accept_spec(&s, t, AcceptSpec::new(20, 1).forced(forced));
            if forced.is_none() {
                canonical.push(h);
            }
        }
        for n in 0..extra {
            s.accept_pending(output_tx(6700 + n));
        }
        canonical.sort();
        ids.extend([0, 1, 2, 3, u8::MAX].map(|b| ProposalShortId::new([b; 10])));
        for (i, phase) in [
            Status::Proposed,
            Status::Gap,
            Status::Proposed,
            Status::Pending,
        ]
        .into_iter()
        .enumerate()
        {
            let base = s.snapshot().1;
            let height = i as u64 + 1;
            let blk = BlockBuilder::default()
                .number(height)
                .epoch(base.epoch_ext().number_with_fraction(height))
                .transaction(tx(0))
                .build();
            let band = |st| {
                if phase == st {
                    ids.clone()
                } else {
                    HashSet::new()
                }
            };
            let next = snapshot(&base, &blk, band(Status::Gap), band(Status::Proposed));
            let batch = apply(
                &s,
                &ChainReorgArgs::for_test(VecDeque::new(), [blk].into(), next),
            )
            .unwrap();
            let got: Vec<_> = callbacks_of(&batch)
                .into_iter()
                .map(|cb| match cb {
                    CallbackEvent::Pending(e) => (false, e.transaction.hash()),
                    CallbackEvent::Proposed(e) => (true, e.transaction.hash()),
                    CallbackEvent::Reject(..) => panic!(),
                })
                .collect();
            let proposed = phase == Status::Proposed;
            assert_eq!(
                got,
                canonical
                    .iter()
                    .cloned()
                    .map(|h| (proposed, h))
                    .collect::<Vec<_>>()
            );
            let sum = s.capture_summary();
            assert_eq!(
                (sum.proposed, sum.gap),
                (
                    1 + if proposed { 2 } else { 0 },
                    if phase == Status::Gap { 2 } else { 0 }
                )
            );
        }
    }

    // 4. Child callback uses final graph after parent commit.
    {
        let s = store();
        let parent = output_tx(6520);
        let ph = s.accept_fee(parent.clone(), 10, Status::Pending);
        let child = spend(6521, &[OutPoint::new(ph, 0)], &[]);
        let ch = accept_unforced(&s, child.clone(), 20, 1);
        let blk = block_with([parent]);
        let next = snapshot(
            &s.snapshot().1,
            &blk,
            HashSet::new(),
            [child.proposal_short_id()].into(),
        );
        let batch = apply(
            &s,
            &ChainReorgArgs::for_test(VecDeque::new(), [blk].into(), next),
        )
        .unwrap();
        let [CallbackEvent::Proposed(e)] = callbacks_of(&batch).as_slice() else {
            panic!()
        };
        assert_eq!(
            (
                e.transaction.hash(),
                e.ancestors_count,
                e.ancestors_fee.as_u64(),
                e.descendants_count
            ),
            (ch, 1, 20, 1)
        );
    }

    // 5. Proposal callbacks validate unchanged descendants with/without warm ranks, and survive isolated leaf confirmation.
    {
        let s = store();
        let root = output_tx(6540);
        let h = accept_unforced(&s, root.clone(), 10, 1);
        let child = s.accept_fee(spend_in(6542, &[&h]), 20, Status::Pending);
        let leaf = s.accept_fee(spend_in(6544, &[&child]), 30, Status::Pending);
        let (old_child, old_leaf) = (s.must_owner(&child), s.must_owner(&leaf));
        let other = s.accept_fee(output_tx(6541), 17, Status::Pending);
        s.accept_fee(
            spend(6543, &[OutPoint::new(other, 0)], &[]),
            13,
            Status::Pending,
        );
        let (view, base) = s.snapshot();
        let blk = block_with([]);
        let next = snapshot(
            &base,
            &blk,
            HashSet::new(),
            [root.proposal_short_id()].into(),
        );
        let cmd = ChainReorgArgs::for_test(VecDeque::new(), [blk].into(), next);
        let mut lim = config();
        lim.max_ancestors_count = 2;
        for warm in [false, true] {
            if warm {
                s.ranked_detail(&h, 3).unwrap();
            }
            assert!(matches!(
                commit_reconcile(&s, &cmd, &lim),
                Err(Error::Rejected(Reject::ExceededMaximumAncestorsCount))
            ));
            assert_eq!(s.snapshot().0, view);
        }
        lim.max_ancestors_count = 3;
        let batch = commit_reconcile(&s, &cmd, &lim).unwrap().unwrap();
        let [CallbackEvent::Proposed(e)] = callbacks_of(&batch).as_slice() else {
            panic!()
        };
        assert_eq!(
            (
                e.transaction.hash(),
                e.ancestors_count,
                e.descendants_count,
                e.descendants_fee.as_u64()
            ),
            (h, 1, 3, 60)
        );
        assert!(
            Arc::ptr_eq(&old_child, &s.must_owner(&child))
                && Arc::ptr_eq(&old_leaf, &s.must_owner(&leaf))
        );
    }
    {
        let s = store();
        let p_tx = output_tx(47_100);
        let p = accept_unforced(&s, p_tx.clone(), 1_000, 10);
        let c1 = accept(&s, spend_in(47_101, &[&p]), 2_000, 20, Status::Pending);
        let c2 = accept(&s, spend_in(47_102, &[&c1]), 3_000, 30, Status::Pending);
        let leaf_tx = output_tx(47_103);
        let leaf = accept(&s, leaf_tx.clone(), 500, 10, Status::Proposed);
        let att = BlockBuilder::default()
            .transaction(tx(47_110))
            .transaction(leaf_tx)
            .build();
        let next = snapshot(
            &s.snapshot().1,
            &att,
            HashSet::new(),
            HashSet::from([p_tx.proposal_short_id()]),
        );
        let batch = apply(
            &s,
            &ChainReorgArgs::for_test(VecDeque::new(), [att].into(), next),
        )
        .unwrap();
        assert!(s.owner_of(&leaf).is_none());
        let [CallbackEvent::Proposed(e)] = callbacks_of(&batch).as_slice() else {
            panic!()
        };
        assert_eq!(
            (
                e.transaction().hash(),
                e.ancestors_count,
                e.descendants_count
            ),
            (p.clone(), 1, 3)
        );
        assert_eq!(
            (
                s.state_read().descendant_count_for(&hash_key(&p)),
                s.state_read().descendant_count_for(&hash_key(&c1)),
                s.state_read().descendant_count_for(&hash_key(&c2))
            ),
            (2, 1, 0)
        );
    }
}

#[test]
fn chain_phase_counts_follow_the_final_owner_during_a_proposal_handoff() {
    let identity = |suffix| {
        let mut b = [7; 32];
        b[31] = suffix;
        Byte32::new(b)
    };
    let block = block_with([]);
    for before in [Status::Pending, Status::Gap, Status::Proposed] {
        for after in [Status::Pending, Status::Gap, Status::Proposed] {
            for accepted_after in [false, true] {
                let s = store();
                let t = output_tx(6800).fake_hash(identity(1));
                let hash = accept_unforced(&s, t.clone(), 1, 1);
                let band = |st, b| {
                    if st == b {
                        [t.proposal_short_id()].into()
                    } else {
                        HashSet::new()
                    }
                };
                let prev = snapshot(
                    &s.snapshot().1,
                    &block,
                    band(before, Status::Gap),
                    band(before, Status::Proposed),
                );
                apply(
                    &s,
                    &ChainReorgArgs::for_test(VecDeque::new(), [block.clone()].into(), prev),
                );
                let sum = s.capture_summary();
                assert_eq!(
                    (sum.proposed, sum.gap),
                    (
                        usize::from(before == Status::Proposed),
                        usize::from(before == Status::Gap)
                    )
                );

                let old = s.must_owner(&hash);
                let mut new = entry(&s, output_tx(6801).fake_hash(identity(2)), Source::Local);
                if accepted_after {
                    new = new.with_phase(Phase::Accepted(old.accepted().unwrap().clone()));
                }
                assert_eq!(old.proposal(), new.proposal());
                let next = snapshot(
                    &s.snapshot().1,
                    &block,
                    band(after, Status::Gap),
                    band(after, Status::Proposed),
                );
                s.commit_with(|tx| {
                    let changes = if let Some(iter) = tx
                        .state()
                        .snapshot
                        .proposals()
                        .status_changes_raw(next.proposals(), tx.state().usage.accepted.items)
                    {
                        crate::core::state::LifecycleProposals::Raw(iter.collect())
                    } else {
                        let owner_changes = accepted_after
                            .then_some((hash_key(&new.hash()), before, after))
                            .filter(|(_, b, a)| b != a)
                            .into_iter()
                            .collect();
                        crate::core::state::LifecycleProposals::Owners(owner_changes)
                    };
                    let mut edits = vec![
                        OwnerEdit::remove(Arc::clone(&old)),
                        OwnerEdit::insert(Arc::clone(&new)),
                    ];
                    tx.commit_lifecycle(
                        &mut edits,
                        &mut Vec::new(),
                        crate::core::store::CommitNotice::None,
                        Arc::clone(&next),
                        &changes,
                        &[],
                    )
                })
                .unwrap();
                assert!(
                    s.owner_of(&hash).is_none()
                        && Arc::ptr_eq(&s.must_owner(&new.hash()), &new)
                        && !s.is_faulted()
                );
                let sum = s.capture_summary();
                assert_eq!(
                    (sum.proposed, sum.gap),
                    (
                        usize::from(after == Status::Proposed && accepted_after),
                        usize::from(after == Status::Gap && accepted_after)
                    )
                );
            }
        }
    }
}

#[test]
fn chain_wakes_cover_owner_removals_and_canonical_only_transactions() {
    for detach in [false, true] {
        let s = store();
        let unrelated = [8748, 8749].map(|n| s.must_owner(&s.accept_pending(output_tx(n))));
        let bodies = [8720, 8721, 8722, 8723].map(|n| spend(n, &[out(&tx(n + 100).hash())], &[]));
        s.accept_pending(bodies[0].clone());
        insert(&s, entry(&s, bodies[1].clone(), Source::Recovery));
        let mut expected = BTreeMap::new();
        for (i, pt) in bodies[..if detach { 4 } else { 3 }]
            .iter()
            .flat_map(|t| t.input_pts_iter().chain(t.output_pts_iter()))
            .enumerate()
        {
            let hist = entry(&s, output_tx(8730 + i as u32), Source::Recovery).with_phase(
                Phase::Replaced(RecoveryTriggers::RetryInputs(op_keys([pt.clone()]))),
            );
            assert!(expected.insert(pt, hist.hash()).is_none());
            insert(&s, hist);
        }
        assert!(s.wake_page(&mut None).is_none());
        let att = block_with(bodies[..3].to_vec());
        let det = BlockBuilder::default()
            .transaction(tx(1))
            .transaction(bodies[3].clone())
            .build();
        let next = snapshot(&s.snapshot().1, &att, HashSet::new(), HashSet::new());
        apply(
            &s,
            &ChainReorgArgs::for_test(
                if detach {
                    [det].into()
                } else {
                    VecDeque::new()
                },
                [att].into(),
                next,
            ),
        );
        assert!(bodies[..3].iter().all(|b| s.owner_of(&b.hash()).is_none()));
        assert_eq!(
            s.owner_of(&bodies[3].hash())
                .is_some_and(|o| matches!(o.phase, Phase::Resolve)),
            detach
        );
        assert!(
            unrelated
                .iter()
                .all(|o| Arc::ptr_eq(o, &s.must_owner(&o.hash())))
        );

        let (mut observed, mut cursor) = (BTreeMap::new(), None);
        for _ in 0..expected.len() {
            let page = s.wake_page(&mut cursor).unwrap();
            assert_eq!(page.hashes().len(), 1);
            assert!(
                observed
                    .insert(page.key().to_out_point(), Byte32::new(page.hashes()[0]))
                    .is_none()
            );
            s.commit_with(|tx| {
                tx.advance_wake(&page.key(), page.pass(), page.hashes().last().copied());
                Ok(())
            })
            .unwrap();
        }
        assert!(observed == expected && s.wake_page(&mut cursor).is_none() && !s.is_faulted());
    }
}

#[test]
fn reorg_priority_gate_escalation_and_recent_leaf_plan_reuse() {
    use crate::authority::state::MAX_RECENT_LEAF_INSERTS;
    use std::sync::Barrier;

    // 1. ReorgGate parks ordinary writers and full-pool captures while allowing point reads and reorg commits.
    {
        let s = store();
        let existing = s.accept_fee(output_tx(8800), 10, Status::Pending);
        let guard = s.enter_reorg_priority();
        assert!(s.reorg_pending());
        let started = Arc::new(Barrier::new(3));
        let (w_done, c_done) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let writer = std::thread::spawn({
            let (s, st, d) = (Arc::clone(&s), Arc::clone(&started), Arc::clone(&w_done));
            move || {
                st.wait();
                s.commit_with(|_| Ok(())).unwrap();
                d.store(true, Ordering::SeqCst);
            }
        });
        let capture = std::thread::spawn({
            let (s, st, d) = (Arc::clone(&s), Arc::clone(&started), Arc::clone(&c_done));
            move || {
                st.wait();
                assert_eq!(s.capture_all().owners.len(), 1);
                d.store(true, Ordering::SeqCst);
            }
        });
        started.wait();
        while s.reorg_parked() < 2 {
            std::thread::yield_now();
        }
        assert!(!w_done.load(Ordering::SeqCst) && !c_done.load(Ordering::SeqCst));
        assert!(s.owner_of(&existing).is_some());
        s.commit_reorg(|_| Ok(())).unwrap();
        assert!(!w_done.load(Ordering::SeqCst) && !c_done.load(Ordering::SeqCst));
        drop(guard);
        writer.join().unwrap();
        capture.join().unwrap();
        assert!(
            w_done.load(Ordering::SeqCst)
                && c_done.load(Ordering::SeqCst)
                && !s.reorg_pending()
                && s.reorg_parked() == 0
        );
    }

    // 2. Optimistic plan escalates on intervening connected commit & emits localized component callbacks.
    {
        let s = store();
        let (p_tx, sa_tx) = (output_tx(8810), output_tx(8812));
        let parent = accept_unforced(&s, p_tx.clone(), 10, 1);
        let _child = accept_unforced(&s, spend_in(8811, &[&parent]), 25, 1);
        let solo_a = accept_unforced(&s, sa_tx.clone(), 15, 1);
        let solo_b = accept_unforced(&s, output_tx(8813), 5, 1);
        let concurrent_tx = spend_in(8814, &[&solo_b]);
        let concurrent_hash = concurrent_tx.hash();
        let (attempts, opt_first, prio_retry) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        *s.before_commit.lock() = Some(Arc::new({
            let (hs, ha, ho, hp, htx) = (
                Arc::clone(&s),
                Arc::clone(&attempts),
                Arc::clone(&opt_first),
                Arc::clone(&prio_retry),
                concurrent_tx,
            );
            move || {
                if ha.fetch_add(1, Ordering::SeqCst) == 0 {
                    ho.store(!hs.reorg_pending(), Ordering::SeqCst);
                    let saved = hs.before_commit.lock().take();
                    hs.accept_fee(htx.clone(), 7, Status::Pending);
                    hs.accept_fee(output_tx(8815), 7, Status::Pending);
                    *hs.before_commit.lock() = saved;
                } else {
                    hp.store(hs.reorg_pending(), Ordering::SeqCst);
                }
            }
        }));
        let blk = block_with([]);
        let next = snapshot(
            &s.snapshot().1,
            &blk,
            HashSet::new(),
            [p_tx.proposal_short_id(), sa_tx.proposal_short_id()].into(),
        );
        let batch = apply(
            &s,
            &ChainReorgArgs::for_test(VecDeque::new(), [blk].into(), next),
        )
        .unwrap();
        *s.before_commit.lock() = None;
        assert!(
            attempts.load(Ordering::SeqCst) == 2
                && opt_first.load(Ordering::SeqCst)
                && prio_retry.load(Ordering::SeqCst)
                && !s.reorg_pending()
        );
        assert!(s.owner_of(&concurrent_hash).is_some() && s.owner_of(&solo_b).is_some());
        let mut cbs: Vec<_> = callbacks_of(&batch)
            .into_iter()
            .filter_map(|cb| match cb {
                CallbackEvent::Proposed(e) => Some(e),
                _ => None,
            })
            .collect();
        let mut expected_order = [parent.clone(), solo_a];
        expected_order.sort_by_key(hash_key);
        assert_eq!(
            cbs.iter().map(|e| e.transaction.hash()).collect::<Vec<_>>(),
            expected_order
        );
        cbs.sort_by_key(|e| e.transaction.hash() != parent);
        assert_eq!(
            (
                cbs[0].ancestors_count,
                cbs[0].descendants_count,
                cbs[0].descendants_fee.as_u64()
            ),
            (1, 2, 35)
        );
        assert_eq!(
            (
                cbs[1].ancestors_count,
                cbs[1].descendants_count,
                cbs[1].descendants_fee.as_u64()
            ),
            (1, 1, 15)
        );
    }

    // 3. Reorg reuses plan iff every intervening leaf insert fits in MAX_RECENT_LEAF_INSERTS and isn't watched.
    for (inserts, watched, expected_attempts) in [
        (1, None, 1),
        (MAX_RECENT_LEAF_INSERTS, None, 1),
        (MAX_RECENT_LEAF_INSERTS + 1, None, 2),
        (1, Some(11_000), 1),
        (1, Some(10_000), 2),
    ] {
        let s = store();
        if let Some(seed) = watched {
            let pt = out(&output_tx(seed).hash());
            insert(
                &s,
                entry(&s, tx(11_100), Source::Recovery).with_phase(Phase::Replaced(
                    RecoveryTriggers::RetryInputs(op_keys([pt])),
                )),
            );
        }
        let (att_tx, solo_tx) = (output_tx(8820), output_tx(8821));
        let att_h = accept_unforced(&s, att_tx.clone(), 10, 1);
        accept_unforced(&s, solo_tx.clone(), 15, 1);
        for seed in 0..MAX_RECENT_LEAF_INSERTS {
            s.accept_fee(output_tx(9000 + seed as u32), 5, Status::Pending);
        }
        let attempts = Arc::new(AtomicUsize::new(0));
        *s.before_commit.lock() = Some(Arc::new({
            let (hs, ha) = (Arc::clone(&s), Arc::clone(&attempts));
            move || {
                let n = ha.fetch_add(1, Ordering::SeqCst);
                assert_eq!(hs.reorg_pending(), n > 0);
                if n == 0 {
                    let saved = hs.before_commit.lock().take();
                    for seed in 0..inserts {
                        hs.accept_fee(output_tx(10000 + seed as u32), 7, Status::Pending);
                    }
                    *hs.before_commit.lock() = saved;
                }
            }
        }));
        let blk = block_with([att_tx]);
        let next = snapshot(
            &s.snapshot().1,
            &blk,
            HashSet::new(),
            [solo_tx.proposal_short_id()].into(),
        );
        apply(
            &s,
            &ChainReorgArgs::for_test(VecDeque::new(), [blk].into(), next),
        );
        *s.before_commit.lock() = None;
        assert!(
            attempts.load(Ordering::SeqCst) == expected_attempts
                && !s.reorg_pending()
                && s.owner_of(&att_h).is_none()
        );
        assert!(
            (0..inserts).all(|seed| s.owner_of(&output_tx(10000 + seed as u32).hash()).is_some())
        );
    }
}

#[test]
fn parallel_filter_map_and_reorg_worker_panic_propagate_atomically() {
    assert!(matches!(
        parallel_filter_map_with_workers((0..512).collect(), 4, None, |item| {
            assert_ne!(item, 150, "simulated worker panic");
            Some(item)
        }),
        Err(Error::Fault(_))
    ));

    let assert_panic_atomic = |s: Arc<Store>,
                               det: BlockView,
                               att: BlockView,
                               expected: BTreeSet<Byte32>,
                               bounded: bool| {
        let (bv, bs) = s.snapshot();
        let next = snapshot(&bs, &att, HashSet::new(), HashSet::new());
        let args = ChainReorgArgs::for_test([det].into(), [att].into(), next);
        let _inject = inject_parallel_worker_panic(1);
        let res = if bounded {
            match PreparedReorg::prepare(&s, &args, &ScopedReorgExecutor) {
                Ok(PreparedReorg::Reset(snapshot)) => {
                    commit_clear(&s, ClearScope::ResetTo(snapshot))
                }
                Ok(PreparedReorg::Fork(fork)) => recovery::commit_recover_bounded_fork(&s, &fork),
                Err(error) => Err(error),
            }
        } else {
            commit_reconcile_with(&s, &args, &config(), &ScopedReorgExecutor)
        };
        assert!(matches!(res, Err(Error::Fault(_))) && s.is_faulted());
        assert_eq!(
            (
                s.snapshot().0,
                s.snapshot().1.tip_hash(),
                accepted_hashes(&s)
            ),
            (bv, bs.tip_hash(), expected)
        );
    };

    for (bounded, base) in [(false, 40_000u32), (true, 44_000)] {
        let s = store();
        let inc = s.accept_fee(tx(base), 10, Status::Pending);
        let det = BlockBuilder::default()
            .transaction(tx(base + 999))
            .transactions((1..=512).map(|i| tx(base + i)))
            .build();
        let att = BlockBuilder::default()
            .transaction(tx(base + 1_000))
            .build();
        assert_panic_atomic(s, det, att, [inc].into(), bounded);
    }
    let s = store();
    let expected: BTreeSet<_> = (0..512u32)
        .map(|i| s.accept_fee(tx(42_000 + i), 10, Status::Pending))
        .collect();
    assert_panic_atomic(
        s,
        BlockBuilder::default().transaction(tx(43_000)).build(),
        BlockBuilder::default().transaction(tx(43_001)).build(),
        expected,
        false,
    );
}

#[test]
fn ancestor_closed_parent_confirmation_and_large_proposal_jump_emit_exact_callbacks_and_counts() {
    use crate::callback::CallbackEvent;

    // 1. Parent confirmation (`p -> c -> g`) with warm `unproposed_ranks`:
    //    `p` confirms in the attached block while `c` and `g` promote to
    //    `Proposed`. The ancestor-closed fast path must compute post-edit
    //    ancestor totals via `SurvivingGraph` (excluding confirmed `p`, never
    //    reading stale `unproposed_ranks`) while reusing live descendants.
    let s = store();
    let cfg = config();
    let p_tx = output_tx(51_001);
    let p = accept_unforced(&s, p_tx.clone(), 100, 10);
    let c_tx = spend(51_002, &[OutPoint::new(p, 0)], &[]);
    let c = accept_unforced(&s, c_tx.clone(), 200, 20);
    let g_tx = spend(51_003, &[OutPoint::new(c.clone(), 0)], &[]);
    let g = accept_unforced(&s, g_tx.clone(), 300, 30);

    // Warm `unproposed_ranks` so pre-edit ancestor sums (including `p`) exist.
    let _ = s
        .rebuild_detail_permitted(&g, cfg.max_ancestors_count)
        .unwrap();
    assert!(s.state_read().unproposed_ranks.is_some());

    let att = BlockBuilder::default()
        .transaction(tx(51_000))
        .transaction(p_tx)
        .build();
    let proposed = HashSet::from([c_tx.proposal_short_id(), g_tx.proposal_short_id()]);
    let next = snapshot(&s.snapshot().1, &att, HashSet::new(), proposed);
    let args = ChainReorgArgs::for_test(VecDeque::new(), [att].into(), next);
    let batch = commit_reconcile(&s, &args, &cfg).unwrap().unwrap();

    let mut callbacks = std::collections::BTreeMap::new();
    for effect in batch.effects() {
        if let Some(CallbackEvent::Proposed(entry)) = effect.callback() {
            callbacks.insert(
                entry.transaction.hash(),
                (
                    entry.ancestors_count,
                    entry.ancestors_fee.as_u64(),
                    entry.descendants_count,
                    entry.descendants_fee.as_u64(),
                ),
            );
        }
    }
    assert_eq!(callbacks.get(&c), Some(&(1, 200, 2, 500)));
    assert_eq!(callbacks.get(&g), Some(&(2, 500, 1, 300)));
    assert_eq!(
        (s.capture_summary().proposed, s.capture_summary().gap),
        (2, 0)
    );
    crate::authority::tests::oracle::assert_store_invariants(
        &s,
        cfg.max_ancestors_count,
        "ancestor-closed parent confirmation",
    );

    // 2. Large proposal jump (`status_changes_raw` returns `None`, exercising
    //    `LifecycleProposals::Owners` without scanning all owners under write lock):
    //    one tx moves Pending -> Gap, one moves Pending -> Proposed.
    let s = store();
    let a_tx = output_tx(51_101);
    let b_tx = output_tx(51_102);
    let a = accept_unforced(&s, a_tx.clone(), 100, 10);
    let b = accept_unforced(&s, b_tx.clone(), 200, 20);
    let mut gap_set = HashSet::from([a_tx.proposal_short_id()]);
    let mut prop_set = HashSet::from([b_tx.proposal_short_id()]);
    // Populate > accepted.items unrelated proposal IDs so `status_changes_raw`
    // exceeds its delta budget and selects `LifecycleProposals::Owners`.
    for i in 0..16u32 {
        gap_set.insert(tx(51_200 + i).proposal_short_id());
        prop_set.insert(tx(51_300 + i).proposal_short_id());
    }
    let att = BlockBuilder::default().transaction(tx(51_100)).build();
    let next = snapshot(&s.snapshot().1, &att, gap_set, prop_set);
    assert!(
        s.state_read()
            .snapshot
            .proposals()
            .status_changes_raw(next.proposals(), s.state_read().usage.accepted.items)
            .is_none()
    );
    let args = ChainReorgArgs::for_test(VecDeque::new(), [att].into(), next);
    let batch = commit_reconcile(&s, &args, &cfg).unwrap().unwrap();
    let promoted: Vec<_> = batch
        .effects()
        .iter()
        .filter_map(|e| match e.callback() {
            Some(CallbackEvent::Proposed(entry)) => Some(entry.transaction.hash()),
            _ => None,
        })
        .collect();
    assert_eq!(promoted, vec![b.clone()]);
    assert_eq!(
        (s.capture_summary().proposed, s.capture_summary().gap),
        (1, 1)
    );
    assert!(s.owner_of(&a).is_some() && s.owner_of(&b).is_some());
    crate::authority::tests::oracle::assert_store_invariants(
        &s,
        cfg.max_ancestors_count,
        "large proposal jump Owners delta",
    );
}

#[test]
fn stale_and_failed_reorg_plans_drop_strictly_outside_state_write_lock() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct PlanDropProbe {
        dropped_under_write: Arc<AtomicBool>,
        drops: Arc<AtomicUsize>,
    }
    impl Drop for PlanDropProbe {
        fn drop(&mut self) {
            if crate::util::in_state_write_for_test() {
                self.dropped_under_write.store(true, Ordering::SeqCst);
            }
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    // 1. Direct `commit_reorg_retry` proof across Stale -> retry -> Full and Stale -> Ok.
    let s = store();
    let dropped_under_write = Arc::new(AtomicBool::new(false));
    let drops = Arc::new(AtomicUsize::new(0));
    let attempts = AtomicUsize::new(0);
    let res: Result<((), _), Error> = s.commit_reorg_retry(
        || {
            Ok(PlanDropProbe {
                dropped_under_write: Arc::clone(&dropped_under_write),
                drops: Arc::clone(&drops),
            })
        },
        |_tx, _plan| match attempts.fetch_add(1, Ordering::SeqCst) {
            0 => Err(Error::Stale),
            _ => Err(Error::Full(
                crate::authority::model::FullReason::NoticeOutbox,
            )),
        },
    );
    assert!(matches!(
        res,
        Err(Error::Full(
            crate::authority::model::FullReason::NoticeOutbox
        ))
    ));
    assert_eq!(drops.load(Ordering::SeqCst), 2);
    assert!(
        !dropped_under_write.load(Ordering::SeqCst),
        "stale and failed reorg plans must drop strictly after releasing state.write()"
    );

    // 2. Real `commit_reconcile` forced `Stale` via `before_commit` drops its
    //    `ReconcilePlan` (guarded by `OffLockDropGuard`) strictly outside `state.write()`.
    let cfg = config();
    let s = store();
    let a = s.accept_pending(output_tx(52_001));
    let b = s.accept_pending(output_tx(52_002));
    let cmd = command(&s, vec![s.must_owner(&a).transaction.as_ref().clone()]);
    let racer = Arc::clone(&s);
    let removed = s.must_owner(&b);
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_obs = Arc::clone(&hits);
    *s.before_commit.lock() = Some(Arc::new(move || {
        if hits_obs.fetch_add(1, Ordering::SeqCst) == 0 {
            racer
                .commit_reorg(|tx| {
                    tx.commit(
                        OwnerEdit::remove(Arc::clone(&removed)),
                        Vec::new(),
                        crate::core::store::CommitNotice::None,
                    )
                })
                .unwrap();
        } else {
            racer.before_commit.lock().take();
        }
    }));
    commit_reconcile(&s, &cmd, &cfg).unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert!(s.owner_of(&a).is_none() && s.owner_of(&b).is_none() && !s.reorg_pending());
    crate::authority::tests::oracle::assert_store_invariants(
        &s,
        cfg.max_ancestors_count,
        "stale reconcile off-lock drop",
    );

    // 3. Real `commit_recover_bounded` forced `Stale` via `before_commit` drops
    //    its `RecoveryPlan` (guarded by `OffLockDropGuard`) strictly outside
    //    `state.write()` and preserves committed hashes in O(K) `replace_generation`.
    let s = store();
    let keep = s.accept_pending(output_tx(52_010));
    let drop_mid = s.accept_pending(output_tx(52_011));
    let att_tx = output_tx(52_012);
    let cmd = command(&s, vec![att_tx.clone()]);
    let racer = Arc::clone(&s);
    let removed = s.must_owner(&drop_mid);
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_obs = Arc::clone(&hits);
    *s.before_commit.lock() = Some(Arc::new(move || {
        if hits_obs.fetch_add(1, Ordering::SeqCst) == 0 {
            racer
                .commit_reorg(|tx| {
                    tx.commit(
                        OwnerEdit::remove(Arc::clone(&removed)),
                        Vec::new(),
                        crate::core::store::CommitNotice::None,
                    )
                })
                .unwrap();
        } else {
            racer.before_commit.lock().take();
        }
    }));
    commit_recover_bounded(&s, &cmd).unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert!(s.owner_of(&drop_mid).is_none());
    assert!(matches!(s.must_owner(&keep).phase, Phase::Resolve));
    assert_eq!(
        s.state_read()
            .committed
            .peek(&crate::authority::model::proposal_key(&hash_key(
                &att_tx.hash()
            ))),
        Some(&hash_key(&att_tx.hash()))
    );
    crate::authority::tests::oracle::assert_store_invariants(
        &s,
        cfg.max_ancestors_count,
        "stale bounded recovery off-lock drop",
    );
}

#[test]
fn bounded_recovery_preserves_peer_pacing_while_full_clear_resets_it() {
    use crate::authority::ingress;
    use crate::authority::queue::{WorkSelection, WorkStage};
    use ckb_network::PeerIndex;
    use std::time::Duration;

    let cfg = config();
    let s = store_with_config(&cfg);
    let paced_peer = PeerIndex::new(7);
    let normal_peer = PeerIndex::new(8);

    // Enqueue valid version-0 remote transactions from both peers and pace
    // `paced_peer`. Insert `paced_peer` first so without pacing it would win
    // round-robin.
    let tx_paced = funded_tx(out(&tx(91_001).hash()), 20_000_000_000);
    let tx_normal = funded_tx(out(&tx(91_002).hash()), 20_000_000_000);
    ingress::commit_ingress(
        &s,
        Arc::new(tx_paced.clone()),
        ingress::remote_source(paced_peer, 1).unwrap(),
    )
    .unwrap();
    ingress::commit_ingress(
        &s,
        Arc::new(tx_normal.clone()),
        ingress::remote_source(normal_peer, 1).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        s.must_owner(&tx_paced.hash()).phase,
        Phase::Resolve
    ));
    assert!(matches!(
        s.must_owner(&tx_normal.hash()).phase,
        Phase::Resolve
    ));
    s.pace_peer(paced_peer, Duration::from_secs(60));

    // Bounded fork recovery replaces resolve/verify lanes in O(K) while
    // preserving active peer pacing deadlines.
    let cmd = command(&s, vec![output_tx(91_099)]);
    commit_recover_bounded(&s, &cmd).unwrap();

    // 1. Both peers have runnable work: unpaced `normal_peer` MUST still be
    //    scheduled before `paced_peer` after bounded recovery.
    let mut first = s
        .pop(WorkStage::Resolve, WorkSelection::Any)
        .unwrap()
        .expect("normal peer work must be popped first");
    assert_eq!(
        first.entry.transaction.hash(),
        tx_normal.hash(),
        "bounded recovery must preserve peer pacing so normal peer stays prioritized"
    );
    first.mark_handled();
    drop(first);

    // 2. Scheduling stays work-conserving: once only `paced_peer` remains, it
    //    is served immediately without waiting for the pacing deadline.
    let mut second = s
        .pop(WorkStage::Resolve, WorkSelection::Any)
        .unwrap()
        .expect("paced peer must still be served immediately when alone");
    assert_eq!(second.entry.transaction.hash(), tx_paced.hash());
    second.mark_handled();
    drop(second);

    // 3. Full generation clear/reset explicitly clears pacing so a fresh
    //    generation starts with clean peer scheduling state.
    commit_clear(&s, ClearScope::All).unwrap();
    let tx_p2 = funded_tx(out(&tx(91_003).hash()), 20_000_000_000);
    let tx_n2 = funded_tx(out(&tx(91_004).hash()), 20_000_000_000);
    ingress::commit_ingress(
        &s,
        Arc::new(tx_p2.clone()),
        ingress::remote_source(paced_peer, 1).unwrap(),
    )
    .unwrap();
    ingress::commit_ingress(
        &s,
        Arc::new(tx_n2),
        ingress::remote_source(normal_peer, 1).unwrap(),
    )
    .unwrap();
    let mut after_clear = s
        .pop(WorkStage::Resolve, WorkSelection::Any)
        .unwrap()
        .expect("post-clear work must be popped");
    assert_eq!(
        after_clear.entry.transaction.hash(),
        tx_p2.hash(),
        "full generation clear must reset peer pacing so insertion order resumes"
    );
    after_clear.mark_handled();
    drop(after_clear);
}
