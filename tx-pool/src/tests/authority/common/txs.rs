//! Layer 0/1 pure transaction, config, chain-snapshot, and diagnostic fixtures
//! with zero `Store`, `Pool`, or `Service` runtime coupling.

use crate::{
    core::entry::{OutPointKey, RemoteOrigin, Source},
    policy::ingress::BoundedTransaction,
};
use ckb_app_config::{BlockAssemblerConfig, TxPoolConfig};
use ckb_chain_spec::consensus::{Consensus, ConsensusBuilder};
use ckb_jsonrpc_types::ScriptHashType;
use ckb_network::PeerIndex;
use ckb_snapshot::Snapshot;
use ckb_store::{ChainStore, attach_block_cell};
use ckb_test_chain_utils::{
    MockStore, always_success_cell, always_success_consensus, create_always_success_out_point,
};
use ckb_types::{
    U256,
    bytes::Bytes,
    core::{
        BlockBuilder, BlockExt, BlockView, Capacity, FeeRate, TransactionBuilder, TransactionView,
    },
    h256,
    packed::{Byte32, CellDep, CellInput, CellOutput, OutPoint},
    prelude::*,
    utilities::merkle_mountain_range::ChainRootMMR,
};
use std::{
    collections::BTreeSet,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

/// Nextest gives each caller its own process and logger. Keep the capture
/// bounded so a diagnostic loop fails instead of hiding unbounded retention.
pub(crate) fn capture_rejections() -> &'static ckb_util::Mutex<Vec<serde_json::Value>> {
    use ckb_logger::internal::{LevelFilter, Log, Metadata, Record};
    static RECORDS: std::sync::OnceLock<ckb_util::Mutex<Vec<serde_json::Value>>> =
        std::sync::OnceLock::new();
    struct Capture;
    impl Log for Capture {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            metadata.target() == "ckb_tx_pool::rejection"
        }

        fn log(&self, record: &Record<'_>) {
            if self.enabled(record.metadata()) {
                let value = serde_json::from_str(&record.args().to_string())
                    .expect("rejection diagnostic is valid JSON");
                let mut records = RECORDS.get().unwrap().lock();
                assert!(records.len() < 128, "bounded rejection capture");
                records.push(value);
            }
        }

        fn flush(&self) {}
    }
    let records = RECORDS.get_or_init(|| ckb_util::Mutex::new(Vec::with_capacity(128)));
    ckb_logger::internal::set_logger(&Capture).expect("one logger per isolated test");
    ckb_logger::internal::set_max_level(LevelFilter::Debug);
    records
}

pub(crate) fn diagnostic_hash(hash: &Byte32) -> String {
    let hash: ckb_types::H256 = hash.unpack();
    format!("{hash:x}")
}

pub(crate) fn config() -> TxPoolConfig {
    TxPoolConfig {
        min_fee_rate: FeeRate::zero(),
        min_rbf_rate: FeeRate::zero(),
        max_tx_pool_size: 4_000_000,
        max_tx_verify_workers: 2,
        max_ancestors_count: 128,
        ..TxPoolConfig::default()
    }
}

pub(crate) fn rbf_config() -> TxPoolConfig {
    TxPoolConfig {
        min_rbf_rate: FeeRate::from_u64(1_000),
        ..config()
    }
}

pub(crate) fn tx(nonce: u32) -> TransactionView {
    TransactionBuilder::default().version(nonce).build()
}

pub(crate) fn output_tx(nonce: u32) -> TransactionView {
    TransactionBuilder::default()
        .version(nonce)
        .output(CellOutput::default())
        .output_data(Bytes::new().pack())
        .build()
}

pub(crate) fn spend(nonce: u32, inputs: &[OutPoint], deps: &[OutPoint]) -> TransactionView {
    TransactionBuilder::default()
        .version(nonce)
        .inputs(inputs.iter().cloned().map(|point| CellInput::new(point, 0)))
        .cell_deps(
            deps.iter()
                .cloned()
                .map(|point| CellDep::new_builder().out_point(point).build()),
        )
        .output(CellOutput::default())
        .output_data(Bytes::new().pack())
        .build()
}

pub(crate) fn out(hash: &Byte32) -> OutPoint {
    OutPoint::new(hash.clone(), 0)
}

pub(crate) fn fake_out(byte: u8) -> OutPoint {
    OutPoint::new(Byte32::new([byte; 32]), 0)
}

pub(crate) fn spend_in(nonce: u32, inputs: &[&Byte32]) -> TransactionView {
    let pts: Vec<_> = inputs.iter().map(|h| out(h)).collect();
    spend(nonce, &pts, &[])
}

pub(crate) fn spend_dep(nonce: u32, deps: &[&Byte32]) -> TransactionView {
    let pts: Vec<_> = deps.iter().map(|h| out(h)).collect();
    spend(nonce, &[], &pts)
}

pub(crate) fn block_with(txs: impl IntoIterator<Item = TransactionView>) -> BlockView {
    BlockBuilder::default()
        .transaction(tx(0))
        .transactions(txs)
        .build()
}

pub(crate) fn op_key(point: &OutPoint) -> OutPointKey {
    OutPointKey::from_out_point(point)
}

pub(crate) fn op_keys(points: impl IntoIterator<Item = OutPoint>) -> BTreeSet<OutPointKey> {
    points
        .into_iter()
        .map(|p| OutPointKey::from_out_point(&p))
        .collect()
}

pub(crate) fn remote(peer: usize, cycles: u64) -> Source {
    Source::Remote {
        origin: RemoteOrigin {
            peer: PeerIndex::from(peer),
            deadline: Instant::now() + Duration::from_secs(60),
        },
        cycles: Some(cycles),
    }
}

pub(crate) fn bounded(tx: TransactionView) -> BoundedTransaction {
    BoundedTransaction::try_new(tx).unwrap()
}

pub(crate) fn chain_snapshot() -> Arc<Snapshot> {
    static CHAIN: OnceLock<(MockStore, Arc<Snapshot>)> = OnceLock::new();
    Arc::clone(
        &CHAIN
            .get_or_init(|| chain_store(Arc::new(always_success_consensus())))
            .1,
    )
}

/// A real genesis cell set, also usable by tests that attach and detach blocks.
pub(crate) fn chain_store(consensus: Arc<Consensus>) -> (MockStore, Arc<Snapshot>) {
    let store = MockStore::default();
    let genesis = consensus.genesis_block();
    let epoch_ext = consensus.genesis_epoch_ext().clone();
    {
        let db_txn = store.store().begin_transaction();
        let previous_epoch_hash = epoch_ext.last_block_hash_in_previous_epoch();
        db_txn
            .insert_block(genesis)
            .expect("the fixture stores genesis");
        db_txn
            .attach_block(genesis)
            .expect("the fixture attaches genesis");
        attach_block_cell(&db_txn, genesis).expect("the fixture stores genesis cells");
        db_txn
            .insert_block_epoch_index(&genesis.hash(), &previous_epoch_hash)
            .expect("the fixture stores the epoch index");
        db_txn
            .insert_epoch_ext(&previous_epoch_hash, &epoch_ext)
            .expect("the fixture stores the epoch extension");
        db_txn
            .insert_block_ext(
                &genesis.hash(),
                &BlockExt {
                    received_at: 0,
                    total_difficulty: U256::zero(),
                    total_uncles_count: 0,
                    verified: Some(true),
                    txs_fees: vec![],
                    cycles: None,
                    txs_sizes: None,
                },
            )
            .expect("the fixture stores the block extension");
        let mut mmr = ChainRootMMR::new(0, &db_txn);
        mmr.push(genesis.digest())
            .expect("the fixture appends the genesis digest");
        mmr.commit().expect("the fixture commits the chain root");
        db_txn.commit().expect("the fixture commits genesis");
    }
    let snapshot = Arc::new(Snapshot::new(
        genesis.header(),
        U256::zero(),
        epoch_ext,
        store.store().get_snapshot(),
        Default::default(),
        consensus,
    ));
    (store, snapshot)
}

pub(crate) fn funded_tx(input: OutPoint, output_capacity: u64) -> TransactionView {
    TransactionBuilder::default()
        .input(CellInput::new(input, 0))
        .output(
            CellOutput::new_builder()
                .capacity(Capacity::shannons(output_capacity))
                .lock(always_success_cell().2.clone())
                .build(),
        )
        .output_data(Bytes::new().pack())
        .cell_dep(
            CellDep::new_builder()
                .out_point(create_always_success_out_point())
                .build(),
        )
        .build()
}

pub(crate) fn funded_parent(nonce: u32, capacity: u64) -> TransactionView {
    TransactionBuilder::default()
        .version(nonce)
        .output(
            CellOutput::new_builder()
                .capacity(Capacity::shannons(capacity))
                .lock(always_success_cell().2.clone())
                .build(),
        )
        .output_data(Bytes::new().pack())
        .build()
}

pub(crate) fn template_config(update_interval_millis: u64) -> BlockAssemblerConfig {
    BlockAssemblerConfig {
        code_hash: h256!("0x0"),
        args: Default::default(),
        hash_type: ScriptHashType::Data,
        message: Default::default(),
        use_binary_version_as_message_prefix: true,
        binary_version: "TEST".to_string(),
        update_interval_millis,
        notify: vec![],
        notify_scripts: vec![],
        notify_timeout_millis: 800,
        notify_auth_token: None,
    }
}

pub(crate) fn template_snapshot_with_child(child_timestamp: Option<u64>) -> Arc<Snapshot> {
    template_snapshot_with_consensus(
        child_timestamp,
        Arc::new(ConsensusBuilder::default().build()),
    )
}

pub(crate) fn template_snapshot_with_consensus(
    child_timestamp: Option<u64>,
    consensus: Arc<Consensus>,
) -> Arc<Snapshot> {
    let (store, base) = chain_store(Arc::clone(&consensus));
    let genesis = consensus.genesis_block();
    let epoch_ext = base.epoch_ext().clone();
    let child = child_timestamp.map(|timestamp| {
        BlockBuilder::default()
            .number(1)
            .parent_hash(genesis.hash())
            .timestamp(timestamp)
            .compact_target(genesis.compact_target())
            .epoch(epoch_ext.number_with_fraction(1))
            .dao(genesis.dao())
            .build()
    });
    if let Some(child) = &child {
        store.insert_block(child, &epoch_ext);
        let db_txn = store.store().begin_transaction();
        // Genesis occupies the first MMR node; append the height-one tip.
        let mut mmr = ChainRootMMR::new(1, &db_txn);
        mmr.push(child.digest())
            .expect("the fixture appends the child digest");
        mmr.commit().expect("the fixture commits the child root");
        db_txn.commit().expect("the fixture commits the child MMR");
        for position in 0..3 {
            assert!(
                store.store().get_header_digest(position).is_some(),
                "the fixture stores child MMR position {position}"
            );
        }
    }
    let tip = child.map_or_else(|| genesis.header(), |child| child.header());
    Arc::new(Snapshot::new(
        tip,
        U256::zero(),
        epoch_ext,
        store.store().get_snapshot(),
        Default::default(),
        consensus,
    ))
}

/// Build a successor `Snapshot` cloning total difficulty, epoch extension, and
/// consensus from `base`, paired with a fresh `MockStore` snapshot and `proposals`.
pub(crate) fn snapshot_with(
    base: &Snapshot,
    tip: ckb_types::core::HeaderView,
    proposals: ckb_proposal_table::ProposalView,
) -> Arc<Snapshot> {
    Arc::new(Snapshot::new(
        tip,
        base.total_difficulty().clone(),
        base.epoch_ext().clone(),
        crate::test_support::empty_store_snapshot(),
        proposals,
        base.cloned_consensus(),
    ))
}

/// Build an always-success consensus whose genesis block includes one funding
/// transaction with `output_count` identical outputs of `output_capacity` shannons.
pub(crate) fn funded_test_genesis(
    output_count: usize,
    output_capacity: u64,
) -> (Arc<Consensus>, Byte32) {
    let (_, _, always_success_script) = always_success_cell();
    let funding_cell = CellOutput::new_builder()
        .capacity(Capacity::shannons(output_capacity))
        .lock(always_success_script.clone())
        .build();
    let mut funding_builder = TransactionBuilder::default();
    for _ in 0..output_count {
        funding_builder = funding_builder
            .output(funding_cell.clone())
            .output_data(Bytes::new().pack());
    }
    let funding_tx = funding_builder.build();
    let funding_hash = funding_tx.hash();
    let genesis = always_success_consensus()
        .genesis_block()
        .as_advanced_builder()
        .transaction(funding_tx)
        .build();
    let consensus = Arc::new(
        ConsensusBuilder::default()
            .genesis_block(genesis)
            .max_block_bytes(2_000_000)
            .max_block_cycles(100_000_000_000)
            .build(),
    );
    (consensus, funding_hash)
}
