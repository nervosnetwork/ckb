//! Runtime-layer tests for `ScopedReorgExecutor` parallel execution and atomic
//! worker panic propagation.

use super::*;
use crate::{
    core::{entry::Status, store::Store},
    policy::chain::{
        ChainReorgArgs, ClearScope, PreparedReorg, commit_clear, commit_reconcile_with,
        commit_recover_bounded_fork,
    },
    tests::common::{
        store::{accepted_hashes, store},
        txs::{config, snapshot_with, tx},
    },
};
use ckb_proposal_table::ProposalView;
use ckb_snapshot::Snapshot;
use ckb_types::{
    core::{BlockBuilder, BlockView},
    packed::Byte32,
};
use std::{
    collections::{BTreeSet, HashSet},
    sync::Arc,
};

fn inject_parallel_worker_panic(chunk: usize) -> ParallelPanicGuard {
    inject_parallel_reorg_worker_panic_for_test(chunk)
}

fn snapshot(base: &Snapshot, tip: &BlockView) -> Arc<Snapshot> {
    snapshot_with(
        base,
        tip.header(),
        ProposalView::new(HashSet::new(), HashSet::new()),
    )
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
        let next = snapshot(&bs, &att);
        let args = ChainReorgArgs::for_test([det].into(), [att].into(), next);
        let _inject = inject_parallel_worker_panic(1);
        let res = if bounded {
            match PreparedReorg::prepare(&s, &args, &ScopedReorgExecutor) {
                Ok(PreparedReorg::Reset(snapshot)) => {
                    commit_clear(&s, ClearScope::ResetTo(snapshot))
                }
                Ok(PreparedReorg::Fork(fork)) => commit_recover_bounded_fork(&s, &fork),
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
