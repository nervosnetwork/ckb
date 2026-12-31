use crate::block_assembler::BlockAssembler;
use crate::component::entry::TxEntry;
use crate::component::pool_map::Status;
use crate::component::tests::util::{MOCK_CYCLES, MOCK_FEE, MOCK_SIZE, build_tx};
use crate::pool::TxPool;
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
        BlockBuilder, BlockNumber, BlockView, Capacity, EpochExt, EpochNumberWithFraction, FeeRate,
        HeaderBuilder, HeaderView, TransactionBuilder, TransactionInfo, TransactionView,
        cell::{CellMetaBuilder, ResolvedTransaction},
    },
    packed::{self, Byte32, CellInput, CellOutput, OutPoint, ProposalShortId},
    prelude::*,
};
use std::collections::HashSet;
use std::sync::Arc;
use tempfile::TempDir;

const EPOCH_LENGTH: BlockNumber = 1000;
// A relative `since` measured in blocks
const RELATIVE_BLOCKS_SINCE_FLAG: u64 = 0x8000_0000_0000_0000;
// An absolute `since` measured in epochs
const ABSOLUTE_EPOCH_SINCE_FLAG: u64 = 0x2000_0000_0000_0000;
// A relative `since` measured in seconds
const RELATIVE_TIMESTAMP_SINCE_FLAG: u64 = 0xC000_0000_0000_0000;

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

// A transaction with `outputs` live cells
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

// Block `number` is in epoch `number / EPOCH_LENGTH`
fn epoch_of(number: BlockNumber) -> EpochExt {
    EpochExt::new_builder()
        .number(number / EPOCH_LENGTH)
        .start_number(number / EPOCH_LENGTH * EPOCH_LENGTH)
        .length(EPOCH_LENGTH)
        .build()
}

fn header(number: BlockNumber) -> HeaderView {
    HeaderBuilder::default()
        .number(number)
        .epoch(epoch_of(number).number_with_fraction(number))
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

    // A chain whose tip is the block committing `funding`, with the tip header stored, so that
    // the median time of the tip can be calculated
    fn with_stored_tip(funding: &TransactionView, tip: BlockNumber) -> Self {
        let chain = Self::new(funding, tip, tip);
        let txn = chain.store.begin_transaction();
        txn.insert_block(&chain.funding_block)
            .expect("insert block");
        txn.commit().expect("commit");
        chain
    }

    fn snapshot(&self, proposed: HashSet<ProposalShortId>) -> Arc<Snapshot> {
        let tip_header = if self.tip == self.funding_block.number() {
            self.funding_block.header()
        } else {
            header(self.tip)
        };
        let consensus = Arc::new(ConsensusBuilder::default().build());
        Arc::new(Snapshot::new(
            tip_header,
            U256::zero(),
            Default::default(),
            self.store.get_snapshot(),
            ProposalView::new(HashSet::new(), proposed),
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
            epoch_of(funding_number).number_with_fraction(funding_number),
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

// Prepare the txs of a block template on top of the tip of `snapshot`, and return the hashes of
// the packaged and the skipped txs
fn prepare_txs(snapshot: &Arc<Snapshot>, entries: Vec<TxEntry>) -> (Vec<Byte32>, Vec<Byte32>) {
    let candidate_number = snapshot.tip_number() + 1;
    let (checked, failed) =
        BlockAssembler::prepare_txs(snapshot, &epoch_of(candidate_number), entries.clone());
    let checked = checked.iter().map(|e| e.transaction().hash()).collect();
    let failed = failed
        .iter()
        .map(|(id, _)| {
            entries
                .iter()
                .find(|e| &e.proposal_short_id() == id)
                .unwrap()
                .transaction()
                .hash()
        })
        .collect();
    (checked, failed)
}

// A tx whose `since` is not satisfied in the next block is left out of the template, together with
// its descendants, and all of them stay in the pool. They are packaged once the tx is mature.
#[test]
fn test_prepare_txs_skips_immature_tx_and_its_descendants() {
    let funding = funding_tx(2);
    let immature = spend_with_since(&funding, 1, 10);
    let mature = spend_with_since(&funding, 0, 1);
    let child = build_tx(vec![(&immature.hash(), 0)], 1);
    let proposed = HashSet::from([
        immature.proposal_short_id(),
        mature.proposal_short_id(),
        child.proposal_short_id(),
    ]);

    // the next block is 1
    let chain = TestChain::new(&funding, 0, 0);
    let snapshot = chain.snapshot(proposed.clone());
    let mut tx_pool = TxPool::new(tx_pool_config(), Arc::clone(&snapshot));
    for tx in [&immature, &mature, &child] {
        tx_pool.add_proposed(entry(tx.clone())).unwrap();
    }
    let (entries, _, _) = tx_pool.package_txs(u64::MAX, usize::MAX);
    assert_eq!(entries.len(), 3);
    let (checked, failed) = prepare_txs(&snapshot, entries);
    assert_eq!(checked, vec![mature.hash()]);
    assert_eq!(failed.len(), 2);
    assert!(failed.contains(&immature.hash()));
    assert!(failed.contains(&child.hash()));
    for tx in [&immature, &mature, &child] {
        assert_eq!(
            tx_pool
                .get_pool_entry(&tx.proposal_short_id())
                .unwrap()
                .status,
            Status::Proposed
        );
    }

    // the next block is 10, the child spends the output of `immature` in the same block
    let chain = TestChain::new(&funding, 0, 9);
    let snapshot = chain.snapshot(proposed);
    let entries = [&immature, &mature, &child]
        .into_iter()
        .map(|tx| entry(tx.clone()))
        .collect();
    let (checked, failed) = prepare_txs(&snapshot, entries);
    assert_eq!(checked, vec![immature.hash(), mature.hash(), child.hash()]);
    assert!(failed.is_empty());
}

// The parent was committed at height 100 when the child entered the pool, and a reorg commits
// the same parent again at height 101. The child has a relative `since` of 4 blocks, so it can
// only be committed from block 105 on. The entry still has the inputs resolved at height 100,
// which would allow it in block 104.
#[test]
fn test_prepare_txs_uses_new_inclusion_height_of_inputs() {
    let funding = funding_tx(1);
    let child = spend_with_since(&funding, 0, RELATIVE_BLOCKS_SINCE_FLAG | 4);
    let proposed = HashSet::from([child.proposal_short_id()]);

    // the next block is 104
    let chain = TestChain::new(&funding, 101, 103);
    let snapshot = chain.snapshot(proposed.clone());
    let (checked, failed) = prepare_txs(
        &snapshot,
        vec![chain.entry_resolved_at(child.clone(), 0, 100)],
    );
    assert!(checked.is_empty());
    assert_eq!(failed, vec![child.hash()]);

    // the next block is 105, the entry is packaged with the inputs resolved under the new chain
    let chain = TestChain::new(&funding, 101, 104);
    let snapshot = chain.snapshot(proposed);
    let (checked, _) = BlockAssembler::prepare_txs(
        &snapshot,
        &epoch_of(105),
        vec![chain.entry_resolved_at(child, 0, 100)],
    );
    assert_eq!(checked.len(), 1);
    let info = checked[0].rtx.resolved_inputs[0]
        .transaction_info
        .as_ref()
        .unwrap();
    assert_eq!(info.block_number, 101);
    assert_eq!(info.block_hash, chain.funding_block.hash());
}

// The tip is the last block of an epoch, so the next block is the first block of the next epoch.
// A tx which can only be committed from the next epoch on is packaged into that block.
#[test]
fn test_prepare_txs_checks_since_against_epoch_of_next_block() {
    let funding = funding_tx(1);
    let since = ABSOLUTE_EPOCH_SINCE_FLAG | EpochNumberWithFraction::new(1, 0, 1).full_value();
    let tx = spend_with_since(&funding, 0, since);
    let proposed = HashSet::from([tx.proposal_short_id()]);

    // the next block is the last block of epoch 0
    let chain = TestChain::new(&funding, 0, EPOCH_LENGTH - 2);
    let snapshot = chain.snapshot(proposed.clone());
    let (checked, failed) = prepare_txs(&snapshot, vec![entry(tx.clone())]);
    assert!(checked.is_empty());
    assert_eq!(failed, vec![tx.hash()]);

    // the next block is the first block of epoch 1
    let chain = TestChain::new(&funding, 0, EPOCH_LENGTH - 1);
    let snapshot = chain.snapshot(proposed);
    let (checked, failed) = prepare_txs(&snapshot, vec![entry(tx.clone())]);
    assert_eq!(checked, vec![tx.hash()]);
    assert!(failed.is_empty());
}

// The inputs of a skipped tx are not spent by the template, so a later tx spending the same
// inputs, e.g. a replacement, can still be packaged.
#[test]
fn test_prepare_txs_releases_inputs_of_skipped_tx() {
    let funding = funding_tx(1);
    let immature = spend_with_since(&funding, 0, 10);
    let other = spend_with_since(&funding, 0, 1);
    let chain = TestChain::new(&funding, 0, 0);
    let snapshot = chain.snapshot(HashSet::new());
    let (checked, failed) = prepare_txs(
        &snapshot,
        vec![entry(immature.clone()), entry(other.clone())],
    );
    assert_eq!(checked, vec![other.hash()]);
    assert_eq!(failed, vec![immature.hash()]);
}

// A tx can spend the output of a tx packaged before it in the same template. Like in block
// verification, that output is committed in the candidate block, so a relative `since` of zero
// blocks is satisfied and a greater one is not.
#[test]
fn test_prepare_txs_checks_relative_since_of_outputs_in_template() {
    let funding = funding_tx(1);
    let parent = spend_with_since(&funding, 0, 0);
    let zero_since = spend_with_since(&parent, 0, RELATIVE_BLOCKS_SINCE_FLAG);
    let one_block_since = spend_with_since(&parent, 0, RELATIVE_BLOCKS_SINCE_FLAG | 1);
    let chain = TestChain::new(&funding, 0, 9);
    let snapshot = chain.snapshot(HashSet::new());

    let (checked, _) = BlockAssembler::prepare_txs(
        &snapshot,
        &epoch_of(10),
        vec![entry(parent.clone()), entry(zero_since.clone())],
    );
    let checked_hashes: Vec<_> = checked.iter().map(|e| e.transaction().hash()).collect();
    assert_eq!(checked_hashes, vec![parent.hash(), zero_since.hash()]);
    let info = checked[1].rtx.resolved_inputs[0]
        .transaction_info
        .as_ref()
        .unwrap();
    assert_eq!(info.block_number, 10);
    assert_eq!(info.block_epoch, epoch_of(10).number_with_fraction(10));
    // the cellbase is the first transaction of the block
    assert_eq!(info.index, 1);

    let (checked, failed) = prepare_txs(
        &snapshot,
        vec![entry(parent.clone()), entry(one_block_since.clone())],
    );
    assert_eq!(checked, vec![parent.hash()]);
    assert_eq!(failed, vec![one_block_since.hash()]);
}

// A relative timestamp `since` of an output in the template is checked against the candidate
// block, whose header is not in the store. Before ckb2021, the base is the median time of the
// tip, so a relative timestamp of zero is satisfied and a greater one is not.
#[test]
fn test_prepare_txs_checks_relative_timestamp_since_of_outputs_in_template() {
    let funding = funding_tx(1);
    let parent = spend_with_since(&funding, 0, 0);
    let zero_since = spend_with_since(&parent, 0, RELATIVE_TIMESTAMP_SINCE_FLAG);
    let one_second_since = spend_with_since(&parent, 0, RELATIVE_TIMESTAMP_SINCE_FLAG | 1);
    let chain = TestChain::with_stored_tip(&funding, 0);
    let snapshot = chain.snapshot(HashSet::new());

    let (checked, failed) = prepare_txs(
        &snapshot,
        vec![entry(parent.clone()), entry(zero_since.clone())],
    );
    assert_eq!(checked, vec![parent.hash(), zero_since.hash()]);
    assert!(failed.is_empty());

    let (checked, failed) = prepare_txs(
        &snapshot,
        vec![entry(parent.clone()), entry(one_second_since.clone())],
    );
    assert_eq!(checked, vec![parent.hash()]);
    assert_eq!(failed, vec![one_second_since.hash()]);
}
