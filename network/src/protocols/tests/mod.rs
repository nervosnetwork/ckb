use super::{
    disconnect_message::DisconnectMessageProtocol,
    discovery::{DiscoveryAddressManager, DiscoveryProtocol},
    feeler::Feeler,
    identify::{Flags, IdentifyCallback, IdentifyProtocol, is_remote_listen_addr_allowed},
    ping::PingHandler,
};

use crate::{
    NetworkState, PeerIdentifyInfo, SupportProtocols, network::EventHandler,
    services::protocol_type_checker::ProtocolTypeCheckerService,
};

use std::{
    borrow::Cow,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use ckb_app_config::NetworkConfig;
use p2p::{
    ProtocolId, SessionId,
    builder::ServiceBuilder,
    multiaddr::{Multiaddr, Protocol},
    service::{ProtocolHandle, ServiceControl, TargetProtocol},
    utils::multiaddr_to_socketaddr,
};
use tempfile::tempdir;

mod discovery;
#[cfg(not(target_family = "wasm"))]
mod hole_punching;

struct Node {
    listen_addr: Multiaddr,
    control: ServiceControl,
    network_state: Arc<NetworkState>,
    _tmp_dir: tempfile::TempDir,
}

impl Node {
    fn dial(&self, node: &Node, protocol: TargetProtocol) {
        self.control
            .dial(node.listen_addr.clone(), protocol)
            .unwrap();
    }

    fn dial_addr(&self, addr: Multiaddr, protocol: TargetProtocol) {
        self.control.dial(addr, protocol).unwrap();
    }

    fn disconnect_all(&self) {
        for id in self.connected_sessions() {
            self.control.disconnect(id).unwrap();
        }
    }

    fn session_num(&self) -> usize {
        self.connected_sessions().len()
    }

    fn connected_sessions(&self) -> Vec<SessionId> {
        self.network_state
            .peer_registry
            .read()
            .peers()
            .keys()
            .cloned()
            .collect()
    }

    fn connected_protocols(&self, id: SessionId) -> Vec<ProtocolId> {
        self.network_state
            .peer_registry
            .read()
            .peers()
            .get(&id)
            .map(|peer| peer.protocols.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn session_version(&self, id: SessionId) -> Option<PeerIdentifyInfo> {
        self.network_state
            .peer_registry
            .read()
            .peers()
            .get(&id)
            .map(|peer| peer.identify_info.clone())
            .unwrap_or_default()
    }

    fn open_protocols(&self, id: SessionId, protocol: TargetProtocol) {
        self.control.open_protocols(id, protocol).unwrap();
    }

    fn ban_all(&self) {
        for id in self.connected_sessions() {
            self.network_state.ban_session(
                &self.control,
                id,
                Duration::from_secs(20),
                Default::default(),
            );
        }
    }
}

fn net_service_start(
    name: String,
    enable_discovery_push: bool,
    required_flags: Flags,
    self_flags: Flags,
) -> Node {
    net_service_start_with_listen(
        name,
        enable_discovery_push,
        required_flags,
        self_flags,
        "/ip4/127.0.0.1/tcp/0".parse().unwrap(),
        false,
    )
}

#[cfg(not(target_family = "wasm"))]
fn net_service_start_quic(name: String, required_flags: Flags, self_flags: Flags) -> Node {
    net_service_start_with_listen(
        name,
        true,
        required_flags,
        self_flags,
        "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap(),
        true,
    )
}

fn net_service_start_with_listen(
    name: String,
    enable_discovery_push: bool,
    required_flags: Flags,
    self_flags: Flags,
    listen: Multiaddr,
    enable_quic: bool,
) -> Node {
    let tmp_dir = tempdir().expect("create tempdir failed");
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
        public_addresses: vec!["/ip4/225.0.0.1/tcp/42".parse().unwrap()],
        ..Default::default()
    };

    let network_state = Arc::new(
        NetworkState::from_config(config.clone())
            .expect("Init network state failed")
            .required_flags(required_flags),
    );

    network_state.protocols.write().push((
        SupportProtocols::Ping.protocol_id(),
        SupportProtocols::Ping.name(),
        SupportProtocols::Ping.support_versions(),
    ));
    network_state.protocols.write().push((
        SupportProtocols::Discovery.protocol_id(),
        SupportProtocols::Discovery.name(),
        SupportProtocols::Discovery.support_versions(),
    ));
    network_state.protocols.write().push((
        SupportProtocols::Identify.protocol_id(),
        SupportProtocols::Identify.name(),
        SupportProtocols::Identify.support_versions(),
    ));
    network_state.protocols.write().push((
        SupportProtocols::Feeler.protocol_id(),
        SupportProtocols::Feeler.name(),
        SupportProtocols::Feeler.support_versions(),
    ));

    // Ping protocol
    let ping_interval = Duration::from_secs(5);
    let ping_timeout = Duration::from_secs(10);

    let ping_network_state = Arc::clone(&network_state);
    let (ping_handler, _ping_controller) =
        PingHandler::new(ping_interval, ping_timeout, ping_network_state);
    let ping_meta = SupportProtocols::Ping
        .build_meta_with_service_handle(move || ProtocolHandle::Callback(Box::new(ping_handler)));

    // Discovery protocol
    let addr_mgr = DiscoveryAddressManager {
        network_state: Arc::clone(&network_state),
        discovery_local_address: config.discovery_local_address,
    };
    let disc_meta = SupportProtocols::Discovery.build_meta_with_service_handle(move || {
        ProtocolHandle::Callback(Box::new(DiscoveryProtocol::new(
            addr_mgr,
            if enable_discovery_push {
                Some(Duration::from_secs(1))
            } else {
                None
            },
        )))
    });

    // Identify protocol
    let identify_callback = IdentifyCallback::new(
        Arc::clone(&network_state),
        name,
        "0.1.0".to_string(),
        self_flags,
    );
    let identify_meta = SupportProtocols::Identify.build_meta_with_service_handle(move || {
        ProtocolHandle::Callback(Box::new(
            IdentifyProtocol::new(identify_callback).global_ip_only(false),
        ))
    });

    let disconnect_message_state = Arc::clone(&network_state);
    let disconnect_message_meta = SupportProtocols::DisconnectMessage
        .build_meta_with_service_handle(move || {
            ProtocolHandle::Callback(Box::new(DisconnectMessageProtocol::new(
                disconnect_message_state,
            )))
        });

    // Feeler protocol
    let feeler_meta = SupportProtocols::Feeler.build_meta_with_service_handle({
        let network_state = Arc::clone(&network_state);
        move || ProtocolHandle::Callback(Box::new(Feeler::new(Arc::clone(&network_state))))
    });

    let service_builder = ServiceBuilder::default()
        .insert_protocol(ping_meta)
        .insert_protocol(disc_meta)
        .insert_protocol(identify_meta)
        .insert_protocol(disconnect_message_meta)
        .insert_protocol(feeler_meta);

    let service_builder = service_builder
        .handshake_type(network_state.local_private_key().clone().into())
        .upnp(config.upnp)
        .forever(true);

    #[cfg(not(target_family = "wasm"))]
    let service_builder = if enable_quic {
        service_builder.quic_config(p2p::quic::config::QuicConfig::default())
    } else {
        service_builder
    };
    #[cfg(target_family = "wasm")]
    let _ = enable_quic;

    let mut p2p_service = service_builder.build(EventHandler {
        network_state: Arc::clone(&network_state),
    });

    let peer_id = network_state.local_peer_id().clone();

    let control = p2p_service.control().clone().into();
    let (addr_sender, addr_receiver) = ::std::sync::mpsc::channel();

    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();

    let rt = RT.get_or_init(|| {
        let num_threads = ::std::cmp::max(num_cpus::get(), 4);
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(num_threads)
            .enable_all()
            .build()
            .unwrap()
    });
    rt.spawn(async move {
        let mut listen_addr = p2p_service.listen(listen).await.unwrap();
        listen_addr.push(Protocol::P2P(Cow::Owned(peer_id.into_bytes())));
        addr_sender.send(listen_addr).unwrap();
        p2p_service.run().await
    });

    let listen_addr = addr_receiver.recv().unwrap();
    Node {
        control,
        listen_addr,
        network_state,
        _tmp_dir: tmp_dir,
    }
}

pub fn wait_until<F>(secs: u64, mut f: F) -> bool
where
    F: FnMut() -> bool,
{
    let start = Instant::now();
    let timeout = Duration::new(secs, 0);
    while Instant::now().saturating_duration_since(start) <= timeout {
        if f() {
            return true;
        }
        thread::sleep(Duration::new(1, 0));
    }
    false
}

fn wait_connect_state(node: &Node, expect_num: usize) {
    if !wait_until(10, || node.session_num() == expect_num) {
        panic!(
            "node session number is {}, not {}",
            node.session_num(),
            expect_num
        )
    }
}

#[allow(clippy::blocks_in_conditions)]
fn wait_discovery(node: &Node, assert: impl Fn(usize) -> bool) {
    if !wait_until(100, || {
        assert(
            node.network_state
                .peer_store
                .lock()
                .mut_addr_manager()
                .count(),
        )
    }) {
        panic!("discovery can't find other node")
    }
}

#[test]
fn test_identify_rejects_dns_loopback_listen_addr() {
    let addr: Multiaddr = format!(
        "/dns4/localhost/tcp/{}/p2p/{}",
        rand::random::<u16>(),
        crate::PeerId::random().to_base58()
    )
    .parse()
    .unwrap();

    assert!(!is_remote_listen_addr_allowed(&addr, true));
    assert!(!is_remote_listen_addr_allowed(&addr, false));
}

#[test]
fn test_identify_accepts_quic_listen_addr() {
    let public_addr: Multiaddr = "/ip4/8.8.8.8/udp/8116/quic-v1".parse().unwrap();
    assert!(is_remote_listen_addr_allowed(&public_addr, true));

    let loopback_addr: Multiaddr = "/ip4/127.0.0.1/udp/8116/quic-v1".parse().unwrap();
    assert!(!is_remote_listen_addr_allowed(&loopback_addr, true));
    assert!(is_remote_listen_addr_allowed(&loopback_addr, false));
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn test_quic_connect_behavior() {
    let node1 = net_service_start_quic(
        "/test/1".to_string(),
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );
    let node2 = net_service_start_quic(
        "/test/1".to_string(),
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );

    // sanity check: both nodes are actually listening on a QUIC address
    assert!(
        matches!(
            crate::network::find_type(&node2.listen_addr),
            crate::network::TransportType::QuicV1
        ),
        "node2 should listen on a QUIC address, got {}",
        node2.listen_addr
    );

    node1.dial(
        &node2,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );

    wait_connect_state(&node1, 1);
    wait_connect_state(&node2, 1);

    // the established session should be over QUIC on both ends
    let session_addr = node1
        .network_state
        .peer_registry
        .read()
        .peers()
        .get(&node1.connected_sessions()[0])
        .map(|peer| peer.connected_addr.clone())
        .unwrap();
    assert!(
        matches!(
            crate::network::find_type(&session_addr),
            crate::network::TransportType::QuicV1
        ),
        "session should be established over QUIC, got {session_addr}"
    );
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn test_quic_inbound_advertises_dialable_listen_addr() {
    let outbound = net_service_start_quic(
        "/test/1".to_string(),
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );
    let inbound = net_service_start_quic(
        "/test/1".to_string(),
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );
    let third = net_service_start_quic(
        "/test/1".to_string(),
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );

    // `outbound.listen_addr` already ends with `/p2p/<peer_id>` and must be
    // accepted by Tentacle's QUIC dialer without duplicating `/p2p`.
    assert!(p2p::quic::endpoint::parse_quic_multiaddr(&outbound.listen_addr).is_ok());
    outbound
        .network_state
        .add_public_addr(outbound.listen_addr.clone());

    outbound.dial(
        &inbound,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );
    wait_connect_state(&outbound, 1);
    wait_connect_state(&inbound, 1);

    let expected = outbound.listen_addr.clone();
    let advertised = wait_until(10, || {
        inbound
            .network_state
            .peer_store
            .lock()
            .fetch_random_addrs(16, Flags::COMPATIBILITY)
            .into_iter()
            .any(|info| info.addr == expected)
    });
    assert!(
        advertised,
        "inbound did not record advertised QUIC listener {expected}"
    );

    let dial_addr = inbound
        .network_state
        .peer_store
        .lock()
        .fetch_random_addrs(16, Flags::COMPATIBILITY)
        .into_iter()
        .find(|info| info.addr == expected)
        .map(|info| info.addr)
        .expect("advertised QUIC listener must be present");

    // A third node must be able to actually dial the advertised QUIC listener.
    third.dial_addr(
        dial_addr,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );
    wait_connect_state(&third, 1);
    wait_connect_state(&outbound, 2);
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn test_quic_ephemeral_observed_port_not_advertised() {
    // Node A does not advertise any QUIC listener in `public_addrs`. When A
    // dials B over QUIC, B observes A's ephemeral UDP client port. That
    // ephemeral port must neither be promoted by B's Discovery nor stored in
    // A's `observed_addrs` and re-advertised by A to C via Identify.
    let node_a = net_service_start_quic(
        "/test/1".to_string(),
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );
    let node_b = net_service_start_quic(
        "/test/1".to_string(),
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );
    let node_c = net_service_start_quic(
        "/test/1".to_string(),
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );

    node_a.dial(
        &node_b,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );
    wait_connect_state(&node_a, 1);
    wait_connect_state(&node_b, 1);

    // Wait for Identify + Discovery handshake between A and B.
    assert!(wait_until(10, || {
        node_b
            .connected_sessions()
            .first()
            .is_some_and(|sid| node_b.session_version(*sid).is_some())
    }));
    assert!(wait_until(10, || {
        node_a
            .connected_sessions()
            .first()
            .is_some_and(|sid| node_a.session_version(*sid).is_some())
    }));

    // Node A must not store observed QUIC endpoints.
    assert!(
        !node_a
            .network_state
            .observed_addrs(16)
            .iter()
            .any(|addr| addr.iter().any(|p| matches!(p, Protocol::QuicV1))),
        "ephemeral QUIC observed address must not be stored"
    );

    // Node B must not promote A's ephemeral QUIC port to a dialable listener.
    let a_peer_id = node_a.network_state.local_peer_id().clone();
    assert!(
        !node_b
            .network_state
            .peer_store
            .lock()
            .addr_manager()
            .addrs_iter()
            .any(|info| {
                info.addr.iter().any(|p| matches!(p, Protocol::QuicV1))
                    && p2p::utils::extract_peer_id(&info.addr).as_ref() == Some(&a_peer_id)
            }),
        "node_b must not record node_a's ephemeral QUIC port in peer store"
    );

    // Now A dials C: C must not record any QUIC listener for A either.
    node_a.dial(
        &node_c,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );
    wait_connect_state(&node_a, 2);
    wait_connect_state(&node_c, 1);
    assert!(wait_until(10, || {
        node_c
            .connected_sessions()
            .first()
            .is_some_and(|sid| node_c.session_version(*sid).is_some())
    }));
    assert!(
        !node_c
            .network_state
            .peer_store
            .lock()
            .fetch_random_addrs(16, Flags::COMPATIBILITY)
            .iter()
            .any(|info| {
                info.addr.iter().any(|p| matches!(p, Protocol::QuicV1))
                    && p2p::utils::extract_peer_id(&info.addr).as_ref() == Some(&a_peer_id)
            }),
        "node_c must not record node_a's ephemeral QUIC port as an outbound address"
    );
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn test_outbound_peer_quic_fallback_when_tcp_unavailable() {
    use crate::{network::TransportType, services::outbound_peer::OutboundPeerService};

    // Server listens ONLY on QUIC (no TCP listener).
    let server = net_service_start_quic(
        "/test/1".to_string(),
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );
    let server_peer_id = server.network_state.local_peer_id().clone();

    // Reserve an ephemeral TCP port and close it immediately so TCP dials fail.
    let closed_tcp_port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let unavailable_tcp_addr: Multiaddr = format!(
        "/ip4/127.0.0.1/tcp/{}/p2p/{}",
        closed_tcp_port,
        server_peer_id.to_base58()
    )
    .parse()
    .unwrap();
    let working_quic_addr = server.listen_addr.clone();

    let client = net_service_start_with_listen(
        "/test/1".to_string(),
        true,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
        "/ip4/127.0.0.1/tcp/0".parse().unwrap(),
        true,
    );

    client.network_state.with_peer_store_mut(|peer_store| {
        peer_store
            .add_addr(unavailable_tcp_addr.clone(), Flags::COMPATIBILITY)
            .unwrap();
        peer_store
            .add_addr(working_quic_addr.clone(), Flags::COMPATIBILITY)
            .unwrap();
    });

    let mut outbound = OutboundPeerService::new(
        Arc::clone(&client.network_state),
        client.control.clone(),
        Duration::from_secs(1),
        vec![TransportType::Tcp, TransportType::QuicV1],
    );

    // Tick 1: `dial_feeler` tries TCP first; QUIC for the same PeerId must NOT
    // be charged a retry while TCP is dialed.
    outbound.dial_feeler();
    {
        let peer_store = client.network_state.peer_store.lock();
        let tcp_info = peer_store
            .addr_manager()
            .get(&unavailable_tcp_addr)
            .unwrap();
        let quic_info = peer_store.addr_manager().get(&working_quic_addr).unwrap();
        assert_eq!(tcp_info.attempts_count, 1);
        assert_eq!(
            quic_info.attempts_count, 0,
            "suppressed QUIC address must not be charged a retry"
        );
    }

    // Subsequent ticks: once the TCP dial fails, TCP is cooled down for 60s,
    // so `dial_feeler` gives QUIC a turn. A successful QUIC feeler runs
    // Identify and records `working_quic_addr` as a connected outbound address
    // in the peer store (`last_connected_at_ms > 0`).
    assert!(
        wait_until(10, || {
            outbound.dial_feeler();
            client
                .network_state
                .peer_store
                .lock()
                .addr_manager()
                .get(&working_quic_addr)
                .is_some_and(|info| info.last_connected_at_ms > 0)
        }),
        "outbound peer service should give QUIC a turn and verify it when TCP is unavailable"
    );

    // The unavailable TCP address must still never have connected.
    assert_eq!(
        client
            .network_state
            .peer_store
            .lock()
            .addr_manager()
            .get(&unavailable_tcp_addr)
            .unwrap()
            .last_connected_at_ms,
        0
    );
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn test_outbound_peer_suppressed_quic_never_exhausts_retry_budget() {
    use crate::{network::TransportType, services::outbound_peer::OutboundPeerService};

    // Start a real service control so dial submissions succeed for TCP, while
    // keeping a synthetic peer's TCP dial pending across multiple ticks.
    let client = net_service_start_with_listen(
        "/test/1".to_string(),
        false,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
        "/ip4/127.0.0.1/tcp/0".parse().unwrap(),
        true,
    );

    let peer_id = crate::PeerId::random();
    // Hold a silent local TCP listener so the TCP dial connects at the kernel
    // level and stays pending in Tentacle's handshake (5s timeout) across all
    // five synchronous ticks below.
    let _silent_tcp_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let silent_port = _silent_tcp_listener.local_addr().unwrap().port();
    let tcp_addr: Multiaddr = format!(
        "/ip4/127.0.0.1/tcp/{}/p2p/{}",
        silent_port,
        peer_id.to_base58()
    )
    .parse()
    .unwrap();
    let quic_addr: Multiaddr = format!(
        "/ip4/127.0.0.1/udp/{}/quic-v1/p2p/{}",
        silent_port,
        peer_id.to_base58()
    )
    .parse()
    .unwrap();

    client.network_state.with_peer_store_mut(|peer_store| {
        peer_store
            .add_addr(tcp_addr.clone(), Flags::COMPATIBILITY)
            .unwrap();
        peer_store
            .add_addr(quic_addr.clone(), Flags::COMPATIBILITY)
            .unwrap();
    });

    let mut outbound = OutboundPeerService::new(
        Arc::clone(&client.network_state),
        client.control.clone(),
        Duration::from_secs(1),
        vec![TransportType::Tcp, TransportType::QuicV1],
    );

    // Tick 1 submits the TCP dial (which remains pending in `dialing_addrs`),
    // and ticks 2..=5 repeat `dial_feeler` while TCP is still pending (so
    // `fetch_addrs_to_feeler` skips TCP due to 1-minute cooldown and picks
    // QUIC on every tick, which `dial_inner` suppresses by peer ID).
    for _ in 0..5 {
        outbound.dial_feeler();
    }

    let peer_store = client.network_state.peer_store.lock();
    let tcp_info = peer_store.addr_manager().get(&tcp_addr).unwrap();
    let quic_info = peer_store.addr_manager().get(&quic_addr).unwrap();
    assert_eq!(
        tcp_info.attempts_count, 1,
        "TCP address should have been dialed once"
    );
    assert_eq!(
        quic_info.attempts_count, 0,
        "QUIC address must keep full retry budget when suppressed by pending TCP dial"
    );
    assert_eq!(
        quic_info.last_tried_at_ms, 0,
        "suppressed QUIC address must not have last_tried_at_ms set"
    );
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn test_proxy_blocks_outbound_quic_from_bootnodes_whitelist_and_peer_store() {
    use crate::{network::TransportType, services::outbound_peer::OutboundPeerService};

    let quic_server = net_service_start_quic(
        "/test/1".to_string(),
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );
    let quic_addr = quic_server.listen_addr.clone();

    let tmp_dir = tempdir().expect("create tempdir failed");
    let mut config = NetworkConfig {
        max_peers: 19,
        max_outbound_peers: 5,
        path: tmp_dir.path().to_path_buf(),
        discovery_local_address: true,
        bootnodes: vec![quic_addr.clone()],
        whitelist_peers: vec![quic_addr.clone()],
        ..Default::default()
    };
    config.proxy.proxy_url = Some("socks5://127.0.0.1:9050".to_owned());

    let network_state = Arc::new(
        NetworkState::from_config(config)
            .unwrap()
            .required_flags(Flags::COMPATIBILITY),
    );
    network_state.with_peer_store_mut(|peer_store| {
        peer_store
            .add_addr(quic_addr.clone(), Flags::COMPATIBILITY)
            .unwrap();
    });

    // Even with a QUIC-capable service control, `NetworkState::dial_inner` and
    // `OutboundPeerService` must never dial QUIC when a proxy is configured.
    let mut outbound = OutboundPeerService::new(
        Arc::clone(&network_state),
        quic_server.control.clone(),
        Duration::from_secs(1),
        vec![TransportType::Tcp],
    );

    // Run enough ticks to exercise whitelist, feeler, peer-store, and bootnodes
    // (bootnodes trigger when `try_identify_count > 3`).
    for _ in 0..5 {
        outbound.dial_feeler();
        outbound.try_dial_peers();
    }
    for addr in network_state.config.whitelist_peers() {
        assert!(!network_state.try_dial(&quic_server.control, addr, false));
    }

    assert_eq!(quic_server.session_num(), 0);
    assert_eq!(
        network_state
            .peer_store
            .lock()
            .addr_manager()
            .get(&quic_addr)
            .unwrap()
            .attempts_count,
        0
    );
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn test_quic_outbound_without_quic_listen() {
    // A node that only listens on TCP must still be able to dial QUIC peers:
    // tentacle creates a one-shot QUIC client endpoint per dial, so only
    // `quic_config` (which production `NetworkService::start` always sets) is
    // required, not a QUIC listen address.
    let node1 = net_service_start_with_listen(
        "/test/1".to_string(),
        true,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
        "/ip4/127.0.0.1/tcp/0".parse().unwrap(),
        true,
    );
    let node2 = net_service_start_quic(
        "/test/1".to_string(),
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );

    node1.dial(
        &node2,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );

    wait_connect_state(&node1, 1);
    wait_connect_state(&node2, 1);
}

#[test]
fn test_identify_behavior() {
    let node1 = net_service_start(
        "/test/1".to_string(),
        false,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );
    let node2 = net_service_start(
        "/test/2".to_string(),
        false,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );
    let node3 = net_service_start(
        "/test/1".to_string(),
        false,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );

    let node4 = net_service_start(
        "/test/1".to_string(),
        false,
        Flags::SYNC | Flags::RELAY | Flags::DISCOVERY | Flags::BLOCK_FILTER,
        Flags::SYNC | Flags::RELAY | Flags::DISCOVERY,
    );

    node4.dial(
        &node1,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );

    thread::sleep(Duration::from_secs(1));
    wait_connect_state(&node4, 0);

    node1.dial(
        &node3,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );

    wait_connect_state(&node1, 1);
    wait_connect_state(&node3, 1);

    // identify will ban node when they are on the different net
    node2.dial(
        &node3,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );

    wait_connect_state(&node2, 0);
    wait_connect_state(&node3, 1);

    let check_nodes_ban_count = |node_a: &Node, node_b: &Node| {
        let node_a_ban_count = node_a
            .network_state
            .peer_store
            .lock()
            .ban_list()
            .get_banned_addrs()
            .len();
        let node_b_ban_count = node_b
            .network_state
            .peer_store
            .lock()
            .ban_list()
            .get_banned_addrs()
            .len();
        node_a_ban_count != 0 || node_b_ban_count != 0
    };

    if !wait_until(10, || check_nodes_ban_count(&node2, &node3)) {
        panic!("identify can't ban not same net")
    }

    node1.dial(
        &node2,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );

    wait_connect_state(&node1, 1);
    wait_connect_state(&node2, 0);

    if !wait_until(10, || check_nodes_ban_count(&node1, &node2)) {
        panic!("identify can't ban not same net")
    }

    let sessions = node3.connected_sessions();

    if !wait_until(10, || node3.connected_protocols(sessions[0]).len() == 4) {
        panic!("identify can't open other protocols")
    }

    assert_eq!(
        node3.session_version(sessions[0]).unwrap().client_version,
        "0.1.0"
    );

    let mut protocols = node3.connected_protocols(sessions[0]);
    protocols.sort();

    assert_eq!(
        protocols,
        vec![
            SupportProtocols::Ping.protocol_id(),
            SupportProtocols::Discovery.protocol_id(),
            SupportProtocols::Identify.protocol_id(),
            SupportProtocols::DisconnectMessage.protocol_id()
        ]
    );
}

#[test]
fn test_feeler_behavior() {
    let node1 = net_service_start(
        "/test/1".to_string(),
        true,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );
    let node2 = net_service_start(
        "/test/1".to_string(),
        true,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );

    node1.dial(
        &node2,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );

    wait_connect_state(&node1, 1);
    wait_connect_state(&node2, 1);

    node2.open_protocols(
        node2.connected_sessions()[0],
        TargetProtocol::Single(SupportProtocols::Feeler.protocol_id()),
    );

    wait_connect_state(&node1, 0);
    wait_connect_state(&node2, 0);
}

#[test]
fn test_discovery_behavior() {
    let node1 = net_service_start(
        "/test/1".to_string(),
        true,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );
    let node2 = net_service_start(
        "/test/1".to_string(),
        true,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );
    let node3 = net_service_start(
        "/test/1".to_string(),
        true,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );

    node1.dial(
        &node2,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );
    wait_connect_state(&node1, 1);

    node3.dial(
        &node2,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );
    wait_connect_state(&node3, 1);

    wait_connect_state(&node2, 2);

    wait_discovery(&node3, |num| num >= 3);

    // use node1 instead of node3 because ANNOUNCE_INTERVAL is 24 hour
    // node2 can't announce node1 address to node3 within 24 hours
    // but the reverse can
    let addrs = {
        let listen_addr = &node1.listen_addr;
        let mut locked = node1.network_state.peer_store.lock();

        locked
            .fetch_addrs_to_feeler(6, |_| true)
            .into_iter()
            .map(|peer| peer.addr)
            .flat_map(|addr| {
                match (
                    multiaddr_to_socketaddr(&addr),
                    multiaddr_to_socketaddr(listen_addr),
                ) {
                    (Some(dis), Some(listen)) => {
                        if dis.port() != listen.port() {
                            Some(addr)
                        } else {
                            None
                        }
                    }
                    _ => None,
                }
            })
            .collect::<Vec<_>>()
    };

    for addr in addrs {
        node1.dial_addr(
            addr,
            TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
        );
    }

    wait_connect_state(&node1, 2);
    wait_connect_state(&node2, 2);
    wait_connect_state(&node3, 2);

    thread::sleep(Duration::from_secs(10));

    let checker = ProtocolTypeCheckerService::new(
        node1.network_state,
        node1.control,
        vec![SupportProtocols::Identify.protocol_id()],
    );

    checker.check_protocol_type();

    let checker = ProtocolTypeCheckerService::new(
        node2.network_state,
        node2.control,
        vec![SupportProtocols::Sync.protocol_id()],
    );

    checker.check_protocol_type();

    let checker = ProtocolTypeCheckerService::new(
        node3.network_state,
        node3.control,
        vec![SupportProtocols::Identify.protocol_id()],
    );

    checker.check_protocol_type();
}

#[test]
fn test_dial_all() {
    let node1 = net_service_start(
        "/test/1".to_string(),
        true,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );
    let node2 = net_service_start(
        "/test/1".to_string(),
        true,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );

    node1.dial(&node2, TargetProtocol::All);

    wait_connect_state(&node1, 0);
    wait_connect_state(&node1, 0);
}

#[test]
fn test_ban() {
    let node1 = net_service_start(
        "/test/1".to_string(),
        true,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );
    let node2 = net_service_start(
        "/test/1".to_string(),
        true,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );

    node1.dial(
        &node2,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );

    wait_connect_state(&node1, 1);
    wait_connect_state(&node2, 1);

    node1.ban_all();

    wait_connect_state(&node1, 0);
    wait_connect_state(&node2, 0);

    node1.dial(
        &node2,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );
    node1.dial(
        &node2,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );
    node1.dial(
        &node2,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );
    node1.dial(
        &node2,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );

    wait_connect_state(&node1, 0);
    wait_connect_state(&node2, 0);
}

#[test]
fn test_bootnode_mode_inbound_eviction() {
    let node1 = net_service_start(
        "/test/1".to_string(),
        true,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );
    let node2 = net_service_start(
        "/test/1".to_string(),
        true,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );
    let node3 = net_service_start(
        "/test/1".to_string(),
        true,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );
    let node4 = net_service_start(
        "/test/1".to_string(),
        true,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );
    let node5 = net_service_start(
        "/test/1".to_string(),
        true,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );
    let node6 = net_service_start(
        "/test/1".to_string(),
        true,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );

    node2.dial(
        &node1,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );
    node3.dial(
        &node1,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );
    node4.dial(
        &node1,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );

    // Normal connection
    wait_connect_state(&node1, 3);
    node5.dial(
        &node1,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );

    wait_connect_state(&node1, 4);
    // Arrival eviction condition 4 + 10, eviction 2
    node6.dial(
        &node1,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );

    // Normal connection, 2 + 1
    wait_connect_state(&node1, 3);
}

#[test]
fn test_dont_reset_peer_flags_on_disconnect() {
    let node1 = net_service_start(
        "/test/1".to_string(),
        true,
        Flags::COMPATIBILITY,
        Flags::all(),
    );
    let node2 = net_service_start(
        "/test/1".to_string(),
        true,
        Flags::COMPATIBILITY,
        Flags::all(),
    );

    node1.dial(
        &node2,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );

    wait_connect_state(&node1, 1);
    wait_connect_state(&node1, 1);

    let check_flags = |node: &Node| {
        for info in node
            .network_state
            .peer_store
            .lock()
            .addr_manager()
            .addrs_iter()
        {
            assert_eq!(info.flags, Flags::all().bits())
        }
    };

    check_flags(&node1);
    check_flags(&node2);
    node1.disconnect_all();

    check_flags(&node1);
    check_flags(&node2);

    node1.dial(
        &node2,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );

    wait_connect_state(&node1, 1);
    wait_connect_state(&node1, 1);

    check_flags(&node1);
    check_flags(&node2);
}
