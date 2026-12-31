use crate::{Relayer, SyncShared};
use ckb_app_config::NetworkConfig;
use ckb_chain::ChainServiceScope;
use ckb_chain_spec::consensus::{ConsensusBuilder, build_genesis_epoch_ext};
use ckb_dao::DaoCalculator;
use ckb_dao_utils::genesis_dao_data;
use ckb_network::{
    Behaviour, CKBProtocolContext, Error, Flags, NetworkController, NetworkService, NetworkState,
    Peer, PeerIndex, ProtocolId, SupportProtocols, TargetSession, async_trait,
    bytes::Bytes as P2pBytes, network::TransportType,
};
use ckb_reward_calculator::RewardCalculator;
use ckb_shared::{Shared, SharedBuilder, Snapshot};
use ckb_store::ChainStore;
use ckb_systemtime::{self, unix_time_as_millis};
use ckb_test_chain_utils::{always_success_cell, always_success_cellbase};
use ckb_types::core::cell::resolve_transaction;
use ckb_types::core::{BlockView, UncleBlockView, capacity_bytes};
use ckb_types::packed::Script;
use ckb_types::prelude::*;
use ckb_types::{
    U256,
    bytes::Bytes,
    core::{
        BlockBuilder, BlockNumber, Capacity, EpochNumberWithFraction, HeaderBuilder, HeaderView,
        TransactionBuilder, TransactionView,
    },
    packed::{
        CellDep, CellInput, CellOutputBuilder, IndexTransaction, IndexTransactionBuilder, OutPoint,
    },
    utilities::difficulty_to_compact,
};
use ckb_verification_traits::Switch;
use std::collections::HashSet;
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

pub(crate) fn new_index_transaction(index: usize) -> IndexTransaction {
    let transaction = TransactionBuilder::default()
        .output(
            CellOutputBuilder::default()
                .capacity(Capacity::bytes(index).unwrap())
                .build(),
        )
        .output_data(Bytes::new())
        .build();

    IndexTransactionBuilder::default()
        .index(index)
        .transaction(transaction.data())
        .build()
}

pub(crate) fn new_header_builder(shared: &Shared, parent: &HeaderView) -> HeaderBuilder {
    let parent_hash = parent.hash();
    let snapshot = shared.snapshot();
    let epoch = snapshot
        .consensus()
        .next_epoch_ext(parent, &snapshot.borrow_as_data_loader())
        .unwrap()
        .epoch();
    HeaderBuilder::default()
        .parent_hash(parent_hash)
        .number(parent.number() + 1)
        .timestamp(parent.timestamp() + 1)
        .epoch(epoch.number_with_fraction(parent.number() + 1))
        .compact_target(epoch.compact_target())
}

pub(crate) fn new_transaction(
    relayer: &Relayer,
    index: usize,
    always_success_out_point: &OutPoint,
) -> TransactionView {
    let previous_output = {
        let snapshot = relayer.shared.shared().snapshot();
        let tip_hash = snapshot.tip_header().hash();
        let block = relayer
            .shared
            .shared()
            .store()
            .get_block(&tip_hash)
            .expect("getting tip block");
        let txs = block.transactions();
        let cellbase = txs.first().expect("getting cellbase from tip block");
        cellbase.output_pts()[0].clone()
    };

    TransactionBuilder::default()
        .input(CellInput::new(previous_output, 0))
        .output(
            CellOutputBuilder::default()
                .capacity(Capacity::bytes(500 + index).unwrap()) // use capacity to identify transactions
                .build(),
        )
        .output_data(Bytes::new())
        .cell_dep(
            CellDep::new_builder()
                .out_point(always_success_out_point.to_owned())
                .build(),
        )
        .build()
}

pub(crate) fn dummy_network(shared: &Shared) -> NetworkController {
    let tmp_dir = tempfile::Builder::new().tempdir().unwrap();
    let config = NetworkConfig {
        max_peers: 19,
        max_outbound_peers: 5,
        path: tmp_dir.path().to_path_buf(),
        ping_interval_secs: 15,
        ping_timeout_secs: 20,
        connect_outbound_interval_secs: 1,
        discovery_local_address: true,
        bootnode_mode: true,
        reuse_port_on_linux: true,
        ..Default::default()
    };

    let network_state =
        Arc::new(NetworkState::from_config(config).expect("Init network state failed"));
    NetworkService::new(
        network_state,
        vec![],
        vec![],
        (
            shared.consensus().identify_name(),
            "test".to_string(),
            Flags::COMPATIBILITY,
        ),
        TransportType::Tcp,
    )
    .start(shared.async_handle())
    .expect("Start network service failed")
}

pub(crate) fn build_chain(tip: BlockNumber) -> (ChainServiceScope, Relayer, OutPoint) {
    build_chain_at(tip, unix_time_as_millis())
}

pub(crate) fn build_chain_at(
    tip: BlockNumber,
    genesis_time: u64,
) -> (ChainServiceScope, Relayer, OutPoint) {
    build_chain_with_pool(tip, genesis_time, true)
}

pub(crate) fn build_chain_with_pool(
    tip: BlockNumber,
    genesis_time: u64,
    start_pool: bool,
) -> (ChainServiceScope, Relayer, OutPoint) {
    let mode = if start_pool {
        PoolMode::Start
    } else {
        PoolMode::Closed
    };
    let (chain, relayer, outpoint, _) =
        build_chain_pool_mode(tip, genesis_time, mode, SharedBuilder::with_temp_db());
    (chain, relayer, outpoint)
}

pub(crate) fn build_chain_with_held_pool() -> (
    ChainServiceScope,
    Relayer,
    ckb_tx_pool::TxPoolServiceBuilder,
) {
    let (chain, relayer, _, pool) = build_chain_pool_mode(
        0,
        unix_time_as_millis(),
        PoolMode::Held,
        SharedBuilder::with_temp_db(),
    );
    (chain, relayer, pool.expect("pool receiver retained"))
}

#[cfg(not(target_family = "wasm"))]
pub(super) fn fixture_builder() -> (ckb_async_runtime::Runtime, SharedBuilder) {
    let (handle, _, runtime) = ckb_async_runtime::new_global_runtime(Some(2));
    (runtime, SharedBuilder::with_temp_db_and_handle(handle))
}

// Fixture services can wait for process-wide shutdown. Own their runtime
// outside Turmoil so dropping the fixture cancels them between scenarios.
// Bind the runtime first so it drops after the chain and relayer.
#[cfg(not(target_family = "wasm"))]
pub(super) fn build_fixture_chain(
    genesis_time: u64,
) -> (
    ckb_async_runtime::Runtime,
    ChainServiceScope,
    Relayer,
    OutPoint,
) {
    let (runtime, builder) = fixture_builder();
    let (chain, relay, outpoint, _) =
        build_chain_pool_mode(0, genesis_time, PoolMode::Start, builder);
    (runtime, chain, relay, outpoint)
}

pub(super) enum PoolMode {
    Start,
    Closed,
    Held,
}

pub(super) fn build_chain_pool_mode(
    tip: BlockNumber,
    genesis_time: u64,
    pool_mode: PoolMode,
    builder: SharedBuilder,
) -> (
    ChainServiceScope,
    Relayer,
    OutPoint,
    Option<ckb_tx_pool::TxPoolServiceBuilder>,
) {
    let (always_success_cell, always_success_cell_data, always_success_script) =
        always_success_cell();
    let always_success_tx = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::null(), 0))
        .output(always_success_cell.clone())
        .output_data(always_success_cell_data)
        .witness(always_success_script.clone().into_witness())
        .build();
    let always_success_out_point = OutPoint::new(always_success_tx.hash(), 0);

    let (shared, mut pack) = {
        let dao = genesis_dao_data(vec![&always_success_tx]).unwrap();
        let genesis = BlockBuilder::default()
            .timestamp(genesis_time)
            .dao(dao)
            .compact_target(difficulty_to_compact(U256::from(1000u64)))
            .transaction(always_success_tx)
            .build();
        let epoch_ext = build_genesis_epoch_ext(
            Capacity::shannons(191_780_821_917_808),
            0x20800000,
            // genesis epoch length change to 1
            1,
            4 * 60 * 60,
            (1, 40),
        );
        let consensus = ConsensusBuilder::new(genesis, epoch_ext)
            .cellbase_maturity(EpochNumberWithFraction::new(0, 0, 1))
            .build();
        builder.consensus(consensus).build().unwrap()
    };

    let pool = match pool_mode {
        PoolMode::Start => {
            pack.take_tx_pool_builder().start(dummy_network(&shared));
            None
        }
        PoolMode::Closed => {
            drop(pack.take_tx_pool_builder());
            None
        }
        PoolMode::Held => Some(pack.take_tx_pool_builder()),
    };

    let chain = ChainServiceScope::new(pack.take_chain_services_builder());

    while chain
        .chain_controller()
        .is_verifying_unverified_blocks_on_startup()
    {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    // Build 1 ~ (tip-1) heights
    for i in 0..tip {
        let parent = shared
            .store()
            .get_block_hash(i)
            .and_then(|block_hash| shared.store().get_block(&block_hash))
            .unwrap();
        let cellbase = TransactionBuilder::default()
            .input(CellInput::new_cellbase_input(parent.header().number() + 1))
            .output(
                CellOutputBuilder::default()
                    .capacity(capacity_bytes!(50000))
                    .lock(always_success_script.to_owned())
                    .build(),
            )
            .output_data(Bytes::new())
            .witness(Script::default().into_witness())
            .build();
        let header = new_header_builder(&shared, &parent.header()).build();

        let dao = {
            let snapshot: &Snapshot = &shared.snapshot();
            let resolved_cellbase =
                resolve_transaction(cellbase.clone(), &mut HashSet::new(), snapshot, snapshot)
                    .unwrap();
            let data_loader = snapshot.borrow_as_data_loader();
            DaoCalculator::new(shared.consensus(), &data_loader)
                .dao_field([resolved_cellbase].iter(), &parent.header())
                .unwrap()
        };
        let block = BlockBuilder::default()
            .header(header)
            .dao(dao)
            .transaction(cellbase)
            .build();
        chain
            .chain_controller()
            .blocking_process_block_with_switch(Arc::new(block), Switch::DISABLE_ALL)
            .expect("processing block should be ok");
    }

    let sync_shared = Arc::new(SyncShared::new(
        shared,
        Default::default(),
        pack.take_relay_tx_receiver(),
    ));
    let relayer = Relayer::new(chain.chain_controller().clone(), sync_shared);
    (chain, relayer, always_success_out_point, pool)
}

pub fn inherit_cellbase(snapshot: &Snapshot, parent_number: BlockNumber) -> TransactionView {
    let parent_header = {
        let parent_hash = snapshot
            .get_block_hash(parent_number)
            .expect("parent exist");
        snapshot
            .get_block_header(&parent_hash)
            .expect("parent exist")
    };
    let (_, reward) = RewardCalculator::new(snapshot.consensus(), snapshot)
        .block_reward_to_finalize(&parent_header)
        .unwrap();
    always_success_cellbase(parent_number + 1, reward.total, snapshot.consensus())
}

pub(crate) fn gen_block(
    parent_header: &HeaderView,
    shared: &Shared,
    target_delta: i32,
    timestamp_delta: i64,
    uncle_opt: Option<UncleBlockView>,
) -> BlockView {
    let snapshot: &Snapshot = &shared.snapshot();
    let number = parent_header.number() + 1;
    let cellbase = inherit_cellbase(snapshot, parent_header.number());
    let txs = vec![cellbase.clone()];

    let dao = {
        let resolved_cellbase =
            resolve_transaction(cellbase, &mut HashSet::new(), snapshot, snapshot).unwrap();
        let data_loader = snapshot.borrow_as_data_loader();
        DaoCalculator::new(shared.consensus(), &data_loader)
            .dao_field([resolved_cellbase].iter(), parent_header)
            .unwrap()
    };

    let epoch = shared
        .consensus()
        .next_epoch_ext(parent_header, &shared.store().borrow_as_data_loader())
        .unwrap()
        .epoch();

    let mut block_builder = BlockBuilder::default()
        .parent_hash(parent_header.hash())
        .timestamp(
            parent_header
                .timestamp()
                .checked_add_signed(timestamp_delta)
                .unwrap(),
        )
        .number(number)
        .compact_target(
            epoch
                .compact_target()
                .checked_add_signed(target_delta)
                .unwrap(),
        )
        .dao(dao)
        .epoch(epoch.number_with_fraction(number))
        .transactions(txs);
    if let Some(uncle) = uncle_opt {
        block_builder = block_builder.uncle(uncle)
    }
    block_builder.build()
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BanRecord {
    pub(crate) peer: PeerIndex,
    pub(crate) duration: Duration,
    pub(crate) reason: String,
}

pub(crate) struct MockProtocolContext {
    bans: Option<Mutex<Vec<BanRecord>>>,
    protocol: SupportProtocols,
    sent_messages: Mutex<Vec<(ProtocolId, PeerIndex, P2pBytes)>>,
    connected_peers: Mutex<Option<Vec<PeerIndex>>>,
    #[cfg(not(target_family = "wasm"))]
    message_sent: tokio::sync::Notify,
    notifications: Mutex<Vec<(Duration, u64)>>,
    #[cfg(not(target_family = "wasm"))]
    timer_updates: Mutex<Vec<TimerUpdate>>,
    #[cfg(not(target_family = "wasm"))]
    banned: tokio::sync::Notify,
    peers: Mutex<std::collections::HashMap<PeerIndex, Peer>>,
    #[cfg(not(target_family = "wasm"))]
    outbound: Option<tokio::sync::mpsc::Sender<(ProtocolId, PeerIndex, P2pBytes)>>,
    #[cfg(not(target_family = "wasm"))]
    fail_next_send: Mutex<bool>,
    #[cfg(not(target_family = "wasm"))]
    failed_sends: Mutex<Vec<(ProtocolId, PeerIndex, P2pBytes)>>,
}

#[cfg(not(target_family = "wasm"))]
pub(crate) enum TimerUpdate {
    Set(Duration, u64),
    Remove(u64),
}

impl MockProtocolContext {
    pub(crate) fn new(protocol: SupportProtocols) -> Self {
        Self {
            protocol,
            bans: None,
            sent_messages: Default::default(),
            connected_peers: Default::default(),
            #[cfg(not(target_family = "wasm"))]
            message_sent: Default::default(),
            notifications: Default::default(),
            #[cfg(not(target_family = "wasm"))]
            timer_updates: Default::default(),
            #[cfg(not(target_family = "wasm"))]
            banned: Default::default(),
            peers: Default::default(),
            #[cfg(not(target_family = "wasm"))]
            outbound: None,
            #[cfg(not(target_family = "wasm"))]
            fail_next_send: Default::default(),
            #[cfg(not(target_family = "wasm"))]
            failed_sends: Default::default(),
        }
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn with_outbound(
        protocol: SupportProtocols,
        outbound: tokio::sync::mpsc::Sender<(ProtocolId, PeerIndex, P2pBytes)>,
    ) -> Self {
        Self {
            outbound: Some(outbound),
            ..Self::new(protocol).with_ban_recording()
        }
    }

    fn record_sent(
        &self,
        proto_id: ProtocolId,
        peer: PeerIndex,
        data: P2pBytes,
    ) -> Result<(), Error> {
        #[cfg(not(target_family = "wasm"))]
        if std::mem::take(&mut *self.fail_next_send.lock().unwrap()) {
            self.failed_sends
                .lock()
                .unwrap()
                .push((proto_id, peer, data));
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "injected simulation send failure",
            )));
        }
        #[cfg(not(target_family = "wasm"))]
        if let Some(outbound) = &self.outbound {
            outbound
                .try_send((proto_id, peer, data.clone()))
                .map_err(|error| {
                    let kind = match error {
                        tokio::sync::mpsc::error::TrySendError::Full(_) => {
                            std::io::ErrorKind::WouldBlock
                        }
                        tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                            std::io::ErrorKind::BrokenPipe
                        }
                    };
                    Error::Io(std::io::Error::new(
                        kind,
                        "simulation transport unavailable",
                    ))
                })?;
        }
        self.sent_messages
            .lock()
            .unwrap()
            .push((proto_id, peer, data));
        #[cfg(not(target_family = "wasm"))]
        self.message_sent.notify_one();
        Ok(())
    }

    fn record_broadcast(
        &self,
        proto_id: ProtocolId,
        target: TargetSession,
        data: P2pBytes,
    ) -> Result<(), Error> {
        let registered = || {
            let mut peers: Vec<_> = self
                .peers
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, peer)| peer.protocols.contains_key(&proto_id))
                .map(|(index, _)| *index)
                .collect();
            peers.sort();
            peers
        };
        let peers: Vec<_> = match target {
            TargetSession::All => registered(),
            TargetSession::Single(peer) => vec![peer],
            TargetSession::Multi(peers) => peers.collect(),
            TargetSession::Filter(mut filter) => registered()
                .into_iter()
                .filter(|peer| filter(peer))
                .collect(),
        };
        for peer in peers {
            self.record_sent(proto_id, peer, data.clone())?;
        }
        Ok(())
    }

    pub(crate) fn with_ban_recording(mut self) -> Self {
        self.bans = Some(Mutex::new(Vec::new()));
        self
    }

    pub(crate) fn take_bans(&self) -> Vec<BanRecord> {
        std::mem::take(
            &mut *self
                .bans
                .as_ref()
                .expect("ban recording disabled")
                .lock()
                .unwrap(),
        )
    }

    pub(crate) fn has_sent(
        &self,
        protocol_id: ProtocolId,
        peer_index: PeerIndex,
        data: P2pBytes,
    ) -> bool {
        self.sent_messages
            .lock()
            .unwrap()
            .contains(&(protocol_id, peer_index, data))
    }

    pub(crate) fn sent_messages_len(&self) -> usize {
        self.sent_messages.lock().unwrap().len()
    }

    // The transport writer owns the outbound receiver. The single test observer
    // waits on the recorded count because notifications may coalesce.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) async fn wait_for_sent_messages(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(1), async {
            while self.sent_messages_len() < count {
                self.message_sent.notified().await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "expected {count} messages, recorded {}",
                self.sent_messages_len()
            )
        });
    }

    pub(crate) fn take_sent_messages(&self) -> Vec<(ProtocolId, PeerIndex, P2pBytes)> {
        std::mem::take(&mut self.sent_messages.lock().unwrap())
    }

    pub(crate) fn take_notifications(&self) -> Vec<(Duration, u64)> {
        std::mem::take(&mut self.notifications.lock().unwrap())
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn take_timer_updates(&self) -> Vec<TimerUpdate> {
        std::mem::take(&mut self.timer_updates.lock().unwrap())
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) async fn wait_for_ban(&self) -> Vec<BanRecord> {
        loop {
            let bans = self.take_bans();
            if !bans.is_empty() {
                return bans;
            }
            self.banned.notified().await;
        }
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn fail_next_send(&self) {
        *self.fail_next_send.lock().unwrap() = true;
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn send_failure_pending(&self) -> bool {
        *self.fail_next_send.lock().unwrap()
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn take_failed_sends(&self) -> Vec<(ProtocolId, PeerIndex, P2pBytes)> {
        std::mem::take(&mut self.failed_sends.lock().unwrap())
    }

    pub(crate) fn add_peer(&self, peer: Peer) {
        self.peers.lock().unwrap().insert(peer.session_id, peer);
    }

    pub(crate) fn remove_peer(&self, peer: PeerIndex) {
        self.peers.lock().unwrap().remove(&peer);
    }
    pub(crate) fn banned_peers_len(&self) -> usize {
        self.bans
            .as_ref()
            .map_or(0, |bans| bans.lock().unwrap().len())
    }

    pub(crate) fn set_connected_peers(&self, peers: Vec<PeerIndex>) {
        *self.connected_peers.lock().unwrap() = Some(peers);
    }
}

#[async_trait]
impl CKBProtocolContext for MockProtocolContext {
    async fn set_notify(&self, interval: Duration, token: u64) -> Result<(), Error> {
        self.notifications.lock().unwrap().push((interval, token));
        #[cfg(not(target_family = "wasm"))]
        self.timer_updates
            .lock()
            .unwrap()
            .push(TimerUpdate::Set(interval, token));
        Ok(())
    }
    async fn remove_notify(&self, token: u64) -> Result<(), Error> {
        self.notifications
            .lock()
            .unwrap()
            .retain(|(_, registered)| *registered != token);
        #[cfg(not(target_family = "wasm"))]
        self.timer_updates
            .lock()
            .unwrap()
            .push(TimerUpdate::Remove(token));
        Ok(())
    }
    async fn async_quick_send_message(
        &self,
        proto_id: ProtocolId,
        peer_index: PeerIndex,
        data: P2pBytes,
    ) -> Result<(), Error> {
        self.quick_send_message(proto_id, peer_index, data)
    }
    async fn async_quick_send_message_to(
        &self,
        peer_index: PeerIndex,
        data: P2pBytes,
    ) -> Result<(), Error> {
        self.quick_send_message_to(peer_index, data)
    }
    async fn async_quick_filter_broadcast(
        &self,
        target: TargetSession,
        data: P2pBytes,
    ) -> Result<(), Error> {
        self.quick_filter_broadcast(target, data)
    }
    async fn async_future_task(
        &self,
        _task: Pin<Box<dyn Future<Output = ()> + 'static + Send>>,
        _blocking: bool,
    ) -> Result<(), Error> {
        Ok(())
    }
    async fn async_send_message(
        &self,
        proto_id: ProtocolId,
        peer_index: PeerIndex,
        data: P2pBytes,
    ) -> Result<(), Error> {
        self.record_sent(proto_id, peer_index, data)
    }
    async fn async_send_message_to(
        &self,
        peer_index: PeerIndex,
        data: P2pBytes,
    ) -> Result<(), Error> {
        let protocol_id = self.protocol_id();
        self.send_message(protocol_id, peer_index, data)
    }

    async fn async_filter_broadcast(
        &self,
        target: TargetSession,
        data: P2pBytes,
    ) -> Result<(), Error> {
        self.quick_filter_broadcast(target, data)
    }
    async fn async_filter_broadcast_with_proto(
        &self,
        proto_id: ProtocolId,
        target: TargetSession,
        data: Bytes,
    ) -> Result<(), Error> {
        self.async_quick_filter_broadcast_with_proto(proto_id, target, data)
            .await
    }
    async fn async_quick_filter_broadcast_with_proto(
        &self,
        proto_id: ProtocolId,
        target: TargetSession,
        data: Bytes,
    ) -> Result<(), Error> {
        self.record_broadcast(proto_id, target, data)
    }
    async fn async_disconnect(&self, _peer_index: PeerIndex, _message: &str) -> Result<(), Error> {
        unimplemented!();
    }
    fn quick_send_message(
        &self,
        proto_id: ProtocolId,
        peer_index: PeerIndex,
        data: P2pBytes,
    ) -> Result<(), Error> {
        self.send_message(proto_id, peer_index, data)
    }
    fn quick_send_message_to(&self, peer_index: PeerIndex, data: P2pBytes) -> Result<(), Error> {
        self.send_message_to(peer_index, data)
    }
    fn quick_filter_broadcast(&self, target: TargetSession, data: P2pBytes) -> Result<(), Error> {
        self.record_broadcast(self.protocol_id(), target, data)
    }
    fn quick_filter_broadcast_with_proto(
        &self,
        proto_id: ProtocolId,
        target: TargetSession,
        data: Bytes,
    ) -> Result<(), Error> {
        self.record_broadcast(proto_id, target, data)
    }
    fn future_task(
        &self,
        _task: Pin<Box<dyn Future<Output = ()> + 'static + Send>>,
        _blocking: bool,
    ) -> Result<(), Error> {
        Ok(())
    }
    fn send_message(
        &self,
        proto_id: ProtocolId,
        peer_index: PeerIndex,
        data: P2pBytes,
    ) -> Result<(), Error> {
        self.record_sent(proto_id, peer_index, data)
    }
    fn send_message_to(&self, peer_index: PeerIndex, data: P2pBytes) -> Result<(), Error> {
        let protocol_id = self.protocol_id();
        self.send_message(protocol_id, peer_index, data)
    }

    fn filter_broadcast(&self, target: TargetSession, data: P2pBytes) -> Result<(), Error> {
        self.quick_filter_broadcast(target, data)
    }
    fn disconnect(&self, _peer_index: PeerIndex, _message: &str) -> Result<(), Error> {
        unimplemented!();
    }
    fn get_peer(&self, peer_index: PeerIndex) -> Option<Peer> {
        self.peers.lock().unwrap().get(&peer_index).cloned()
    }
    fn with_peer_mut(&self, _peer_index: PeerIndex, _f: Box<dyn FnOnce(&mut Peer)>) {
        unimplemented!();
    }
    fn connected_peers(&self) -> Vec<PeerIndex> {
        if let Some(peers) = self.connected_peers.lock().unwrap().as_ref() {
            return peers.clone();
        }
        let mut peers: Vec<_> = self
            .peers
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, peer)| peer.protocols.contains_key(&self.protocol_id()))
            .map(|(index, _)| *index)
            .collect();
        peers.sort();
        peers
    }
    fn full_relay_connected_peers(&self) -> Vec<PeerIndex> {
        let mut peers: Vec<_> = self
            .peers
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, peer)| {
                peer.protocols.contains_key(&self.protocol_id()) && !peer.is_block_relay_only()
            })
            .map(|(index, _)| *index)
            .collect();
        peers.sort();
        peers
    }
    fn report_peer(&self, _peer_index: PeerIndex, _behaviour: Behaviour) {
        unimplemented!();
    }
    fn ban_peer(&self, peer: PeerIndex, duration: Duration, reason: String) {
        let record = BanRecord {
            peer,
            duration,
            reason,
        };
        let Some(bans) = &self.bans else {
            panic!("unexpected ban: {record:?}");
        };
        bans.lock().unwrap().push(record);
        #[cfg(not(target_family = "wasm"))]
        self.banned.notify_one();
    }
    fn protocol_id(&self) -> ProtocolId {
        self.protocol.protocol_id()
    }
}
