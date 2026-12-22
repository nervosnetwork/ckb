use crate::TxPoolNetwork;
use ckb_chain_spec::consensus::ConsensusBuilder;
use ckb_network::PeerIndex;
use ckb_snapshot::Snapshot;
use ckb_test_chain_utils::MockStore;
use ckb_types::{
    U256,
    core::{Capacity, TransactionBuilder, TransactionView},
    packed::{self, Byte32, CellDep, CellInput, CellOutput, OutPoint},
    prelude::*,
};
use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

/// No-op network implementation for unit tests.
#[derive(Debug, Default, Clone)]
pub(crate) struct DummyTxPoolNetwork;

impl TxPoolNetwork for DummyTxPoolNetwork {
    fn ban_peer(&self, _peer: PeerIndex, _duration: Duration, _reason: String) {}
}

/// Shared read-only empty RocksDB backing so synthetic snapshots avoid creating
/// a temporary RocksDB directory on every call.
pub(crate) fn empty_store_snapshot() -> ckb_store::StoreSnapshot {
    static EMPTY: OnceLock<MockStore> = OnceLock::new();
    EMPTY.get_or_init(MockStore::default).store().get_snapshot()
}

pub(crate) fn genesis_snapshot() -> Arc<Snapshot> {
    static GENESIS: OnceLock<Arc<Snapshot>> = OnceLock::new();
    Arc::clone(GENESIS.get_or_init(|| {
        let consensus = Arc::new(ConsensusBuilder::default().build());
        let genesis = consensus.genesis_block();
        Arc::new(Snapshot::new(
            genesis.header(),
            U256::zero(),
            consensus.genesis_epoch_ext().clone(),
            empty_store_snapshot(),
            Default::default(),
            consensus,
        ))
    }))
}

pub(crate) fn build_tx(inputs: Vec<(&Byte32, u32)>, outputs_len: usize) -> TransactionView {
    build_tx_with_dep(inputs, Vec::new(), outputs_len)
}

pub(crate) fn build_tx_with_dep(
    inputs: Vec<(&Byte32, u32)>,
    deps: Vec<(&Byte32, u32)>,
    outputs_len: usize,
) -> TransactionView {
    TransactionBuilder::default()
        .inputs(
            inputs
                .into_iter()
                .map(|(txid, index)| CellInput::new(OutPoint::new(txid.to_owned(), index), 0)),
        )
        .cell_deps(deps.into_iter().map(|(txid, index)| {
            CellDep::new_builder()
                .out_point(OutPoint::new(txid.to_owned(), index))
                .build()
        }))
        .outputs((0..outputs_len).map(|i| {
            CellOutput::new_builder()
                .capacity(Capacity::bytes(i + 1).unwrap())
                .build()
        }))
        .outputs_data((0..outputs_len).map(|_| packed::Bytes::default()))
        .build()
}
