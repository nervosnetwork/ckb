use crate::{
    NetworkState,
    network::TransportType,
    peer_store::{PeerStore, types::AddrInfo},
};
use ckb_logger::trace;
use ckb_systemtime::unix_time_as_millis;
use futures::{Future, StreamExt};
use p2p::runtime::{Interval, MissedTickBehavior};
use p2p::{
    multiaddr::{Multiaddr, Protocol},
    service::ServiceControl,
};
use rand::prelude::IteratorRandom;
use std::{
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
pub struct OutboundPeerService {
    network_state: Arc<NetworkState>,
    p2p_control: ServiceControl,
    interval: Option<Interval>,
    try_connect_interval: Duration,
    try_identify_count: u8,
    transport_type: TransportType,
    update_outbound_connected_count: u8,
}

impl OutboundPeerService {
    pub fn new(
        network_state: Arc<NetworkState>,
        p2p_control: ServiceControl,
        try_connect_interval: Duration,
        transport_type: TransportType,
    ) -> Self {
        OutboundPeerService {
            network_state,
            p2p_control,
            interval: None,
            try_connect_interval,
            try_identify_count: 0,
            update_outbound_connected_count: 0,
            transport_type,
        }
    }

    fn dial_feeler(&mut self) {
        let now_ms = unix_time_as_millis();
        let filter = |peer_addr: &AddrInfo| match self.transport_type {
            TransportType::Tcp => true,
            TransportType::Ws => peer_addr
                .addr
                .iter()
                .any(|p| matches!(p, Protocol::Dns4(_) | Protocol::Dns6(_) | Protocol::Tcp(_))),
            TransportType::Wss => peer_addr
                .addr
                .iter()
                .any(|p| matches!(p, Protocol::Dns4(_) | Protocol::Dns6(_))),
        };
        let attempt_peers = self.network_state.with_peer_store_mut(|peer_store| {
            let paddrs = peer_store.fetch_addrs_to_feeler(FEELER_CONNECTION_COUNT, filter);
            for paddr in paddrs.iter() {
                // mark addr as tried
                if let Some(paddr) = peer_store.mut_addr_manager().get_mut(&paddr.addr) {
                    paddr.mark_tried(now_ms);
                }
            }
            paddrs
        });

        trace!(
            "feeler dial count={}, attempt_peers: {:?}",
            attempt_peers.len(),
            attempt_peers,
        );

        for mut addr in attempt_peers.into_iter().map(|info| info.addr) {
            self.network_state.dial_feeler(&self.p2p_control, {
                match &self.transport_type {
                    TransportType::Tcp => (),
                    TransportType::Ws => addr.push(Protocol::Ws),
                    TransportType::Wss => addr.push(Protocol::Wss),
                }
                addr
            });
        }
    }

    fn try_dial_peers(&mut self) {
        let status = self.network_state.connection_status();
        let count = status
            .max_outbound
            .saturating_sub(status.non_whitelist_outbound) as usize;
        if count == 0 {
            self.try_identify_count = 0;
            return;
        }
        self.try_identify_count += 1;

        let target = &self.network_state.required_flags;

        let filter = |peer_addr: &AddrInfo| match self.transport_type {
            TransportType::Tcp => true,
            TransportType::Ws => peer_addr
                .addr
                .iter()
                .any(|p| matches!(p, Protocol::Dns4(_) | Protocol::Dns6(_) | Protocol::Tcp(_))),
            TransportType::Wss => peer_addr
                .addr
                .iter()
                .any(|p| matches!(p, Protocol::Dns4(_) | Protocol::Dns6(_))),
        };

        let f = |peer_store: &mut PeerStore, number: usize, now_ms: u64| -> Vec<AddrInfo> {
            let paddrs = peer_store.fetch_addrs_to_attempt(number, *target, filter);
            for paddr in paddrs.iter() {
                // mark addr as tried
                if let Some(paddr) = peer_store.mut_addr_manager().get_mut(&paddr.addr) {
                    paddr.mark_tried(now_ms);
                }
            }
            paddrs
        };

        let peers: Box<dyn Iterator<Item = Multiaddr>> = if self.try_identify_count > 3 {
            self.try_identify_count = 0;
            let len = self.network_state.bootnodes.len();
            if len < count {
                let now_ms = unix_time_as_millis();
                let attempt_peers = self
                    .network_state
                    .with_peer_store_mut(|peer_store| f(peer_store, count - len, now_ms));

                Box::new(
                    attempt_peers
                        .into_iter()
                        .map(|info| info.addr)
                        .chain(self.network_state.bootnodes.iter().cloned()),
                )
            } else {
                Box::new(
                    crate::with_network_rng(|rng| {
                        self.network_state
                            .bootnodes
                            .iter()
                            .choose_multiple(rng, count)
                            .into_iter()
                            .cloned()
                            .collect::<Vec<_>>()
                    })
                    .into_iter(),
                )
            }
        } else {
            let now_ms = unix_time_as_millis();
            let attempt_peers = self
                .network_state
                .with_peer_store_mut(|peer_store| f(peer_store, count, now_ms));

            trace!(
                "identify dial count={}, attempt_peers: {:?}",
                attempt_peers.len(),
                attempt_peers,
            );

            Box::new(attempt_peers.into_iter().map(|info| info.addr))
        };

        for mut addr in peers {
            self.network_state.dial_identify(&self.p2p_control, {
                match &self.transport_type {
                    TransportType::Tcp => (),
                    TransportType::Ws => addr.push(Protocol::Ws),
                    TransportType::Wss => addr.push(Protocol::Wss),
                }
                addr
            });
        }
    }

    fn try_dial_whitelist(&self) {
        for mut addr in self.network_state.config.whitelist_peers() {
            self.network_state.dial_identify(&self.p2p_control, {
                match &self.transport_type {
                    TransportType::Tcp => (),
                    TransportType::Ws => addr.push(Protocol::Ws),
                    TransportType::Wss => addr.push(Protocol::Wss),
                }
                addr
            });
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

#[cfg(all(test, feature = "simulation", not(target_family = "wasm")))]
mod simulation_tests {
    use super::*;
    use crate::network::EventHandler;
    use std::sync::Mutex;

    fn choose_bootnodes(seed: u64) -> Vec<Multiaddr> {
        let dir = tempfile::tempdir().unwrap();
        let bootnodes = (1..=8)
            .map(|number| {
                let peer = p2p::secio::SecioKeyPair::secp256k1_raw_key([number; 32])
                    .unwrap()
                    .peer_id();
                format!("/ip4/10.0.0.{number}/tcp/8114/p2p/{}", peer.to_base58())
                    .parse()
                    .unwrap()
            })
            .collect();
        let state = Arc::new(
            NetworkState::from_config(ckb_app_config::NetworkConfig {
                path: dir.path().to_path_buf(),
                max_peers: 19,
                max_outbound_peers: 2,
                bootnodes,
                ..Default::default()
            })
            .unwrap(),
        );
        let calls = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&calls);
        state.set_simulation_dialer(move |addr, _| {
            observed.lock().unwrap().push(addr);
            Ok(())
        });
        let service = p2p::builder::ServiceBuilder::default()
            .handshake_type(state.local_private_key().clone().into())
            .build(EventHandler::new(Arc::clone(&state)));
        let control = service.control().clone().into();
        let mut outbound =
            OutboundPeerService::new(state, control, Duration::from_secs(1), TransportType::Tcp);
        outbound.try_identify_count = 3;
        crate::with_simulation_seed(seed, || outbound.try_dial_peers());
        let selected = calls.lock().unwrap().clone();
        assert_eq!(selected.len(), 2);
        selected
    }

    #[test]
    fn bootnode_selection_repeats_with_same_seed() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();
        assert_eq!(choose_bootnodes(7), choose_bootnodes(7));
    }

    #[test]
    fn public_address_selection_ignores_hash_iteration_order() {
        let select = |reverse: bool, count: usize| {
            let dir = tempfile::tempdir().unwrap();
            let state = NetworkState::from_config(ckb_app_config::NetworkConfig {
                path: dir.path().to_path_buf(),
                max_peers: 19,
                max_outbound_peers: 2,
                ..Default::default()
            })
            .unwrap();
            let mut addresses: Vec<Multiaddr> = (1..=8)
                .map(|i| format!("/ip4/10.0.0.{i}/tcp/8114").parse().unwrap())
                .collect();
            if reverse {
                addresses.reverse();
            }
            for address in addresses {
                state.add_public_addr(address);
            }
            crate::with_simulation_seed(7, || state.public_addrs(count))
        };
        assert_eq!(select(false, 3), select(true, 3));
        assert_eq!(select(false, 8), select(true, 8));
    }
}
