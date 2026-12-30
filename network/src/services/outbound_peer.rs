use crate::{
    NetworkState,
    network::{TransportType, find_type},
    peer_store::{PeerStore, types::AddrInfo},
};
use ckb_logger::trace;
use ckb_systemtime::unix_time_as_millis;
use futures::{Future, StreamExt};
use p2p::runtime::{Interval, MissedTickBehavior};
use p2p::{
    multiaddr::{Multiaddr, Protocol},
    secio::PeerId,
    service::ServiceControl,
    utils::extract_peer_id,
};
use rand::prelude::IteratorRandom;
use std::{
    collections::HashSet,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

const FEELER_CONNECTION_COUNT: usize = 10;

/// Ensure that the outbound of the current node reaches the expected upper limit as much as possible
/// Periodically detect and verify data in the peer store
/// Keep the whitelist nodes connected as much as possible
/// Periodically detection finds that the observed addresses are all valid
///
/// A single service instance handles all dialable transports. The dial budget
/// of each tick (outbound slots, feeler count) is shared across transports so
/// that enabling additional transports (e.g. QUIC) does not multiply the
/// number of dial attempts.
pub struct OutboundPeerService {
    network_state: Arc<NetworkState>,
    p2p_control: ServiceControl,
    interval: Option<Interval>,
    try_connect_interval: Duration,
    try_identify_count: u8,
    /// Transports this node can dial, primary transport first.
    transport_types: Vec<TransportType>,
    update_outbound_connected_count: u8,
}

impl OutboundPeerService {
    pub fn new(
        network_state: Arc<NetworkState>,
        p2p_control: ServiceControl,
        try_connect_interval: Duration,
        transport_types: Vec<TransportType>,
    ) -> Self {
        debug_assert!(!transport_types.is_empty());
        OutboundPeerService {
            network_state,
            p2p_control,
            interval: None,
            try_connect_interval,
            try_identify_count: 0,
            update_outbound_connected_count: 0,
            transport_types,
        }
    }

    fn primary_transport_type(&self) -> TransportType {
        self.transport_types
            .first()
            .copied()
            .unwrap_or(TransportType::Tcp)
    }

    /// Whether the given peer address is dialable by the given transport.
    ///
    /// A QUIC address always carries an explicit `quic-v1` protocol component,
    /// so all TCP-based transports (TCP/WS/WSS) explicitly exclude QUIC
    /// addresses. For QUIC itself, only addresses accepted by Tentacle's QUIC
    /// dialer (`/ip4/.../udp/.../quic-v1` and `/ip6/.../udp/.../quic-v1`) are
    /// matched; DNS-based QUIC addresses are excluded until DNS resolution for
    /// QUIC is supported.
    fn addr_matches_transport(transport_type: TransportType, peer_addr: &AddrInfo) -> bool {
        let is_quic = peer_addr.addr.iter().any(|p| matches!(p, Protocol::QuicV1));
        match transport_type {
            TransportType::Tcp => !is_quic,
            TransportType::Ws => {
                !is_quic
                    && peer_addr.addr.iter().any(|p| {
                        matches!(p, Protocol::Dns4(_) | Protocol::Dns6(_) | Protocol::Tcp(_))
                    })
            }
            TransportType::Wss => {
                !is_quic
                    && peer_addr
                        .addr
                        .iter()
                        .any(|p| matches!(p, Protocol::Dns4(_) | Protocol::Dns6(_)))
            }
            TransportType::QuicV1 => {
                #[cfg(not(target_family = "wasm"))]
                {
                    p2p::quic::endpoint::parse_quic_multiaddr(&peer_addr.addr).is_ok()
                }
                #[cfg(target_family = "wasm")]
                {
                    let _ = is_quic;
                    false
                }
            }
        }
    }

    /// Complete a bare peer address with the transport-specific protocol
    /// component so that p2p dials it over the intended transport. QUIC and TCP
    /// addresses already carry their transport information, so nothing is added.
    fn complete_dial_addr(transport_type: TransportType, mut addr: Multiaddr) -> Multiaddr {
        match transport_type {
            TransportType::Tcp | TransportType::QuicV1 => (),
            TransportType::Ws => addr.push(Protocol::Ws),
            TransportType::Wss => addr.push(Protocol::Wss),
        }
        addr
    }

    /// Complete a configured (bootnode / whitelist) address with the primary
    /// transport suffix when it does not already specify an explicit transport
    /// (`quic-v1`, `ws`, `wss`, or `onion3`).
    fn complete_configured_addr(primary: TransportType, addr: Multiaddr) -> Multiaddr {
        if addr.iter().any(|p| {
            matches!(
                p,
                Protocol::QuicV1 | Protocol::Ws | Protocol::Wss | Protocol::Onion3(_)
            )
        }) {
            addr
        } else {
            Self::complete_dial_addr(primary, addr)
        }
    }

    /// Fetch up to `count` addresses from the peer store, sharing the budget
    /// across all dialable transports (primary transport first). Returns
    /// `(store_addr, dial_addr)` pairs without marking them tried yet; callers
    /// must charge a retry only for addresses accepted by `NetworkState::try_dial`.
    fn fetch_dial_addrs<F>(&self, count: usize, mut fetch: F) -> Vec<(Multiaddr, Multiaddr)>
    where
        F: FnMut(
            &mut PeerStore,
            usize,
            TransportType,
            &HashSet<Multiaddr>,
            &HashSet<PeerId>,
        ) -> Vec<AddrInfo>,
    {
        let mut remain = count;
        let mut addrs = Vec::with_capacity(count);
        let mut seen_addrs: HashSet<Multiaddr> = HashSet::with_capacity(count);
        let mut seen_peer_ids: HashSet<PeerId> = HashSet::with_capacity(count);
        for &transport_type in &self.transport_types {
            if remain == 0 {
                break;
            }
            let paddrs = self.network_state.with_peer_store_mut(|peer_store| {
                fetch(
                    peer_store,
                    remain,
                    transport_type,
                    &seen_addrs,
                    &seen_peer_ids,
                )
            });
            remain = remain.saturating_sub(paddrs.len());
            for info in paddrs {
                seen_addrs.insert(info.addr.clone());
                if let Some(peer_id) = extract_peer_id(&info.addr) {
                    seen_peer_ids.insert(peer_id);
                }
                let dial_addr = Self::complete_dial_addr(transport_type, info.addr.clone());
                addrs.push((info.addr, dial_addr));
            }
        }
        addrs
    }

    fn mark_addrs_tried(&self, addrs: &[Multiaddr], now_ms: u64) {
        if addrs.is_empty() {
            return;
        }
        self.network_state.with_peer_store_mut(|peer_store| {
            for addr in addrs {
                if let Some(paddr) = peer_store.mut_addr_manager().get_mut(addr) {
                    paddr.mark_tried(now_ms);
                }
            }
        });
    }

    #[cfg_attr(test, allow(dead_code))]
    pub(crate) fn dial_feeler(&mut self) {
        let now_ms = unix_time_as_millis();
        let attempt_addrs = self.fetch_dial_addrs(
            FEELER_CONNECTION_COUNT,
            |peer_store, count, transport_type, seen_addrs, seen_peer_ids| {
                peer_store.fetch_addrs_to_feeler(count, |peer_addr: &AddrInfo| {
                    !seen_addrs.contains(&peer_addr.addr)
                        && extract_peer_id(&peer_addr.addr)
                            .is_none_or(|peer_id| !seen_peer_ids.contains(&peer_id))
                        && Self::addr_matches_transport(transport_type, peer_addr)
                })
            },
        );

        trace!(
            "feeler dial count={}, attempt_addrs: {:?}",
            attempt_addrs.len(),
            attempt_addrs,
        );

        let mut tried_addrs = Vec::new();
        for (store_addr, dial_addr) in attempt_addrs {
            if self
                .network_state
                .try_dial(&self.p2p_control, dial_addr, true)
            {
                tried_addrs.push(store_addr);
            }
        }
        self.mark_addrs_tried(&tried_addrs, now_ms);
    }

    #[cfg_attr(test, allow(dead_code))]
    pub(crate) fn try_dial_peers(&mut self) {
        let status = self.network_state.connection_status();
        let count = status
            .max_outbound
            .saturating_sub(status.non_whitelist_outbound) as usize;
        if count == 0 {
            self.try_identify_count = 0;
            return;
        }
        self.try_identify_count += 1;

        let now_ms = unix_time_as_millis();
        let required_flags = self.network_state.required_flags;
        let primary = self.primary_transport_type();
        let proxy_enabled = self.network_state.config.proxy.proxy_url.is_some();
        let fetch = |peer_store: &mut PeerStore,
                     number: usize,
                     transport_type: TransportType,
                     seen_addrs: &HashSet<Multiaddr>,
                     seen_peer_ids: &HashSet<PeerId>| {
            peer_store.fetch_addrs_to_attempt(number, required_flags, |peer_addr: &AddrInfo| {
                !seen_addrs.contains(&peer_addr.addr)
                    && extract_peer_id(&peer_addr.addr)
                        .is_none_or(|peer_id| !seen_peer_ids.contains(&peer_id))
                    && Self::addr_matches_transport(transport_type, peer_addr)
            })
        };

        let peers: Vec<(Option<Multiaddr>, Multiaddr)> = if self.try_identify_count > 3 {
            self.try_identify_count = 0;
            let bootnodes: Vec<Multiaddr> = self
                .network_state
                .bootnodes
                .iter()
                .filter(|addr| !proxy_enabled || !matches!(find_type(addr), TransportType::QuicV1))
                .cloned()
                .map(|addr| Self::complete_configured_addr(primary, addr))
                .collect();
            let len = bootnodes.len();
            if len < count {
                let mut peers: Vec<(Option<Multiaddr>, Multiaddr)> = self
                    .fetch_dial_addrs(count - len, fetch)
                    .into_iter()
                    .map(|(store_addr, dial_addr)| (Some(store_addr), dial_addr))
                    .collect();
                peers.extend(bootnodes.into_iter().map(|addr| (None, addr)));
                peers
            } else {
                bootnodes
                    .into_iter()
                    .choose_multiple(&mut rand::thread_rng(), count)
                    .into_iter()
                    .map(|addr| (None, addr))
                    .collect()
            }
        } else {
            self.fetch_dial_addrs(count, fetch)
                .into_iter()
                .map(|(store_addr, dial_addr)| (Some(store_addr), dial_addr))
                .collect()
        };

        trace!(
            "identify dial count={}, attempt_peers: {:?}",
            peers.len(),
            peers
        );

        let mut tried_addrs = Vec::new();
        for (store_addr, dial_addr) in peers {
            if self
                .network_state
                .try_dial(&self.p2p_control, dial_addr, false)
                && let Some(store_addr) = store_addr
            {
                tried_addrs.push(store_addr);
            }
        }
        self.mark_addrs_tried(&tried_addrs, now_ms);
    }

    fn try_dial_whitelist(&self) {
        // Whitelist addresses already determine their own transport (a QUIC
        // whitelist address carries `/quic-v1`, a WSS one carries `/wss`, ...);
        // only bare TCP addresses need completion for WS/WSS-primary nodes.
        // Dial each address exactly once to avoid duplicate dial attempts.
        let primary = self.primary_transport_type();
        for addr in self.network_state.config.whitelist_peers() {
            let addr = Self::complete_configured_addr(primary, addr);
            self.network_state.dial_identify(&self.p2p_control, addr);
        }
    }

    fn update_outbound_connected_ms(&mut self) {
        if self.update_outbound_connected_count > 10 {
            let connected_outbounds: Vec<p2p::multiaddr::Multiaddr> =
                self.network_state.with_peer_registry(|re| {
                    re.peers()
                        .values()
                        .filter_map(|p| {
                            if p.is_outbound() {
                                Some(p.connected_addr.clone())
                            } else {
                                None
                            }
                        })
                        .collect()
                });

            self.network_state.with_peer_store_mut(|p| {
                for addr in connected_outbounds {
                    p.update_outbound_addr_last_connected_ms(addr)
                }
            });
            self.update_outbound_connected_count = 0;
        } else {
            self.update_outbound_connected_count += 1;
        }
    }
}

impl Future for OutboundPeerService {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.interval.is_none() {
            self.interval = {
                let mut interval =
                    Interval::new_at(self.try_connect_interval, self.try_connect_interval);
                // The outbound service does not need to urgently compensate for the missed wake,
                // just skip behavior is enough
                interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
                Some(interval)
            }
        }
        while self
            .interval
            .as_mut()
            .unwrap()
            .poll_next_unpin(cx)
            .is_ready()
        {
            // keep whitelist peer on connected
            self.try_dial_whitelist();
            // ensure feeler work at any time
            self.dial_feeler();
            // keep outbound peer is enough
            self.try_dial_peers();
            // Keep connected nodes up to date in the peer store
            self.update_outbound_connected_ms();
        }
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::{AddrInfo, OutboundPeerService, TransportType};
    use p2p::{multiaddr::Multiaddr, secio::PeerId};

    fn addr_info(addr: &str) -> AddrInfo {
        AddrInfo::new(addr.parse().unwrap(), 0, 0, 0)
    }

    #[test]
    fn transport_matching() {
        let peer_id = PeerId::random().to_base58();
        let tcp = addr_info("/ip4/127.0.0.1/tcp/8115");
        let dns_tcp = addr_info("/dns4/example.com/tcp/8115");
        let quic_v4 = addr_info(&format!("/ip4/127.0.0.1/udp/8115/quic-v1/p2p/{peer_id}"));
        let quic_v6 = addr_info(&format!("/ip6/::1/udp/8115/quic-v1/p2p/{peer_id}"));
        let dns_quic = addr_info(&format!("/dns4/example.com/udp/8115/quic-v1/p2p/{peer_id}"));

        let matches = OutboundPeerService::addr_matches_transport;

        assert!(matches(TransportType::Tcp, &tcp));
        assert!(matches(TransportType::Ws, &tcp));
        assert!(!matches(TransportType::QuicV1, &tcp));

        #[cfg(not(target_family = "wasm"))]
        for quic in [&quic_v4, &quic_v6] {
            assert!(matches(TransportType::QuicV1, quic));
            assert!(!matches(TransportType::Tcp, quic));
            assert!(!matches(TransportType::Ws, quic));
            assert!(!matches(TransportType::Wss, quic));
            let dial_addr =
                OutboundPeerService::complete_dial_addr(TransportType::QuicV1, quic.addr.clone());
            assert!(
                p2p::quic::endpoint::parse_quic_multiaddr(&dial_addr).is_ok(),
                "matched QUIC address must be accepted by tentacle's QUIC dialer: {dial_addr}"
            );
        }

        // DNS-based QUIC addresses are not supported by tentacle's QUIC dialer
        // yet, so they must be excluded from QUIC scheduling and never matched
        // by TCP/WS/WSS either.
        assert!(!matches(TransportType::QuicV1, &dns_quic));
        assert!(!matches(TransportType::Tcp, &dns_quic));
        assert!(!matches(TransportType::Ws, &dns_quic));
        assert!(!matches(TransportType::Wss, &dns_quic));

        assert!(matches(TransportType::Ws, &dns_tcp));
        assert!(matches(TransportType::Wss, &dns_tcp));
    }

    #[test]
    fn complete_dial_addr_keeps_quic_untouched() {
        let quic: Multiaddr = "/ip4/127.0.0.1/udp/8115/quic-v1".parse().unwrap();
        assert_eq!(
            OutboundPeerService::complete_dial_addr(TransportType::QuicV1, quic.clone()),
            quic
        );

        let tcp: Multiaddr = "/ip4/127.0.0.1/tcp/8115".parse().unwrap();
        let ws: Multiaddr = "/ip4/127.0.0.1/tcp/8115/ws".parse().unwrap();
        assert_eq!(
            OutboundPeerService::complete_dial_addr(TransportType::Ws, tcp),
            ws
        );
    }

    #[test]
    fn complete_configured_addr_preserves_explicit_and_completes_bare() {
        let peer_id = PeerId::random().to_base58();
        let bare: Multiaddr = format!("/dns4/example.org/tcp/443/p2p/{peer_id}")
            .parse()
            .unwrap();
        let expected_wss: Multiaddr = format!("/dns4/example.org/tcp/443/p2p/{peer_id}/wss")
            .parse()
            .unwrap();
        let expected_ws: Multiaddr = format!("/dns4/example.org/tcp/443/p2p/{peer_id}/ws")
            .parse()
            .unwrap();

        assert_eq!(
            OutboundPeerService::complete_configured_addr(TransportType::Wss, bare.clone()),
            expected_wss
        );
        assert_eq!(
            OutboundPeerService::complete_configured_addr(TransportType::Ws, bare.clone()),
            expected_ws
        );
        assert_eq!(
            OutboundPeerService::complete_configured_addr(TransportType::Tcp, bare.clone()),
            bare
        );

        // Explicit transport suffixes must not be duplicated or overwritten.
        let explicit_wss: Multiaddr = format!("/dns4/example.org/tcp/443/wss/p2p/{peer_id}")
            .parse()
            .unwrap();
        let explicit_quic: Multiaddr = format!("/ip4/127.0.0.1/udp/8115/quic-v1/p2p/{peer_id}")
            .parse()
            .unwrap();
        assert_eq!(
            OutboundPeerService::complete_configured_addr(TransportType::Wss, explicit_wss.clone()),
            explicit_wss
        );
        assert_eq!(
            OutboundPeerService::complete_configured_addr(
                TransportType::Wss,
                explicit_quic.clone()
            ),
            explicit_quic
        );
    }
}
