use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use ckb_logger::{debug, error, trace, warn};
use ckb_systemtime::{Duration, Instant};
use p2p::{
    SessionId, async_trait,
    bytes::Bytes,
    context::{ProtocolContext, ProtocolContextMutRef, SessionContext},
    multiaddr::{Multiaddr, Protocol},
    service::TargetProtocol,
    traits::ServiceProtocol,
    utils::{extract_peer_id, multiaddr_to_socketaddr},
};

mod protocol;

use super::is_allowed_remote_addr;

use crate::{NetworkState, PeerIdentifyInfo, SupportProtocols, peer_store::required_flags_filter};
use ckb_types::{packed, prelude::*};

use protocol::IdentifyMessage;

const MAX_RETURN_LISTEN_ADDRS: usize = 10;
const BAN_ON_NOT_SAME_NET: Duration = Duration::from_secs(5 * 60);
const CHECK_TIMEOUT_TOKEN: u64 = 100;
// Check timeout interval (seconds)
const CHECK_TIMEOUT_INTERVAL: u64 = 1;
const DEFAULT_TIMEOUT: u64 = 8;
const MAX_ADDRS: usize = 10;

/// Whether an address that a remote peer says it observed for us may be recorded.
///
/// Observed addresses are mixed into the listen addresses this node advertises (Identify and
/// HolePunching), so only IP addresses passing `is_allowed_remote_addr` without peer-supplied
/// `/tls` components are kept: no DNS component, no `/tls/<domain>`, and with `global_ip_only`
/// a globally reachable IP (an IPv4-mapped IPv6 address is checked as the IPv4 address it maps to).
fn is_observed_addr_allowed(addr: &Multiaddr, global_ip_only: bool) -> bool {
    multiaddr_to_socketaddr(addr).is_some()
        && !addr.iter().any(|proto| matches!(proto, Protocol::Tls(_)))
        && is_allowed_remote_addr(addr, global_ip_only)
}

/// The misbehavior to report to underlying peer storage
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub enum Misbehavior {
    /// Repeat received message
    DuplicateReceived,
    /// Timeout reached
    Timeout,
    /// Remote peer send invalid data
    InvalidData,
    /// Send too many addresses in listen addresses
    TooManyAddresses(usize),
}

/// Misbehavior report result
pub enum MisbehaveResult {
    /// Continue to run
    Continue,
    /// Disconnect this peer
    Disconnect,
}

impl MisbehaveResult {
    pub fn is_disconnect(&self) -> bool {
        matches!(self, MisbehaveResult::Disconnect)
    }
}

/// Result of registering a session with the Identify protocol
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegisterResult {
    /// Registered peer or active feeler that may exchange listen addresses
    Registered,
    /// Anchor (block-relay-only) peer that should not receive listen addresses
    Anchor,
    /// Unregistered session that must be disconnected immediately
    Unregistered,
}

/// The trait to communicate with underlying peer storage
#[async_trait]
pub trait Callback: Clone + Send {
    /// Register open protocol
    fn register(&self, context: &ProtocolContextMutRef, version: &str) -> RegisterResult;
    /// Whether `session_id` is still known to the peer registry (registered peer or active feeler)
    fn is_known_session(&self, session_id: SessionId) -> bool;
    /// Remove registered identify protocol
    fn unregister(&self, context: &ProtocolContextMutRef);
    /// Received custom message
    async fn received_identify(
        &mut self,
        context: &mut ProtocolContextMutRef<'_>,
        identify: &[u8],
    ) -> MisbehaveResult;
    /// Get custom identify message
    fn identify(&mut self) -> &[u8];
    /// Get local listen addresses
    fn local_listen_addrs(&mut self) -> Vec<Multiaddr>;
    /// Add remote peer's listen addresses
    fn add_remote_listen_addrs(&mut self, session: &SessionContext, addrs: Vec<Multiaddr>);
    /// Add our address observed by remote peer
    fn add_observed_addr(&mut self, addr: Multiaddr, session_id: SessionId) -> MisbehaveResult;
    /// Report misbehavior
    fn misbehave(&mut self, session: &SessionContext, kind: Misbehavior) -> MisbehaveResult;
}

/// Identify protocol
pub struct IdentifyProtocol<T> {
    callback: T,
    remote_infos: HashMap<SessionId, RemoteInfo>,
    global_ip_only: bool,
}

impl<T: Callback> IdentifyProtocol<T> {
    pub fn new(callback: T) -> IdentifyProtocol<T> {
        IdentifyProtocol {
            callback,
            remote_infos: HashMap::default(),
            global_ip_only: true,
        }
    }

    fn check_duplicate(&mut self, context: &mut ProtocolContextMutRef) -> MisbehaveResult {
        let session = context.session;
        let Some(info) = self.remote_infos.get_mut(&session.id) else {
            warn!(
                "IdentifyProtocol received message before remote info was registered, session: {:?}",
                session.id,
            );
            return MisbehaveResult::Disconnect;
        };

        if info.has_received {
            self.callback
                .misbehave(&info.session, Misbehavior::DuplicateReceived)
        } else {
            info.has_received = true;
            MisbehaveResult::Continue
        }
    }

    fn process_listens(
        &mut self,
        context: &mut ProtocolContextMutRef,
        listens: Vec<Multiaddr>,
    ) -> MisbehaveResult {
        let session = context.session;
        if listens.len() > MAX_ADDRS {
            self.callback
                .misbehave(session, Misbehavior::TooManyAddresses(listens.len()))
        } else {
            let global_ip_only = self.global_ip_only;
            let reachable_addrs = listens
                .into_iter()
                .filter(|addr| is_allowed_remote_addr(addr, global_ip_only))
                .collect::<Vec<_>>();
            self.callback
                .add_remote_listen_addrs(session, reachable_addrs);
            MisbehaveResult::Continue
        }
    }

    fn process_observed(
        &mut self,
        context: &mut ProtocolContextMutRef,
        observed: Multiaddr,
    ) -> MisbehaveResult {
        debug!(
            "IdentifyProtocol process observed address, session: {:?}, observed: {}",
            context.session, observed,
        );

        let session = context.session;
        if !is_observed_addr_allowed(&observed, self.global_ip_only) {
            // honest peers in the same local network report private addresses, ignore them
            // instead of treating the peer as misbehaving
            debug!(
                "IdentifyProtocol ignore unreachable observed address {}, session: {:?}",
                observed, session
            );
            return MisbehaveResult::Continue;
        }
        self.callback.add_observed_addr(observed, session.id);
        MisbehaveResult::Continue
    }
}

pub(crate) struct RemoteInfo {
    session: SessionContext,
    connected_at: Instant,
    timeout: Duration,
    has_received: bool,
}

impl RemoteInfo {
    fn new(session: SessionContext, timeout: Duration) -> RemoteInfo {
        RemoteInfo {
            session,
            connected_at: crate::monotonic_now(),
            timeout,
            has_received: false,
        }
    }
}

#[async_trait]
impl<T: Callback> ServiceProtocol for IdentifyProtocol<T> {
    async fn init(&mut self, context: &mut ProtocolContext) {
        let proto_id = context.proto_id;
        if let Err(err) = context
            .set_service_notify(
                proto_id,
                Duration::from_secs(CHECK_TIMEOUT_INTERVAL),
                CHECK_TIMEOUT_TOKEN,
            )
            .await
        {
            error!("IdentifyProtocol init error: {:?}", err)
        }
    }

    async fn connected(&mut self, context: ProtocolContextMutRef<'_>, version: &str) {
        let session = context.session;
        debug!("IdentifyProtocol connected, session: {:?}", session);
        let listen_addrs = match self.callback.register(&context, version) {
            RegisterResult::Unregistered => {
                debug!(
                    "IdentifyProtocol disconnect unregistered session: {:?}",
                    session
                );
                let _ = context.disconnect(session.id).await;
                return;
            }
            RegisterResult::Anchor => Vec::new(),
            RegisterResult::Registered => self
                .callback
                .local_listen_addrs()
                .iter()
                .filter(|addr| is_allowed_remote_addr(addr, self.global_ip_only))
                .take(MAX_ADDRS)
                .cloned()
                .collect(),
        };
        let remote_info = RemoteInfo::new(session.clone(), Duration::from_secs(DEFAULT_TIMEOUT));
        self.remote_infos.insert(session.id, remote_info);

        let identify = self.callback.identify();
        let max_frame_length = SupportProtocols::Identify.max_frame_length();
        match IdentifyMessage::new(listen_addrs, session.address.clone(), identify)
            .encode_within_limit(max_frame_length)
        {
            Ok(data) => {
                let _ = context
                    .quick_send_message(data)
                    .await
                    .map_err(|err| error!("IdentifyProtocol quick_send_message, error: {:?}", err));
            }
            Err(encoded_len) => {
                error!(
                    "IdentifyProtocol base message ({} bytes) exceeds {}-byte frame limit, session: {:?}",
                    encoded_len, max_frame_length, session
                );
                let _ = context.disconnect(session.id).await;
            }
        }
    }

    async fn disconnected(&mut self, context: ProtocolContextMutRef<'_>) {
        let was_registered = self.remote_infos.remove(&context.session.id).is_some();
        debug!(
            "IdentifyProtocol disconnected, session: {:?}, registered: {}",
            context.session, was_registered
        );
        if was_registered {
            self.callback.unregister(&context);
        }
    }

    async fn received(&mut self, mut context: ProtocolContextMutRef<'_>, data: Bytes) {
        let session = context.session;
        if !self.remote_infos.contains_key(&session.id)
            || !self.callback.is_known_session(session.id)
        {
            debug!(
                "IdentifyProtocol ignore message from unregistered session: {:?}",
                session.id
            );
            let _ = context.disconnect(session.id).await;
            return;
        }

        match IdentifyMessage::decode(&data) {
            Some(message) => {
                trace!(
                    "IdentifyProtocol received, session: {:?}, listen_addrs: {:?}, observed_addr: {}",
                    context.session, message.listen_addrs, message.observed_addr
                );

                // Interrupt processing if error, avoid pollution
                if let MisbehaveResult::Disconnect = self.check_duplicate(&mut context) {
                    error!(
                        "Disconnect IdentifyProtocol session {:?} due to duplication.",
                        session
                    );
                    let _ = context.disconnect(session.id).await;
                    return;
                }
                if let MisbehaveResult::Disconnect = self
                    .callback
                    .received_identify(&mut context, message.identify)
                    .await
                {
                    error!(
                        "Disconnect IdentifyProtocol session {:?} due to invalid identify message.",
                        session,
                    );
                    let _ = context.disconnect(session.id).await;
                    return;
                }
                if let MisbehaveResult::Disconnect =
                    self.process_listens(&mut context, message.listen_addrs.clone())
                {
                    error!(
                        "Disconnect IdentifyProtocol session {:?} due to invalid listen addrs: {:?}.",
                        session, message.listen_addrs,
                    );
                    let _ = context.disconnect(session.id).await;
                    return;
                }
                if let MisbehaveResult::Disconnect =
                    self.process_observed(&mut context, message.observed_addr.clone())
                {
                    error!(
                        "Disconnect IdentifyProtocol session {:?} due to invalid observed addr: {}.",
                        session, message.observed_addr,
                    );
                    let _ = context.disconnect(session.id).await;
                }
            }
            None => {
                if self
                    .callback
                    .misbehave(session, Misbehavior::InvalidData)
                    .is_disconnect()
                {
                    let _ = context.disconnect(session.id).await;
                }
            }
        }
    }

    async fn notify(&mut self, context: &mut ProtocolContext, _token: u64) {
        if crate::seeded_network_rng_active() {
            for id in super::sorted_session_ids(self.remote_infos.keys().copied()) {
                check_timeout(&mut self.callback, context, id, &self.remote_infos[&id]).await;
            }
        } else {
            for (session_id, info) in &self.remote_infos {
                check_timeout(&mut self.callback, context, *session_id, info).await;
            }
        }
    }
}

async fn check_timeout<T: Callback>(
    callback: &mut T,
    context: &mut ProtocolContext,
    session_id: SessionId,
    info: &RemoteInfo,
) {
    if !info.has_received && (info.connected_at + info.timeout) <= crate::monotonic_now() {
        let result = callback.misbehave(&info.session, Misbehavior::Timeout);
        if result.is_disconnect() {
            let _ = context.disconnect(session_id).await;
        }
    }
}

#[derive(Clone)]
pub struct IdentifyCallback {
    network_state: Arc<NetworkState>,
    identify: Identify,
}

impl IdentifyCallback {
    pub(crate) fn new(
        network_state: Arc<NetworkState>,
        name: String,
        client_version: String,
        flags: Flags,
    ) -> IdentifyCallback {
        IdentifyCallback {
            network_state,
            identify: Identify::new(name, flags, client_version),
        }
    }

    fn listen_addrs(&self) -> Vec<Multiaddr> {
        let addrs = self.network_state.public_addrs(MAX_RETURN_LISTEN_ADDRS * 2);
        addrs
            .into_iter()
            .take(MAX_RETURN_LISTEN_ADDRS)
            .collect::<Vec<_>>()
    }
}

#[async_trait]
impl Callback for IdentifyCallback {
    fn register(&self, context: &ProtocolContextMutRef, version: &str) -> RegisterResult {
        let session_id = context.session.id;
        self.network_state.with_peer_registry_mut(|reg| {
            if let Some(peer) = reg.get_peer_mut(session_id) {
                peer.protocols.insert(context.proto_id, version.to_owned());
                if peer.is_block_relay_only() {
                    RegisterResult::Anchor
                } else {
                    RegisterResult::Registered
                }
            } else if reg.is_active_feeler_session(session_id) {
                RegisterResult::Registered
            } else {
                RegisterResult::Unregistered
            }
        })
    }

    fn is_known_session(&self, session_id: SessionId) -> bool {
        self.network_state
            .with_peer_registry(|reg| reg.is_known_session(session_id))
    }

    fn unregister(&self, context: &ProtocolContextMutRef) {
        if context.session.ty.is_outbound() {
            // Due to the filtering strategy of the peer store, if the node is
            // disconnected after a long connection is maintained for more than seven days,
            // it is possible that the node will be accidentally evicted, so it is necessary
            // to reset the last_connected_time of the node when disconnected.
            self.network_state.with_peer_store_mut(|peer_store| {
                peer_store.update_outbound_addr_last_connected_ms(context.session.address.clone());
            });
        }
    }

    fn identify(&mut self) -> &[u8] {
        self.identify.encode()
    }

    async fn received_identify(
        &mut self,
        context: &mut ProtocolContextMutRef<'_>,
        identify: &[u8],
    ) -> MisbehaveResult {
        match self.identify.verify(identify) {
            None => {
                self.network_state.ban_session(
                    &context.control().clone().into(),
                    context.session.id,
                    BAN_ON_NOT_SAME_NET,
                    "The nodes are not on the same network".to_string(),
                );
                MisbehaveResult::Disconnect
            }
            Some((flags, client_version)) => {
                let is_registered_peer = self.network_state.with_peer_registry_mut(|registry| {
                    if let Some(peer) = registry.get_peer_mut(context.session.id) {
                        peer.identify_info = Some(PeerIdentifyInfo {
                            client_version,
                            flags,
                        });
                        true
                    } else {
                        false
                    }
                });
                let is_active_feeler = !is_registered_peer
                    && context.session.ty.is_outbound()
                    && self.network_state.with_peer_registry_mut(|reg| {
                        reg.change_feeler_flags_for_session(
                            context.session.id,
                            &context.session.address,
                            flags,
                        )
                    });
                if !is_registered_peer && !is_active_feeler {
                    debug!(
                        "IdentifyProtocol ignore identify from unregistered session: {:?}",
                        context.session.id
                    );
                    return MisbehaveResult::Disconnect;
                }

                let required_flags = self.network_state.required_flags;

                if context.session.ty.is_outbound() {
                    // why don't set inbound here?
                    // because inbound address can't feeler during staying connected
                    // and if set it to peer store, it will be broadcast to the entire network,
                    // but this is an unverified address

                    self.network_state.with_peer_store_mut(|peer_store| {
                        peer_store.add_outbound_addr(context.session.address.clone(), flags);
                    });

                    if is_active_feeler {
                        let _ = context
                            .open_protocols(
                                context.session.id,
                                TargetProtocol::Single(SupportProtocols::Feeler.protocol_id()),
                            )
                            .await;
                    } else if required_flags_filter(required_flags, flags) {
                        // The remote end can support all local protocols.
                        let _ = context
                            .open_protocols(
                                context.session.id,
                                TargetProtocol::Filter(Box::new(move |id| {
                                    id != &SupportProtocols::Feeler.protocol_id()
                                })),
                            )
                            .await;
                    } else {
                        // The remote end cannot support all local protocols.
                        warn!(
                            "Session closed from IdentifyProtocol due to peer's flag not meeting the requirements"
                        );
                        return MisbehaveResult::Disconnect;
                    }
                }
                MisbehaveResult::Continue
            }
        }
    }

    /// Get local listen addresses
    fn local_listen_addrs(&mut self) -> Vec<Multiaddr> {
        let mut listens = self.listen_addrs();

        if listens.len() < MAX_RETURN_LISTEN_ADDRS {
            let observe_addrs = self
                .network_state
                .observed_addrs(MAX_RETURN_LISTEN_ADDRS - listens.len());
            listens.extend(observe_addrs);
            listens
        } else {
            listens
        }
    }

    fn add_remote_listen_addrs(&mut self, session: &SessionContext, addrs: Vec<Multiaddr>) {
        trace!(
            "IdentifyProtocol add remote listening addresses, session: {:?}, addresses : {:?}",
            session, addrs,
        );
        let Some(flags) = self.network_state.with_peer_registry_mut(|reg| {
            if let Some(peer) = reg.get_peer_mut(session.id) {
                peer.listened_addrs = addrs.clone();
                Some(
                    peer.identify_info
                        .as_ref()
                        .map(|a| a.flags)
                        .unwrap_or(Flags::COMPATIBILITY),
                )
            } else {
                reg.feeler_flags_for_session(session.id, &session.address)
            }
        }) else {
            debug!(
                "IdentifyProtocol ignore listen addrs from unregistered session: {:?}",
                session.id
            );
            return;
        };
        self.network_state.with_peer_store_mut(|peer_store| {
            for addr in addrs {
                if let Err(err) = peer_store.add_addr(addr.clone(), flags) {
                    error!("IdentifyProtocol failed to add address to peer store, address: {}, error: {:?}", addr, err);
                }
            }
        })
    }

    fn add_observed_addr(&mut self, mut addr: Multiaddr, session_id: SessionId) -> MisbehaveResult {
        let local_peer_id = self.network_state.local_peer_id();
        match extract_peer_id(&addr) {
            Some(peer_id) if &peer_id != local_peer_id => {
                debug!(
                    "IdentifyProtocol ignore observed address with mismatched peer id {}, session: {:?}",
                    addr, session_id
                );
                return MisbehaveResult::Continue;
            }
            Some(_) => {}
            None => {
                addr.push(Protocol::P2P(Cow::Borrowed(local_peer_id.as_bytes())));
            }
        }

        self.network_state.add_observed_addr(session_id, addr);
        // NOTE: for future usage
        MisbehaveResult::Continue
    }

    fn misbehave(&mut self, session: &SessionContext, reason: Misbehavior) -> MisbehaveResult {
        error!(
            "IdentifyProtocol detects abnormal behavior, session: {:?}, reason: {:?}",
            session, reason
        );
        MisbehaveResult::Disconnect
    }
}

#[derive(Clone)]
struct Identify {
    name: String,
    encode_data: ckb_types::bytes::Bytes,
}

impl Identify {
    fn new(name: String, flags: Flags, client_version: String) -> Self {
        Identify {
            encode_data: packed::Identify::new_builder()
                .name(name.as_str())
                .flag(flags.bits())
                .client_version(client_version.as_str())
                .build()
                .as_bytes(),
            name,
        }
    }

    fn encode(&mut self) -> &[u8] {
        &self.encode_data
    }

    fn verify(&self, data: &[u8]) -> Option<(Flags, String)> {
        let reader = packed::IdentifyReader::from_slice(data).ok()?;

        let name = reader.name().as_utf8().ok()?.to_owned();
        if self.name != name {
            warn!(
                "IdentifyProtocol detects peer has different network identifiers, local network id: {}, remote network id: {}",
                self.name, name,
            );
            return None;
        }

        let flag: u64 = reader.flag().into();
        if flag == 0 {
            return None;
        }

        let raw_client_version = reader.client_version().as_utf8().ok()?.to_owned();

        Some((Flags::from_bits_truncate(flag), raw_client_version))
    }
}

bitflags::bitflags! {
    /// Node Function Identification
    #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
    pub struct Flags: u64 {
        /// Compatibility reserved
        const COMPATIBILITY = 0b1;
        /// Discovery protocol, which can provide peers data service
        const DISCOVERY = 0b10;
        /// Sync protocol can provide Block and Header download service
        const SYNC = 0b100;
        /// Relay protocol, which can provide CompactBlock and Transaction broadcast/forwarding services
        const RELAY = 0b1000;
        /// Light client protocol, which can provide Block / Transaction data and existence-proof services
        const LIGHT_CLIENT = 0b10000;
        /// Client-side block filter protocol can provide BlockFilter download service
        const BLOCK_FILTER = 0b100000;
    }
}

#[cfg(test)]
mod tests;
