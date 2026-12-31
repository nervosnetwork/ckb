//! Global state struct and start function
use crate::compress::OutboundPayloadLimits;
use crate::errors::Error;
#[cfg(not(target_family = "wasm"))]
use crate::errors::P2PError;
use crate::peer_registry::{BanTarget, ConnectionStatus, PeerRegistry};
use crate::peer_store::{
    PeerStore,
    types::{AddrInfo, BannedAddr},
};
use crate::protocols::{
    disconnect_message::DisconnectMessageProtocol,
    discovery::{DiscoveryAddressManager, DiscoveryProtocol},
    feeler::Feeler,
    identify::{Flags, IdentifyCallback, IdentifyProtocol},
    is_globally_reachable_unicast,
    ping::PingHandler,
    support_protocols::SupportProtocols,
};
#[cfg(not(target_family = "wasm"))]
use crate::proxy;
use crate::services::{
    dump_peer_store::DumpPeerStoreService, outbound_peer::OutboundPeerService,
    protocol_type_checker::ProtocolTypeCheckerService,
};
use crate::{Behaviour, CKBProtocol, Peer, PeerIndex, ProtocolId, ServiceControl};
use ckb_app_config::{NetworkConfig, SupportProtocol, default_support_all_protocols};
use ckb_logger::{debug, error, info, trace, warn};
use ckb_spawn::Spawn;
use ckb_stop_handler::{CancellationToken, broadcast_exit_signals, new_tokio_exit_rx};
use ckb_systemtime::{Duration, Instant};
use ckb_util::{Condvar, Mutex, RwLock};
use futures::{Future, channel::mpsc::Sender};
use ipnetwork::IpNetwork;
use p2p::error::TransportErrorKind;
use p2p::{
    SessionId, async_trait,
    builder::ServiceBuilder,
    bytes::Bytes,
    context::{ServiceContext, SessionContext},
    error::{DialerErrorKind, HandshakeErrorKind, ProtocolHandleErrorKind, SendErrorKind},
    multiaddr::{Multiaddr, Protocol},
    secio::{self, PeerId, SecioKeyPair, error::SecioError},
    service::{
        ProtocolHandle, Service, ServiceAsyncControl, ServiceError, ServiceEvent, TargetProtocol,
        TargetSession,
    },
    traits::ServiceHandle,
    utils::{extract_peer_id, multiaddr_to_socketaddr},
    yamux::config::Config as YamuxConfig,
};
use rand::prelude::IteratorRandom;
#[cfg(feature = "with_sentry")]
use sentry::{Level, capture_message, with_scope};
#[cfg(not(target_family = "wasm"))]
use std::sync::mpsc;
use std::{
    borrow::Cow,
    cmp::max,
    collections::{HashMap, HashSet},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};
use tokio::{self, sync::oneshot};

const P2P_SEND_TIMEOUT: Duration = Duration::from_secs(6);
const P2P_TRY_SEND_INTERVAL: Duration = Duration::from_millis(100);
// After 5 minutes we consider this dial hang
pub(crate) const DIAL_HANG_TIMEOUT: Duration = Duration::from_secs(300);

/// The global shared state of the network module
pub struct NetworkState {
    pub(crate) peer_registry: RwLock<PeerRegistry>,
    pub(crate) peer_store: Mutex<PeerStore>,
    /// Node listened addresses
    pub(crate) listened_addrs: RwLock<Vec<Multiaddr>>,
    dialing_addrs: RwLock<HashMap<PeerId, Instant>>,
    #[cfg(all(feature = "simulation", not(target_family = "wasm")))]
    simulation_dialer: RwLock<Option<Arc<SimulationDialer>>>,
    /// Node public addresses by config
    public_addrs: RwLock<HashSet<Multiaddr>>,
    observed_addrs: RwLock<HashMap<PeerIndex, Multiaddr>>,
    local_private_key: secio::SecioKeyPair,
    local_peer_id: PeerId,
    pub(crate) bootnodes: Vec<Multiaddr>,
    pub(crate) config: NetworkConfig,
    pub(crate) active: AtomicBool,
    /// Node supported protocols
    /// fields: ProtocolId, Protocol Name, Supported Versions
    pub(crate) protocols: RwLock<Vec<(ProtocolId, String, Vec<String>)>>,
    /// Per-protocol outbound payload limits, used to reject oversized outbound
    /// messages before they reach the network codec.
    pub(crate) outbound_payload_limits: RwLock<HashMap<ProtocolId, OutboundPayloadLimits>>,
    pub(crate) required_flags: Flags,
}

#[cfg(all(feature = "simulation", not(target_family = "wasm")))]
type SimulationDialer = dyn Fn(Multiaddr, TargetProtocol) -> Result<(), String> + Send + Sync;

impl NetworkState {
    /// Init from config
    #[cfg(not(target_family = "wasm"))]
    pub fn from_config(config: NetworkConfig) -> Result<NetworkState, Error> {
        config.create_dir_if_not_exists()?;
        let local_private_key = config.fetch_private_key()?;
        let local_peer_id = local_private_key.peer_id();
        // set max score to public addresses
        let public_addrs: HashSet<Multiaddr> = config
            .listen_addresses
            .iter()
            .chain(config.public_addresses.iter())
            .cloned()
            .filter_map(|mut addr| match multiaddr_to_socketaddr(&addr) {
                Some(socket_addr) if !is_globally_reachable_unicast(socket_addr.ip()) => None,
                _ => {
                    match extract_peer_id(&addr) {
                        Some(peer_id) if peer_id != local_peer_id => {
                            error!("Don't include addresses that not associated with this node in the public_addresses list: {:?}", addr);
                            std::process::exit(1);
                        }
                        Some(_) => (),
                        None => addr.push(Protocol::P2P(Cow::Borrowed(local_peer_id.as_bytes()))),
                    }
                    Some(addr)
                }
            })
            .collect();
        info!("Loading the peer store. This process may take a few seconds to complete.");

        let mut peer_store = PeerStore::load_from_dir_or_default(config.peer_store_path());
        peer_store.retain_canonical_addrs();
        let peer_store = Mutex::new(peer_store);
        info!("Loaded the peer store.");

        if let Some(ref proxy_url) = config.proxy.proxy_url {
            proxy::check_proxy_url(proxy_url).map_err(Error::Config)?;
        }

        let bootnodes = config.bootnodes();

        let peer_registry = PeerRegistry::new(
            config.max_inbound_peers(),
            config.max_outbound_peers(),
            config.whitelist_only,
            config.whitelist_peers(),
            config.disable_block_relay_only_connection,
        );

        Ok(NetworkState {
            peer_store,
            config,
            bootnodes,
            peer_registry: RwLock::new(peer_registry),
            dialing_addrs: RwLock::new(HashMap::default()),
            #[cfg(feature = "simulation")]
            simulation_dialer: RwLock::new(None),
            public_addrs: RwLock::new(public_addrs),
            listened_addrs: RwLock::new(Vec::new()),
            observed_addrs: RwLock::new(HashMap::default()),
            local_private_key,
            local_peer_id,
            active: AtomicBool::new(true),
            protocols: RwLock::new(Vec::new()),
            outbound_payload_limits: RwLock::new(HashMap::new()),
            required_flags: Flags::SYNC | Flags::DISCOVERY | Flags::RELAY,
        })
    }

    #[cfg(target_family = "wasm")]
    pub async fn from_config(config: NetworkConfig) -> Result<NetworkState, Error> {
        let local_private_key = config.fetch_private_key()?;
        let local_peer_id = local_private_key.peer_id();
        // set max score to public addresses
        let public_addrs: HashSet<Multiaddr> = config
            .listen_addresses
            .iter()
            .chain(config.public_addresses.iter())
            .cloned()
            .filter_map(|mut addr| match multiaddr_to_socketaddr(&addr) {
                Some(socket_addr) if !is_globally_reachable_unicast(socket_addr.ip()) => None,
                _ => {
                    if extract_peer_id(&addr).is_none() {
                        addr.push(Protocol::P2P(Cow::Borrowed(local_peer_id.as_bytes())));
                    }
                    Some(addr)
                }
            })
            .collect();
        info!("Loading the peer store. This process may take a few seconds to complete.");
        let mut peer_store = PeerStore::load_from_idb(config.peer_store_path()).await;
        peer_store.retain_canonical_addrs();
        let peer_store = Mutex::new(peer_store);
        let bootnodes = config.bootnodes();

        let peer_registry = PeerRegistry::new(
            config.max_inbound_peers(),
            config.max_outbound_peers(),
            config.whitelist_only,
            config.whitelist_peers(),
            config.disable_block_relay_only_connection,
        );
        Ok(NetworkState {
            peer_store,
            config,
            bootnodes,
            peer_registry: RwLock::new(peer_registry),
            dialing_addrs: RwLock::new(HashMap::default()),
            public_addrs: RwLock::new(public_addrs),
            listened_addrs: RwLock::new(Vec::new()),
            observed_addrs: RwLock::new(HashMap::default()),
            local_private_key,
            local_peer_id,
            active: AtomicBool::new(true),
            protocols: RwLock::new(Vec::new()),
            outbound_payload_limits: RwLock::new(HashMap::new()),
            required_flags: Flags::SYNC | Flags::DISCOVERY | Flags::RELAY,
        })
    }

    /// use to discovery get nodes message to announce what kind of node information need from the other peer
    /// default with `Flags::SYNC | Flags::DISCOVERY | Flags::RELAY`
    pub fn required_flags(mut self, flags: Flags) -> Self {
        self.required_flags = flags;
        self
    }

    pub(crate) fn report_session(
        &self,
        p2p_control: &ServiceControl,
        session_id: SessionId,
        behaviour: Behaviour,
    ) {
        if let Some(addr) = self.with_peer_registry(|reg| {
            reg.get_peer(session_id)
                .filter(|peer| !peer.is_whitelist)
                .map(|peer| peer.connected_addr.clone())
        }) {
            trace!("Report {:?} because {:?}", addr, behaviour);
            let report_result = self.peer_store.lock().report(&addr, behaviour);
            if report_result.is_banned()
                && let Err(err) = disconnect_with_message(p2p_control, session_id, "banned")
            {
                debug!("Disconnect failed {:?}, error: {:?}", session_id, err);
            }
        } else {
            debug!(
                "Report {} failure: not found in peer registry or it is on the whitelist",
                session_id
            );
        }
    }

    pub(crate) fn handle_protocol_error(
        &self,
        control: &ServiceControl,
        id: SessionId,
        proto_id: ProtocolId,
        error: std::io::Error,
    ) {
        debug!("ProtocolError({}, {}) {}", id, proto_id, error);
        if crate::compress::is_outbound_payload_too_large(&error) {
            warn!(
                "Skip banning peer {} on protocol {} after local outbound size error: {}",
                id, proto_id, error
            );
            return;
        }
        // A peer can close the stream while we are writing. Disconnect the
        // session without penalizing the peer for a failed write.
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            if let Err(err) = control.disconnect(id) {
                debug!("Disconnect failed {id:?}, error: {err:?}");
            }
            return;
        }
        if error.kind() != std::io::ErrorKind::InvalidData {
            debug!(
                "Skip banning peer {} on protocol {} for non-InvalidData protocol error: {}",
                id, proto_id, error
            );
            return;
        }

        self.ban_session(
            control,
            id,
            Duration::from_secs(300),
            format!("ProtocolError id={proto_id}"),
        );
    }

    pub(crate) fn ban_session(
        &self,
        p2p_control: &ServiceControl,
        session_id: SessionId,
        duration: Duration,
        reason: String,
    ) {
        match self.with_peer_registry_mut(|reg| reg.take_ban_target(session_id)) {
            BanTarget::Whitelisted => {
                debug!(
                    "Ban session({}) skipped: peer is on the whitelist",
                    session_id
                );
            }
            BanTarget::Peer(addr) => {
                info!(
                    "Ban peer {:?} for {} seconds, reason: {}",
                    addr,
                    duration.as_secs(),
                    reason
                );
                if let Some(metrics) = ckb_metrics::handle() {
                    metrics.ckb_network_ban_peer.inc();
                }
                let message = format!("Ban for {} seconds, reason: {}", duration.as_secs(), reason);
                let duration_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
                {
                    let mut peer_store = self.peer_store.lock();
                    peer_store.remove_disconnected_peer(&addr);
                    peer_store.ban_addr(&addr, duration_ms, reason);
                }
                if let Err(err) = disconnect_with_message(p2p_control, session_id, message.as_str())
                {
                    debug!("Disconnect failed {:?}, error: {:?}", session_id, err);
                }
            }
            BanTarget::Feeler(addr) => {
                info!(
                    "Ban feeler peer {:?} for {} seconds, reason: {}",
                    addr,
                    duration.as_secs(),
                    reason
                );
                if let Some(metrics) = ckb_metrics::handle() {
                    metrics.ckb_network_ban_peer.inc();
                }
                let duration_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
                {
                    let mut peer_store = self.peer_store.lock();
                    peer_store.remove_disconnected_peer(&addr);
                    peer_store.ban_addr(&addr, duration_ms, reason);
                }
                if let Err(err) = disconnect_session(p2p_control, session_id) {
                    debug!("Disconnect failed {:?}, error: {:?}", session_id, err);
                }
            }
            BanTarget::Unregistered => {
                debug!(
                    "Ban session({}) not found in peer registry; forcing disconnect",
                    session_id
                );
                if let Err(err) = disconnect_session(p2p_control, session_id) {
                    debug!("Disconnect failed {:?}, error: {:?}", session_id, err);
                }
            }
        }
    }

    pub(crate) fn open_feeler_session(&self, session_context: &SessionContext) -> bool {
        // Keep the same lock order as `accept_peer`: lock `peer_store` before `peer_registry`.
        let peer_store = self.peer_store.lock();
        self.peer_registry.write().open_feeler_session(
            session_context.id,
            &session_context.address,
            &peer_store,
        )
    }

    pub(crate) fn accept_peer(
        &self,
        session_context: &SessionContext,
    ) -> Result<Option<Peer>, Error> {
        // NOTE: be careful, here easy cause a deadlock,
        //    because peer_store's lock scope across peer_registry's lock scope
        let mut peer_store = self.peer_store.lock();

        {
            self.peer_registry.write().accept_peer(
                session_context.address.clone(),
                session_context.id,
                session_context.ty,
                &mut peer_store,
            )
        }
    }

    /// For restrict lock in inner scope
    pub fn with_peer_registry<F, T>(&self, callback: F) -> T
    where
        F: FnOnce(&PeerRegistry) -> T,
    {
        callback(&self.peer_registry.read())
    }

    // For restrict lock in inner scope
    pub(crate) fn with_peer_registry_mut<F, T>(&self, callback: F) -> T
    where
        F: FnOnce(&mut PeerRegistry) -> T,
    {
        callback(&mut self.peer_registry.write())
    }

    // For restrict lock in inner scope
    pub(crate) fn with_peer_store_mut<F, T>(&self, callback: F) -> T
    where
        F: FnOnce(&mut PeerStore) -> T,
    {
        callback(&mut self.peer_store.lock())
    }

    /// Get peer id of local node
    pub fn local_peer_id(&self) -> &PeerId {
        &self.local_peer_id
    }

    /// Use on test
    pub fn local_private_key(&self) -> &secio::SecioKeyPair {
        &self.local_private_key
    }

    /// Get local node's peer id in base58 format string
    pub fn node_id(&self) -> String {
        self.local_peer_id().to_base58()
    }

    pub(crate) fn public_addrs(&self, count: usize) -> Vec<Multiaddr> {
        Self::sample_addrs(self.public_addrs.read().iter().cloned(), count)
    }

    fn sample_addrs(
        addrs: impl ExactSizeIterator<Item = Multiaddr>,
        count: usize,
    ) -> Vec<Multiaddr> {
        // Only seeded replay needs a stable order before sampling a hash set.
        #[cfg(feature = "simulation")]
        if crate::seeded_network_rng_active() {
            let mut ordered: Vec<_> = addrs.collect();
            ordered.sort_by_key(ToString::to_string);
            if ordered.len() <= count {
                return ordered;
            }
            return crate::with_network_rng(|rng| ordered.into_iter().choose_multiple(rng, count));
        }
        if addrs.len() <= count {
            return addrs.collect();
        }
        addrs.choose_multiple(&mut rand::thread_rng(), count)
    }

    /// After onion service created,
    /// ckb use this method to add onion address to public_addr
    pub fn add_public_addr(&self, addr: Multiaddr) {
        self.public_addrs.write().insert(addr);
    }

    pub(crate) fn connection_status(&self) -> ConnectionStatus {
        self.peer_registry.read().connection_status()
    }

    /// Get local node's listen address list
    pub fn public_urls(&self, max_urls: usize) -> Vec<(String, u8)> {
        let listened_addrs = self.listened_addrs.read();
        self.public_addrs(max_urls.saturating_sub(listened_addrs.len()))
            .into_iter()
            .filter_map(|addr| {
                if !listened_addrs.contains(&addr) {
                    Some((addr, 1))
                } else {
                    None
                }
            })
            .chain(listened_addrs.iter().map(|addr| (addr.clone(), 1)))
            .map(|(addr, score)| (addr.to_string(), score))
            .collect()
    }

    pub(crate) fn add_node(&self, p2p_control: &ServiceControl, address: Multiaddr) {
        self.dial_identify(p2p_control, address);
    }

    /// Outbound payload limits registered for a protocol.
    pub(crate) fn outbound_payload_limits(
        &self,
        proto_id: ProtocolId,
    ) -> Option<OutboundPayloadLimits> {
        self.outbound_payload_limits.read().get(&proto_id).copied()
    }

    /// use a filter to get protocol id list
    pub fn get_protocol_ids<F: Fn(ProtocolId) -> bool>(&self, filter: F) -> Vec<ProtocolId> {
        self.protocols
            .read()
            .iter()
            .filter_map(|&(id, _, _)| if filter(id) { Some(id) } else { None })
            .collect::<Vec<_>>()
    }

    #[cfg(test)]
    pub(crate) fn can_dial(&self, addr: &Multiaddr) -> bool {
        let Some(peer_id) = extract_peer_id(addr) else {
            error!("Do not dial addr without peer id, addr: {}", addr);
            return false;
        };

        if self.local_peer_id() == &peer_id {
            trace!("Do not dial self: {:?}, {}", peer_id, addr);
            return false;
        }
        if self.public_addrs.read().contains(addr) {
            trace!(
                "Do not dial listened address(self): {:?}, {}",
                peer_id, addr
            );
            return false;
        }

        let (peer_in_registry, is_whitelist, whitelist_only) = self.with_peer_registry(|reg| {
            (
                reg.get_key_by_peer_id(&peer_id).is_some() || reg.is_feeler(addr),
                reg.is_whitelist(&peer_id),
                reg.is_whitelist_only(),
            )
        });
        if peer_in_registry {
            trace!("Do not dial peer in registry: {:?}, {}", peer_id, addr);
            return false;
        }
        if whitelist_only && !is_whitelist {
            trace!(
                "Do not dial non-whitelist peer in whitelist_only mode: {:?}, {}",
                peer_id, addr
            );
            return false;
        }
        if !is_whitelist && self.peer_store.lock().is_addr_banned(addr) {
            trace!("Do not dial banned peer: {:?}, {}", peer_id, addr);
            return false;
        }

        if let Some(dial_started) = self.dialing_addrs.read().get(&peer_id) {
            trace!(
                "Do not send repeated dial commands to network service: {:?}, {}",
                peer_id, addr
            );
            if crate::monotonic_now().saturating_duration_since(*dial_started) > DIAL_HANG_TIMEOUT {
                #[cfg(feature = "with_sentry")]
                with_scope(
                    |scope| scope.set_fingerprint(Some(&["ckb-network", "dialing-timeout"])),
                    || {
                        capture_message(
                            &format!(
                                "Dialing {:?}, {:?} for more than {} seconds, \
                                 something is wrong in network service",
                                peer_id,
                                addr,
                                DIAL_HANG_TIMEOUT.as_secs(),
                            ),
                            Level::Warning,
                        )
                    },
                );
            }
            return false;
        }

        true
    }

    fn dial_inner(
        &self,
        addr: &Multiaddr,
        feeler: bool,
        submit: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        let denied = || Error::Dial(format!("ignore dialing addr {addr}"));
        let Some(peer_id) = extract_peer_id(addr) else {
            error!("Do not dial addr without peer id, addr: {}", addr);
            return Err(denied());
        };

        if self.local_peer_id() == &peer_id {
            trace!("Do not dial self: {:?}, {}", peer_id, addr);
            return Err(denied());
        }
        if self.public_addrs.read().contains(addr) {
            trace!(
                "Do not dial listened address(self): {:?}, {}",
                peer_id, addr
            );
            return Err(denied());
        }

        let (is_whitelist, whitelist_only) =
            self.with_peer_registry(|reg| (reg.is_whitelist(&peer_id), reg.is_whitelist_only()));
        if whitelist_only && !is_whitelist {
            trace!(
                "Do not dial non-whitelist peer in whitelist_only mode: {:?}, {}",
                peer_id, addr
            );
            return Err(denied());
        }
        if !is_whitelist && self.peer_store.lock().is_addr_banned(addr) {
            trace!("Do not dial banned peer: {:?}, {}", peer_id, addr);
            return Err(denied());
        }

        // Keep the registry and dial state locked through the nonblocking
        // queue submission. Completion handlers cannot race registration,
        // and a rejected command never becomes visible as a pending dial.
        let mut registry = self.peer_registry.write();
        if registry.get_key_by_peer_id(&peer_id).is_some() || registry.is_feeler(addr) {
            trace!("Do not dial peer in registry: {:?}, {}", peer_id, addr);
            return Err(denied());
        }

        let mut dialing = self.dialing_addrs.write();
        if let Some(dial_started) = dialing.get(&peer_id) {
            trace!(
                "Do not send repeated dial commands to network service: {:?}, {}",
                peer_id, addr
            );
            let elapsed = crate::monotonic_now().saturating_duration_since(*dial_started);
            drop(dialing);
            drop(registry);
            if elapsed > DIAL_HANG_TIMEOUT {
                #[cfg(feature = "with_sentry")]
                with_scope(
                    |scope| scope.set_fingerprint(Some(&["ckb-network", "dialing-timeout"])),
                    || {
                        capture_message(
                            &format!(
                                "Dialing {:?}, {:?} for more than {} seconds, \
                                 something is wrong in network service",
                                peer_id,
                                addr,
                                DIAL_HANG_TIMEOUT.as_secs(),
                            ),
                            Level::Warning,
                        )
                    },
                );
            }
            return Err(denied());
        }

        debug!("Dialing {addr}");
        submit()?;
        dialing.insert(peer_id, crate::monotonic_now());
        if feeler {
            let added = registry.try_add_feeler(addr);
            debug_assert!(added);
        }
        Ok(())
    }

    pub(crate) fn dial_success(&self, addr: &Multiaddr) {
        if let Some(peer_id) = extract_peer_id(addr) {
            self.dialing_addrs.write().remove(&peer_id);
        }
    }

    pub(crate) fn dial_failed(&self, addr: &Multiaddr) {
        self.with_peer_registry_mut(|reg| {
            reg.remove_pending_feeler(addr);
        });

        if let Some(peer_id) = extract_peer_id(addr) {
            self.dialing_addrs.write().remove(&peer_id);
        }
    }

    /// Route outgoing dial requests through a simulation transport.
    #[cfg(all(feature = "simulation", not(target_family = "wasm")))]
    pub fn set_simulation_dialer(
        &self,
        dialer: impl Fn(Multiaddr, TargetProtocol) -> Result<(), String> + Send + Sync + 'static,
    ) {
        *self.simulation_dialer.write() = Some(Arc::new(dialer));
    }

    /// Clear pending dial and feeler state after a simulated connection failure.
    #[cfg(all(feature = "simulation", not(target_family = "wasm")))]
    pub fn simulation_dial_failed(&self, addr: &Multiaddr) {
        self.dial_failed(addr);
    }

    pub(crate) fn prune_expired_pending_feelers(&self, now: Instant, timeout: Duration) {
        let expired_peer_ids =
            self.with_peer_registry_mut(|reg| reg.remove_expired_pending_feelers(now, timeout));
        if !expired_peer_ids.is_empty() {
            let mut dialing_addrs = self.dialing_addrs.write();
            for peer_id in expired_peer_ids {
                debug!("Remove expired pending feeler {:?}", peer_id);
                dialing_addrs.remove(&peer_id);
            }
        }
    }

    fn dial(&self, control: &ServiceControl, addr: Multiaddr, feeler: bool) {
        let target = TargetProtocol::Single(SupportProtocols::Identify.protocol_id());
        #[cfg(all(feature = "simulation", not(target_family = "wasm")))]
        {
            let dialer = self.simulation_dialer.read().clone();
            if let Some(dialer) = dialer {
                // A simulated transport can report failure synchronously. Register
                // under the normal locks, but invoke the hook after releasing them.
                if let Err(err) = self.dial_inner(&addr, feeler, || Ok(())) {
                    debug!("dial error: {err}");
                } else if let Err(err) = dialer(addr.clone(), target) {
                    self.dial_failed(&addr);
                    debug!("simulation dial error: {err}");
                }
                return;
            }
        }
        if let Err(err) = self.dial_inner(&addr, feeler, || {
            control.dial(addr.clone(), target)?;
            Ok(())
        }) {
            debug!("dial error: {err}");
        }
    }

    /// Dial just identify protocol
    pub fn dial_identify(&self, p2p_control: &ServiceControl, addr: Multiaddr) {
        self.dial(p2p_control, addr, false);
    }

    /// Dial just feeler protocol
    pub fn dial_feeler(&self, p2p_control: &ServiceControl, addr: Multiaddr) {
        self.dial(p2p_control, addr, true);
    }

    /// add observed address for identify protocol
    pub(crate) fn add_observed_addr(&self, session_id: SessionId, addr: Multiaddr) {
        let mut pending_observed_addrs = self.observed_addrs.write();
        pending_observed_addrs.insert(session_id, addr);
    }

    // randomly select count addresses from observed_addrs
    pub(crate) fn observed_addrs(&self, count: usize) -> Vec<Multiaddr> {
        let observed_addrs = self
            .observed_addrs
            .read()
            .values()
            .cloned()
            .collect::<HashSet<_>>();
        Self::sample_addrs(observed_addrs.into_iter(), count)
    }

    /// Network message processing controller, default is true, if false, discard any received messages
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
}

/// Used to handle global events of tentacle, such as session open/close
pub struct EventHandler {
    pub(crate) network_state: Arc<NetworkState>,
}

impl EventHandler {
    /// init an event handler
    pub fn new(network_state: Arc<NetworkState>) -> Self {
        Self { network_state }
    }
}

/// Exit trait used to notify all other module to exit
pub trait ExitHandler: Send + Unpin + 'static {
    /// notify other module to exit
    fn notify_exit(&self);
}

/// Default exit handle
#[derive(Clone, Default)]
pub struct DefaultExitHandler {
    lock: Arc<Mutex<()>>,
    exit: Arc<Condvar>,
}

impl DefaultExitHandler {
    /// Block on current thread util exit notify
    pub fn wait_for_exit(&self) {
        self.exit.wait(&mut self.lock.lock());
    }
}

impl ExitHandler for DefaultExitHandler {
    fn notify_exit(&self) {
        self.exit.notify_all();
    }
}

impl EventHandler {
    #[cfg(test)]
    pub(crate) fn handle_protocol_error(
        &self,
        control: &ServiceControl,
        id: SessionId,
        proto_id: ProtocolId,
        error: std::io::Error,
    ) {
        self.network_state
            .handle_protocol_error(control, id, proto_id, error);
    }

    fn inbound_eviction(&self) -> Vec<PeerIndex> {
        if self.network_state.config.bootnode_mode {
            let status = self.network_state.connection_status();

            if status.max_inbound <= status.non_whitelist_inbound.saturating_add(10) {
                self.network_state
                    .with_peer_registry(|registry| {
                        registry
                            .peers()
                            .values()
                            .filter(|peer| peer.is_inbound() && !peer.is_whitelist)
                            .map(|peer| peer.session_id)
                            .collect::<Vec<SessionId>>()
                    })
                    .into_iter()
                    .enumerate()
                    .filter_map(|(index, peer)| if index & 0x1 != 0 { Some(peer) } else { None })
                    .collect()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        }
    }
}

#[async_trait]
impl ServiceHandle for EventHandler {
    async fn handle_error(&mut self, context: &mut ServiceContext, error: ServiceError) {
        match error {
            ServiceError::DialerError { address, error } => {
                match error {
                    DialerErrorKind::HandshakeError(HandshakeErrorKind::SecioError(
                        SecioError::ConnectSelf,
                    )) => {
                        debug!("dial observed address success: {:?}", address);
                    }
                    DialerErrorKind::IoError(e)
                        if e.kind() == std::io::ErrorKind::AddrNotAvailable =>
                    {
                        warn!("DialerError({}) {}", address, e);
                    }
                    DialerErrorKind::TransportError(e)
                        if matches!(&e, TransportErrorKind::ProxyError(_proxy_err)) =>
                    {
                        let err = e.to_string();
                        if err.contains("failed to establish connection to target:General failure")
                            || err.contains(
                                "failed to establish connection to target:Connection refused",
                            )
                        {
                            debug!("DialerError({}) {}", address, e);
                        } else {
                            error!("Is the proxy server down? DialerError({}) {}", address, e);
                        }
                    }
                    _ => {
                        debug!("DialerError({}) {}", address, error);
                    }
                }
                self.network_state.dial_failed(&address);
            }
            ServiceError::ProtocolError {
                id,
                proto_id,
                error,
            } => self.network_state.handle_protocol_error(
                &context.control().clone().into(),
                id,
                proto_id,
                error,
            ),
            ServiceError::SessionTimeout { session_context } => {
                debug!(
                    "SessionTimeout({}, {})",
                    session_context.id, session_context.address,
                );
            }
            ServiceError::MuxerError {
                session_context,
                error,
            } => {
                debug!(
                    "MuxerError({}, {}), substream error {}, disconnect it",
                    session_context.id, session_context.address, error,
                );
            }
            ServiceError::ListenError { address, error } => {
                debug!("ListenError: address={:?}, error={:?}", address, error);
            }
            ServiceError::ProtocolSelectError {
                proto_name,
                session_context,
            } => {
                debug!(
                    "ProtocolSelectError: proto_name={:?}, session_id={}",
                    proto_name, session_context.id,
                );
            }
            ServiceError::SessionBlocked { session_context } => {
                debug!("SessionBlocked: {}", session_context.id);
            }
            ServiceError::ProtocolHandleError { proto_id, error } => {
                debug!("ProtocolHandleError: {:?}, proto_id: {}", error, proto_id);

                let ProtocolHandleErrorKind::AbnormallyClosed(opt_session_id) = error;
                {
                    if let Some(id) = opt_session_id {
                        self.network_state.ban_session(
                            &context.control().clone().into(),
                            id,
                            Duration::from_secs(300),
                            format!("protocol {proto_id} panic when process peer message"),
                        );
                    }
                    #[cfg(feature = "with_sentry")]
                    with_scope(
                        |scope| scope.set_fingerprint(Some(&["ckb-network", "p2p-service-error"])),
                        || {
                            capture_message(
                                &format!(
                                    "ProtocolHandleError: AbnormallyClosed, proto_id: {opt_session_id:?}, session id: {opt_session_id:?}"
                                ),
                                Level::Warning,
                            )
                        },
                    );
                    error!(
                        "ProtocolHandleError: AbnormallyClosed, proto_id: {opt_session_id:?}, session id: {opt_session_id:?}"
                    );

                    broadcast_exit_signals();
                }
            }
        }
    }

    async fn handle_event(&mut self, context: &mut ServiceContext, event: ServiceEvent) {
        // When session disconnect update status anyway
        match event {
            ServiceEvent::SessionOpen { session_context } => {
                debug!(
                    "SessionOpen({}, {})",
                    session_context.id, session_context.address,
                );

                if session_context.ty.is_outbound() {
                    self.network_state.dial_success(&session_context.address);
                }

                let iter = self.inbound_eviction();

                let control = context.control().clone().into();

                for peer in iter {
                    if let Err(err) =
                        disconnect_with_message(&control, peer, "bootnode random eviction")
                    {
                        debug!("Inbound eviction failed {:?}, error: {:?}", peer, err);
                    }
                }

                if session_context.ty.is_outbound()
                    && self.network_state.open_feeler_session(&session_context)
                {
                    debug!(
                        "Feeler connected {} => {}",
                        session_context.id, session_context.address,
                    );
                } else {
                    match self.network_state.accept_peer(&session_context) {
                        Ok(Some(evicted_peer)) => {
                            debug!(
                                "Disconnect peer, {} => {}",
                                evicted_peer.session_id, evicted_peer.connected_addr,
                            );
                            if let Err(err) = disconnect_with_message(
                                &control,
                                evicted_peer.session_id,
                                "evict because accepted better peer",
                            ) {
                                debug!(
                                    "Disconnect failed {:?}, error: {:?}",
                                    evicted_peer.session_id, err
                                );
                            }
                        }
                        Ok(None) => debug!(
                            "{} open, registry {} success",
                            session_context.id, session_context.address,
                        ),
                        Err(err) => {
                            debug!(
                                "Peer registry failed {:?}. Disconnect {} => {}",
                                err, session_context.id, session_context.address,
                            );
                            if let Err(err) = disconnect_session(&control, session_context.id) {
                                debug!(
                                    "Disconnect failed {:?}, error: {:?}",
                                    session_context.id, err
                                );
                            }
                        }
                    }
                }
            }
            ServiceEvent::SessionClose { session_context } => {
                debug!(
                    "SessionClose({}, {})",
                    session_context.id, session_context.address,
                );
                let peer_exists = self.network_state.with_peer_registry_mut(|reg| {
                    // should make sure feelers is clean
                    reg.remove_feeler_session(session_context.id);
                    reg.remove_peer(session_context.id).is_some()
                });
                if peer_exists {
                    debug!(
                        "{} closed. Remove {} from peer_registry",
                        session_context.id, session_context.address,
                    );
                    self.network_state.with_peer_store_mut(|peer_store| {
                        peer_store.remove_disconnected_peer(&session_context.address);
                    });
                }
                self.network_state
                    .observed_addrs
                    .write()
                    .remove(&session_context.id);
            }
            _ => {
                info!("p2p service event: {:?}", event);
            }
        }
    }
}

/// Ckb network service, use to start p2p network
pub struct NetworkService {
    p2p_service: Service<EventHandler, SecioKeyPair>,
    network_state: Arc<NetworkState>,
    ping_controller: Option<Sender<()>>,
    // Background services
    bg_services: Vec<Pin<Box<dyn Future<Output = ()> + 'static + Send>>>,
    version: String,
}

impl NetworkService {
    /// Start the protocol service on the current simulated runtime.
    ///
    /// The caller supplies established streams through `raw_session`. The normal
    /// listener and initial dial are not started here; network background
    /// services run on the current runtime and stop with the protocol service.
    #[cfg(all(feature = "simulation", not(target_family = "wasm")))]
    pub fn start_simulation(
        self,
    ) -> (
        NetworkController,
        ServiceAsyncControl,
        tokio::task::JoinHandle<()>,
    ) {
        let Self {
            mut p2p_service,
            network_state,
            ping_controller,
            version,
            bg_services,
        } = self;
        // Never fall back to native TCP while a simulated host has no transport.
        network_state
            .simulation_dialer
            .write()
            .get_or_insert_with(|| Arc::new(|_, _| Err("no simulation dialer installed".into())));
        let async_control = p2p_service.control().clone();
        let p2p_control = async_control.clone().into();
        let task = tokio::spawn(async move {
            // The JoinSet cancels background services if this task is aborted.
            let mut background = tokio::task::JoinSet::new();
            for service in bg_services {
                background.spawn(service);
            }
            p2p_service.run().await;
            background.abort_all();
            let mut first_panic = None;
            while let Some(result) = background.join_next().await {
                if let Err(error) = result
                    && error.is_panic()
                {
                    first_panic.get_or_insert_with(|| error.into_panic());
                }
            }
            if let Some(payload) = first_panic {
                std::panic::resume_unwind(payload);
            }
        });
        (
            NetworkController {
                version,
                network_state,
                p2p_control,
                ping_controller,
            },
            async_control,
            task,
        )
    }

    /// init with all config
    pub fn new(
        network_state: Arc<NetworkState>,
        protocols: Vec<CKBProtocol>,
        required_protocol_ids: Vec<ProtocolId>,
        // name, version, flags
        identify_announce: (String, String, Flags),
        transport_type: TransportType,
    ) -> Self {
        let config = &network_state.config;

        if config.support_protocols.iter().collect::<HashSet<_>>()
            != default_support_all_protocols()
                .iter()
                .collect::<HashSet<_>>()
        {
            warn!(
                "Customized supported protocols: {:?}",
                config.support_protocols
            );
        }

        // == Build p2p service struct
        let mut protocol_metas = protocols
            .into_iter()
            .map(CKBProtocol::build)
            .collect::<Vec<_>>();

        // == Build special protocols

        // Identify is a core protocol, user cannot disable it via config
        let identify_callback = IdentifyCallback::new(
            Arc::clone(&network_state),
            identify_announce.0,
            identify_announce.1.clone(),
            identify_announce.2,
        );
        let identify_meta = SupportProtocols::Identify.build_meta_with_service_handle(move || {
            ProtocolHandle::Callback(Box::new(IdentifyProtocol::new(identify_callback)))
        });
        protocol_metas.push(identify_meta);

        // Ping protocol
        let ping_controller = if config.support_protocols.contains(&SupportProtocol::Ping) {
            let ping_interval = Duration::from_secs(config.ping_interval_secs);
            let ping_timeout = Duration::from_secs(config.ping_timeout_secs);

            let ping_network_state = Arc::clone(&network_state);
            let (ping_handler, ping_controller) =
                PingHandler::new(ping_interval, ping_timeout, ping_network_state);
            let ping_meta = SupportProtocols::Ping.build_meta_with_service_handle(move || {
                ProtocolHandle::Callback(Box::new(ping_handler))
            });
            protocol_metas.push(ping_meta);
            Some(ping_controller)
        } else {
            None
        };

        // Discovery protocol
        if config
            .support_protocols
            .contains(&SupportProtocol::Discovery)
        {
            let addr_mgr = DiscoveryAddressManager {
                network_state: Arc::clone(&network_state),
                discovery_local_address: config.discovery_local_address,
            };
            let disc_meta = SupportProtocols::Discovery.build_meta_with_service_handle(move || {
                ProtocolHandle::Callback(Box::new(DiscoveryProtocol::new(
                    addr_mgr,
                    config
                        .discovery_announce_check_interval_secs
                        .map(Duration::from_secs),
                )))
            });
            protocol_metas.push(disc_meta);
        }

        // Feeler protocol
        if config.support_protocols.contains(&SupportProtocol::Feeler) {
            let feeler_meta = SupportProtocols::Feeler.build_meta_with_service_handle({
                let network_state = Arc::clone(&network_state);
                move || ProtocolHandle::Callback(Box::new(Feeler::new(Arc::clone(&network_state))))
            });
            protocol_metas.push(feeler_meta);
        }

        // DisconnectMessage protocol
        if config
            .support_protocols
            .contains(&SupportProtocol::DisconnectMessage)
        {
            let disconnect_message_state = Arc::clone(&network_state);
            let disconnect_message_meta = SupportProtocols::DisconnectMessage
                .build_meta_with_service_handle(move || {
                    ProtocolHandle::Callback(Box::new(DisconnectMessageProtocol::new(
                        disconnect_message_state,
                    )))
                });
            protocol_metas.push(disconnect_message_meta);
        }

        // HolePunching protocol
        #[cfg(not(target_family = "wasm"))]
        if config
            .support_protocols
            .contains(&SupportProtocol::HolePunching)
        {
            let hole_punching_state = Arc::clone(&network_state);
            let hole_punching_meta =
                SupportProtocols::HolePunching.build_meta_with_service_handle(move || {
                    ProtocolHandle::Callback(Box::new(
                        crate::protocols::hole_punching::HolePunching::new(hole_punching_state),
                    ))
                });
            protocol_metas.push(hole_punching_meta);
        }

        let mut service_builder = ServiceBuilder::default();
        let yamux_config = YamuxConfig {
            max_stream_count: protocol_metas.len(),
            max_stream_window_size: 1024 * 1024,
            ..Default::default()
        };
        for meta in protocol_metas.into_iter() {
            network_state
                .protocols
                .write()
                .push((meta.id(), meta.name(), meta.support_versions()));
            service_builder = service_builder.insert_protocol(meta);
        }
        let event_handler = EventHandler {
            network_state: Arc::clone(&network_state),
        };
        service_builder = service_builder
            .handshake_type(network_state.local_private_key.clone().into())
            .yamux_config(yamux_config)
            .forever(true)
            .max_connection_number(1024)
            .set_send_buffer_size(config.max_send_buffer())
            .set_channel_size(config.channel_size())
            .timeout(Duration::from_secs(5))
            .onion_timeout(Duration::from_secs(120))
            .trusted_proxies(config.trusted_proxies.clone());

        #[cfg(not(target_family = "wasm"))]
        {
            service_builder = service_builder.upnp(config.upnp);

            // set proxy and onion config

            if let Some(proxy_url) = &config.proxy.proxy_url {
                service_builder = service_builder
                    .tcp_proxy_config(proxy_url)
                    .tcp_proxy_random_auth(config.proxy.proxy_random_auth);
                info!(
                    "set tcp_proxy_config: {:?}, proxy_random_auth: {}",
                    proxy::redact_proxy_url(proxy_url),
                    config.proxy.proxy_random_auth
                );
            };

            let onion_proxy_url = {
                config.onion.onion_server.clone().map(|onion_server| {
                    if !onion_server.starts_with("socks5://") {
                        format!("socks5://{}", onion_server)
                    } else {
                        onion_server
                    }
                })
            };
            if let Some(onion_proxy_url) = onion_proxy_url {
                info!(
                    "set tcp_onion_config: {:?}",
                    proxy::redact_proxy_url(&onion_proxy_url)
                );
                service_builder = service_builder.tcp_onion_config(&onion_proxy_url);
            }
        }

        #[cfg(target_os = "linux")]
        let p2p_service = {
            if config.reuse_port_on_linux {
                let iter = config.listen_addresses.iter();

                #[derive(Clone, Copy, Debug, Eq, PartialEq)]
                enum BindType {
                    None,
                    Ws,
                    Tcp,
                    Both,
                }
                impl BindType {
                    fn transform(&mut self, other: TransportType) {
                        match (&self, other) {
                            (BindType::None, TransportType::Ws) => *self = BindType::Ws,
                            (BindType::None, TransportType::Tcp) => *self = BindType::Tcp,
                            (BindType::Ws, TransportType::Tcp) => *self = BindType::Both,
                            (BindType::Tcp, TransportType::Ws) => *self = BindType::Both,
                            _ => (),
                        }
                    }

                    fn is_ready(&self) -> bool {
                        // should change to Both if ckb enable ws
                        matches!(self, BindType::Both)
                    }
                }

                let mut init = BindType::None;

                let proxy_config_enable =
                    config.proxy.proxy_url.is_some() || config.onion.onion_server.is_some();

                let bind_fn_with_addr =
                    move |socket: p2p::service::TcpSocket,
                          ctxt: p2p::service::TransformerContext,
                          addr: std::net::SocketAddr| {
                        let socket_ref = socket2::SockRef::from(&socket);
                        #[cfg(all(unix, not(target_os = "solaris"), not(target_os = "illumos")))]
                        socket_ref.set_reuse_port(true)?;
                        socket_ref.set_reuse_address(true)?;
                        match ctxt.state {
                            p2p::service::SocketState::Listen => Ok(socket),
                            p2p::service::SocketState::Dial => {
                                let domain = socket2::Domain::for_address(addr);
                                if socket_ref.domain()? == domain {
                                    if proxy_config_enable {
                                        // skip bind if proxy enabled
                                        debug!("skip bind since proxy is enabled");
                                    } else {
                                        socket_ref.bind(&addr.into())?;
                                    }
                                }
                                Ok(socket)
                            }
                        }
                    };

                for multi_addr in iter {
                    if init.is_ready() {
                        break;
                    }

                    match find_type(multi_addr) {
                        TransportType::Tcp => {
                            // only bind once
                            if matches!(init, BindType::Tcp) {
                                continue;
                            }
                            if let Some(addr) = multiaddr_to_socketaddr(multi_addr) {
                                let bind_fn = move |socket: p2p::service::TcpSocket,
                                                    ctxt: p2p::service::TransformerContext| {
                                    bind_fn_with_addr(socket, ctxt, addr)
                                };
                                init.transform(TransportType::Tcp);
                                service_builder = service_builder.tcp_config(bind_fn);
                            }
                        }
                        TransportType::Ws | TransportType::Wss => {
                            // only bind once
                            if matches!(init, BindType::Ws) {
                                continue;
                            }
                            if let Some(addr) = multiaddr_to_socketaddr(multi_addr) {
                                let bind_fn = move |socket: p2p::service::TcpSocket,
                                                    ctxt: p2p::service::TransformerContext| {
                                    bind_fn_with_addr(socket, ctxt, addr)
                                };
                                init.transform(TransportType::Ws);
                                service_builder = service_builder.tcp_config_on_ws(bind_fn);
                            }
                        }
                    }
                }
            }

            service_builder.build(event_handler)
        };

        #[cfg(not(target_os = "linux"))]
        // The default permissions of Windows are not enough to enable this function,
        // and the administrator permissions of group permissions must be turned on.
        // This operation is very burdensome for windows users, so it is turned off by default
        //
        // The integration test fails after MacOS is turned on, the behavior is different from linux.
        // Decision to turn off it
        let p2p_service = service_builder.build(event_handler);

        // == Build background service tasks
        let dump_peer_store_service = DumpPeerStoreService::new(Arc::clone(&network_state));
        let protocol_type_checker_service = ProtocolTypeCheckerService::new(
            Arc::clone(&network_state),
            p2p_service.control().to_owned().into(),
            required_protocol_ids,
        );
        let mut bg_services = vec![
            Box::pin(dump_peer_store_service) as Pin<Box<_>>,
            Box::pin(protocol_type_checker_service) as Pin<Box<_>>,
        ];
        if config.outbound_peer_service_enabled() {
            let outbound_peer_service = OutboundPeerService::new(
                Arc::clone(&network_state),
                p2p_service.control().to_owned().into(),
                Duration::from_secs(config.connect_outbound_interval_secs),
                transport_type,
            );
            bg_services.push(Box::pin(outbound_peer_service) as Pin<Box<_>>);
        };

        #[cfg(feature = "with_dns_seeding")]
        if config.dns_seeding_service_enabled() {
            let dns_seeding_service = crate::services::dns_seeding::DnsSeedingService::new(
                Arc::clone(&network_state),
                config.dns_seeds.clone(),
            );
            bg_services.push(Box::pin(dns_seeding_service.start()) as Pin<Box<_>>);
        };

        NetworkService {
            p2p_service,
            network_state,
            ping_controller,
            bg_services,
            version: identify_announce.1,
        }
    }

    #[cfg(test)]
    pub(crate) fn into_p2p_service(self) -> Service<EventHandler, SecioKeyPair> {
        self.p2p_service
    }

    /// Start the network in the background and return a controller
    pub fn start<S: Spawn>(self, handle: &S) -> Result<NetworkController, Error> {
        let config = self.network_state.config.clone();

        let p2p_control: ServiceControl = self.p2p_service.control().to_owned().into();

        // dial whitelist_nodes
        for addr in self.network_state.config.whitelist_peers() {
            debug!("Dial whitelist_peers {:?}", addr);
            self.network_state.dial_identify(&p2p_control, addr);
        }

        let target = &self.network_state.required_flags;

        // get bootnodes
        // try get addrs from peer_store, if peer_store have no enough addrs then use bootnodes
        let bootnodes = self.network_state.with_peer_store_mut(|peer_store| {
            let count = max((config.max_outbound_peers >> 1) as usize, 1);
            let mut addrs: Vec<_> = peer_store
                .fetch_addrs_to_attempt(count, *target, |_| true)
                .into_iter()
                .map(|paddr| paddr.addr)
                .collect();
            // tried to re-connect to anchors on startup
            let anchors: Vec<_> = peer_store.mut_anchors().drain().collect();
            addrs.extend(anchors);
            // Get bootnodes randomly
            let bootnodes = crate::with_network_rng(|rng| {
                self.network_state
                    .bootnodes
                    .iter()
                    .choose_multiple(rng, count.saturating_sub(addrs.len()))
            });
            addrs.extend(bootnodes.into_iter().cloned());
            addrs
        });

        // dial half bootnodes
        for addr in bootnodes {
            debug!("Dial bootnode {:?}", addr);
            self.network_state.dial_identify(&p2p_control, addr);
        }

        let Self {
            mut p2p_service,
            network_state,
            ping_controller,
            bg_services,
            version,
        } = self;

        // NOTE: for ensure background task finished
        let (bg_signals, bg_receivers): (Vec<_>, Vec<_>) = bg_services
            .into_iter()
            .map(|bg_service| {
                let (signal_sender, signal_receiver) = oneshot::channel::<()>();
                (signal_sender, (bg_service, signal_receiver))
            })
            .unzip();

        let receiver: CancellationToken = new_tokio_exit_rx();
        #[cfg(not(target_family = "wasm"))]
        let (start_sender, start_receiver) = mpsc::channel();
        {
            #[cfg(not(target_family = "wasm"))]
            let network_state = Arc::clone(&network_state);
            let p2p_control: ServiceAsyncControl = p2p_control.clone().into();
            handle.spawn_task(async move {
                #[cfg(not(target_family = "wasm"))]
                {
                    let listen_addresses = {
                        let mut addresses = config.listen_addresses.clone();
                        if config.reuse_tcp_with_ws {
                            let ws_listens = addresses
                                .iter()
                                .cloned()
                                .filter_map(|mut addr| {
                                    if matches!(find_type(&addr), TransportType::Tcp) {
                                        addr.push(Protocol::Ws);
                                        Some(addr)
                                    } else {
                                        None
                                    }
                                })
                                .collect::<Vec<_>>();

                            addresses.extend(ws_listens);
                        }
                        let mut addresses = addresses
                            .into_iter()
                            .collect::<HashSet<_>>()
                            .into_iter()
                            .collect::<Vec<_>>();
                        addresses.sort_by(|a, b| {
                            let ty_a = find_type(a);
                            let ty_b = find_type(b);

                            ty_a.cmp(&ty_b)
                        });

                        addresses
                    };

                    for addr in &listen_addresses {
                        match p2p_service.listen(addr.to_owned()).await {
                            Ok(listen_address) => {
                                info!("Listen on address: {}", listen_address);
                                network_state
                                    .listened_addrs
                                    .write()
                                    .push(listen_address.clone());
                            }
                            Err(err) => {
                                warn!(
                                    "Listen on address {} failed, due to error: {}",
                                    addr.clone(),
                                    err
                                );
                                start_sender
                                    .send(Err(Error::P2P(P2PError::Transport(err))))
                                    .expect("channel abnormal shutdown");
                                return;
                            }
                        };
                    }
                    start_sender.send(Ok(())).unwrap();
                }

                p2p::runtime::spawn(async move { p2p_service.run().await });
                tokio::select! {
                    _ = receiver.cancelled() => {
                        info!("NetworkService receive exit signal, start shutdown...");
                        let _ = p2p_control.shutdown().await;
                        // Drop senders to stop all corresponding background task
                        drop(bg_signals);

                        info!("NetworkService shutdown now");
                    },
                    else => {
                        let _ = p2p_control.shutdown().await;
                        // Drop senders to stop all corresponding background task
                        drop(bg_signals);
                    },
                }
            });
        }
        for (mut service, mut receiver) in bg_receivers {
            handle.spawn_task(async move {
                loop {
                    tokio::select! {
                        _ = &mut service => {},
                        _ = &mut receiver => break
                    }
                }
            });
        }
        #[cfg(not(target_family = "wasm"))]
        if let Ok(Err(e)) = start_receiver.recv() {
            return Err(e);
        }

        Ok(NetworkController {
            version,
            network_state,
            p2p_control,
            ping_controller,
        })
    }
}

/// Network controller
#[derive(Clone)]
pub struct NetworkController {
    version: String,
    network_state: Arc<NetworkState>,
    p2p_control: ServiceControl,
    ping_controller: Option<Sender<()>>,
}

impl NetworkController {
    /// Node listen address list
    pub fn public_urls(&self, max_urls: usize) -> Vec<(String, u8)> {
        self.network_state.public_urls(max_urls)
    }

    /// ckb version
    pub fn version(&self) -> &String {
        &self.version
    }

    /// Node peer id's base58 format string
    pub fn node_id(&self) -> String {
        self.network_state.node_id()
    }

    /// p2p service control
    pub fn p2p_control(&self) -> &ServiceControl {
        &self.p2p_control
    }

    /// async p2p service control
    pub fn async_p2p_control(&self) -> ServiceAsyncControl {
        self.p2p_control.clone().into()
    }

    /// Dial remote node
    pub fn add_node(&self, address: Multiaddr) {
        self.network_state.add_node(&self.p2p_control, address)
    }

    /// Add a public_addr to NetworkState.public_addrs
    pub fn add_public_addr(&self, public_addr: Multiaddr) {
        self.network_state.add_public_addr(public_addr)
    }

    /// Disconnect session with peer id
    pub fn remove_node(&self, peer_id: &PeerId) {
        if let Some(session_id) = self
            .network_state
            .peer_registry
            .read()
            .get_key_by_peer_id(peer_id)
        {
            if let Err(err) =
                disconnect_with_message(&self.p2p_control, session_id, "disconnect manually")
            {
                debug!("Disconnect failed {:?}, error: {:?}", session_id, err);
            }
        } else {
            error!("Cannot find peer {:?}", peer_id);
        }
    }

    /// Get banned peer list
    pub fn get_banned_addrs(&self) -> Vec<BannedAddr> {
        self.network_state
            .peer_store
            .lock()
            .ban_list()
            .get_banned_addrs()
    }

    /// Clear banned list
    pub fn clear_banned_addrs(&self) {
        self.network_state.peer_store.lock().clear_ban_list();
    }

    /// Get address info from peer store
    pub fn addr_info(&self, addr: &Multiaddr) -> Option<AddrInfo> {
        self.network_state
            .peer_store
            .lock()
            .addr_manager()
            .get(addr)
            .cloned()
    }

    /// Ban an ip
    pub fn ban(&self, address: IpNetwork, ban_until: u64, ban_reason: String) {
        self.disconnect_peers_in_ip_range(address, &ban_reason);
        self.network_state
            .peer_store
            .lock()
            .ban_network(address, ban_until, ban_reason)
    }

    /// Unban an ip
    pub fn unban(&self, address: &IpNetwork) {
        self.network_state
            .peer_store
            .lock()
            .mut_ban_list()
            .unban_network(address);
    }

    /// Return all connected peers' information
    pub fn connected_peers(&self) -> Vec<(PeerIndex, Peer)> {
        self.network_state.with_peer_registry(|reg| {
            reg.peers()
                .iter()
                .map(|(peer_index, peer)| (*peer_index, peer.clone()))
                .collect::<Vec<_>>()
        })
    }

    /// Ban an peer through peer index
    pub fn ban_peer(&self, peer_index: PeerIndex, duration: Duration, reason: String) {
        self.network_state
            .ban_session(&self.p2p_control, peer_index, duration, reason);
    }

    /// disconnect peers with matched peer_ip or peer_ip_network, eg: 192.168.0.2 or 192.168.0.0/24
    fn disconnect_peers_in_ip_range(&self, address: IpNetwork, reason: &str) {
        let canonical_range = crate::peer_store::ban_list::canonicalize_ip_network(address);
        self.network_state.with_peer_registry(|reg| {
            reg.peers().iter().for_each(|(peer_index, peer)| {
                if let Some(addr) = multiaddr_to_socketaddr(&peer.connected_addr) {
                    let ip = addr.ip();
                    let canonical_ip = ip.to_canonical();
                    if canonical_range.contains(canonical_ip)
                        || (canonical_ip != ip && canonical_range.contains(ip))
                    {
                        let _ = disconnect_with_message(
                            &self.p2p_control,
                            *peer_index,
                            &format!("Ban peer {}, reason: {}", addr.ip(), reason),
                        );
                    }
                }
            })
        });
    }

    fn try_broadcast(
        &self,
        quick: bool,
        target: Option<SessionId>,
        proto_id: ProtocolId,
        data: Bytes,
    ) -> Result<(), SendErrorKind> {
        let now = Instant::now();
        loop {
            let target = target
                .map(TargetSession::Single)
                .unwrap_or(TargetSession::All);
            let result = if quick {
                self.p2p_control
                    .quick_filter_broadcast(target, proto_id, data.clone())
            } else {
                self.p2p_control
                    .filter_broadcast(target, proto_id, data.clone())
            };
            match result {
                Ok(()) => {
                    return Ok(());
                }
                Err(SendErrorKind::WouldBlock) => {
                    if Instant::now().saturating_duration_since(now) > P2P_SEND_TIMEOUT {
                        warn!("Broadcast message to {} timeout", proto_id);
                        return Err(SendErrorKind::WouldBlock);
                    }
                    thread::sleep(P2P_TRY_SEND_INTERVAL);
                }
                Err(err) => {
                    warn!("Broadcast message to {} failed: {:?}", proto_id, err);
                    return Err(err);
                }
            }
        }
    }

    fn broadcast_inner<S: Spawn>(
        &self,
        quick: bool,
        target: TargetSession,
        proto_id: ProtocolId,
        data: Bytes,
        handle: &S,
    ) {
        let async_control: ServiceAsyncControl = self.p2p_control.clone().into();

        handle.spawn_task(async move {
            if quick {
                let _ignore = async_control
                    .quick_filter_broadcast(target, proto_id, data)
                    .await;
            } else {
                let _ignore = async_control.filter_broadcast(target, proto_id, data).await;
            }
        })
    }

    /// Broadcast a message to all connected peers
    pub fn broadcast(&self, proto_id: ProtocolId, data: Bytes) -> Result<(), SendErrorKind> {
        self.try_broadcast(false, None, proto_id, data)
    }

    /// Broadcast a message to all connected peers through quick queue
    pub fn quick_broadcast(&self, proto_id: ProtocolId, data: Bytes) -> Result<(), SendErrorKind> {
        self.try_broadcast(true, None, proto_id, data)
    }

    /// Send message to one connected peer
    pub fn send_message_to(
        &self,
        session_id: SessionId,
        proto_id: ProtocolId,
        data: Bytes,
    ) -> Result<(), SendErrorKind> {
        self.try_broadcast(false, Some(session_id), proto_id, data)
    }

    /// Broadcast a message to all connected peers
    pub fn broadcast_with_handle<S: Spawn>(&self, proto_id: ProtocolId, data: Bytes, handle: &S) {
        self.broadcast_inner(false, TargetSession::All, proto_id, data, handle)
    }

    /// Broadcast a message to all connected peers through quick queue
    pub fn quick_broadcast_with_handle<S: Spawn>(
        &self,
        proto_id: ProtocolId,
        data: Bytes,
        handle: &S,
    ) {
        self.broadcast_inner(true, TargetSession::All, proto_id, data, handle)
    }

    /// Send message to one connected peer
    pub fn send_message_to_with_handle<S: Spawn>(
        &self,
        session_id: SessionId,
        proto_id: ProtocolId,
        data: Bytes,
        handle: &S,
    ) {
        self.broadcast_inner(
            false,
            TargetSession::Single(session_id),
            proto_id,
            data,
            handle,
        )
    }

    /// network message processing controller, always true, if false, discard any received messages
    pub fn is_active(&self) -> bool {
        self.network_state.is_active()
    }

    /// Change active status, if set false discard any received messages
    pub fn set_active(&self, active: bool) {
        self.network_state.active.store(active, Ordering::Release);
    }

    /// Return all connected peers' protocols info
    pub fn protocols(&self) -> Vec<(ProtocolId, String, Vec<String>)> {
        self.network_state.protocols.read().clone()
    }

    /// Try ping all connected peers
    pub fn ping_peers(&self) {
        if let Some(mut ping_controller) = self.ping_controller.clone() {
            let _ignore = ping_controller.try_send(());
        }
    }
}

/// Disconnect a session without sending a disconnect message, falling back to an
/// async task (or bounded retry off-runtime) if tentacle's command queue is full.
pub(crate) fn disconnect_session(
    control: &ServiceControl,
    peer_index: SessionId,
) -> Result<(), SendErrorKind> {
    match control.disconnect(peer_index) {
        Ok(()) => Ok(()),
        Err(SendErrorKind::WouldBlock) => {
            let async_control: ServiceAsyncControl = control.clone().into();
            #[cfg(not(target_family = "wasm"))]
            {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        if let Err(err) = async_control.disconnect(peer_index).await {
                            debug!("Async disconnect failed {:?}, error: {:?}", peer_index, err);
                        }
                    });
                    return Ok(());
                }
                let now = Instant::now();
                loop {
                    thread::sleep(P2P_TRY_SEND_INTERVAL);
                    match control.disconnect(peer_index) {
                        Ok(()) => return Ok(()),
                        Err(SendErrorKind::WouldBlock) => {
                            if Instant::now().saturating_duration_since(now) > P2P_SEND_TIMEOUT {
                                warn!("Disconnect peer {:?} timeout", peer_index);
                                return Err(SendErrorKind::WouldBlock);
                            }
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
            #[cfg(target_family = "wasm")]
            {
                p2p::runtime::spawn(async move {
                    if let Err(err) = async_control.disconnect(peer_index).await {
                        debug!("Async disconnect failed {:?}, error: {:?}", peer_index, err);
                    }
                });
                Ok(())
            }
        }
        Err(err) => Err(err),
    }
}

// Send an optional message before disconnect a peer
pub(crate) fn disconnect_with_message(
    control: &ServiceControl,
    peer_index: SessionId,
    message: &str,
) -> Result<(), SendErrorKind> {
    if !message.is_empty() {
        let data = Bytes::from(message.as_bytes().to_vec());
        // Must quick send, otherwise this message will be dropped.
        // Best-effort only: never abort the disconnect if the send queue is full.
        if let Err(err) = control.quick_send_message_to(
            peer_index,
            SupportProtocols::DisconnectMessage.protocol_id(),
            data,
        ) {
            debug!(
                "Send disconnect message to {:?} failed: {:?}",
                peer_index, err
            );
        }
    }
    disconnect_session(control, peer_index)
}

pub(crate) async fn async_disconnect_with_message(
    control: &ServiceAsyncControl,
    peer_index: SessionId,
    message: &str,
) -> Result<(), SendErrorKind> {
    if !message.is_empty() {
        let data = Bytes::from(message.as_bytes().to_vec());
        // Must quick send, otherwise this message will be dropped.
        if let Err(err) = control
            .quick_send_message_to(
                peer_index,
                SupportProtocols::DisconnectMessage.protocol_id(),
                data,
            )
            .await
        {
            debug!(
                "Send disconnect message to {:?} failed: {:?}",
                peer_index, err
            );
        }
    }
    control.disconnect(peer_index).await
}

/// Transport type on ckb
#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub enum TransportType {
    /// Tcp
    Tcp,
    /// Ws
    Ws,
    /// Wss only on wasm
    Wss,
}

#[allow(dead_code)]
pub(crate) fn find_type(addr: &Multiaddr) -> TransportType {
    let mut iter = addr.iter();

    iter.find_map(|proto| match proto {
        Protocol::Ws => Some(TransportType::Ws),
        Protocol::Wss => Some(TransportType::Wss),
        _ => None,
    })
    .unwrap_or(TransportType::Tcp)
}

#[cfg(all(test, feature = "simulation", not(target_family = "wasm")))]
mod simulation_lifecycle {
    use super::*;
    use tokio::sync::oneshot;

    fn service(dir: &tempfile::TempDir) -> NetworkService {
        let state = NetworkState::from_config(NetworkConfig {
            path: dir.path().to_owned(),
            max_peers: 19,
            max_outbound_peers: 5,
            ..Default::default()
        })
        .unwrap();
        NetworkService::new(
            Arc::new(state),
            vec![],
            vec![],
            ("dst".into(), "test".into(), Flags::SYNC),
            TransportType::Tcp,
        )
    }

    #[tokio::test]
    async fn cancelling_service_drops_background_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service(&dir);
        let (started, ready) = oneshot::channel();
        let (mut guard, dropped) = oneshot::channel::<()>();
        service.bg_services.push(Box::pin(async move {
            started.send(()).unwrap();
            guard.closed().await;
        }));
        let (_network, _control, task) = service.start_simulation();
        ready.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        tokio::time::timeout(Duration::from_secs(1), dropped)
            .await
            .expect("background task still running")
            .unwrap_err();
    }

    #[tokio::test]
    async fn background_panic_fails_service() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service(&dir);
        let (started, ready) = oneshot::channel();
        service.bg_services.push(Box::pin(async move {
            started.send(()).unwrap();
            panic!("background probe");
        }));
        let (_network, control, task) = service.start_simulation();
        ready.await.unwrap();
        let _ = control.shutdown().await;
        let panic = task.await.unwrap_err().into_panic();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"background probe"));
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod dial_tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, NetworkState, Multiaddr) {
        let dir = tempfile::tempdir().unwrap();
        let state = NetworkState::from_config(NetworkConfig {
            path: dir.path().to_owned(),
            ..Default::default()
        })
        .unwrap();
        let addr: Multiaddr = format!("/ip4/127.0.0.1/tcp/42/p2p/{}", PeerId::random().to_base58())
            .parse()
            .unwrap();
        (dir, state, addr)
    }

    #[test]
    fn dial_registration_is_serialized_with_completion() {
        let (_dir, state, addr) = setup();
        for feeler in [false, true] {
            // Immediate queue failure must allow another attempt.
            assert!(
                state
                    .dial_inner(&addr, feeler, || Err(Error::Dial("full".into())))
                    .is_err()
            );
            assert!(state.dialing_addrs.read().is_empty());
            assert!(!state.peer_registry.read().is_feeler(&addr));

            state
                .dial_inner(&addr, feeler, || {
                    // A completion at the earliest possible point must wait.
                    assert!(state.peer_registry.try_write().is_none());
                    assert!(state.dialing_addrs.try_write().is_none());
                    Ok(())
                })
                .unwrap();
            assert_eq!(state.peer_registry.read().is_feeler(&addr), feeler);
            assert!(
                state
                    .dial_inner(&addr, !feeler, || panic!("duplicate dial"))
                    .is_err()
            );
            state.dial_failed(&addr);
            assert!(state.dialing_addrs.read().is_empty());
            assert!(!state.peer_registry.read().is_feeler(&addr));
        }
    }

    #[test]
    fn regular_dial_success_clears_pending_entry() {
        let (_dir, state, addr) = setup();
        let peer = extract_peer_id(&addr).unwrap();
        state.dial_inner(&addr, false, || Ok(())).unwrap();
        assert!(state.dialing_addrs.read().contains_key(&peer));
        state.dial_success(&addr);
        assert!(!state.dialing_addrs.read().contains_key(&peer));
        assert!(!state.peer_registry.read().is_feeler(&addr));
    }

    #[test]
    fn successful_feeler_allows_retry_only_after_disconnect() {
        let (_dir, state, addr) = setup();
        let peer = extract_peer_id(&addr).unwrap();
        state.dial_inner(&addr, true, || Ok(())).unwrap();
        assert!(state.dialing_addrs.read().contains_key(&peer));
        state.dial_success(&addr);
        assert!(!state.dialing_addrs.read().contains_key(&peer));
        assert!(state.peer_registry.read().is_feeler(&addr));

        // The connected feeler still owns the peer until its disconnect callback.
        assert!(
            state
                .dial_inner(&addr, false, || panic!("active feeler"))
                .is_err()
        );
        state.with_peer_registry_mut(|reg| reg.remove_feeler(&addr));
        assert!(!state.peer_registry.read().is_feeler(&addr));
        state.dial_inner(&addr, true, || Ok(())).unwrap();
        assert!(state.dialing_addrs.read().contains_key(&peer));
        assert!(state.peer_registry.read().is_feeler(&addr));
    }
}
