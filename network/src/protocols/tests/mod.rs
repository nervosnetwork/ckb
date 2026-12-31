use super::{
    MAX_TLS_DOMAIN_LEN,
    disconnect_message::DisconnectMessageProtocol,
    discovery::{AddressManager, DiscoveryAddressManager, DiscoveryProtocol},
    feeler::Feeler,
    identify::{Flags, IdentifyCallback, IdentifyProtocol},
    is_allowed_remote_addr,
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
    net_service_with_handlers(
        name,
        enable_discovery_push,
        required_flags,
        self_flags,
        Vec::new(),
    )
}

fn net_service_with_handlers(
    name: String,
    enable_discovery_push: bool,
    required_flags: Flags,
    self_flags: Flags,
    handlers: Vec<(SupportProtocols, Box<dyn crate::CKBProtocolHandler>)>,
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
        public_addresses: vec!["/ip4/1.2.3.4/tcp/42".parse().unwrap()],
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

    let service_builder =
        handlers
            .into_iter()
            .fold(service_builder, |builder, (protocol, handler)| {
                builder.insert_protocol(
                    crate::CKBProtocol::new_with_support_protocol(
                        protocol,
                        handler,
                        Arc::clone(&network_state),
                    )
                    .build(),
                )
            });
    let mut p2p_service = service_builder
        .handshake_type(network_state.local_private_key().clone().into())
        .upnp(config.upnp)
        .forever(true)
        .build(EventHandler {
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
        let mut listen_addr = p2p_service
            .listen("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .await
            .unwrap();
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

pub fn wait_until<F>(secs: u64, f: F) -> bool
where
    F: Fn() -> bool,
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
fn remote_addr_policy_rejects_dns() {
    for addr in [
        format!(
            "/dns4/localhost/tcp/{}/p2p/{}",
            rand::random::<u16>(),
            crate::PeerId::random().to_base58()
        ),
        format!(
            "/dns6/localhost/tcp/{}/p2p/{}",
            rand::random::<u16>(),
            crate::PeerId::random().to_base58()
        ),
    ] {
        let addr: Multiaddr = addr.parse().unwrap();
        assert!(!is_allowed_remote_addr(&addr, true));
        assert!(!is_allowed_remote_addr(&addr, false));
    }

    // The dialer resolves the first Dns4/Dns6+Tcp pair even when the address
    // also contains a literal Ip4+Tcp pair, so the whole address is rejected.
    let mixed: Multiaddr = "/ip4/8.8.8.8/tcp/80/dns4/internal.corp/tcp/81"
        .parse()
        .unwrap();
    assert!(!is_allowed_remote_addr(&mixed, true));
    assert!(!is_allowed_remote_addr(&mixed, false));
}

#[test]
fn remote_addr_policy_applies_global_ip_rule() {
    let global: Multiaddr = "/ip4/8.8.8.8/tcp/1234".parse().unwrap();
    let loopback: Multiaddr = "/ip4/127.0.0.1/tcp/1234".parse().unwrap();

    assert!(is_allowed_remote_addr(&global, true));
    assert!(!is_allowed_remote_addr(&loopback, true));
    assert!(is_allowed_remote_addr(&loopback, false));
}

#[test]
fn remote_addr_policy_allows_onion3() {
    let onion: Multiaddr = "/onion3/vww6ybal4bd7szmgncyruucpgfkqahzddi37ktceo3ah7ngmcopnpyyd:1234"
        .parse()
        .unwrap();

    assert!(is_allowed_remote_addr(&onion, true));
    assert!(is_allowed_remote_addr(&onion, false));
}

#[test]
fn remote_addr_policy_rejects_protocol_fusion_and_non_global_ranges() {
    let peer_id = crate::PeerId::random().to_base58();
    // Interleaved /ws before /tcp would fuse into /ip4/127.0.0.1/tcp/8114 after base_addr().
    let fused: Multiaddr = format!("/ip4/127.0.0.1/ws/tcp/8114/ip4/8.8.8.8/tcp/8115/p2p/{peer_id}")
        .parse()
        .unwrap();
    assert!(!is_allowed_remote_addr(&fused, true));
    assert!(!is_allowed_remote_addr(&fused, false));

    // Port 0 and multiple IP pairs are rejected.
    let zero_port: Multiaddr = format!("/ip4/8.8.8.8/tcp/0/p2p/{peer_id}").parse().unwrap();
    let multi_ip: Multiaddr = format!("/ip4/8.8.8.8/tcp/8115/ip4/127.0.0.1/tcp/8114/p2p/{peer_id}")
        .parse()
        .unwrap();
    assert!(!is_allowed_remote_addr(&zero_port, true));
    assert!(!is_allowed_remote_addr(&zero_port, false));
    assert!(!is_allowed_remote_addr(&multi_ip, true));
    assert!(!is_allowed_remote_addr(&multi_ip, false));

    // Valid transport overlays and IANA globally reachable ranges (incl. RFC 6052 NAT64 and RFC 9374 DRIP) remain accepted.
    let max_tls_domain = "a".repeat(MAX_TLS_DOMAIN_LEN);
    for valid in [
        format!("/ip4/8.8.8.8/tcp/8115/ws/p2p/{peer_id}"),
        format!("/ip4/8.8.8.8/tcp/8115/p2p/{peer_id}/ws"),
        format!("/ip4/8.8.8.8/tcp/8115/tls/example.com/wss/p2p/{peer_id}"),
        format!("/ip4/8.8.8.8/tcp/8115/tls/{max_tls_domain}/p2p/{peer_id}"),
        format!("/ip4/192.0.0.9/tcp/8115/p2p/{peer_id}"),
        format!("/ip4/192.0.0.10/tcp/8115/p2p/{peer_id}"),
        format!("/ip6/64:ff9b::8.8.8.8/tcp/8115/p2p/{peer_id}"),
        format!("/ip6/2001:1::3/tcp/8115/p2p/{peer_id}"),
        format!("/ip6/2001:20::1/tcp/8115/p2p/{peer_id}"),
        format!("/ip6/2001:30::1/tcp/8115/p2p/{peer_id}"),
        format!("/ip6/2001:4860::8888/tcp/8115/p2p/{peer_id}"),
    ] {
        let addr: Multiaddr = valid.parse().unwrap();
        assert!(is_allowed_remote_addr(&addr, true), "{addr}");
    }

    // Empty /tls component (produced by Tentacle TLS listener) remains accepted;
    // oversized /tls domains (> MAX_TLS_DOMAIN_LEN) are rejected.
    let mut empty_tls: Multiaddr = "/ip4/8.8.8.8/tcp/8115".parse().unwrap();
    empty_tls.push(Protocol::Tls(Cow::Borrowed("")));
    assert!(is_allowed_remote_addr(&empty_tls, true));

    for oversized_len in [MAX_TLS_DOMAIN_LEN + 1, 1950] {
        let mut oversized_tls: Multiaddr = "/ip4/8.8.8.8/tcp/8115".parse().unwrap();
        oversized_tls.push(Protocol::Tls(Cow::Owned("a".repeat(oversized_len))));
        assert!(!is_allowed_remote_addr(&oversized_tls, true));
        assert!(!is_allowed_remote_addr(&oversized_tls, false));
    }

    // RFC 6751 / 6890 / 8190 / 9602 / 9637 / 9780 non-globally-reachable ranges missed by tentacle::is_reachable.
    for non_global in [
        "/ip4/100.64.0.1/tcp/8115",
        "/ip4/100.100.100.200/tcp/80",
        "/ip4/0.1.2.3/tcp/8115",
        "/ip4/192.0.0.8/tcp/8115",
        "/ip4/192.88.99.2/tcp/8115",
        "/ip4/198.18.0.1/tcp/8115",
        "/ip4/224.0.0.1/tcp/8115",
        "/ip4/240.0.0.1/tcp/8115",
        "/ip6/ff0e::1/tcp/8115",
        "/ip6/::ffff:0:0:1/tcp/8115",
        "/ip6/64:ff9b::127.0.0.1/tcp/8115",
        "/ip6/64:ff9b:1::1/tcp/8115",
        "/ip6/100::1/tcp/8115",
        "/ip6/100:0:0:1::1/tcp/8115",
        "/ip6/2001:1::4/tcp/8115",
        "/ip6/2001:40::1/tcp/8115",
        "/ip6/3fff::1/tcp/8115",
        "/ip6/5f00::1/tcp/8115",
        "/ip6/::ffff:100.100.100.200/tcp/80",
    ] {
        let addr: Multiaddr = non_global.parse().unwrap();
        assert!(!is_allowed_remote_addr(&addr, true), "{addr}");
        assert!(is_allowed_remote_addr(&addr, false), "{addr}");
    }
}

#[test]
fn identify_observed_addr_rejects_foreign_peer_id() {
    use crate::protocols::identify::{Callback, IdentifyCallback};
    let tmp_dir = tempdir().expect("create tempdir failed");
    let state = Arc::new(
        NetworkState::from_config(NetworkConfig {
            path: tmp_dir.path().to_path_buf(),
            ..Default::default()
        })
        .expect("init network state"),
    );
    let mut cb = IdentifyCallback::new(
        Arc::clone(&state),
        "/test/1".into(),
        "0.1.0".into(),
        Flags::COMPATIBILITY,
    );
    let foreign: Multiaddr = format!(
        "/ip4/8.8.8.8/tcp/8115/p2p/{}",
        crate::PeerId::random().to_base58()
    )
    .parse()
    .unwrap();
    cb.add_observed_addr(foreign, 1.into());
    assert!(state.observed_addrs(10).is_empty());

    let own_ws: Multiaddr = "/ip4/8.8.8.8/tcp/8115/ws".parse().unwrap();
    cb.add_observed_addr(own_ws, 2.into());
    let observed = state.observed_addrs(10);
    assert_eq!(observed.len(), 1);
    assert_eq!(
        observed[0].to_string(),
        format!(
            "/ip4/8.8.8.8/tcp/8115/ws/p2p/{}",
            state.local_peer_id().to_base58()
        )
    );
}

#[test]
fn discovery_drops_rejected_addrs_before_peer_store() {
    let tmp_dir = tempdir().expect("create tempdir failed");
    let config = NetworkConfig {
        path: tmp_dir.path().to_path_buf(),
        discovery_local_address: false,
        ..Default::default()
    };
    let network_state =
        Arc::new(NetworkState::from_config(config).expect("Init network state failed"));
    let mut manager = DiscoveryAddressManager {
        network_state: Arc::clone(&network_state),
        discovery_local_address: false,
    };

    let peer_id = || crate::PeerId::random().to_base58();
    let dns: Multiaddr = format!("/dns4/internal.corp/tcp/18144/p2p/{}", peer_id())
        .parse()
        .unwrap();
    let mixed: Multiaddr = format!(
        "/ip4/8.8.8.8/tcp/80/dns4/internal.corp/tcp/81/p2p/{}",
        peer_id()
    )
    .parse()
    .unwrap();
    let onion: Multiaddr = format!(
        "/onion3/vww6ybal4bd7szmgncyruucpgfkqahzddi37ktceo3ah7ngmcopnpyyd:1234/p2p/{}",
        peer_id()
    )
    .parse()
    .unwrap();
    let reachable: Multiaddr = format!("/ip4/8.8.8.8/tcp/18144/p2p/{}", peer_id())
        .parse()
        .unwrap();
    let loopback: Multiaddr = format!("/ip4/127.0.0.1/tcp/18144/p2p/{}", peer_id())
        .parse()
        .unwrap();

    manager.add_new_addrs(
        0.into(),
        vec![
            (dns.clone(), Flags::COMPATIBILITY),
            (mixed.clone(), Flags::COMPATIBILITY),
            (onion.clone(), Flags::COMPATIBILITY),
            (reachable.clone(), Flags::COMPATIBILITY),
            (loopback.clone(), Flags::COMPATIBILITY),
        ],
    );

    let is_stored = |addr: &Multiaddr| {
        network_state
            .peer_store
            .lock()
            .addr_manager()
            .get(addr)
            .is_some()
    };

    assert!(!is_stored(&dns));
    assert!(!is_stored(&mixed));
    assert!(!is_stored(&loopback));
    assert!(is_stored(&onion));
    assert!(is_stored(&reachable));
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

#[test]
fn relay_disconnect_cleanup_while_inactive() {
    use crate::{BoxedCKBProtocolContext, CKBProtocolHandler};
    use std::sync::{atomic::Ordering, mpsc};

    struct Probe(mpsc::Sender<(bool, SessionId)>);

    #[crate::async_trait]
    impl CKBProtocolHandler for Probe {
        async fn init(&mut self, _: BoxedCKBProtocolContext) {}
        fn notify_disconnected_when_inactive(&self) -> bool {
            true
        }
        async fn connected(&mut self, _: BoxedCKBProtocolContext, peer: SessionId, _: &str) {
            let _ = self.0.send((true, peer));
        }
        async fn disconnected(&mut self, _: BoxedCKBProtocolContext, peer: SessionId) {
            let _ = self.0.send((false, peer));
        }
    }

    struct DefaultProbe(mpsc::Sender<(bool, SessionId)>);

    #[crate::async_trait]
    impl CKBProtocolHandler for DefaultProbe {
        async fn init(&mut self, _: BoxedCKBProtocolContext) {}
        async fn connected(&mut self, _: BoxedCKBProtocolContext, peer: SessionId, _: &str) {
            let _ = self.0.send((true, peer));
        }
        async fn disconnected(&mut self, _: BoxedCKBProtocolContext, peer: SessionId) {
            let _ = self.0.send((false, peer));
        }
    }

    let start = || {
        let (tx, rx) = mpsc::channel();
        let (default_tx, default_rx) = mpsc::channel();
        let node = net_service_with_handlers(
            "/test/1".into(),
            false,
            Flags::COMPATIBILITY,
            Flags::COMPATIBILITY,
            vec![
                (SupportProtocols::RelayV3, Box::new(Probe(tx))),
                (SupportProtocols::Sync, Box::new(DefaultProbe(default_tx))),
            ],
        );
        (node, rx, default_rx)
    };
    let (local, events, default_events) = start();
    let (remote, _, _) = start();
    let relay = SupportProtocols::RelayV3.protocol_id();
    let sync = SupportProtocols::Sync.protocol_id();
    local.dial(
        &remote,
        TargetProtocol::Filter(Box::new(move |id| *id == relay || *id == sync)),
    );
    let timeout = Duration::from_secs(10);
    let (connected, peer) = events.recv_timeout(timeout).unwrap();
    assert!(connected);
    assert_eq!(default_events.recv_timeout(timeout).unwrap(), (true, peer));
    local.network_state.active.store(false, Ordering::Release);
    // Close Sync first so its removal is observable while Relay is still open.
    local.control.close_protocol(peer, sync).unwrap();
    assert!(wait_until(10, || {
        let protocols = local.connected_protocols(peer);
        protocols.contains(&relay) && !protocols.contains(&sync)
    }));
    local.control.disconnect(peer).unwrap();
    assert_eq!(events.recv_timeout(timeout).unwrap(), (false, peer));
    local.control.close().unwrap();
    remote.control.shutdown().unwrap();
    // Wait for the default handler to drop, ruling out a late callback.
    assert_eq!(
        default_events.recv_timeout(timeout),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
}

#[test]
fn test_identify_outbound_frame_budget_with_many_long_addrs() {
    let victim = net_service_start(
        "/test/1".to_string(),
        false,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );
    let honest = net_service_start(
        "/test/1".to_string(),
        false,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );

    // Seed 10 valid-length /tls/<253B> entries (~310B each, > 3KB combined) so
    // an unbudgeted outbound IdentifyMessage would exceed the 2048B codec limit.
    let victim_peer_id = victim.network_state.local_peer_id().to_base58();
    for i in 1..=10u8 {
        let domain = format!("{:0>width$}", i, width = MAX_TLS_DOMAIN_LEN);
        let addr: Multiaddr = format!("/ip4/8.8.8.{i}/tcp/8115/tls/{domain}/p2p/{victim_peer_id}")
            .parse()
            .unwrap();
        victim
            .network_state
            .add_observed_addr((100 + i as usize).into(), addr);
    }

    honest.dial(
        &victim,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );

    wait_connect_state(&honest, 1);
    wait_connect_state(&victim, 1);

    let identified = |node: &Node| {
        node.connected_sessions()
            .into_iter()
            .any(|id| node.session_version(id).is_some())
    };
    assert!(
        wait_until(5, || identified(&honest) && identified(&victim)),
        "Identify handshake should complete within 2048B frame limit"
    );
    assert!(
        victim
            .network_state
            .peer_store
            .lock()
            .ban_list()
            .get_banned_addrs()
            .is_empty()
    );
    assert!(
        honest
            .network_state
            .peer_store
            .lock()
            .ban_list()
            .get_banned_addrs()
            .is_empty()
    );
}

#[test]
fn test_inbound_peer_cannot_bypass_accept_peer_via_pending_feeler() {
    let victim = net_service_start(
        "/test/1".to_string(),
        false,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );
    let attacker = net_service_start(
        "/test/1".to_string(),
        false,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );

    // Simulate OutboundPeerService::dial_feeler having inserted attacker's PeerId
    // into victim's feeler_peers before an inbound connection races in.
    let attacker_peer_id = attacker.network_state.local_peer_id().to_base58();
    let tarpit_feeler_addr: Multiaddr = format!("/ip4/203.0.113.1/tcp/8115/p2p/{attacker_peer_id}")
        .parse()
        .unwrap();
    victim.network_state.with_peer_registry_mut(|reg| {
        reg.add_feeler(&tarpit_feeler_addr);
    });

    // 1. Attacker connects INBOUND using the same PeerId: must be admitted into
    // PeerRegistry (not a ghost session), and must remain bannable.
    attacker.dial(
        &victim,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );
    wait_connect_state(&victim, 1);
    wait_connect_state(&attacker, 1);

    // Pending feeler entry must remain untouched by the inbound session.
    assert!(
        victim
            .network_state
            .with_peer_registry(|reg| reg.is_feeler(&tarpit_feeler_addr))
    );

    // Banning the attacker removes and disconnects it cleanly (including PeerStore.connected_peers).
    victim.ban_all();
    wait_connect_state(&victim, 0);
    wait_connect_state(&attacker, 0);
    assert_eq!(
        victim
            .network_state
            .with_peer_store_mut(|ps| ps.peer_status(attacker.network_state.local_peer_id())),
        crate::peer_store::Status::Disconnected
    );

    // 2. While banned AND the pending feeler is still present, a second inbound
    // connection with the same PeerId must be rejected by accept_peer (no ghost session).
    assert!(
        victim
            .network_state
            .with_peer_registry(|reg| reg.is_feeler(&tarpit_feeler_addr))
    );
    attacker.dial(
        &victim,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );
    thread::sleep(Duration::from_secs(1));
    wait_connect_state(&victim, 0);
    wait_connect_state(&attacker, 0);
}

#[test]
fn test_feeler_ban_wrong_network_bans_addr() {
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

    // Dial node2 as a feeler: Identify detects the network mismatch and calls ban_session.
    // Because dial_feeler registers before dialing and ban_session checks active feelers,
    // node2's address must be banned in peer_store and the feeler entry cleaned up.
    node1
        .network_state
        .dial_feeler(&node1.control, node2.listen_addr.clone());

    assert!(
        wait_until(5, || {
            node1
                .network_state
                .with_peer_store_mut(|ps| ps.is_addr_banned(&node2.listen_addr))
        }),
        "wrong-network feeler address should be banned in peer_store"
    );
    assert!(wait_until(5, || {
        !node1
            .network_state
            .with_peer_registry(|reg| reg.is_feeler(&node2.listen_addr))
    }));
    wait_connect_state(&node1, 0);
}

#[test]
fn test_unregistered_session_ckb_handler_does_not_fire_disconnected() {
    use crate::{CKBProtocol, CKBProtocolContext, CKBProtocolHandler, PeerIndex, async_trait};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingHandler {
        connected: Arc<AtomicUsize>,
        disconnected: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl CKBProtocolHandler for CountingHandler {
        async fn init(&mut self, _nc: Arc<dyn CKBProtocolContext + Sync>) {}

        async fn connected(
            &mut self,
            _nc: Arc<dyn CKBProtocolContext + Sync>,
            _peer_index: PeerIndex,
            _version: &str,
        ) {
            self.connected.fetch_add(1, Ordering::SeqCst);
        }

        async fn disconnected(
            &mut self,
            _nc: Arc<dyn CKBProtocolContext + Sync>,
            _peer_index: PeerIndex,
        ) {
            self.disconnected.fetch_add(1, Ordering::SeqCst);
        }
    }

    let start_with_ckb_protocol = || {
        let tmp_dir = tempdir().unwrap();
        let config = NetworkConfig {
            max_peers: 19,
            max_outbound_peers: 5,
            path: tmp_dir.path().to_path_buf(),
            ping_interval_secs: 15,
            ping_timeout_secs: 20,
            connect_outbound_interval_secs: 1,
            discovery_local_address: true,
            bootnode_mode: false,
            reuse_port_on_linux: true,
            ..Default::default()
        };
        let network_state =
            Arc::new(NetworkState::from_config(config).expect("Init network state failed"));
        let connected = Arc::new(AtomicUsize::new(0));
        let disconnected = Arc::new(AtomicUsize::new(0));
        let proto_id = ProtocolId::new(199);
        let ckb_proto = CKBProtocol::new(
            "test_pairing".to_string(),
            proto_id,
            &["1".to_string()],
            1024,
            Box::new(CountingHandler {
                connected: Arc::clone(&connected),
                disconnected: Arc::clone(&disconnected),
            }),
            Arc::clone(&network_state),
        );
        let mut p2p_service = ServiceBuilder::default()
            .insert_protocol(ckb_proto.build())
            .handshake_type(network_state.local_private_key().clone().into())
            .forever(true)
            .build(EventHandler {
                network_state: Arc::clone(&network_state),
            });
        let peer_id = network_state.local_peer_id().clone();
        let control: ServiceControl = p2p_service.control().clone().into();
        let (addr_sender, addr_receiver) = std::sync::mpsc::channel();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.spawn(async move {
            let mut listen_addr = p2p_service
                .listen("/ip4/127.0.0.1/tcp/0".parse().unwrap())
                .await
                .unwrap();
            listen_addr.push(Protocol::P2P(Cow::Owned(peer_id.into_bytes())));
            addr_sender.send(listen_addr).unwrap();
            p2p_service.run().await
        });
        let listen_addr = addr_receiver.recv().unwrap();
        (
            Node {
                listen_addr,
                control,
                network_state,
                _tmp_dir: tmp_dir,
            },
            connected,
            disconnected,
            rt,
        )
    };

    let (node1, connected1, disconnected1, _rt1) = start_with_ckb_protocol();
    let (node2, _connected2, _disconnected2, _rt2) = start_with_ckb_protocol();

    // Register node2 as a pending feeler on node1, then open the CKB protocol directly so
    // node1's SessionOpen binds it as a feeler (unregistered in PeerRegistry::peers).
    node1.network_state.with_peer_registry_mut(|reg| {
        reg.add_feeler(&node2.listen_addr);
    });
    node1.dial(&node2, TargetProtocol::Single(ProtocolId::new(199)));

    // CKBHandler::connected must disconnect the unregistered feeler session immediately,
    // without invoking either connected() or disconnected() on the inner CKBProtocolHandler.
    assert!(
        wait_until(5, || {
            !node1
                .network_state
                .with_peer_registry(|reg| reg.is_feeler(&node2.listen_addr))
        }),
        "unregistered feeler session opening CKB protocol should be disconnected"
    );
    thread::sleep(Duration::from_millis(200));
    assert_eq!(connected1.load(Ordering::SeqCst), 0);
    assert_eq!(disconnected1.load(Ordering::SeqCst), 0);
}

#[test]
fn test_can_dial_enforces_whitelist_only_and_ban_list() {
    let whitelisted_addr: Multiaddr = format!(
        "/ip4/8.8.4.4/tcp/8115/p2p/{}",
        crate::PeerId::random().to_base58()
    )
    .parse()
    .unwrap();
    let other_addr: Multiaddr = format!(
        "/ip4/8.8.8.8/tcp/8115/p2p/{}",
        crate::PeerId::random().to_base58()
    )
    .parse()
    .unwrap();

    // 1. whitelist_only = true blocks non-whitelisted dials while allowing whitelisted peers.
    let tmp_dir1 = tempdir().unwrap();
    let wl_state = NetworkState::from_config(NetworkConfig {
        path: tmp_dir1.path().to_path_buf(),
        whitelist_only: true,
        whitelist_peers: vec![whitelisted_addr.clone()],
        ..Default::default()
    })
    .expect("init whitelist_only state");
    assert!(wl_state.can_dial(&whitelisted_addr));
    assert!(!wl_state.can_dial(&other_addr));

    // Whitelisted peers remain dialable even if their IP is in the ban_list.
    wl_state.with_peer_store_mut(|ps| {
        ps.ban_addr(&whitelisted_addr, 60_000, "test".into());
    });
    assert!(wl_state.can_dial(&whitelisted_addr));

    // 2. whitelist_only = false blocks banned non-whitelisted addresses.
    let tmp_dir2 = tempdir().unwrap();
    let open_state = NetworkState::from_config(NetworkConfig {
        path: tmp_dir2.path().to_path_buf(),
        whitelist_only: false,
        ..Default::default()
    })
    .expect("init open state");
    assert!(open_state.can_dial(&other_addr));
    open_state.with_peer_store_mut(|ps| {
        ps.ban_addr(&other_addr, 60_000, "banned".into());
    });
    assert!(!open_state.can_dial(&other_addr));
}

#[test]
fn test_discovery_register_distinguishes_registered_anchor_and_unregistered() {
    use crate::protocols::discovery::RegisterResult;
    use p2p::service::SessionType as RawSessionType;

    let tmp_dir = tempdir().unwrap();
    let state = Arc::new(
        NetworkState::from_config(NetworkConfig {
            path: tmp_dir.path().to_path_buf(),
            max_peers: 2,
            max_outbound_peers: 1,
            ..Default::default()
        })
        .expect("init state"),
    );
    let manager = DiscoveryAddressManager {
        network_state: Arc::clone(&state),
        discovery_local_address: true,
    };
    let proto_id = SupportProtocols::Discovery.protocol_id();

    let peer_addr: Multiaddr = format!(
        "/ip4/8.8.8.8/tcp/8115/p2p/{}",
        crate::PeerId::random().to_base58()
    )
    .parse()
    .unwrap();
    let anchor_addr: Multiaddr = format!(
        "/ip4/8.8.4.4/tcp/8115/p2p/{}",
        crate::PeerId::random().to_base58()
    )
    .parse()
    .unwrap();
    let feeler_addr: Multiaddr = format!(
        "/ip4/1.1.1.1/tcp/8115/p2p/{}",
        crate::PeerId::random().to_base58()
    )
    .parse()
    .unwrap();

    // Unregistered session -> Unregistered
    assert_eq!(
        manager.register(99.into(), proto_id, "1"),
        RegisterResult::Unregistered
    );

    // First outbound peer fills max_outbound_peers (1) -> Registered
    state.with_peer_store_mut(|ps| {
        state.with_peer_registry_mut(|reg| {
            reg.accept_peer(peer_addr, 1.into(), RawSessionType::Outbound, ps)
                .expect("accept normal outbound");
            // Second outbound peer exceeds max_outbound_peers -> BlockRelayOnly (Anchor)
            reg.accept_peer(anchor_addr, 2.into(), RawSessionType::Outbound, ps)
                .expect("accept anchor outbound");
            // Active feeler is not in PeerRegistry::peers -> Unregistered for Discovery
            reg.add_feeler(&feeler_addr);
            assert!(reg.open_feeler_session(3.into(), &feeler_addr, ps));
        });
    });

    assert_eq!(
        manager.register(1.into(), proto_id, "1"),
        RegisterResult::Registered
    );
    assert!(manager.is_registered(1.into()));
    assert_eq!(
        manager.register(2.into(), proto_id, "1"),
        RegisterResult::Anchor
    );
    assert!(!manager.is_registered(2.into()));
    assert_eq!(
        manager.register(3.into(), proto_id, "1"),
        RegisterResult::Unregistered
    );
    assert!(!manager.is_registered(3.into()));
}

#[test]
fn test_banned_inbound_peer_cannot_inject_identify_listen_addrs() {
    let victim = net_service_start(
        "/test/1".to_string(),
        false,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );
    let attacker = net_service_start(
        "/test/1".to_string(),
        false,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );

    // Advertise a synthetic public listen address from attacker.
    let injected_addr: Multiaddr = format!(
        "/ip4/203.0.113.55/tcp/8115/p2p/{}",
        attacker.network_state.local_peer_id().to_base58()
    )
    .parse()
    .unwrap();
    attacker
        .network_state
        .listened_addrs
        .write()
        .push(injected_addr.clone());

    // Ban attacker's IP on victim before attacker connects.
    victim.network_state.with_peer_store_mut(|ps| {
        ps.ban_addr(&attacker.listen_addr, 60_000, "pre-banned".into());
    });

    // Attacker dials victim with Identify; victim must reject on SessionOpen and
    // IdentifyProtocol::connected/received must drop any pipelined Identify frame
    // without inserting attacker's listen_addrs into victim's PeerStore.
    attacker.dial(
        &victim,
        TargetProtocol::Single(SupportProtocols::Identify.protocol_id()),
    );
    thread::sleep(Duration::from_millis(500));
    wait_connect_state(&victim, 0);
    wait_connect_state(&attacker, 0);

    let stored = victim
        .network_state
        .with_peer_store_mut(|ps| ps.addr_manager().get(&injected_addr).is_some());
    assert!(
        !stored,
        "banned inbound peer must not inject listen addresses via Identify"
    );
}

#[test]
fn test_active_feeler_opening_discovery_is_disconnected() {
    let node1 = net_service_start(
        "/test/1".to_string(),
        false,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );
    let node2 = net_service_start(
        "/test/1".to_string(),
        false,
        Flags::COMPATIBILITY,
        Flags::COMPATIBILITY,
    );

    // Register node2 as a pending feeler on node1, then open Discovery directly.
    // DiscoveryProtocol::connected must treat the active feeler as Unregistered and disconnect it.
    node1.network_state.with_peer_registry_mut(|reg| {
        reg.add_feeler(&node2.listen_addr);
    });
    node1.dial(
        &node2,
        TargetProtocol::Single(SupportProtocols::Discovery.protocol_id()),
    );

    assert!(
        wait_until(5, || {
            !node1
                .network_state
                .with_peer_registry(|reg| reg.is_feeler(&node2.listen_addr))
        }),
        "active feeler opening Discovery protocol should be disconnected"
    );
    wait_connect_state(&node1, 0);
}
