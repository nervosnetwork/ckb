use super::*;
use std::time::Duration;

#[test]
fn test_cache_entry_expiration() {
    let entry = CacheEntry::new("test_data");
    assert!(!entry.is_expired(Duration::from_secs(1)));

    // Even with 0ms duration, there might be a tiny delay due to execution time
    // so we just test that it doesn't panic and returns a boolean
    let _ = entry.is_expired(Duration::from_millis(0));
}

#[test]
fn test_refresh_kind_flags() {
    let nothing = RefreshKind::NOTHING;
    assert!(!nothing.contains(RefreshKind::SYSTEM_INFO));
    assert!(!nothing.contains(RefreshKind::MINING_INFO));

    let system = RefreshKind::SYSTEM_INFO;
    assert!(system.contains(RefreshKind::SYSTEM_INFO));
    assert!(!system.contains(RefreshKind::MINING_INFO));

    let all = RefreshKind::EVERYTHING;
    assert!(all.contains(RefreshKind::SYSTEM_INFO));
    assert!(all.contains(RefreshKind::MINING_INFO));
    assert!(all.contains(RefreshKind::TX_POOL_INFO));
    assert!(all.contains(RefreshKind::CELLS_INFO));
}

#[test]
fn test_terminal_cache_basic_operations() {
    let cache = TerminalCache::new();

    // Test that cache is initially empty
    assert!(cache.get_sys_info().is_none());
    assert!(cache.get_mining_info().is_none());

    // Test setting and getting values
    let sys_info = SysInfo {
        global: Global {
            total_memory: 1000,
            used_memory: 500,
            global_cpu_usage: 50.0,
            disks: vec![],
            networks: vec![],
        },
        cpu_usage: 0.0,
        memory: 0,
        disk_usage: DiskUsage {
            total_written_bytes: 0,
            written_bytes: 0,
            total_read_bytes: 0,
            read_bytes: 0,
        },
        virtual_memory: 0,
    };

    cache.set_sys_info(sys_info);
    assert!(cache.get_sys_info().is_some());

    // Test clear all
    cache.clear_all();
    assert!(cache.get_sys_info().is_none());
}

#[test]
fn test_network_info_basic_operations() {
    let cache = TerminalCache::new();

    // Test that network cache is initially empty
    assert!(cache.get_network_info().is_none());

    // Test setting and getting network info
    let network_info = NetworkInfo {
        connected_peers: 5u64.into(),
        outbound_peers: 3u64.into(),
        inbound_peers: 2u64.into(),
        peers: vec![
            PeerInfo {
                peer_id: 0,
                is_outbound: true,
                latency_ms: 150u64.into(),
                address: "/ip4/192.168.1.100/tcp/8114".to_string(),
            },
            PeerInfo {
                peer_id: 1,
                is_outbound: true,
                latency_ms: 50u64.into(),
                address: "/ip4/192.168.1.101/tcp/8114".to_string(),
            },
            PeerInfo {
                peer_id: 2,
                is_outbound: false,
                latency_ms: 300u64.into(),
                address: "/ip4/192.168.1.102/tcp/8114".to_string(),
            },
            PeerInfo {
                peer_id: 3,
                is_outbound: false,
                latency_ms: 100u64.into(),
                address: "/ip4/192.168.1.103/tcp/8114".to_string(),
            },
            PeerInfo {
                peer_id: 4,
                is_outbound: true,
                latency_ms: 0u64.into(),
                address: "/ip4/192.168.1.104/tcp/8114".to_string(),
            },
        ],
    };

    cache.set_network_info(network_info);
    let cached = cache
        .get_network_info()
        .expect("Should have cached network info");

    assert_eq!(cached.connected_peers, 5u64.into());
    assert_eq!(cached.outbound_peers, 3u64.into());
    assert_eq!(cached.inbound_peers, 2u64.into());
    assert_eq!(cached.peers.len(), 5);
    assert_eq!(cached.peers[0].peer_id, 0);
    assert!(cached.peers[0].is_outbound);
    assert_eq!(cached.peers[0].latency_ms, 150u64.into());
}

#[test]
fn test_refresh_kind_network_flag() {
    let nothing = RefreshKind::NOTHING;
    assert!(!nothing.contains(RefreshKind::NETWORK_INFO));

    let network = RefreshKind::NETWORK_INFO;
    assert!(network.contains(RefreshKind::NETWORK_INFO));
    assert!(!network.contains(RefreshKind::SYSTEM_INFO));

    let all = RefreshKind::EVERYTHING;
    assert!(all.contains(RefreshKind::NETWORK_INFO));
    assert!(all.contains(RefreshKind::SYSTEM_INFO));
    assert!(all.contains(RefreshKind::MINING_INFO));
    assert!(all.contains(RefreshKind::TX_POOL_INFO));
    assert!(all.contains(RefreshKind::CELLS_INFO));
}

#[test]
fn test_cache_stats_includes_network() {
    let cache = TerminalCache::new();
    let stats = cache.get_stats();

    // All cache stats should be 0 initially
    assert_eq!(stats.sys_info_cached, 0);
    assert_eq!(stats.mining_info_cached, 0);
    assert_eq!(stats.tx_pool_info_cached, 0);
    assert_eq!(stats.cells_info_cached, 0);
    assert_eq!(stats.network_info_cached, 0);

    // Add network info and check stats
    let network_info = NetworkInfo::default();
    cache.set_network_info(network_info);

    let stats = cache.get_stats();
    assert_eq!(stats.network_info_cached, 1);
}
