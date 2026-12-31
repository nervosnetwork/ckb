#![allow(clippy::unchecked_time_subtraction)]

use super::random_addr;
use crate::{
    PeerId, RawSessionType,
    errors::{Error, PeerError},
    extract_peer_id,
    multiaddr::Multiaddr,
    peer_registry::{EVICTION_PROTECT_PEERS, PeerRegistry},
    peer_store::{PeerStore, Status},
};
use std::time::{Duration, Instant};

#[test]
fn test_accept_inbound_peer_in_reserve_only_mode() {
    let mut peer_store = PeerStore::default();
    let whitelist_addr = format!("/ip4/127.0.0.1/tcp/43/p2p/{}", PeerId::random().to_base58())
        .parse::<Multiaddr>()
        .unwrap();
    let session_id = 1.into();

    // whitelist_only mode: only accept whitelist_peer
    let mut peers = PeerRegistry::new(3, 3, true, vec![whitelist_addr.clone()], true);
    let err = peers
        .accept_peer(
            random_addr(),
            session_id,
            RawSessionType::Inbound,
            &mut peer_store,
        )
        .unwrap_err();
    assert_eq!(
        format!("{err}"),
        format!("{}", Error::Peer(PeerError::NonReserved))
    );

    peers
        .accept_peer(
            whitelist_addr,
            session_id,
            RawSessionType::Inbound,
            &mut peer_store,
        )
        .expect("accept");
}

#[test]
fn test_accept_inbound_peer_until_full() {
    let mut peer_store = PeerStore::default();
    let whitelist_addr = format!("/ip4/127.0.0.1/tcp/43/p2p/{}", PeerId::random().to_base58())
        .parse::<Multiaddr>()
        .unwrap();
    // accept node until inbound connections is full
    let mut peers = PeerRegistry::new(3, 3, false, vec![whitelist_addr.clone()], true);
    for session_id in 1..=3 {
        peers
            .accept_peer(
                random_addr(),
                session_id.into(),
                RawSessionType::Inbound,
                &mut peer_store,
            )
            .expect("accept");
    }

    let err = peers
        .accept_peer(
            random_addr(),
            3.into(),
            RawSessionType::Outbound,
            &mut peer_store,
        )
        .unwrap_err();
    assert_eq!(
        format!("{err}"),
        format!("{}", Error::Peer(PeerError::SessionExists(3.into()))),
    );

    let evicted = peers
        .accept_peer(
            random_addr(),
            4.into(),
            RawSessionType::Inbound,
            &mut peer_store,
        )
        .expect("accept")
        .expect("evict an inbound peer");
    let id = extract_peer_id(&evicted.connected_addr).unwrap();
    assert_eq!(peer_store.peer_status(&id), Status::Disconnected);

    // should still accept whitelist peer
    peers
        .accept_peer(
            whitelist_addr.clone(),
            5.into(),
            RawSessionType::Inbound,
            &mut peer_store,
        )
        .expect("accept");
    let err = peers
        .accept_peer(
            whitelist_addr.clone(),
            6.into(),
            RawSessionType::Inbound,
            &mut peer_store,
        )
        .unwrap_err();
    assert_eq!(
        format!("{err}"),
        format!(
            "{}",
            Error::Peer(PeerError::PeerIdExists(
                extract_peer_id(&whitelist_addr).unwrap()
            ))
        ),
    );
}

#[test]
fn test_accept_inbound_peer_eviction() {
    // eviction inbound peer
    // We build an unprotected evict targets set
    // PeerRegistry should
    // 1. evict from largest network groups
    // 2. never evict whitelist peer
    let mut peer_store = PeerStore::default();
    let whitelist_addr = format!("/ip4/127.0.0.1/tcp/43/p2p/{}", PeerId::random().to_base58())
        .parse::<Multiaddr>()
        .unwrap();
    let mut evict_targets = vec![random_addr()];
    // prepare protected peers
    let longest_connection_time_peers_count = 5;
    let protected_peers_count = 2 * (EVICTION_PROTECT_PEERS + longest_connection_time_peers_count);
    let mut peers_registry = PeerRegistry::new(
        (protected_peers_count) as u32,
        3,
        false,
        vec![whitelist_addr],
        true,
    );
    // prepare all peers
    for session_id in 0..protected_peers_count {
        assert!(
            peers_registry
                .accept_peer(
                    random_addr(),
                    session_id.into(),
                    RawSessionType::Inbound,
                    &mut peer_store,
                )
                .is_ok()
        );
    }
    let peers: Vec<_> = {
        peers_registry
            .peers()
            .values()
            .map(|peer| peer.connected_addr.clone())
            .collect()
    };

    let mut peers_iter = peers.iter();
    // lowest ping peers
    for _ in 0..EVICTION_PROTECT_PEERS {
        let peer_addr = peers_iter.next().unwrap();
        let peer_id = extract_peer_id(peer_addr).unwrap();
        let session_id = peers_registry
            .get_key_by_peer_id(&peer_id)
            .expect("get_key_by_peer_id failed");
        if let Some(peer) = peers_registry.get_peer_mut(session_id) {
            peer.ping_rtt = Some(Duration::from_secs(0));
        };
    }

    // to prevent time error, we set now to 10ago.
    let now = Instant::now() - Duration::from_secs(10);
    // peers which most recently sent messages
    for _ in 0..EVICTION_PROTECT_PEERS {
        let peer_addr = peers_iter.next().unwrap();
        let peer_id = extract_peer_id(peer_addr).unwrap();
        let session_id = peers_registry
            .get_key_by_peer_id(&peer_id)
            .expect("get_key_by_peer_id failed");
        if let Some(peer) = peers_registry.get_peer_mut(session_id) {
            peer.last_ping_protocol_message_received_at = Some(now + Duration::from_secs(10));
        };
    }
    // protect half peers which have the longest connection time
    for _ in 0..longest_connection_time_peers_count {
        let peer_addr = peers_iter.next().unwrap();
        let peer_id = extract_peer_id(peer_addr).unwrap();
        let session_id = peers_registry
            .get_key_by_peer_id(&peer_id)
            .expect("get_key_by_peer_id failed");
        if let Some(peer) = peers_registry.get_peer_mut(session_id) {
            peer.connected_time = now - Duration::from_secs(10);
        };
    }
    // these peers will not be protect, we add them to evict_targets
    for _ in 0..longest_connection_time_peers_count {
        let peer_addr = peers_iter.next().unwrap();
        let peer_id = extract_peer_id(peer_addr).unwrap();
        evict_targets.push(peer_addr.to_owned());
        let session_id = peers_registry
            .get_key_by_peer_id(&peer_id)
            .expect("get_key_by_peer_id failed");
        if let Some(peer) = peers_registry.get_peer_mut(session_id) {
            peer.connected_time = now - Duration::from_secs(10);
        };
    }

    peers_registry
        .accept_peer(
            random_addr(),
            2000.into(),
            RawSessionType::Inbound,
            &mut peer_store,
        )
        .expect("accept");
    let len_after_eviction = evict_targets
        .iter()
        .filter_map(|peer_addr| {
            peers_registry.get_key_by_peer_id(&extract_peer_id(peer_addr).unwrap())
        })
        .count();
    // should evict from one of evict_targets
    assert_eq!(len_after_eviction, evict_targets.len() - 1);
}

#[test]
fn test_feeler_session_binding_and_expiration() {
    use crate::Flags;

    let peer_store = PeerStore::default();
    let mut reg = PeerRegistry::new(5, 5, false, vec![], false);
    let peer_id = PeerId::random();
    let dialed_addr: Multiaddr = format!("/ip4/8.8.8.8/tcp/8115/ws/p2p/{}", peer_id.to_base58())
        .parse()
        .unwrap();
    let wrong_socket_same_peer: Multiaddr =
        format!("/ip4/1.1.1.1/tcp/9999/p2p/{}", peer_id.to_base58())
            .parse()
            .unwrap();
    let same_base_addr: Multiaddr = format!("/ip4/8.8.8.8/tcp/8115/p2p/{}", peer_id.to_base58())
        .parse()
        .unwrap();

    reg.add_feeler(&dialed_addr);
    assert!(reg.is_feeler(&dialed_addr));
    assert!(!reg.is_known_session(2.into()));

    // A session from a different socket address with the same PeerId must not bind to the feeler.
    assert!(!reg.open_feeler_session(1.into(), &wrong_socket_same_peer, &peer_store));
    assert!(reg.is_feeler(&dialed_addr));

    // Matching base socket address + PeerId binds cleanly to session 2, and a second session cannot steal it.
    assert!(reg.open_feeler_session(2.into(), &same_base_addr, &peer_store));
    assert!(reg.is_known_session(2.into()));
    assert!(!reg.open_feeler_session(3.into(), &same_base_addr, &peer_store));

    // Calling add_feeler again must not overwrite an active feeler session.
    reg.add_feeler(&wrong_socket_same_peer);
    assert!(reg.is_known_session(2.into()));
    assert_eq!(
        reg.feeler_flags_for_session(2.into(), &same_base_addr),
        Some(Flags::COMPATIBILITY)
    );

    // Session-scoped flag updates/reads ignore unrelated session IDs.
    assert!(!reg.change_feeler_flags_for_session(1.into(), &same_base_addr, Flags::SYNC));
    assert_eq!(
        reg.feeler_flags_for_session(1.into(), &same_base_addr),
        None
    );
    assert!(reg.change_feeler_flags_for_session(2.into(), &same_base_addr, Flags::SYNC));
    assert_eq!(
        reg.feeler_flags_for_session(2.into(), &same_base_addr),
        Some(Flags::SYNC)
    );

    // Failed pending dial cleanup and unrelated session closes must not drop the bound active feeler.
    reg.remove_pending_feeler(&dialed_addr);
    assert!(!reg.remove_feeler_session(1.into()));
    assert!(reg.is_feeler(&dialed_addr));

    // Active feeler sessions are reported once their timeout elapses.
    let future = Instant::now() + Duration::from_secs(60);
    assert_eq!(
        reg.expired_feeler_sessions(future, Duration::from_secs(10)),
        vec![2.into()]
    );

    // Closing the bound session clears the feeler entry.
    assert!(reg.remove_feeler_session(2.into()));
    assert!(!reg.is_feeler(&dialed_addr));
}

#[test]
fn test_feeler_ban_target_dns_matching_and_pending_expiration() {
    use crate::peer_registry::BanTarget;

    let whitelisted_peer_id = PeerId::random();
    let whitelisted_addr: Multiaddr = format!(
        "/ip4/8.8.4.4/tcp/8115/p2p/{}",
        whitelisted_peer_id.to_base58()
    )
    .parse()
    .unwrap();
    let normal_peer_id = PeerId::random();
    let normal_addr: Multiaddr =
        format!("/ip4/8.8.8.8/tcp/8115/p2p/{}", normal_peer_id.to_base58())
            .parse()
            .unwrap();
    let dns_peer_id = PeerId::random();
    let dns_addr: Multiaddr = format!(
        "/dns4/bootnode.example.com/tcp/8115/p2p/{}",
        dns_peer_id.to_base58()
    )
    .parse()
    .unwrap();
    let dns_resolved_wrong_port: Multiaddr =
        format!("/ip4/203.0.113.10/tcp/9999/p2p/{}", dns_peer_id.to_base58())
            .parse()
            .unwrap();
    let dns_resolved_addr: Multiaddr =
        format!("/ip4/203.0.113.10/tcp/8115/p2p/{}", dns_peer_id.to_base58())
            .parse()
            .unwrap();
    let pending_peer_id = PeerId::random();
    let pending_addr: Multiaddr =
        format!("/ip4/9.9.9.9/tcp/8115/p2p/{}", pending_peer_id.to_base58())
            .parse()
            .unwrap();

    let mut peer_store = PeerStore::default();
    let mut reg = PeerRegistry::new(5, 5, false, vec![whitelisted_addr.clone()], false);
    reg.add_feeler(&whitelisted_addr);
    reg.add_feeler(&normal_addr);
    reg.add_feeler(&dns_addr);
    reg.add_feeler(&pending_addr);

    // Pending feelers are not yet bound to any session ID.
    assert_eq!(reg.take_ban_target(10.into()), BanTarget::Unregistered);

    // Post-resolution DNS dial failure (emitted with resolved IP on the same port) clears pending feeler;
    // a mismatched port leaves it intact.
    reg.remove_pending_feeler(&dns_resolved_wrong_port);
    assert!(reg.is_feeler(&dns_addr));
    reg.remove_pending_feeler(&dns_resolved_addr);
    assert!(!reg.is_feeler(&dns_addr));

    // Re-add DNS feeler to test open_feeler_session matching.
    reg.add_feeler(&dns_addr);

    // DNS feeler rejects mismatched port, accepts resolved IP on the same port.
    assert!(!reg.open_feeler_session(12.into(), &dns_resolved_wrong_port, &peer_store));
    assert!(reg.open_feeler_session(12.into(), &dns_resolved_addr, &peer_store));

    assert!(reg.open_feeler_session(10.into(), &whitelisted_addr, &peer_store));
    assert!(reg.open_feeler_session(11.into(), &normal_addr, &peer_store));

    // Regular peer returns BanTarget::Peer.
    let regular_addr = random_addr();
    reg.accept_peer(
        regular_addr.clone(),
        13.into(),
        RawSessionType::Inbound,
        &mut peer_store,
    )
    .expect("accept regular peer");
    assert!(reg.is_known_session(13.into()));
    assert_eq!(
        reg.take_ban_target(13.into()),
        BanTarget::Peer(regular_addr)
    );
    assert!(!reg.is_known_session(13.into()));

    // Whitelisted active feeler is skipped (and remains present); non-whitelisted feelers are removed and returned.
    assert_eq!(reg.take_ban_target(10.into()), BanTarget::Whitelisted);
    assert!(reg.is_feeler(&whitelisted_addr));

    assert_eq!(
        reg.take_ban_target(11.into()),
        BanTarget::Feeler(normal_addr.clone())
    );
    assert!(!reg.is_feeler(&normal_addr));

    assert_eq!(
        reg.take_ban_target(12.into()),
        BanTarget::Feeler(dns_resolved_addr.clone())
    );
    assert!(!reg.is_feeler(&dns_addr));

    // Not yet expired: pending feeler remains intact.
    assert!(
        reg.remove_expired_pending_feelers(Instant::now(), Duration::from_secs(300))
            .is_empty()
    );
    assert!(reg.is_feeler(&pending_addr));

    // Once timeout elapses, only the unopened pending feeler is pruned; active feelers stay.
    let future = Instant::now() + Duration::from_secs(301);
    assert_eq!(
        reg.remove_expired_pending_feelers(future, Duration::from_secs(300)),
        vec![pending_peer_id]
    );
    assert!(!reg.is_feeler(&pending_addr));
    assert!(reg.is_feeler(&whitelisted_addr));
}

#[test]
fn test_feeler_enforces_whitelist_only_and_ban_list() {
    let whitelisted_peer_id = PeerId::random();
    let whitelisted_addr: Multiaddr = format!(
        "/ip4/8.8.4.4/tcp/8115/p2p/{}",
        whitelisted_peer_id.to_base58()
    )
    .parse()
    .unwrap();
    let non_whitelisted_peer_id = PeerId::random();
    let non_whitelisted_addr: Multiaddr = format!(
        "/ip4/8.8.8.8/tcp/8115/p2p/{}",
        non_whitelisted_peer_id.to_base58()
    )
    .parse()
    .unwrap();

    // 1. Under whitelist_only = true, non-whitelisted feelers are rejected on both try_add_feeler and open_feeler_session.
    let mut peer_store = PeerStore::default();
    let mut wl_reg = PeerRegistry::new(5, 5, true, vec![whitelisted_addr.clone()], false);
    assert!(!wl_reg.try_add_feeler(&non_whitelisted_addr));
    wl_reg.add_feeler(&non_whitelisted_addr);
    assert!(!wl_reg.open_feeler_session(1.into(), &non_whitelisted_addr, &peer_store));
    assert!(!wl_reg.is_feeler(&non_whitelisted_addr));

    // Whitelisted peer is still allowed even if its IP is in the ban_list (matching accept_peer).
    peer_store.ban_addr(&whitelisted_addr, 60_000, "test ban".into());
    assert!(wl_reg.try_add_feeler(&whitelisted_addr));
    assert!(wl_reg.open_feeler_session(2.into(), &whitelisted_addr, &peer_store));
    assert!(wl_reg.is_known_session(2.into()));

    // 2. Under whitelist_only = false, a non-whitelisted pending feeler banned in-flight is rejected and cleared.
    let mut open_reg = PeerRegistry::new(5, 5, false, vec![], false);
    assert!(open_reg.try_add_feeler(&non_whitelisted_addr));
    // Duplicate try_add_feeler for the same PeerId is rejected.
    assert!(!open_reg.try_add_feeler(&non_whitelisted_addr));
    peer_store.ban_addr(&non_whitelisted_addr, 60_000, "in-flight ban".into());
    assert!(!open_reg.open_feeler_session(3.into(), &non_whitelisted_addr, &peer_store));
    assert!(!open_reg.is_feeler(&non_whitelisted_addr));
    assert!(!open_reg.is_known_session(3.into()));
}
