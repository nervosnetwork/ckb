use super::{
    Callback, IdentifyProtocol, is_allowed_remote_addr, is_identify_timeout_due,
    is_observed_addr_allowed, protocol::IdentifyMessage,
};
use crate::{SupportProtocols, protocols::MAX_TLS_DOMAIN_LEN};
use ckb_systemtime::{Duration, Instant};
use p2p::multiaddr::{Multiaddr, Protocol};
use std::borrow::Cow;

impl<T: Callback> IdentifyProtocol<T> {
    pub fn global_ip_only(mut self, only: bool) -> Self {
        self.global_ip_only = only;
        self
    }
}

#[test]
fn test_identify_timeout_boundary_uses_the_supplied_clock_snapshot() {
    let connected_at = Instant::now();
    let timeout = Duration::from_secs(8);

    assert!(!is_identify_timeout_due(
        false,
        connected_at,
        timeout,
        connected_at + timeout - Duration::from_nanos(1)
    ));
    assert!(is_identify_timeout_due(
        false,
        connected_at,
        timeout,
        connected_at + timeout
    ));
    assert!(!is_identify_timeout_due(
        true,
        connected_at,
        timeout,
        connected_at + timeout
    ));
}

#[test]
fn test_identify_zero_timeout_is_due_immediately_only_for_pending_peers() {
    let now = Instant::now();

    assert!(is_identify_timeout_due(false, now, Duration::ZERO, now));
    assert!(!is_identify_timeout_due(true, now, Duration::ZERO, now));
}

#[test]
fn test_identify_timeout_is_not_due_before_connection() {
    let now = Instant::now();
    let connected_at = now + Duration::from_nanos(1);

    assert!(!is_identify_timeout_due(
        false,
        connected_at,
        Duration::ZERO,
        now
    ));
}

#[test]
fn test_identify_received_peer_stays_exempt_after_deadline() {
    let connected_at = Instant::now();
    let timeout = Duration::from_secs(8);
    let now = connected_at + timeout + Duration::from_secs(60);

    assert!(!is_identify_timeout_due(true, connected_at, timeout, now));
}

#[test]
fn test_identify_observed_addr_allowed_by_policy() {
    let global: Multiaddr = "/ip4/8.8.8.8/tcp/8115".parse().unwrap();
    let global_ws: Multiaddr = "/ip4/8.8.8.8/tcp/8115/ws".parse().unwrap();
    let loopback: Multiaddr = "/ip4/127.0.0.1/tcp/8115".parse().unwrap();
    let private: Multiaddr = "/ip4/192.168.1.1/tcp/8115".parse().unwrap();
    let dns: Multiaddr = "/dns4/example.com/tcp/8115".parse().unwrap();
    let mixed_dns: Multiaddr = "/ip4/8.8.8.8/tcp/8115/dns4/localhost/tcp/8116"
        .parse()
        .unwrap();
    let tls_domain: Multiaddr = "/ip4/8.8.8.8/tcp/8115/tls/example.com".parse().unwrap();
    let mut tls_empty = global.clone();
    tls_empty.push(Protocol::Tls(Cow::Borrowed("")));
    let mut tls_padded = global.clone();
    tls_padded.push(Protocol::Tls(Cow::Owned("a".repeat(1950))));

    assert!(!is_observed_addr_allowed(&mixed_dns, true));
    assert!(!is_observed_addr_allowed(&mixed_dns, false));
    assert!(!is_observed_addr_allowed(&tls_domain, true));
    assert!(!is_observed_addr_allowed(&tls_domain, false));
    assert!(!is_observed_addr_allowed(&tls_empty, true));
    assert!(!is_observed_addr_allowed(&tls_empty, false));
    assert!(!is_observed_addr_allowed(&tls_padded, true));
    assert!(!is_observed_addr_allowed(&tls_padded, false));

    assert!(is_observed_addr_allowed(&global, true));
    assert!(is_observed_addr_allowed(&global_ws, true));
    assert!(!is_observed_addr_allowed(&loopback, true));
    assert!(!is_observed_addr_allowed(&private, true));
    assert!(!is_observed_addr_allowed(&dns, true));
    let mapped_global: Multiaddr = "/ip6/::ffff:8.8.8.8/tcp/8115".parse().unwrap();
    let mapped_private: Multiaddr = "/ip6/::ffff:192.168.1.1/tcp/8115".parse().unwrap();
    let mapped_loopback: Multiaddr = "/ip6/::ffff:127.0.0.1/tcp/8115".parse().unwrap();
    assert!(is_observed_addr_allowed(&mapped_global, true));
    assert!(!is_observed_addr_allowed(&mapped_private, true));
    assert!(!is_observed_addr_allowed(&mapped_loopback, true));
    assert!(is_allowed_remote_addr(&mapped_global, true));
    assert!(!is_allowed_remote_addr(&mapped_private, true));
    assert!(!is_allowed_remote_addr(&mapped_loopback, true));

    assert!(is_observed_addr_allowed(&loopback, false));
    assert!(is_observed_addr_allowed(&private, false));
    assert!(!is_observed_addr_allowed(&dns, false));
}

#[test]
fn test_identify_message_encode_within_limit() {
    let max_frame_length = SupportProtocols::Identify.max_frame_length();
    let observed_addr: Multiaddr = "/ip4/8.8.8.8/tcp/8115".parse().unwrap();
    let identify_payload = vec![0x42u8; 80];
    let peer_id = crate::PeerId::random().to_base58();

    // 10 valid-length /tls/<253B> entries (~310B each) exceed 2048B in aggregate;
    // encoding truncates listen_addrs so the frame stays within 2048B.
    let listen_addrs: Vec<Multiaddr> = (1..=10)
        .map(|i| {
            let domain = format!("{:0>width$}", i, width = MAX_TLS_DOMAIN_LEN);
            format!("/ip4/8.8.8.{i}/tcp/8115/tls/{domain}/p2p/{peer_id}")
                .parse()
                .unwrap()
        })
        .collect();
    let compact_addr: Multiaddr = format!("/ip4/1.1.1.1/tcp/8115/p2p/{peer_id}")
        .parse()
        .unwrap();

    let encoded = IdentifyMessage::new(listen_addrs, observed_addr.clone(), &identify_payload)
        .encode_within_limit(max_frame_length)
        .expect("encode IdentifyMessage within limit");
    assert!(
        encoded.len() <= max_frame_length,
        "encoded IdentifyMessage ({} bytes) exceeded frame limit ({max_frame_length})",
        encoded.len()
    );
    let decoded = IdentifyMessage::decode(&encoded).expect("decode IdentifyMessage");
    assert_eq!(decoded.observed_addr, observed_addr);
    assert_eq!(decoded.identify, identify_payload.as_slice());
    assert!(
        !decoded.listen_addrs.is_empty() && decoded.listen_addrs.len() < 10,
        "expected oversized listen_addrs to be truncated to fit budget, got {}",
        decoded.listen_addrs.len()
    );

    // Even if an oversized ~1960B address appears first, it is skipped while a
    // smaller trailing address that fits in the remaining budget is still packed.
    let mut huge_addr: Multiaddr = "/ip4/1.1.1.1/tcp/8115".parse().unwrap();
    huge_addr.push(Protocol::Tls(Cow::Owned("a".repeat(1960))));
    let encoded = IdentifyMessage::new(
        vec![huge_addr, compact_addr.clone()],
        observed_addr.clone(),
        &identify_payload,
    )
    .encode_within_limit(max_frame_length)
    .expect("encode IdentifyMessage within limit");
    assert!(encoded.len() <= max_frame_length);
    let decoded = IdentifyMessage::decode(&encoded).expect("decode IdentifyMessage");
    assert_eq!(decoded.listen_addrs, vec![compact_addr]);

    // If the fixed base (header + observed_addr + identify) itself exceeds
    // max_frame_length, encode_within_limit returns Err(min_len) rather than an
    // oversized frame.
    let oversized_identify = vec![0x42u8; max_frame_length];
    let err_len = IdentifyMessage::new(Vec::new(), observed_addr, &oversized_identify)
        .encode_within_limit(max_frame_length)
        .expect_err("oversized base IdentifyMessage should return Err");
    assert!(err_len > max_frame_length);
}
