use super::*;
use crate::protocols::hole_punching::MAX_HOPS;
use ckb_types::packed;

#[test]
fn test_route() {
    // Simulate the entire message flow from from to to, passing through forward_a, forward_b.
    let from = PeerId::random();
    let to = PeerId::random();
    let forward_a = PeerId::random();
    let forward_b = PeerId::random();

    // empty listen addrs
    let listen_addrs = packed::AddressVec::new_builder().build();

    let init_request = init_request(&from, &to, listen_addrs.clone());

    assert_eq!(init_request.from(), from.as_bytes().into());
    assert_eq!(init_request.to(), to.as_bytes().into());
    assert_eq!(init_request.max_hops(), MAX_HOPS.into());
    // from is not in the route
    assert_eq!(
        init_request.route().as_bytes(),
        packed::BytesVec::new_builder().build().as_bytes()
    );

    // in forward_a
    let forward_request_a = forward_request(init_request.as_reader(), &forward_a);
    assert_eq!(forward_request_a.from(), from.as_bytes().into());
    assert_eq!(forward_request_a.to(), to.as_bytes().into());
    assert_eq!(forward_request_a.max_hops(), (MAX_HOPS - 1).into());
    // forward_a is in the route
    assert_eq!(
        forward_request_a.route().as_bytes(),
        packed::BytesVec::new_builder()
            .push(forward_a.as_bytes())
            .build()
            .as_bytes()
    );

    // in forward_b
    let forward_request_b = forward_request(forward_request_a.as_reader(), &forward_b);
    assert_eq!(forward_request_b.from(), from.as_bytes().into());
    assert_eq!(forward_request_b.to(), to.as_bytes().into());
    assert_eq!(forward_request_b.max_hops(), (MAX_HOPS - 2).into());
    // forward_b is in the route
    assert_eq!(
        forward_request_b.route().as_bytes(),
        packed::BytesVec::new_builder()
            .push(forward_a.as_bytes())
            .push(forward_b.as_bytes())
            .build()
            .as_bytes()
    );

    // in to
    let init_delivered = init_delivered(forward_request_b.as_reader(), listen_addrs);
    assert_eq!(init_delivered.from(), from.as_bytes().into());
    assert_eq!(init_delivered.to(), to.as_bytes().into());
    // forward_b is not in the route
    assert_eq!(
        init_delivered.route().as_bytes(),
        packed::BytesVec::new_builder()
            .push(forward_a.as_bytes())
            .build()
            .as_bytes()
    );
    // sync route is forward_b <- forward_a
    assert_eq!(
        init_delivered.sync_route().as_bytes(),
        packed::BytesVec::new_builder()
            .push(forward_b.as_bytes())
            .push(forward_a.as_bytes())
            .build()
            .as_bytes()
    );

    // now we can start to send back the delivered message to the from

    // in forward_b
    assert_eq!(
        init_delivered
            .as_reader()
            .route()
            .iter()
            .last()
            .unwrap()
            .as_slice(),
        Into::<packed::Bytes>::into(forward_a.as_bytes()).as_slice()
    );
    let forward_delivered_b = forward_delivered(init_delivered.as_reader());
    assert_eq!(forward_delivered_b.from(), from.as_bytes().into());
    assert_eq!(forward_delivered_b.to(), to.as_bytes().into());
    assert_eq!(
        forward_delivered_b.route().as_bytes(),
        packed::BytesVec::new_builder().build().as_bytes()
    );
    assert_eq!(
        forward_delivered_b.sync_route().as_bytes(),
        init_delivered.sync_route().as_bytes()
    );

    // in forward_a
    assert!(
        forward_delivered_b
            .as_reader()
            .route()
            .iter()
            .last()
            .is_none()
    );
    let forward_delivered_a = forward_delivered(forward_delivered_b.as_reader());
    assert_eq!(forward_delivered_a.from(), from.as_bytes().into());
    assert_eq!(forward_delivered_a.to(), to.as_bytes().into());
    assert_eq!(
        forward_delivered_a.route().as_bytes(),
        packed::BytesVec::new_builder().build().as_bytes()
    );
    assert_eq!(
        forward_delivered_a.sync_route().as_bytes(),
        init_delivered.sync_route().as_bytes()
    );

    // in from
    assert!(
        forward_delivered_a
            .as_reader()
            .route()
            .iter()
            .last()
            .is_none()
    );
    let init_sync = init_sync(forward_delivered_a.as_reader());
    assert_eq!(init_sync.from(), from.as_bytes().into());
    assert_eq!(init_sync.to(), to.as_bytes().into());
    assert_eq!(
        init_sync.route().as_bytes(),
        packed::BytesVec::new_builder()
            .push(forward_b.as_bytes())
            .build()
            .as_bytes()
    );

    // now we can start to send back the sync message to the to

    // in forward_a
    assert_eq!(
        init_sync
            .as_reader()
            .route()
            .iter()
            .last()
            .unwrap()
            .as_slice(),
        Into::<packed::Bytes>::into(forward_b.as_bytes()).as_slice()
    );
    let forward_sync_a = forward_sync(init_sync.as_reader());
    assert_eq!(forward_sync_a.from(), from.as_bytes().into());
    assert_eq!(forward_sync_a.to(), to.as_bytes().into());
    assert_eq!(
        forward_sync_a.route().as_bytes(),
        packed::BytesVec::new_builder().build().as_bytes()
    );

    // in forward_b
    assert!(forward_sync_a.as_reader().route().iter().last().is_none());
    let forward_sync_b = forward_sync(forward_sync_a.as_reader());
    assert_eq!(forward_sync_b.from(), from.as_bytes().into());
    assert_eq!(forward_sync_b.to(), to.as_bytes().into());
    assert_eq!(
        forward_sync_b.route().as_bytes(),
        packed::BytesVec::new_builder().build().as_bytes()
    );

    // in to
    assert!(forward_sync_b.as_reader().route().iter().last().is_none());
}

#[test]
fn traversal_addr_filter() {
    let peer_id = PeerId::random().to_base58();
    let addr = |s: &str| -> Multiaddr { format!("{s}/p2p/{peer_id}").parse().unwrap() };

    let global = [
        addr("/ip4/8.8.8.8/tcp/8115"),
        addr("/ip6/2001:4860::8888/tcp/8115"),
        addr("/ip6/::ffff:8.8.8.8/tcp/8115"),
    ];
    let local = [
        addr("/ip4/127.0.0.1/tcp/8115"),
        addr("/ip4/10.0.0.1/tcp/8115"),
        addr("/ip4/192.168.1.1/tcp/8115"),
        addr("/ip4/169.254.169.254/tcp/80"),
        addr("/ip4/0.0.0.0/tcp/8115"),
        addr("/ip6/::1/tcp/8115"),
        addr("/ip6/fe80::1/tcp/8115"),
        // IPv4-mapped forms of local addresses
        addr("/ip6/::ffff:127.0.0.1/tcp/8115"),
        addr("/ip6/::ffff:192.168.1.1/tcp/8115"),
        addr("/ip6/::ffff:169.254.169.254/tcp/80"),
    ];
    let unsupported = [
        addr("/dns4/localhost/tcp/8115"),
        // a DNS component after a global socket pair, which a redial would resolve
        addr("/ip4/8.8.8.8/tcp/8115/dns4/localhost/tcp/8116"),
        addr("/ip6/2001:4860::8888/tcp/8115/dns6/localhost/tcp/8116"),
        addr("/ip4/8.8.8.8/tcp/8115/ws"),
        "/memory/8115".parse().unwrap(),
    ];

    for a in &global {
        assert!(is_traversal_addr_allowed(a, true), "{a}");
        assert!(is_traversal_addr_allowed(a, false), "{a}");
    }
    for a in &local {
        assert!(!is_traversal_addr_allowed(a, true), "{a}");
        assert!(is_traversal_addr_allowed(a, false), "{a}");
    }
    for a in &unsupported {
        assert!(!is_traversal_addr_allowed(a, true), "{a}");
        assert!(!is_traversal_addr_allowed(a, false), "{a}");
    }

    // Raw SocketAddr dedup removes exact duplicates while keeping both IPv4-mapped IPv6
    // and native IPv4 candidates so a local IPv4 bind socket can still reuse its port.
    let selected = select_traversal_addrs(
        vec![
            addr("/ip6/::ffff:8.8.8.8/tcp/8115"),
            addr("/ip4/8.8.8.8/tcp/8115"),
            addr("/ip4/8.8.8.8/tcp/8115"),
            addr("/ip6/2001:4860::8888/tcp/8115"),
        ],
        true,
    );
    assert_eq!(selected.len(), 3);
}
