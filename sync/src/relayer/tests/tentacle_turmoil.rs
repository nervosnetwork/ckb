use super::helper::{build_chain_at, new_transaction};
use crate::{Relayer, SyncShared, synchronizer::Synchronizer};
use ckb_app_config::{NetworkConfig, SupportProtocol};
use ckb_chain::ChainServiceScope;
use ckb_network::{
    CKBProtocol, Flags, NetworkService, NetworkState, RawSessionInfo, SupportProtocols,
    TargetProtocol, network::TransportType, socketaddr_to_multiaddr,
};
use ckb_shared::SharedBuilder;
use ckb_store::ChainStore;
use ckb_types::{
    core::{BlockView, TransactionView},
    packed,
    prelude::*,
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use turmoil::net::{TcpListener, TcpStream};

const GENESIS_TIME_MS: u64 = 1_700_000_000_000;
const SIMULATION_EPOCH_MS: u64 = GENESIS_TIME_MS + 60_000;

struct ObservedTimeProtocol {
    inner: crate::net_time_checker::NetTimeProtocol,
    received: Arc<AtomicUsize>,
}

struct LightClientProbe {
    tip: packed::Byte32,
    replies: Arc<AtomicUsize>,
}

struct FilterProbe {
    genesis: packed::Byte32,
    replies: Arc<AtomicUsize>,
    expected: Arc<Mutex<Option<packed::Bytes>>>,
}

#[ckb_network::async_trait]
impl ckb_network::CKBProtocolHandler for FilterProbe {
    async fn init(&mut self, _context: Arc<dyn ckb_network::CKBProtocolContext + Sync>) {}

    async fn connected(
        &mut self,
        context: Arc<dyn ckb_network::CKBProtocolContext + Sync>,
        peer: ckb_network::PeerIndex,
        _version: &str,
    ) {
        let request = packed::BlockFilterMessage::new_builder()
            .set(
                packed::GetBlockFilters::new_builder()
                    .start_number(0u64)
                    .build(),
            )
            .build();
        context
            .async_send_message_to(peer, request.as_bytes())
            .await
            .unwrap();
    }

    async fn received(
        &mut self,
        _context: Arc<dyn ckb_network::CKBProtocolContext + Sync>,
        _peer: ckb_network::PeerIndex,
        data: ckb_network::bytes::Bytes,
    ) {
        let message =
            packed::BlockFilterMessageReader::from_slice(&data).expect("valid filter message");
        let packed::BlockFilterMessageUnionReader::BlockFilters(filters) = message.to_enum() else {
            panic!("expected block filters response");
        };
        assert_eq!(
            filters.block_hashes().get(0).unwrap().to_entity(),
            self.genesis
        );
        assert_eq!(
            filters.filters().get(0).unwrap().to_entity(),
            self.expected.lock().unwrap().clone().expect("built filter")
        );
        self.replies.fetch_add(1, Ordering::Relaxed);
    }
}

#[ckb_network::async_trait]
impl ckb_network::CKBProtocolHandler for LightClientProbe {
    async fn init(&mut self, _context: Arc<dyn ckb_network::CKBProtocolContext + Sync>) {}

    async fn connected(
        &mut self,
        context: Arc<dyn ckb_network::CKBProtocolContext + Sync>,
        peer: ckb_network::PeerIndex,
        _version: &str,
    ) {
        let request = packed::LightClientMessage::new_builder()
            .set(packed::GetLastState::new_builder().build())
            .build();
        context
            .async_send_message_to(peer, request.as_bytes())
            .await
            .unwrap();
    }

    async fn received(
        &mut self,
        _context: Arc<dyn ckb_network::CKBProtocolContext + Sync>,
        _peer: ckb_network::PeerIndex,
        data: ckb_network::bytes::Bytes,
    ) {
        let message = packed::LightClientMessageReader::from_slice(&data)
            .expect("valid light client message");
        let packed::LightClientMessageUnionReader::SendLastState(state) = message.to_enum() else {
            panic!("expected light client tip response");
        };
        assert_eq!(
            state.last_header().header().to_entity().into_view().hash(),
            self.tip
        );
        self.replies.fetch_add(1, Ordering::Relaxed);
    }
}

#[ckb_network::async_trait]
impl ckb_network::CKBProtocolHandler for ObservedTimeProtocol {
    async fn init(&mut self, context: Arc<dyn ckb_network::CKBProtocolContext + Sync>) {
        self.inner.init(context).await;
    }
    async fn connected(
        &mut self,
        context: Arc<dyn ckb_network::CKBProtocolContext + Sync>,
        peer: ckb_network::PeerIndex,
        version: &str,
    ) {
        self.inner.connected(context, peer, version).await;
    }

    async fn received(
        &mut self,
        context: Arc<dyn ckb_network::CKBProtocolContext + Sync>,
        peer: ckb_network::PeerIndex,
        data: ckb_network::bytes::Bytes,
    ) {
        assert!(
            packed::TimeReader::from_slice(&data).is_ok(),
            "invalid time message"
        );
        self.inner.received(context, peer, data).await;
        self.received.fetch_add(1, Ordering::Relaxed);
    }
}

pub(super) fn simulation_seeds() -> Vec<u64> {
    match std::env::var("CKB_DST_SEEDS") {
        Ok(seeds) => {
            let parsed: Vec<_> = seeds
                .split(',')
                .map(|seed| {
                    seed.trim()
                        .parse()
                        .expect("CKB_DST_SEEDS must contain comma-separated u64 values")
                })
                .collect();
            assert!(!parsed.is_empty(), "CKB_DST_SEEDS must not be empty");
            parsed
        }
        Err(std::env::VarError::NotPresent) => vec![7, 19],
        Err(err) => panic!("invalid CKB_DST_SEEDS: {err}"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ProtocolDelays {
    sync_ms: u64,
    relay_ms: u64,
}

struct NodeConfig {
    delays: Option<ProtocolDelays>,
    relay_released: Arc<AtomicBool>,
    consensus: ckb_chain_spec::consensus::Consensus,
    blocks: Vec<BlockView>,
    target_tip: packed::Byte32,
    transaction: Option<TransactionView>,
    leader: bool,
    chain_ready: tokio::sync::watch::Sender<bool>,
    ready: tokio::sync::watch::Receiver<bool>,
    finished: tokio::sync::watch::Sender<bool>,
    stopped: tokio::sync::watch::Receiver<bool>,
    scope: Arc<Mutex<Option<ChainServiceScope>>>,
    connected: Arc<AtomicUsize>,
    database_dir: Option<std::path::PathBuf>,
    initial_tip: Option<packed::Byte32>,
    weak: Arc<Mutex<Option<std::sync::Weak<SyncShared>>>>,
    use_worker: bool,
    expect_ping_timeout: bool,
    ping_timeout_reconnect: bool,
    registered: Arc<AtomicUsize>,
    disconnected: Arc<AtomicUsize>,
    reconnect: bool,
    incoming: Option<tokio::sync::mpsc::UnboundedReceiver<TcpStream>>,
    network_dir: Option<std::path::PathBuf>,
    auto_dial: Option<ckb_network::multiaddr::Multiaddr>,
    dial_attempts: Arc<AtomicUsize>,
    time_messages: Arc<AtomicUsize>,
    light_replies: Arc<AtomicUsize>,
    filter_replies: Arc<AtomicUsize>,
    genesis_filter: Arc<Mutex<Option<packed::Bytes>>>,
}

async fn run_node(socket: Option<TcpStream>, config: NodeConfig) -> std::io::Result<()> {
    let NodeConfig {
        delays,
        relay_released,
        consensus,
        blocks,
        target_tip,
        transaction,
        leader,
        chain_ready,
        mut ready,
        finished,
        mut stopped,
        scope,
        connected,
        database_dir,
        initial_tip,
        weak,
        use_worker,
        expect_ping_timeout,
        ping_timeout_reconnect,
        registered,
        disconnected,
        reconnect,
        mut incoming,
        network_dir,
        auto_dial,
        dial_attempts,
        time_messages,
        light_replies,
        filter_replies,
        genesis_filter,
    } = config;
    let handle = ckb_async_runtime::Handle::new(tokio::runtime::Handle::current(), None);
    let builder = if let Some(path) = database_dir {
        let db = ckb_app_config::DBConfig {
            path: path.clone(),
            ..Default::default()
        };
        SharedBuilder::new("ckb", &path, &db, None, handle, consensus).unwrap()
    } else {
        SharedBuilder::with_temp_db()
            .consensus(consensus)
            .async_handle(handle)
    };
    let assembler = ckb_app_config::BlockAssemblerConfig {
        code_hash: Default::default(),
        args: Default::default(),
        hash_type: ckb_jsonrpc_types::ScriptHashType::Data,
        message: Default::default(),
        use_binary_version_as_message_prefix: false,
        binary_version: "DST".into(),
        update_interval_millis: 100,
        notify: vec![],
        notify_scripts: vec![],
        notify_timeout_millis: 800,
        notify_auth_token: None,
    };
    let (shared, mut pack) = builder
        .block_assembler_config(Some(assembler))
        .build()
        .unwrap();
    if let Some(tip) = initial_tip {
        assert_eq!(shared.snapshot().tip_header().hash(), tip);
    }
    let chain = ChainServiceScope::new(pack.take_chain_services_builder());
    let controller = chain.chain_controller().clone();
    *scope.lock().unwrap() = Some(chain);
    let shared = Arc::new(SyncShared::new(
        shared,
        Default::default(),
        pack.take_relay_tx_receiver(),
    ));
    *weak.lock().unwrap() = Some(Arc::downgrade(&shared));
    shared.use_simulation_clock(1_000);
    let mut sync = Synchronizer::new(controller.clone(), Arc::clone(&shared));
    sync.inline_blocking_for_simulation();
    if use_worker {
        sync.use_download_worker_for_simulation();
    }
    let relay = Relayer::new(controller.clone(), Arc::clone(&shared));
    let genesis = shared.consensus().genesis_hash();
    let dir = tempfile::tempdir()?;
    let network_path = network_dir.unwrap_or_else(|| dir.path().to_path_buf());
    let key_path = network_path.join("secret_key");
    if !key_path.exists() {
        ckb_app_config::write_secret_to_file(&[if leader { 1 } else { 2 }; 32], key_path)?;
    }
    let state = Arc::new(
        NetworkState::from_config(NetworkConfig {
            path: network_path,
            max_peers: 19,
            max_outbound_peers: 5,
            support_protocols: vec![SupportProtocol::Ping, SupportProtocol::Discovery],
            ping_interval_secs: 1,
            ping_timeout_secs: if expect_ping_timeout || ping_timeout_reconnect {
                3
            } else {
                60
            },
            connect_outbound_interval_secs: if auto_dial.is_some() { 1 } else { 0 },
            whitelist_peers: auto_dial.iter().cloned().collect(),
            ..Default::default()
        })
        .unwrap(),
    );
    let advertised = delays.map(|_| {
        let mut addr: ckb_network::multiaddr::Multiaddr = "/ip4/8.8.8.8/tcp/8114".parse().unwrap();
        let id = ckb_network::secio::SecioKeyPair::secp256k1_raw_key([5; 32])
            .unwrap()
            .peer_id();
        addr.push(ckb_network::multiaddr::Protocol::P2P(
            std::borrow::Cow::Owned(id.as_bytes().to_vec()),
        ));
        if leader {
            ckb_network::simulation::seed_discovery_address(
                &state,
                addr.clone(),
                Flags::SYNC | Flags::DISCOVERY | Flags::RELAY,
            );
        }
        addr
    });
    let mut dial_receiver = auto_dial
        .as_ref()
        .map(|_| ckb_network::simulation::dial_requests(&state));
    let light_handler: Box<dyn ckb_network::CKBProtocolHandler + Send> = if leader {
        Box::new(ckb_light_client_protocol_server::LightClientProtocol::new(
            shared.shared().clone(),
        ))
    } else {
        Box::new(LightClientProbe {
            tip: target_tip.clone(),
            replies: Arc::clone(&light_replies),
        })
    };
    let filter_handler: Box<dyn ckb_network::CKBProtocolHandler + Send> = if leader {
        Box::new(crate::filter::BlockFilter::new(Arc::clone(&shared)))
    } else {
        Box::new(FilterProbe {
            genesis,
            replies: Arc::clone(&filter_replies),
            expected: Arc::clone(&genesis_filter),
        })
    };
    let protocols = vec![
        CKBProtocol::new_with_support_protocol(
            SupportProtocols::Sync,
            Box::new(sync),
            Arc::clone(&state),
        ),
        CKBProtocol::new_with_support_protocol(
            SupportProtocols::RelayV3,
            Box::new(relay),
            Arc::clone(&state),
        ),
        CKBProtocol::new_with_support_protocol(
            SupportProtocols::Time,
            Box::new(ObservedTimeProtocol {
                inner: crate::net_time_checker::NetTimeProtocol::default(),
                received: Arc::clone(&time_messages),
            }),
            Arc::clone(&state),
        ),
        CKBProtocol::new_with_support_protocol(
            SupportProtocols::LightClient,
            light_handler,
            Arc::clone(&state),
        ),
        CKBProtocol::new_with_support_protocol(
            SupportProtocols::Filter,
            filter_handler,
            Arc::clone(&state),
        ),
    ];
    let network = NetworkService::new(
        Arc::clone(&state),
        protocols,
        vec![
            SupportProtocols::Identify.protocol_id(),
            SupportProtocols::Ping.protocol_id(),
            SupportProtocols::Discovery.protocol_id(),
            SupportProtocols::Sync.protocol_id(),
            SupportProtocols::RelayV3.protocol_id(),
            SupportProtocols::Time.protocol_id(),
            SupportProtocols::LightClient.protocol_id(),
            SupportProtocols::Filter.protocol_id(),
        ],
        (
            "dst".to_owned(),
            "dst-test".to_owned(),
            Flags::SYNC | Flags::DISCOVERY | Flags::RELAY,
        ),
        TransportType::Tcp,
    );
    let (network_controller, control, service_task) = network.start_simulation();
    if !leader && let Some(addr) = &advertised {
        assert!(network_controller.addr_info(addr).is_none());
    }
    pack.take_tx_pool_builder()
        .start(network_controller.clone());
    if leader {
        ckb_block_filter::filter::BlockFilter::new(shared.shared().clone())
            .start_simulation()
            .await
            .map_err(std::io::Error::other)?;
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(filter) = shared
                    .store()
                    .get_block_filter(&shared.consensus().genesis_hash())
                {
                    *genesis_filter.lock().unwrap() = Some(filter);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(std::io::Error::other)?;
    }
    let starting_fork_tip = if leader {
        None
    } else {
        blocks.last().map(BlockView::hash)
    };
    for block in blocks {
        let controller = controller.clone();
        tokio::task::spawn_blocking(move || {
            controller.blocking_process_block_with_switch(
                Arc::new(block),
                ckb_verification_traits::Switch::DISABLE_ALL,
            )
        })
        .await
        .unwrap()
        .unwrap();
    }
    if let Some(fork_tip) = starting_fork_tip {
        assert_ne!(fork_tip, target_tip);
        assert_eq!(shared.active_chain().tip_header().hash(), fork_tip);
    }
    if leader {
        tokio::time::timeout(Duration::from_secs(30), async {
            while shared.store().get_block_filter(&target_tip).is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(std::io::Error::other)?;
        let expected_parent: ckb_types::H256 = target_tip.unpack();
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let controller = shared.shared().tx_pool_controller().clone();
                let template = tokio::task::spawn_blocking(move || {
                    controller.get_block_template(None, None, None)
                })
                .await
                .unwrap();
                if template
                    .ok()
                    .and_then(Result::ok)
                    .is_some_and(|template| template.parent_hash == expected_parent)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(std::io::Error::other)?;
    }
    if let Some(socket) = socket {
        let remote = socketaddr_to_multiaddr(socket.peer_addr()?);
        let info = if leader {
            RawSessionInfo::inbound(socketaddr_to_multiaddr(socket.local_addr()?))
        } else {
            RawSessionInfo::outbound(TargetProtocol::Single(
                SupportProtocols::Identify.protocol_id(),
            ))
        };
        control
            .raw_session(socket, remote, info)
            .await
            .map_err(std::io::Error::other)?;
    }
    let mut poll = tokio::time::interval(Duration::from_millis(100));
    let mut synchronized = false;
    let mut submitted = false;
    let mut observed_connection = false;
    let mut previous_session = None;
    let mut disconnect_requested = false;
    let mut reconnect_started = false;
    loop {
        tokio::select! {
            biased;
            _ = stopped.changed() => break,
            Some((addr, target)) = async { dial_receiver.as_mut().unwrap().recv().await }, if dial_receiver.is_some() => {
                if dial_attempts.fetch_add(1, Ordering::Relaxed) == 0 {
                    // Model a failed connection before the outbound service retries.
                    state.simulation_dial_failed(&addr);
                    continue;
                }
                let _ = ckb_network::simulation::dial(&state, &control, addr, target).await;
            }
            Some(socket) = async { incoming.as_mut().unwrap().recv().await }, if incoming.is_some() => {
                let remote = socketaddr_to_multiaddr(socket.peer_addr()?);
                let local = socketaddr_to_multiaddr(socket.local_addr()?);
                control.raw_session(socket, remote, RawSessionInfo::inbound(local)).await.map_err(std::io::Error::other)?;
                incoming = None;
            }
            _ = ready.changed(), if leader && !submitted && transaction.is_some() && (!reconnect || connected.load(Ordering::Relaxed) >= 4) => {
                if delays.is_some() {
                    turmoil::hold("leader", "follower");
                    mixed_stage(format_args!("hold-relay"));
                }
                shared.shared().tx_pool_controller().notify_txs_async(vec![transaction.clone().unwrap()]).await.unwrap();
                if let Some(plan) = delays {
                    tokio::time::sleep(Duration::from_millis(plan.relay_ms)).await;
                    relay_released.store(true, Ordering::Release);
                    turmoil::release("leader", "follower");
                    mixed_stage(format_args!("release-relay"));
                }
                submitted = true;
            }
            _ = poll.tick() => {
                if reconnect && !ping_timeout_reconnect && leader && !disconnect_requested && connected.load(Ordering::Relaxed) >= 2 {
                    assert!(!*chain_ready.borrow(), "follower already synchronized before disconnect");
                    let peer = state.with_peer_registry(|registry| registry.peers().keys().next().copied());
                    if let Some(peer) = peer {
                        control.disconnect(peer).await.map_err(std::io::Error::other)?;
                        disconnect_requested = true;
                    }
                }
                if reconnect && observed_connection && state.with_peer_registry(|registry| registry.peers().is_empty()) {
                    observed_connection = false;
                    disconnected.fetch_or(if leader { 1 } else { 2 }, Ordering::Relaxed);
                    if !leader && !reconnect_started && auto_dial.is_none() {
                        let socket = TcpStream::connect(("leader", 7891)).await?;
                        let remote = socketaddr_to_multiaddr(socket.peer_addr()?);
                        control.raw_session(socket, remote, RawSessionInfo::outbound(TargetProtocol::Single(
                            SupportProtocols::Identify.protocol_id(),
                        ))).await.map_err(std::io::Error::other)?;
                        reconnect_started = true;
                    }
                }
                if observed_connection && expect_ping_timeout && state.with_peer_registry(|registry| registry.peers().is_empty()) {
                    finished.send(true).unwrap();
                    break;
                }
                if !observed_connection {
                    let session = state.with_peer_registry(|registry| registry.peers().values().find(|peer| {
                        peer.identify_info.is_some()
                            && peer.protocols.contains_key(&SupportProtocols::Ping.protocol_id())
                            && peer.protocols.contains_key(&SupportProtocols::Discovery.protocol_id())
                            && peer.protocols.contains_key(&SupportProtocols::Sync.protocol_id())
                            && peer.protocols.contains_key(&SupportProtocols::RelayV3.protocol_id())
                    }).map(|peer| peer.session_id));
                    if let Some(session) = session {
                        if ping_timeout_reconnect && let Some(previous) = previous_session {
                            assert_ne!(session, previous, "reconnect must use a new session");
                        }
                        previous_session = Some(session);
                        registered.fetch_or(if leader { 1 } else { 2 }, Ordering::Relaxed);
                        connected.fetch_add(1, Ordering::Relaxed);
                        observed_connection = true;
                    }
                }
                if !leader && shared.active_chain().tip_header().hash() == target_tip {
                    if !synchronized {
                        let connected = state.with_peer_registry(|registry| registry.peers().values().any(|peer| {
                            peer.identify_info.is_some()
                                && peer.protocols.contains_key(&SupportProtocols::Ping.protocol_id())
                                && peer.protocols.contains_key(&SupportProtocols::Discovery.protocol_id())
                                && peer.protocols.contains_key(&SupportProtocols::Sync.protocol_id())
                                && peer.protocols.contains_key(&SupportProtocols::RelayV3.protocol_id())
                        }));
                        assert!(connected, "real protocol sessions were not registered");
                        if delays.is_some() {
                            mixed_stage(format_args!("tip {:?}", shared.active_chain().tip_header().hash()));
                        }
                        chain_ready.send(true).unwrap();
                        synchronized = true;
                    }
                    let transaction_received = if let Some(tx) = &transaction {
                        !shared.shared().tx_pool_controller()
                            .fetch_txs_with_cycles(std::collections::HashSet::from([tx.hash()])).await.unwrap().is_empty()
                    } else { true };
                    if transaction_received {
                        assert!(relay_released.load(Ordering::Acquire), "transaction arrived before link release");
                    }
                    let ping_received = state.with_peer_registry(|registry| registry.peers().values().any(|peer| peer.ping_rtt.is_some()));
                    let discovered = advertised.as_ref().is_none_or(|addr| network_controller.addr_info(addr)
                        .is_some_and(|info| info.last_connected_at_ms == 0 && info.flags == (Flags::SYNC | Flags::DISCOVERY | Flags::RELAY).bits()));
                    if discovered && transaction_received && ping_received && time_messages.load(Ordering::Relaxed) > 0 && light_replies.load(Ordering::Relaxed) > 0 && filter_replies.load(Ordering::Relaxed) > 0 && (!reconnect || connected.load(Ordering::Relaxed) >= 4) {
                        if let Some(address) = &advertised {
                            let tx = transaction.as_ref().expect("mixed workload transaction");
                            mixed_stage(format_args!("received {:?} {address}", tx.hash()));
                        }
                        finished.send(true).unwrap();
                        break;
                    }
                }
            }
        }
    }
    control.shutdown().await.map_err(std::io::Error::other)?;
    service_task.await.map_err(std::io::Error::other)?;
    Ok(())
}

#[test]
fn real_tentacle_sync_and_relay_over_turmoil() {
    for seed in simulation_seeds() {
        run_scenario(seed, LinkFault::None, false);
    }
}

#[test]
fn real_tentacle_sync_and_relay_resume_after_hold() {
    for seed in simulation_seeds() {
        run_scenario(seed, LinkFault::HoldAfterConnect, false);
    }
}

#[test]
fn real_tentacle_node_restarts_and_continues_sync() {
    run_scenario(7, LinkFault::None, true);
}

#[test]
fn real_tentacle_retries_blocks_after_long_link_hold() {
    for seed in simulation_seeds() {
        run_scenario(seed, LinkFault::HoldBlocks, false);
    }
}

#[test]
fn real_tentacle_disconnects_after_ping_timeout() {
    run_scenario(7, LinkFault::PingTimeout, false);
}

#[test]
fn real_tentacle_recovers_after_link_hold_disconnect() {
    for seed in simulation_seeds() {
        run_scenario(seed, LinkFault::PingTimeoutReconnect, false);
    }
}

#[test]
fn real_tentacle_sync_and_relay_after_reconnect() {
    for seed in simulation_seeds() {
        run_scenario(seed, LinkFault::Reconnect, false);
    }
}

#[test]
fn real_outbound_service_reconnects_and_resumes_sync() {
    for seed in simulation_seeds() {
        run_scenario(seed, LinkFault::AutoReconnect, false);
    }
}

#[test]
fn real_tentacle_sync_reorganizes_a_shorter_fork() {
    for seed in simulation_seeds() {
        run_scenario(seed, LinkFault::Fork, false);
    }
}

// Keep the milestone in the parent-owned journal even if the worker
// times out. Only compare causal stages, never scheduler timestamps.
fn mixed_stage(stage: std::fmt::Arguments<'_>) {
    super::turmoil::progress(|| format!("{:?} {stage}", turmoil::elapsed()));
    eprintln!("MIXED {stage}");
}

const MIXED_INPUT: &str = "CKB_DST_MIXED_WORKER_CASE";

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MixedCase {
    version: u8,
    seed: u64,
    delays: ProtocolDelays,
}

impl MixedCase {
    fn execute(&self) {
        assert_eq!(self.version, 1);
        assert!((1100..=2800).contains(&self.delays.sync_ms));
        assert!((1200..=3200).contains(&self.delays.relay_ms));
        run_scenario(self.seed, LinkFault::Mixed(self.delays), false);
    }

    pub(super) fn replay(&self) {
        let json = serde_json::to_string(self).unwrap();
        let run = || {
            let output = super::turmoil::run_trace_child(
                "relayer::tests::tentacle_turmoil::seeded_protocol_delays_preserve_discovery_and_relay",
                MIXED_INPUT, &json, Duration::from_secs(90),
            ).unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{json}: {stderr}");
            let trace: Vec<_> = stderr
                .lines()
                .filter_map(|line| line.strip_prefix("MIXED ").map(str::to_owned))
                .collect();
            let stages: Vec<_> = trace
                .iter()
                .map(|line| line.split_whitespace().next().unwrap())
                .collect();
            assert_eq!(
                stages,
                [
                    "hold-sync",
                    "release-sync",
                    "tip",
                    "hold-relay",
                    "release-relay",
                    "received"
                ],
                "{json}: {trace:?}"
            );
            trace
        };
        assert_eq!(run(), run(), "mixed protocol outcomes differed for {json}");
    }
}

#[test]
fn seeded_protocol_delays_preserve_discovery_and_relay() {
    use rand::{Rng, SeedableRng, rngs::StdRng};
    if let Some(json) = std::env::var_os(MIXED_INPUT) {
        serde_json::from_str::<MixedCase>(json.to_str().unwrap())
            .unwrap()
            .execute();
        return;
    }
    let root = std::env::var_os("CKB_DST_FAILURE_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    std::fs::create_dir_all(&root).unwrap();
    for seed in simulation_seeds() {
        let mut rng = StdRng::seed_from_u64(seed ^ 0x5032_5000);
        let case = MixedCase {
            version: 1,
            seed,
            delays: ProtocolDelays {
                sync_ms: rng.gen_range(1100..=2800),
                relay_ms: rng.gen_range(1200..=3200),
            },
        };
        let dir = tempfile::Builder::new()
            .prefix("mixed-")
            .tempdir_in(&root)
            .unwrap()
            .keep();
        let input = dir.join("original.json");
        super::turmoil::explore::ReplayInput::Mixed(case.clone()).write(&input);
        eprintln!("seed={seed} input={}", input.display());
        case.replay();
        std::fs::remove_file(input).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LinkFault {
    Mixed(ProtocolDelays),
    None,
    HoldAfterConnect,
    HoldBlocks,
    PingTimeout,
    PingTimeoutReconnect,
    Reconnect,
    AutoReconnect,
    Fork,
}

fn run_scenario(seed: u64, fault: LinkFault, persist: bool) {
    eprintln!("running real-network simulation with seed {seed}");
    let (fixture_chain, fixture_relayer, always_success) = build_chain_at(0, GENESIS_TIME_MS);
    let height = fixture_relayer
        .shared()
        .consensus()
        .finalization_delay_length()
        + 1;
    crate::tests::util::generate_blocks(
        fixture_relayer.shared().shared(),
        fixture_chain.chain_controller(),
        height,
    );
    let consensus = fixture_relayer.shared().consensus().clone();
    let blocks: Vec<_> = (1..=height)
        .map(|number| {
            let hash = fixture_relayer
                .shared()
                .store()
                .get_block_hash(number)
                .unwrap();
            fixture_relayer.shared().store().get_block(&hash).unwrap()
        })
        .collect();
    let transaction = new_transaction(&fixture_relayer, 0, &always_success);
    let mut follower_blocks = Vec::new();
    if fault == LinkFault::Fork {
        let mut parent = consensus.genesis_hash();
        for _ in 0..3 {
            let parent_header = fixture_relayer
                .shared()
                .store()
                .get_block_header(&parent)
                .unwrap();
            let block =
                crate::tests::util::inherit_block(fixture_relayer.shared().shared(), &parent)
                    .timestamp(parent_header.timestamp() + 3)
                    .build();
            parent = block.hash();
            fixture_chain
                .chain_controller()
                .blocking_process_block_with_switch(
                    Arc::new(block.clone()),
                    ckb_verification_traits::Switch::DISABLE_ALL,
                )
                .unwrap();
            follower_blocks.push(block);
        }
    }
    let database_dir = persist.then(|| tempfile::tempdir().unwrap());
    let db_path = database_dir.as_ref().map(|dir| dir.path().join("db"));
    let old_tip = blocks.last().unwrap().hash();
    run_pair(
        consensus.clone(),
        blocks,
        Some(transaction),
        seed,
        fault,
        db_path.clone(),
        (None, follower_blocks),
    );
    if let Some(path) = db_path {
        crate::tests::util::generate_blocks(
            fixture_relayer.shared().shared(),
            fixture_chain.chain_controller(),
            height + 1,
        );
        let blocks: Vec<_> = (1..=height + 1)
            .map(|number| {
                let hash = fixture_relayer
                    .shared()
                    .store()
                    .get_block_hash(number)
                    .unwrap();
                fixture_relayer.shared().store().get_block(&hash).unwrap()
            })
            .collect();
        run_pair(
            consensus,
            blocks,
            None,
            19,
            LinkFault::None,
            Some(path),
            (Some(old_tip), Vec::new()),
        );
    }
}

fn run_pair(
    consensus: ckb_chain_spec::consensus::Consensus,
    blocks: Vec<BlockView>,
    transaction: Option<TransactionView>,
    seed: u64,
    fault: LinkFault,
    database_dir: Option<std::path::PathBuf>,
    follower_initial: (Option<packed::Byte32>, Vec<BlockView>),
) {
    let (initial_tip, follower_blocks) = follower_initial;
    let target_tip = blocks.last().unwrap().hash();
    let use_worker = database_dir.is_some();
    let leader_scope = Arc::new(Mutex::new(None));
    let follower_scope = Arc::new(Mutex::new(None));
    let (chain_ready, ready) = tokio::sync::watch::channel(false);
    let (finished, stopped) = tokio::sync::watch::channel(false);
    let observer = stopped.clone();
    let mut fault_observer = stopped.clone();
    let fault_chain_ready = ready.clone();
    let connected = Arc::new(AtomicUsize::new(0));
    // Bits 1 and 2 track the leader and follower independently.
    let disconnected = Arc::new(AtomicUsize::new(0));
    let registered = Arc::new(AtomicUsize::new(0));
    let weak_leader = Arc::new(Mutex::new(None));
    let weak_follower = Arc::new(Mutex::new(None));
    let dial_attempts = Arc::new(AtomicUsize::new(0));
    let time_messages = Arc::new(AtomicUsize::new(0));
    let light_replies = Arc::new(AtomicUsize::new(0));
    let filter_replies = Arc::new(AtomicUsize::new(0));
    let genesis_filter = Arc::new(Mutex::new(None));
    let mut sim = turmoil::Builder::new()
        .rng_seed(seed)
        .epoch(std::time::UNIX_EPOCH + Duration::from_millis(SIMULATION_EPOCH_MS))
        .simulation_duration(Duration::from_secs(80))
        .build();
    let leader_ip = sim.lookup("leader");
    let leader_network_dir = matches!(
        fault,
        LinkFault::AutoReconnect | LinkFault::PingTimeoutReconnect
    )
    .then(|| tempfile::tempdir().unwrap());
    let auto_dial = leader_network_dir.as_ref().map(|dir| {
        let config = NetworkConfig {
            path: dir.path().to_path_buf(),
            ..Default::default()
        };
        ckb_app_config::write_secret_to_file(&[1; 32], config.secret_key_path()).unwrap();
        let peer = config.fetch_private_key().unwrap().peer_id();
        let mut addr = socketaddr_to_multiaddr(std::net::SocketAddr::new(leader_ip, 7891));
        addr.push(ckb_network::multiaddr::Protocol::P2P(
            std::borrow::Cow::Owned(peer.as_bytes().to_vec()),
        ));
        addr
    });
    let delays = match fault {
        LinkFault::Mixed(plan) => Some(plan),
        _ => None,
    };
    let relay_released = Arc::new(AtomicBool::new(delays.is_none()));
    let leader = NodeConfig {
        delays,
        relay_released: Arc::clone(&relay_released),
        consensus: consensus.clone(),
        blocks,
        target_tip: target_tip.clone(),
        transaction: transaction.clone(),
        leader: true,
        chain_ready: chain_ready.clone(),
        ready: ready.clone(),
        finished: finished.clone(),
        stopped: stopped.clone(),
        scope: Arc::clone(&leader_scope),
        connected: Arc::clone(&connected),
        database_dir: None,
        initial_tip: None,
        weak: Arc::clone(&weak_leader),
        use_worker,
        expect_ping_timeout: fault == LinkFault::PingTimeout,
        ping_timeout_reconnect: fault == LinkFault::PingTimeoutReconnect,
        registered: Arc::clone(&registered),
        disconnected: Arc::clone(&disconnected),
        reconnect: matches!(
            fault,
            LinkFault::Reconnect | LinkFault::AutoReconnect | LinkFault::PingTimeoutReconnect
        ),
        incoming: None,
        network_dir: leader_network_dir
            .as_ref()
            .map(|dir| dir.path().to_path_buf()),
        auto_dial: None,
        dial_attempts: Arc::clone(&dial_attempts),
        time_messages: Arc::clone(&time_messages),
        light_replies: Arc::clone(&light_replies),
        filter_replies: Arc::clone(&filter_replies),
        genesis_filter: Arc::clone(&genesis_filter),
    };
    let fault_target_tip = target_tip.clone();
    let follower = NodeConfig {
        delays,
        relay_released,
        consensus,
        blocks: follower_blocks,
        target_tip,
        transaction,
        leader: false,
        chain_ready,
        ready,
        finished,
        stopped,
        scope: Arc::clone(&follower_scope),
        connected: Arc::clone(&connected),
        database_dir,
        initial_tip,
        weak: Arc::clone(&weak_follower),
        use_worker,
        expect_ping_timeout: fault == LinkFault::PingTimeout,
        ping_timeout_reconnect: fault == LinkFault::PingTimeoutReconnect,
        registered: Arc::clone(&registered),
        disconnected: Arc::clone(&disconnected),
        reconnect: matches!(
            fault,
            LinkFault::Reconnect | LinkFault::AutoReconnect | LinkFault::PingTimeoutReconnect
        ),
        incoming: None,
        network_dir: None,
        auto_dial,
        dial_attempts: Arc::clone(&dial_attempts),
        time_messages,
        light_replies,
        filter_replies,
        genesis_filter,
    };
    if !matches!(
        fault,
        LinkFault::None | LinkFault::Reconnect | LinkFault::AutoReconnect | LinkFault::Fork
    ) {
        let connected = Arc::clone(&connected);
        let follower_state = Arc::clone(&weak_follower);
        let disconnected = Arc::clone(&disconnected);
        let registered = Arc::clone(&registered);
        sim.client("fault", async move {
            while connected.load(Ordering::Relaxed) < 2
                || (fault == LinkFault::PingTimeoutReconnect
                    && registered.load(Ordering::Relaxed) != 3)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let inflight = if fault == LinkFault::HoldBlocks {
                loop {
                    let request = follower_state
                        .lock()
                        .unwrap()
                        .as_ref()
                        .and_then(|weak| weak.upgrade())
                        .and_then(|shared| {
                            let inflight = shared.state().read_inflight_blocks();
                            let block = inflight
                                .blocks_iter()
                                .flat_map(|(_, blocks)| blocks.iter())
                                .min_by_key(|block| block.number())
                                .cloned()?;
                            let timestamp = inflight.inflight_state_by_block(&block)?.timestamp;
                            Some((block, timestamp))
                        });
                    if let Some(request) = request {
                        break Some(request);
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            } else {
                None
            };
            if fault == LinkFault::PingTimeoutReconnect {
                assert!(
                    !*fault_chain_ready.borrow(),
                    "follower synchronized before the link was held"
                );
            }
            turmoil::hold("leader", "follower");
            let held_at = tokio::time::Instant::now();
            let delay = if let Some(plan) = delays {
                mixed_stage(format_args!("hold-sync"));
                assert!(
                    !*fault_chain_ready.borrow(),
                    "sync finished before the hold"
                );
                Duration::from_millis(plan.sync_ms)
            } else if inflight.is_some() {
                Duration::from_millis(ckb_constant::sync::BLOCK_DOWNLOAD_TIMEOUT + 2_000)
            } else {
                Duration::from_secs(2)
            };
            tokio::time::sleep(delay).await;
            assert!(
                !*fault_observer.borrow(),
                "scenario finished while the link was held"
            );
            if delays.is_some() {
                assert!(
                    !*fault_chain_ready.borrow(),
                    "sync finished during the hold"
                );
            }
            if fault == LinkFault::PingTimeout {
                tokio::time::timeout(Duration::from_secs(12), fault_observer.changed()).await??;
                assert!(
                    held_at.elapsed() >= Duration::from_secs(3),
                    "peer disconnected before the ping timeout"
                );
            }
            if fault == LinkFault::PingTimeoutReconnect {
                tokio::time::timeout(Duration::from_secs(12), async {
                    while disconnected.load(Ordering::Relaxed) != 3 {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await?;
                assert!(
                    held_at.elapsed() >= Duration::from_secs(3),
                    "peer disconnected before the ping timeout"
                );
                assert!(
                    !*fault_chain_ready.borrow(),
                    "follower synchronized before reconnection"
                );
                let shared = follower_state
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(|weak| weak.upgrade())
                    .expect("follower state");
                assert_ne!(
                    shared.active_chain().tip_header().hash(),
                    fault_target_tip,
                    "follower reached the source tip before reconnection"
                );
            }
            if let Some((block, original)) = inflight {
                let shared = follower_state
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .upgrade()
                    .unwrap();
                let inflight = shared.state().read_inflight_blocks();
                assert!(
                    inflight
                        .inflight_state_by_block(&block)
                        .is_some_and(|state| state.timestamp > original),
                    "held block was not retried"
                );
            }
            turmoil::release("leader", "follower");
            if delays.is_some() {
                mixed_stage(format_args!("release-sync"));
            }
            Ok(())
        });
    }
    sim.client("leader", async move {
        let listener = TcpListener::bind("0.0.0.0:7891").await?;
        let (socket, _) = listener.accept().await?;
        let mut leader = leader;
        if leader.reconnect {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            leader.incoming = Some(receiver);
            tokio::spawn(async move {
                if let Ok((socket, _)) = listener.accept().await {
                    let _ = sender.send(socket);
                }
            });
        }
        run_node(Some(socket), leader).await?;
        Ok(())
    });
    sim.client("follower", async move {
        let socket = if follower.auto_dial.is_some() {
            None
        } else {
            tokio::time::sleep(Duration::from_millis(10)).await;
            Some(TcpStream::connect(("leader", 7891)).await?)
        };
        run_node(socket, follower).await?;
        Ok(())
    });
    let result = ckb_network::with_simulation_seed(seed, || {
        ckb_systemtime::with_simulation_clock(
            || turmoil::since_epoch().map(|time| u64::try_from(time.as_millis()).unwrap()),
            || sim.run(),
        )
    });
    if result.is_err() {
        for (name, weak) in [("leader", &weak_leader), ("follower", &weak_follower)] {
            if let Some(shared) = weak
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|weak| weak.upgrade())
            {
                eprintln!(
                    "simulation {name}: tip={}, best={}, peers={}, inflight={}",
                    shared.active_chain().tip_number(),
                    shared.state().shared_best_header().number(),
                    shared.state().peers().state.len(),
                    shared.state().read_inflight_blocks().total_inflight_count()
                );
            }
        }
    }
    drop(sim);
    drop(leader_scope.lock().unwrap().take());
    drop(follower_scope.lock().unwrap().take());
    // The production block-download workers run on OS threads. Wait for their
    // channel-close shutdown before reopening a node's database.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    for weak in [&weak_leader, &weak_follower] {
        while weak
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|weak| weak.strong_count() != 0)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "sync state was retained after shutdown"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    result.unwrap();
    assert!(
        *observer.borrow(),
        "follower did not synchronize and accept the transaction"
    );
    assert_eq!(
        connected.load(Ordering::Relaxed),
        if matches!(
            fault,
            LinkFault::Reconnect | LinkFault::AutoReconnect | LinkFault::PingTimeoutReconnect
        ) {
            4
        } else {
            2
        }
    );
    if matches!(
        fault,
        LinkFault::AutoReconnect | LinkFault::PingTimeoutReconnect
    ) {
        assert!(
            dial_attempts.load(Ordering::Relaxed) >= 3,
            "expected a failed dial, successful dial and reconnect"
        );
    }
}
