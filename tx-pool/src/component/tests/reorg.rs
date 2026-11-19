use crate::callback::Callbacks;
use crate::component::entry::TxEntry;
use crate::component::pool_map::Status;
use crate::component::tests::util::{MOCK_CYCLES, MOCK_FEE, MOCK_SIZE, build_tx};
use crate::pool::TxPool;
use crate::process::{_update_tx_pool_for_reorg, recheck_entries_after_reorg};
use ckb_app_config::TxPoolConfig;
use ckb_chain_spec::consensus::ConsensusBuilder;
use ckb_db::RocksDB;
use ckb_db_schema::COLUMNS;
use ckb_proposal_table::ProposalView;
use ckb_snapshot::Snapshot;
use ckb_store::{ChainDB, attach_block_cell};
use ckb_types::{
    U256,
    bytes::Bytes,
    core::{
        BlockBuilder, BlockNumber, BlockView, Capacity, EpochNumberWithFraction, FeeRate,
        HeaderBuilder, HeaderView, TransactionBuilder, TransactionInfo, TransactionView,
        cell::{CellMetaBuilder, ResolvedTransaction},
    },
    packed::{self, Byte32, CellInput, CellOutput, OutPoint, ProposalShortId},
    prelude::*,
};
use ckb_util::LinkedHashSet;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

// A relative `since` measured in blocks
const RELATIVE_BLOCKS_SINCE_FLAG: u64 = 0x8000_0000_0000_0000;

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

// A transaction with `outputs` live cells, committed at `block_number` in the test chain
fn funding_tx(outputs: usize) -> TransactionView {
    TransactionBuilder::default()
        .input(CellInput::new(OutPoint::new(Byte32::zero(), 0), 0))
        .outputs((0..outputs).map(|_| {
            CellOutput::new_builder()
                .capacity(Capacity::bytes(100).unwrap())
                .build()
        }))
        .outputs_data((0..outputs).map(|_| packed::Bytes::default()))
        .build()
}

fn header(number: BlockNumber) -> HeaderView {
    HeaderBuilder::default()
        .number(number)
        .epoch(EpochNumberWithFraction::new(0, number, 1000))
        .build()
}

// The chain state of a test: `funding` is committed at `funding_number`, and the tip is `tip`.
struct TestChain {
    _tmp_dir: TempDir,
    store: ChainDB,
    funding_block: BlockView,
    tip: BlockNumber,
}

impl TestChain {
    fn new(funding: &TransactionView, funding_number: BlockNumber, tip: BlockNumber) -> Self {
        assert!(funding_number <= tip);
        let tmp_dir = TempDir::new().expect("create temp dir");
        let store = ChainDB::new(RocksDB::open_in(&tmp_dir, COLUMNS), Default::default());
        let cellbase = TransactionBuilder::default()
            .input(CellInput::new_cellbase_input(funding_number))
            .build();
        let funding_block = BlockBuilder::default()
            .header(header(funding_number))
            .transaction(cellbase)
            .transaction(funding.clone())
            .build();
        let txn = store.begin_transaction();
        attach_block_cell(&txn, &funding_block).expect("attach block cells");
        txn.commit().expect("commit");
        TestChain {
            _tmp_dir: tmp_dir,
            store,
            funding_block,
            tip,
        }
    }

    fn snapshot(
        &self,
        gap: HashSet<ProposalShortId>,
        proposed: HashSet<ProposalShortId>,
    ) -> Arc<Snapshot> {
        let consensus = Arc::new(ConsensusBuilder::default().build());
        Arc::new(Snapshot::new(
            header(self.tip),
            U256::zero(),
            Default::default(),
            self.store.get_snapshot(),
            ProposalView::new(gap, proposed),
            consensus,
        ))
    }

    // An entry of a tx spending `funding` output `index`, resolved as if `funding` was committed
    // at `funding_number` instead
    fn entry_resolved_at(
        &self,
        tx: TransactionView,
        index: u32,
        funding_number: BlockNumber,
    ) -> TxEntry {
        let funding = self.funding_block.transaction(1).unwrap();
        let input = CellMetaBuilder::from_cell_output(
            funding.output(index as usize).unwrap(),
            Bytes::new(),
        )
        .out_point(OutPoint::new(funding.hash(), index))
        .transaction_info(TransactionInfo::new(
            funding_number,
            EpochNumberWithFraction::new(0, 0, 1),
            Byte32::zero(),
            1,
        ))
        .build();
        let rtx = ResolvedTransaction {
            transaction: tx,
            resolved_cell_deps: vec![],
            resolved_inputs: vec![input],
            resolved_dep_groups: vec![],
        };
        TxEntry::new(Arc::new(rtx), MOCK_CYCLES, MOCK_FEE, MOCK_SIZE)
    }
}

// Build a tx spending `funding` output `index` with `since` on its input
fn spend_with_since(funding: &TransactionView, index: u32, since: u64) -> TransactionView {
    TransactionBuilder::default()
        .input(CellInput::new(OutPoint::new(funding.hash(), index), since))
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
    if reorg {
        // `update_tx_pool_for_reorg` re-adds the detached transactions in between
        recheck_entries_after_reorg(tx_pool, callbacks);
    }
}

#[test]
fn test_reject_immature_since_tx_instead_of_promoting_to_proposed() {
    // the tip is the genesis block, so the earliest block to commit a proposed tx is 1
    let funding = funding_tx(2);
    let chain = TestChain::new(&funding, 0, 0);
    let immature = spend_with_since(&funding, 1, 10);
    let mature = spend_with_since(&funding, 0, 1);
    let child = build_tx(vec![(&immature.hash(), 0)], 1);
    let proposed = HashSet::from([
        immature.proposal_short_id(),
        mature.proposal_short_id(),
        child.proposal_short_id(),
    ]);
    let snapshot = chain.snapshot(HashSet::new(), proposed);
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
    let funding = funding_tx(2);
    let chain = TestChain::new(&funding, 0, 0);
    let immature = spend_with_since(&funding, 1, 3);
    let mature = spend_with_since(&funding, 0, 2);
    let gap = HashSet::from([immature.proposal_short_id(), mature.proposal_short_id()]);
    let snapshot = chain.snapshot(gap, HashSet::new());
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
    let funding = funding_tx(2);
    let chain = TestChain::new(&funding, 0, 0);
    let immature = spend_with_since(&funding, 1, 10);
    let mature = spend_with_since(&funding, 0, 1);
    let proposed = HashSet::from([immature.proposal_short_id(), mature.proposal_short_id()]);
    let snapshot = chain.snapshot(HashSet::new(), proposed);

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

// The parent was committed at height 100 when the child entered the pool, and the reorg commits
// the same parent again at height 101. The child has a relative `since` of 4 blocks, so it can
// only be committed from block 105 on. The entry still has the inputs resolved at height 100,
// which would allow it in block 104.
#[test]
fn test_recheck_after_reorg_uses_new_inclusion_height_of_inputs() {
    let funding = funding_tx(1);
    let child = spend_with_since(&funding, 0, RELATIVE_BLOCKS_SINCE_FLAG | 4);
    let proposed = HashSet::from([child.proposal_short_id()]);

    // the next block is 104
    let chain = TestChain::new(&funding, 101, 103);
    let snapshot = chain.snapshot(HashSet::new(), proposed.clone());
    let mut tx_pool = TxPool::new(tx_pool_config(), Arc::clone(&snapshot));
    tx_pool
        .add_proposed(chain.entry_resolved_at(child.clone(), 0, 100))
        .unwrap();
    let (callbacks, rejected) = reject_recorder();
    update(&mut tx_pool, snapshot, true, &callbacks);
    assert!(tx_pool.get_pool_entry(&child.proposal_short_id()).is_none());
    assert_eq!(*rejected.lock().unwrap(), vec![child.hash()]);

    // the next block is 105, the entry is kept with the inputs resolved under the new chain
    let chain = TestChain::new(&funding, 101, 104);
    let snapshot = chain.snapshot(HashSet::new(), proposed);
    let mut tx_pool = TxPool::new(tx_pool_config(), Arc::clone(&snapshot));
    tx_pool
        .add_proposed(chain.entry_resolved_at(child.clone(), 0, 100))
        .unwrap();
    let (callbacks, rejected) = reject_recorder();
    update(&mut tx_pool, snapshot, true, &callbacks);
    let entry = tx_pool.get_pool_entry(&child.proposal_short_id()).unwrap();
    assert_eq!(entry.status, Status::Proposed);
    let info = entry.inner.rtx.resolved_inputs[0]
        .transaction_info
        .as_ref()
        .unwrap();
    assert_eq!(info.block_number, 101);
    assert_eq!(info.block_hash, chain.funding_block.hash());
    assert!(rejected.lock().unwrap().is_empty());
}

// The inputs of an entry may come from a transaction detached by the reorg, which is only
// re-added to the pool after the entries are updated, so the entry is verified after that.
#[test]
fn test_recheck_after_reorg_resolves_inputs_from_readded_txs() {
    let funding = funding_tx(1);
    let chain = TestChain::new(&funding, 0, 0);
    // `parent` was committed in a detached block and is not in the new chain
    let parent = spend_with_since(&funding, 0, 0);
    let child = build_tx(vec![(&parent.hash(), 0)], 1);
    let gap = HashSet::from([child.proposal_short_id()]);
    let snapshot = chain.snapshot(gap, HashSet::new());
    let mut tx_pool = TxPool::new(tx_pool_config(), Arc::clone(&snapshot));
    tx_pool.add_pending(entry(child.clone())).unwrap();

    let (callbacks, rejected) = reject_recorder();
    _update_tx_pool_for_reorg(
        &mut tx_pool,
        &LinkedHashSet::default(),
        &HashSet::from([Byte32::zero()]),
        HashSet::new(),
        snapshot,
        &callbacks,
        true,
    );
    // what `readd_detached_tx` does
    tx_pool.add_pending(entry(parent.clone())).unwrap();
    recheck_entries_after_reorg(&mut tx_pool, &callbacks);

    assert_eq!(
        tx_pool
            .get_pool_entry(&child.proposal_short_id())
            .unwrap()
            .status,
        Status::Gap
    );
    assert!(
        tx_pool
            .get_pool_entry(&parent.proposal_short_id())
            .is_some()
    );
    assert!(rejected.lock().unwrap().is_empty());
}
