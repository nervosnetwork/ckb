use crate::callback::Callbacks;
use crate::component::entry::TxEntry;
use crate::component::pool_map::Status;
use crate::component::tests::util::{MOCK_CYCLES, MOCK_FEE, MOCK_SIZE, build_tx};
use crate::pool::TxPool;
use crate::process::_update_tx_pool_for_reorg;
use ckb_app_config::TxPoolConfig;
use ckb_chain_spec::consensus::ConsensusBuilder;
use ckb_db::RocksDB;
use ckb_proposal_table::ProposalView;
use ckb_snapshot::Snapshot;
use ckb_store::ChainDB;
use ckb_types::{
    U256,
    core::{Capacity, FeeRate, TransactionBuilder, TransactionView},
    packed::{self, Byte32, CellInput, CellOutput, OutPoint, ProposalShortId},
    prelude::*,
};
use ckb_util::LinkedHashSet;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

const UNUSED_SNAPSHOT_COLUMNS: u32 = 1;

fn tx_pool_config() -> TxPoolConfig {
    TxPoolConfig {
        max_tx_pool_size: 180_000_000,
        min_fee_rate: FeeRate::zero(),
        min_rbf_rate: FeeRate::zero(),
        max_tx_verify_cycles: 70_000_000,
        max_tx_verify_workers: 1,
        max_ancestors_count: 125,
        keep_rejected_tx_hashes_days: 1,
        keep_rejected_tx_hashes_count: 1000,
        persisted_data: Default::default(),
        recent_reject: Default::default(),
        expiry_hours: 24,
    }
}

// The snapshot tip is the genesis block, so the earliest block to commit a proposed tx is 1.
fn snapshot_with_proposals(
    gap: HashSet<ProposalShortId>,
    proposed: HashSet<ProposalShortId>,
) -> Arc<Snapshot> {
    let consensus = Arc::new(ConsensusBuilder::default().build());
    let tmp_dir = TempDir::new().expect("create temp dir");
    let store = ChainDB::new(
        RocksDB::open_in(&tmp_dir, UNUSED_SNAPSHOT_COLUMNS),
        Default::default(),
    );
    Arc::new(Snapshot::new(
        consensus.genesis_block().header(),
        U256::zero(),
        Default::default(),
        store.get_snapshot(),
        ProposalView::new(gap, proposed),
        consensus,
    ))
}

// Build a tx with an absolute block number `since` on its input
fn build_tx_with_since(index: u32, since: u64) -> TransactionView {
    TransactionBuilder::default()
        .input(CellInput::new(OutPoint::new(Byte32::zero(), index), since))
        .output(
            CellOutput::new_builder()
                .capacity(Capacity::bytes(1).unwrap())
                .build(),
        )
        .output_data(packed::Bytes::default())
        .build()
}

fn entry(tx: TransactionView) -> TxEntry {
    TxEntry::dummy_resolve(tx, MOCK_CYCLES, MOCK_FEE, MOCK_SIZE)
}

fn reject_recorder() -> (Callbacks, Arc<Mutex<Vec<Byte32>>>) {
    let rejected = Arc::new(Mutex::new(Vec::new()));
    let mut callbacks = Callbacks::new();
    let recorder = Arc::clone(&rejected);
    callbacks.register_reject(Box::new(move |_, entry, _| {
        recorder.lock().unwrap().push(entry.transaction().hash());
    }));
    (callbacks, rejected)
}

fn update(tx_pool: &mut TxPool, snapshot: Arc<Snapshot>, reorg: bool, callbacks: &Callbacks) {
    let detached_headers = if reorg {
        HashSet::from([Byte32::zero()])
    } else {
        HashSet::new()
    };
    _update_tx_pool_for_reorg(
        tx_pool,
        &LinkedHashSet::default(),
        &detached_headers,
        HashSet::new(),
        snapshot,
        callbacks,
        true,
    );
}

#[test]
fn test_reject_immature_since_tx_instead_of_promoting_to_proposed() {
    let immature = build_tx_with_since(1, 10);
    let mature = build_tx_with_since(0, 1);
    let child = build_tx(vec![(&immature.hash(), 0)], 1);
    let proposed = HashSet::from([
        immature.proposal_short_id(),
        mature.proposal_short_id(),
        child.proposal_short_id(),
    ]);
    let snapshot = snapshot_with_proposals(HashSet::new(), proposed);
    let mut tx_pool = TxPool::new(tx_pool_config(), Arc::clone(&snapshot));
    for tx in [&immature, &mature, &child] {
        tx_pool.add_pending(entry(tx.clone())).unwrap();
    }

    let (callbacks, rejected) = reject_recorder();
    update(&mut tx_pool, snapshot, false, &callbacks);

    assert!(
        tx_pool
            .get_pool_entry(&immature.proposal_short_id())
            .is_none()
    );
    assert!(tx_pool.get_pool_entry(&child.proposal_short_id()).is_none());
    assert_eq!(
        tx_pool
            .get_pool_entry(&mature.proposal_short_id())
            .unwrap()
            .status,
        Status::Proposed
    );
    let rejected = rejected.lock().unwrap();
    assert_eq!(rejected.len(), 2);
    assert!(rejected.contains(&immature.hash()));
    assert!(rejected.contains(&child.hash()));
}

#[test]
fn test_reject_immature_since_tx_instead_of_promoting_to_gap() {
    // the earliest block to commit a gap tx is 2
    let immature = build_tx_with_since(1, 3);
    let mature = build_tx_with_since(0, 2);
    let gap = HashSet::from([immature.proposal_short_id(), mature.proposal_short_id()]);
    let snapshot = snapshot_with_proposals(gap, HashSet::new());
    let mut tx_pool = TxPool::new(tx_pool_config(), Arc::clone(&snapshot));
    for tx in [&immature, &mature] {
        tx_pool.add_pending(entry(tx.clone())).unwrap();
    }

    let (callbacks, rejected) = reject_recorder();
    update(&mut tx_pool, snapshot, false, &callbacks);

    assert!(
        tx_pool
            .get_pool_entry(&immature.proposal_short_id())
            .is_none()
    );
    assert_eq!(
        tx_pool
            .get_pool_entry(&mature.proposal_short_id())
            .unwrap()
            .status,
        Status::Gap
    );
    assert_eq!(*rejected.lock().unwrap(), vec![immature.hash()]);
}

#[test]
fn test_recheck_proposed_tx_after_reorg() {
    let immature = build_tx_with_since(1, 10);
    let mature = build_tx_with_since(0, 1);
    let proposed = HashSet::from([immature.proposal_short_id(), mature.proposal_short_id()]);
    let snapshot = snapshot_with_proposals(HashSet::new(), proposed);

    // without reorg, the status of proposed entries won't be changed and they are not re-verified
    let mut tx_pool = TxPool::new(tx_pool_config(), Arc::clone(&snapshot));
    for tx in [&immature, &mature] {
        tx_pool.add_proposed(entry(tx.clone())).unwrap();
    }
    let (callbacks, rejected) = reject_recorder();
    update(&mut tx_pool, Arc::clone(&snapshot), false, &callbacks);
    assert!(
        tx_pool
            .get_pool_entry(&immature.proposal_short_id())
            .is_some()
    );
    assert!(rejected.lock().unwrap().is_empty());

    // after reorg, proposed entries are re-verified under the new chain
    update(&mut tx_pool, snapshot, true, &callbacks);
    assert!(
        tx_pool
            .get_pool_entry(&immature.proposal_short_id())
            .is_none()
    );
    assert_eq!(
        tx_pool
            .get_pool_entry(&mature.proposal_short_id())
            .unwrap()
            .status,
        Status::Proposed
    );
    assert_eq!(*rejected.lock().unwrap(), vec![immature.hash()]);
}
