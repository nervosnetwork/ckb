pub(crate) mod disconnect_message;
pub(crate) mod discovery;
pub(crate) mod feeler;
pub(crate) mod identify;
pub(crate) mod ping;
pub(crate) mod support_protocols;

#[cfg(not(target_family = "wasm"))]
pub(crate) mod hole_punching;

#[cfg(test)]
mod tests;

use ckb_logger::{debug, trace};
use futures::{Future, FutureExt};
use p2p::{
    ProtocolId, SessionId, async_trait,
    builder::MetaBuilder,
    bytes::Bytes,
    context::{ProtocolContext, ProtocolContextMutRef},
    multiaddr::{Multiaddr, Protocol},
    service::{ProtocolHandle, ProtocolMeta, ServiceAsyncControl, ServiceControl, TargetSession},
    traits::ServiceProtocol,
};
use std::{
    collections::HashSet,
    io,
    net::IpAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio_util::codec::length_delimited;

/// Alias session id
pub type PeerIndex = SessionId;
/// Boxed future task
pub type BoxedFutureTask = Pin<Box<dyn Future<Output = ()> + 'static + Send>>;

use crate::{
    Behaviour, Error, NetworkState, Peer, ProtocolVersion,
    compress::{
        LengthDelimitedCodecWithCompress, OutboundPayloadLimits, clamp_decoded_payload_limit,
        default_decoded_payload_limit,
    },
    network::{async_disconnect_with_message, disconnect_with_message},
};

#[cfg(not(target_family = "wasm"))]
use crate::SupportProtocols;

/// Whether an IP address is a globally reachable unicast address per IANA
/// Special-Purpose Address Registries (RFC 6890 / RFC 8190 / RFC 9637).
///
/// IPv4-mapped IPv6 addresses are normalized to IPv4 before checking, and
/// RFC 6052 well-known NAT64 addresses (`64:ff9b::/96`) validate their
/// embedded IPv4 address.
pub(crate) fn is_globally_reachable_unicast(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, c, d] = v4.octets();
            !(a == 0 // 0.0.0.0/8 ("this network")
                || v4.is_private() // 10/8, 172.16/12, 192.168/16
                || (a == 100 && (b & 0b1100_0000) == 64) // 100.64.0.0/10 (RFC 6598 shared)
                || v4.is_loopback() // 127.0.0.0/8
                || v4.is_link_local() // 169.254.0.0/16
                || (a == 192 && b == 0 && c == 0 && d != 9 && d != 10) // 192.0.0.0/24 except .9/.10
                || v4.is_documentation() // 192.0.2/24, 198.51.100/24, 203.0.113/24
                || (a == 192 && b == 88 && c == 99 && d == 2) // 192.88.99.2/32 (RFC 6751 6a44-relay)
                || (a == 198 && (b & 0xfe) == 18) // 198.18.0.0/15 (RFC 2544 benchmarking)
                || v4.is_multicast() // 224.0.0.0/4
                || a >= 240) // 240.0.0.0/4 (reserved + 255.255.255.255)
        }
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            // RFC 6052 well-known NAT64 prefix (64:ff9b::/96) is globally reachable,
            // provided the embedded IPv4 address is itself globally reachable unicast.
            if seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2..6] == [0, 0, 0, 0] {
                let embedded = std::net::Ipv4Addr::from(((seg[6] as u32) << 16) | (seg[7] as u32));
                return is_globally_reachable_unicast(IpAddr::V4(embedded));
            }
            let is_ietf_non_global = seg[0] == 0x2001
                && seg[1] < 0x0200
                && !(seg == [0x2001, 0x0001, 0, 0, 0, 0, 0, 1] // 2001:1::1/128 (PCP)
                    || seg == [0x2001, 0x0001, 0, 0, 0, 0, 0, 2] // 2001:1::2/128 (TURN)
                    || seg == [0x2001, 0x0001, 0, 0, 0, 0, 0, 3] // 2001:1::3/128 (DNS-SD SRP)
                    || seg[1] == 0x0003 // 2001:3::/32 (AMT)
                    || (seg[1] == 0x0004 && seg[2] == 0x0112) // 2001:4:112::/48 (AS112-v6)
                    || (seg[1] & 0xfff0) == 0x0020 // 2001:20::/28 (ORCHIDv2)
                    || (seg[1] & 0xfff0) == 0x0030); // 2001:30::/28 (RFC 9374 DRIP DETs)
            !(seg[..6] == [0, 0, 0, 0, 0, 0] // ::/128, ::1/128, deprecated ::/96
                || seg[..6] == [0, 0, 0, 0, 0xffff, 0] // ::ffff:0:0:0/96 (RFC 2765 SIIT)
                || (seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 1) // 64:ff9b:1::/48 (RFC 8215)
                || seg[..4] == [0x0100, 0, 0, 0] // 100::/64 (RFC 6666 discard-only)
                || seg[..4] == [0x0100, 0, 0, 1] // 100:0:0:1::/64 (RFC 9780 dummy prefix)
                || is_ietf_non_global // 2001::/23 non-global assignments
                || (seg[0] == 0x2001 && seg[1] == 0x0db8) // 2001:db8::/32 (RFC 3849 doc)
                || (seg[0] == 0x3fff && seg[1] < 0x1000) // 3fff::/20 (RFC 9637 doc)
                || seg[0] == 0x5f00 // 5f00::/16 (RFC 9602 SRv6 SIDs)
                || (seg[0] & 0xfe00) == 0xfc00 // fc00::/7 (unique local)
                || (seg[0] & 0xffc0) == 0xfe80 // fe80::/10 (link local)
                || (seg[0] & 0xffc0) == 0xfec0 // fec0::/10 (deprecated site local)
                || v6.is_multicast()) // ff00::/8 (multicast, incl. ff0e::/16)
        }
    }
}

/// Maximum length of a DNS hostname in a TLS SNI / `/tls/<domain>` component:
/// 253 ASCII bytes in dot-separated form without a trailing dot (255 wire octets
/// per RFC 1035 §2.3.4 minus the leading label length and trailing null root).
///
/// References:
/// - <https://datatracker.ietf.org/doc/html/rfc1035#section-2.3.4>
/// - <https://datatracker.ietf.org/doc/html/rfc6066#section-3>
const MAX_TLS_DOMAIN_LEN: usize = 253;

fn check_ip_tcp_tail<'a>(
    ip: IpAddr,
    mut iter: impl Iterator<Item = Protocol<'a>>,
    global_ip_only: bool,
) -> bool {
    match iter.next() {
        Some(Protocol::Tcp(port)) if port != 0 => {}
        _ => return false,
    }
    let (mut has_p2p, mut has_tls, mut has_ws) = (false, false, false);
    for proto in iter {
        match proto {
            Protocol::P2P(_) if !has_p2p => has_p2p = true,
            Protocol::Tls(domain) if !has_tls && domain.len() <= MAX_TLS_DOMAIN_LEN => {
                has_tls = true
            }
            Protocol::Ws | Protocol::Wss if !has_ws => has_ws = true,
            _ => return false,
        }
    }
    !global_ip_only || is_globally_reachable_unicast(ip)
}

/// Whether an address is acceptable to advertise to, or accept from, a remote peer.
///
/// Only canonical single-endpoint addresses are accepted:
/// - `/ip4|ip6/<ip>/tcp/<port != 0>` with optional `/p2p`, `/tls`, `/ws|/wss`
/// - `/onion3/<addr>:<port != 0>` with optional `/p2p`
///
/// This rejects DNS components, multiple IP/TCP pairs, and interleaved transport
/// layers that `base_addr()` could collapse into a different socket address.
pub(crate) fn is_allowed_remote_addr(addr: &Multiaddr, global_ip_only: bool) -> bool {
    let mut iter = addr.iter();
    match iter.next() {
        Some(Protocol::Ip4(ip)) => check_ip_tcp_tail(IpAddr::V4(ip), iter, global_ip_only),
        Some(Protocol::Ip6(ip)) => check_ip_tcp_tail(IpAddr::V6(ip), iter, global_ip_only),
        Some(Protocol::Onion3(onion)) if onion.port() != 0 => {
            let mut has_p2p = false;
            for proto in iter {
                match proto {
                    Protocol::P2P(_) if !has_p2p => has_p2p = true,
                    _ => return false,
                }
            }
            true
        }
        _ => false,
    }
}

pub(crate) fn has_dns_component(addr: &Multiaddr) -> bool {
    addr.iter()
        .any(|protocol| matches!(protocol, Protocol::Dns4(_) | Protocol::Dns6(_)))
}

/// Abstract protocol context
#[async_trait]
pub trait CKBProtocolContext: Send {
    /// Set notify to tentacle
    // Interact with underlying p2p service
    async fn set_notify(&self, interval: Duration, token: u64) -> Result<(), Error>;
    /// Remove notify
    async fn remove_notify(&self, token: u64) -> Result<(), Error>;
    /// Send message through quick queue
    async fn async_quick_send_message(
        &self,
        proto_id: ProtocolId,
        peer_index: PeerIndex,
        data: Bytes,
    ) -> Result<(), Error>;
    /// Send message through quick queue
    async fn async_quick_send_message_to(
        &self,
        peer_index: PeerIndex,
        data: Bytes,
    ) -> Result<(), Error>;
    /// Filter broadcast message through quick queue
    async fn async_quick_filter_broadcast(
        &self,
        target: TargetSession,
        data: Bytes,
    ) -> Result<(), Error>;
    /// spawn a future task, if `blocking` is true we use tokio_threadpool::blocking to handle the task.
    async fn async_future_task(&self, task: BoxedFutureTask, blocking: bool) -> Result<(), Error>;
    /// Send message
    async fn async_send_message(
        &self,
        proto_id: ProtocolId,
        peer_index: PeerIndex,
        data: Bytes,
    ) -> Result<(), Error>;
    /// Send message
    async fn async_send_message_to(&self, peer_index: PeerIndex, data: Bytes) -> Result<(), Error>;
    /// Filter broadcast message
    async fn async_filter_broadcast(&self, target: TargetSession, data: Bytes)
    -> Result<(), Error>;
    /// Filter broadcast message through queue and specify protocol id
    async fn async_filter_broadcast_with_proto(
        &self,
        proto_id: ProtocolId,
        target: TargetSession,
        data: Bytes,
    ) -> Result<(), Error>;
    /// Filter broadcast message through quick queue and specify protocol id
    async fn async_quick_filter_broadcast_with_proto(
        &self,
        proto_id: ProtocolId,
        target: TargetSession,
        data: Bytes,
    ) -> Result<(), Error>;
    /// Disconnect session
    async fn async_disconnect(&self, peer_index: PeerIndex, message: &str) -> Result<(), Error>;
    /// Send message through quick queue
    fn quick_send_message(
        &self,
        proto_id: ProtocolId,
        peer_index: PeerIndex,
        data: Bytes,
    ) -> Result<(), Error>;
    /// Send message through quick queue
    fn quick_send_message_to(&self, peer_index: PeerIndex, data: Bytes) -> Result<(), Error>;
    /// Filter broadcast message through quick queue
    fn quick_filter_broadcast(&self, target: TargetSession, data: Bytes) -> Result<(), Error>;
    /// Filter broadcast message through quick queue and specify protocol id
    fn quick_filter_broadcast_with_proto(
        &self,
        proto_id: ProtocolId,
        target: TargetSession,
        data: Bytes,
    ) -> Result<(), Error>;
    /// spawn a future task, if `blocking` is true we use tokio_threadpool::blocking to handle the task.
    fn future_task(&self, task: BoxedFutureTask, blocking: bool) -> Result<(), Error>;
    /// Send message
    fn send_message(
        &self,
        proto_id: ProtocolId,
        peer_index: PeerIndex,
        data: Bytes,
    ) -> Result<(), Error>;
    /// Send message
    fn send_message_to(&self, peer_index: PeerIndex, data: Bytes) -> Result<(), Error>;
    /// Filter broadcast message
    fn filter_broadcast(&self, target: TargetSession, data: Bytes) -> Result<(), Error>;
    /// Disconnect session
    fn disconnect(&self, peer_index: PeerIndex, message: &str) -> Result<(), Error>;
    // Interact with NetworkState
    /// Get peer info
    fn get_peer(&self, peer_index: PeerIndex) -> Option<Peer>;
    /// Modify peer info
    fn with_peer_mut(&self, peer_index: PeerIndex, f: Box<dyn FnOnce(&mut Peer)>);
    /// Get all session id
    fn connected_peers(&self) -> Vec<PeerIndex>;
    /// Get all full_relay (exclude block-relay-only) id
    fn full_relay_connected_peers(&self) -> Vec<PeerIndex>;
    /// Report peer behavior
    fn report_peer(&self, peer_index: PeerIndex, behaviour: Behaviour);
    /// Ban peer
    fn ban_peer(&self, peer_index: PeerIndex, duration: Duration, reason: String);
    /// current protocol id
    fn protocol_id(&self) -> ProtocolId;
    /// Raw tentacle controller
    fn p2p_control(&self) -> Option<&ServiceControl> {
        None
    }
}

/// type alias of dyn ckb protocol context
pub type BoxedCKBProtocolContext = Arc<dyn CKBProtocolContext + Sync>;

/// Abstract protocol handle base on tentacle service handle
#[async_trait]
pub trait CKBProtocolHandler: Sync + Send {
    /// Init action on service run
    async fn init(&mut self, nc: BoxedCKBProtocolContext);
    /// Called when opening protocol
    async fn connected(
        &mut self,
        _nc: BoxedCKBProtocolContext,
        _peer_index: PeerIndex,
        _version: &str,
    ) {
    }
    /// Whether disconnect cleanup must also run while network message processing is paused.
    fn notify_disconnected_when_inactive(&self) -> bool {
        false
    }
    /// Called when closing protocol
    async fn disconnected(&mut self, _nc: BoxedCKBProtocolContext, _peer_index: PeerIndex) {}
    /// Called when the corresponding protocol message is received
    async fn received(
        &mut self,
        _nc: BoxedCKBProtocolContext,
        _peer_index: PeerIndex,
        _data: Bytes,
    ) {
    }
    /// Called when the Service receives the notify task
    async fn notify(&mut self, _nc: BoxedCKBProtocolContext, _token: u64) {}
    /// Behave like `Stream::poll`
    async fn poll(&mut self, _nc: BoxedCKBProtocolContext) -> Option<()> {
        None
    }
}

/// Help to build protocol meta
pub struct CKBProtocol {
    id: ProtocolId,
    // for example: b"/ckb/"
    protocol_name: String,
    // supported version, used to check protocol version
    supported_versions: Vec<ProtocolVersion>,
    max_frame_length: usize,
    decoded_payload_limit: usize,
    handler: Box<dyn CKBProtocolHandler>,
    network_state: Arc<NetworkState>,
    compress: bool,
}

impl CKBProtocol {
    /// New with support protocol
    // a helper constructor to build `CKBProtocol` with `SupportProtocols` enum
    pub fn new_with_support_protocol(
        support_protocol: support_protocols::SupportProtocols,
        handler: Box<dyn CKBProtocolHandler>,
        network_state: Arc<NetworkState>,
    ) -> Self {
        let max_frame_length = support_protocol.max_frame_length();
        CKBProtocol {
            id: support_protocol.protocol_id(),
            max_frame_length,
            decoded_payload_limit: support_protocol.default_decoded_payload_limit(),
            protocol_name: support_protocol.name(),
            supported_versions: support_protocol.support_versions(),
            network_state,
            handler,
            compress: true,
        }
    }

    /// New with all config
    pub fn new(
        protocol_name: String,
        id: ProtocolId,
        versions: &[ProtocolVersion],
        max_frame_length: usize,
        handler: Box<dyn CKBProtocolHandler>,
        network_state: Arc<NetworkState>,
    ) -> Self {
        CKBProtocol {
            id,
            max_frame_length,
            decoded_payload_limit: default_decoded_payload_limit(max_frame_length),
            network_state,
            handler,
            protocol_name: format!("/ckb/{protocol_name}"),
            supported_versions: {
                let mut versions: Vec<_> = versions.to_vec();
                versions.sort_by(|a, b| b.cmp(a));
                versions
            },
            compress: true,
        }
    }

    /// Enable or disable compression, default is enabled
    pub fn compress(mut self, enable: bool) -> Self {
        self.compress = enable;
        self
    }

    /// Raise the maximum decompressed payload size for this protocol.
    ///
    /// The wire frame limit is unchanged; this is for protocols whose
    /// legitimate messages compress below the wire limit but decompress above
    /// it (LightClient, RelayV3, and Sync on custom chains). The decoded budget
    /// is never lowered below its current value or the wire-derived default.
    pub fn with_decoded_payload_limit(mut self, limit: usize) -> Self {
        self.decoded_payload_limit = self
            .decoded_payload_limit
            .max(clamp_decoded_payload_limit(limit, self.max_frame_length));
        self
    }

    /// Protocol id
    pub fn id(&self) -> ProtocolId {
        self.id
    }

    /// Protocol name
    pub fn protocol_name(&self) -> String {
        self.protocol_name.clone()
    }

    /// Whether support this version
    pub fn match_version(&self, version: ProtocolVersion) -> bool {
        self.supported_versions.contains(&version)
    }

    /// Build to tentacle protocol meta
    pub fn build(self) -> ProtocolMeta {
        let protocol_name = self.protocol_name();
        let max_frame_length = self.max_frame_length;
        let decoded_payload_limit = self.decoded_payload_limit;
        self.network_state.outbound_payload_limits.write().insert(
            self.id,
            OutboundPayloadLimits {
                enable_compress: self.compress,
                max_frame_length,
                decoded_payload_limit,
            },
        );
        let supported_versions = self
            .supported_versions
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        MetaBuilder::default()
            .id(self.id)
            .name(move |_| protocol_name.clone())
            .codec(move || {
                Box::new(
                    LengthDelimitedCodecWithCompress::new(
                        self.compress,
                        length_delimited::Builder::new()
                            .max_frame_length(max_frame_length)
                            .new_codec(),
                        self.id,
                    )
                    .with_decoded_payload_limit(decoded_payload_limit),
                )
            })
            .support_versions(supported_versions)
            .service_handle(move || {
                ProtocolHandle::Callback(Box::new(CKBHandler {
                    proto_id: self.id,
                    network_state: Arc::clone(&self.network_state),
                    handler: self.handler,
                    connected_sessions: HashSet::new(),
                }))
            })
            .build()
    }
}

struct CKBHandler {
    proto_id: ProtocolId,
    network_state: Arc<NetworkState>,
    handler: Box<dyn CKBProtocolHandler>,
    connected_sessions: HashSet<SessionId>,
}

// Just proxy to inner handler, this struct exists for convenient unit test.
#[async_trait]
impl ServiceProtocol for CKBHandler {
    async fn init(&mut self, context: &mut ProtocolContext) {
        let nc = DefaultCKBProtocolContext {
            proto_id: self.proto_id,
            network_state: Arc::clone(&self.network_state),
            p2p_control: context.control().to_owned().into(),
            async_p2p_control: context.control().to_owned(),
        };
        self.handler.init(Arc::new(nc)).await;
    }

    async fn connected(&mut self, context: ProtocolContextMutRef<'_>, version: &str) {
        let is_registered = self.network_state.with_peer_registry_mut(|reg| {
            if let Some(peer) = reg.get_peer_mut(context.session.id) {
                peer.protocols.insert(self.proto_id, version.to_owned());
                true
            } else {
                false
            }
        });
        if !is_registered {
            debug!(
                "Disconnect unregistered session {:?} attempting to open protocol {}",
                context.session.id, self.proto_id
            );
            let _ = context.disconnect(context.session.id).await;
            return;
        }

        if !self.network_state.is_active() {
            return;
        }

        let nc = DefaultCKBProtocolContext {
            proto_id: self.proto_id,
            network_state: Arc::clone(&self.network_state),
            p2p_control: context.control().to_owned().into(),
            async_p2p_control: context.control().to_owned(),
        };
        let peer_index = context.session.id;
        self.connected_sessions.insert(peer_index);

        self.handler
            .connected(Arc::new(nc), peer_index, version)
            .await;
    }

    async fn disconnected(&mut self, context: ProtocolContextMutRef<'_>) {
        self.network_state.with_peer_registry_mut(|reg| {
            if let Some(peer) = reg.get_peer_mut(context.session.id) {
                peer.protocols.remove(&self.proto_id);
            }
        });

        let was_connected = self.connected_sessions.remove(&context.session.id);
        if !was_connected
            || (!self.network_state.is_active()
                && !self.handler.notify_disconnected_when_inactive())
        {
            return;
        }

        let nc = DefaultCKBProtocolContext {
            proto_id: self.proto_id,
            network_state: Arc::clone(&self.network_state),
            p2p_control: context.control().to_owned().into(),
            async_p2p_control: context.control().to_owned(),
        };
        let peer_index = context.session.id;
        self.handler.disconnected(Arc::new(nc), peer_index).await;
    }

    async fn received(&mut self, context: ProtocolContextMutRef<'_>, data: Bytes) {
        if !self.network_state.is_active() {
            return;
        }
        if !self.connected_sessions.contains(&context.session.id)
            || self
                .network_state
                .with_peer_registry(|reg| reg.get_peer(context.session.id).is_none())
        {
            debug!(
                "Ignore protocol {} message from unregistered session {:?}",
                self.proto_id, context.session.id
            );
            return;
        }

        trace!(
            "[received message]: {}, {}, length={}",
            self.proto_id,
            context.session.id,
            data.len()
        );
        let nc = DefaultCKBProtocolContext {
            proto_id: self.proto_id,
            network_state: Arc::clone(&self.network_state),
            p2p_control: context.control().to_owned().into(),
            async_p2p_control: context.control().to_owned(),
        };
        let peer_index = context.session.id;
        self.handler.received(Arc::new(nc), peer_index, data).await;
    }

    async fn notify(&mut self, context: &mut ProtocolContext, token: u64) {
        if !self.network_state.is_active() {
            return;
        }
        let nc = DefaultCKBProtocolContext {
            proto_id: self.proto_id,
            network_state: Arc::clone(&self.network_state),
            p2p_control: context.control().to_owned().into(),
            async_p2p_control: context.control().to_owned(),
        };
        self.handler.notify(Arc::new(nc), token).await;
    }

    async fn poll(&mut self, context: &mut ProtocolContext) -> Option<()> {
        let nc = DefaultCKBProtocolContext {
            proto_id: self.proto_id,
            network_state: Arc::clone(&self.network_state),
            p2p_control: context.control().to_owned().into(),
            async_p2p_control: context.control().to_owned(),
        };
        self.handler.poll(Arc::new(nc)).await
    }
}

pub(crate) struct DefaultCKBProtocolContext {
    proto_id: ProtocolId,
    network_state: Arc<NetworkState>,
    p2p_control: ServiceControl,
    async_p2p_control: ServiceAsyncControl,
}

impl DefaultCKBProtocolContext {
    #[cfg(test)]
    pub(crate) fn new_for_test(
        proto_id: ProtocolId,
        network_state: Arc<NetworkState>,
        async_p2p_control: ServiceAsyncControl,
    ) -> Self {
        Self {
            proto_id,
            network_state,
            p2p_control: async_p2p_control.clone().into(),
            async_p2p_control,
        }
    }

    fn ensure_outbound_payload_fits(
        &self,
        proto_id: ProtocolId,
        data_len: usize,
    ) -> Result<(), Error> {
        if let Some(limits) = self.network_state.outbound_payload_limits(proto_id)
            && let Err(limit) = limits.check(data_len)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "outbound payload too large: protocol {proto_id}, len {data_len}, limit {limit}"
                ),
            )
            .into());
        }
        Ok(())
    }
}

#[async_trait]
impl CKBProtocolContext for DefaultCKBProtocolContext {
    async fn set_notify(&self, interval: Duration, token: u64) -> Result<(), Error> {
        self.async_p2p_control
            .set_service_notify(self.proto_id, interval, token)
            .await?;
        Ok(())
    }
    async fn remove_notify(&self, token: u64) -> Result<(), Error> {
        self.async_p2p_control
            .remove_service_notify(self.proto_id, token)
            .await?;
        Ok(())
    }
    async fn async_quick_send_message(
        &self,
        proto_id: ProtocolId,
        peer_index: PeerIndex,
        data: Bytes,
    ) -> Result<(), Error> {
        self.ensure_outbound_payload_fits(proto_id, data.len())?;
        trace!(
            "[send message]: {}, to={}, length={}",
            proto_id,
            peer_index,
            data.len()
        );
        self.async_p2p_control
            .quick_send_message_to(peer_index, proto_id, data)
            .await?;
        Ok(())
    }
    async fn async_quick_send_message_to(
        &self,
        peer_index: PeerIndex,
        data: Bytes,
    ) -> Result<(), Error> {
        self.ensure_outbound_payload_fits(self.proto_id, data.len())?;
        trace!(
            "[send message to]: {}, to={}, length={}",
            self.proto_id,
            peer_index,
            data.len()
        );
        self.async_p2p_control
            .quick_send_message_to(peer_index, self.proto_id, data)
            .await?;
        Ok(())
    }
    async fn async_quick_filter_broadcast(
        &self,
        target: TargetSession,
        data: Bytes,
    ) -> Result<(), Error> {
        self.ensure_outbound_payload_fits(self.proto_id, data.len())?;
        self.async_p2p_control
            .quick_filter_broadcast(target, self.proto_id, data)
            .await?;
        Ok(())
    }
    async fn async_future_task(&self, task: BoxedFutureTask, blocking: bool) -> Result<(), Error> {
        let task = if blocking {
            Box::pin(BlockingFutureTask::new(task))
        } else {
            task
        };
        self.async_p2p_control.future_task(task).await?;
        Ok(())
    }
    async fn async_send_message(
        &self,
        proto_id: ProtocolId,
        peer_index: PeerIndex,
        data: Bytes,
    ) -> Result<(), Error> {
        self.ensure_outbound_payload_fits(proto_id, data.len())?;
        trace!(
            "[send message]: {}, to={}, length={}",
            proto_id,
            peer_index,
            data.len()
        );
        self.async_p2p_control
            .send_message_to(peer_index, proto_id, data)
            .await?;
        Ok(())
    }
    async fn async_send_message_to(&self, peer_index: PeerIndex, data: Bytes) -> Result<(), Error> {
        self.ensure_outbound_payload_fits(self.proto_id, data.len())?;
        trace!(
            "[send message to]: {}, to={}, length={}",
            self.proto_id,
            peer_index,
            data.len()
        );
        self.async_p2p_control
            .send_message_to(peer_index, self.proto_id, data)
            .await?;
        Ok(())
    }
    async fn async_filter_broadcast(
        &self,
        target: TargetSession,
        data: Bytes,
    ) -> Result<(), Error> {
        self.ensure_outbound_payload_fits(self.proto_id, data.len())?;
        self.async_p2p_control
            .filter_broadcast(target, self.proto_id, data)
            .await?;
        Ok(())
    }
    async fn async_filter_broadcast_with_proto(
        &self,
        proto_id: ProtocolId,
        target: TargetSession,
        data: Bytes,
    ) -> Result<(), Error> {
        self.ensure_outbound_payload_fits(proto_id, data.len())?;
        self.async_p2p_control
            .filter_broadcast(target, proto_id, data)
            .await?;
        Ok(())
    }
    async fn async_quick_filter_broadcast_with_proto(
        &self,
        proto_id: ProtocolId,
        target: TargetSession,
        data: Bytes,
    ) -> Result<(), Error> {
        self.ensure_outbound_payload_fits(proto_id, data.len())?;
        self.async_p2p_control
            .quick_filter_broadcast(target, proto_id, data)
            .await?;
        Ok(())
    }
    async fn async_disconnect(&self, peer_index: PeerIndex, message: &str) -> Result<(), Error> {
        debug!("Disconnect peer: {}, message: {}", peer_index, message);
        async_disconnect_with_message(&self.async_p2p_control, peer_index, message).await?;
        Ok(())
    }
    fn quick_send_message(
        &self,
        proto_id: ProtocolId,
        peer_index: PeerIndex,
        data: Bytes,
    ) -> Result<(), Error> {
        self.ensure_outbound_payload_fits(proto_id, data.len())?;
        trace!(
            "[send message]: {}, to={}, length={}",
            proto_id,
            peer_index,
            data.len()
        );
        self.p2p_control
            .quick_send_message_to(peer_index, proto_id, data)?;
        Ok(())
    }
    fn quick_send_message_to(&self, peer_index: PeerIndex, data: Bytes) -> Result<(), Error> {
        self.ensure_outbound_payload_fits(self.proto_id, data.len())?;
        trace!(
            "[send message to]: {}, to={}, length={}",
            self.proto_id,
            peer_index,
            data.len()
        );
        self.p2p_control
            .quick_send_message_to(peer_index, self.proto_id, data)?;
        Ok(())
    }
    fn quick_filter_broadcast(&self, target: TargetSession, data: Bytes) -> Result<(), Error> {
        self.ensure_outbound_payload_fits(self.proto_id, data.len())?;
        self.p2p_control
            .quick_filter_broadcast(target, self.proto_id, data)?;
        Ok(())
    }
    fn quick_filter_broadcast_with_proto(
        &self,
        proto_id: ProtocolId,
        target: TargetSession,
        data: Bytes,
    ) -> Result<(), Error> {
        self.ensure_outbound_payload_fits(proto_id, data.len())?;
        self.p2p_control
            .quick_filter_broadcast(target, proto_id, data)?;
        Ok(())
    }
    fn future_task(&self, task: BoxedFutureTask, blocking: bool) -> Result<(), Error> {
        let task = if blocking {
            Box::pin(BlockingFutureTask::new(task))
        } else {
            task
        };
        self.p2p_control.future_task(task)?;
        Ok(())
    }
    fn send_message(
        &self,
        proto_id: ProtocolId,
        peer_index: PeerIndex,
        data: Bytes,
    ) -> Result<(), Error> {
        self.ensure_outbound_payload_fits(proto_id, data.len())?;
        trace!(
            "[send message]: {}, to={}, length={}",
            proto_id,
            peer_index,
            data.len()
        );
        self.p2p_control
            .send_message_to(peer_index, proto_id, data)?;
        Ok(())
    }
    fn send_message_to(&self, peer_index: PeerIndex, data: Bytes) -> Result<(), Error> {
        self.ensure_outbound_payload_fits(self.proto_id, data.len())?;
        trace!(
            "[send message to]: {}, to={}, length={}",
            self.proto_id,
            peer_index,
            data.len()
        );
        self.p2p_control
            .send_message_to(peer_index, self.proto_id, data)?;
        Ok(())
    }
    fn filter_broadcast(&self, target: TargetSession, data: Bytes) -> Result<(), Error> {
        self.ensure_outbound_payload_fits(self.proto_id, data.len())?;
        self.p2p_control
            .filter_broadcast(target, self.proto_id, data)?;
        Ok(())
    }
    fn disconnect(&self, peer_index: PeerIndex, message: &str) -> Result<(), Error> {
        debug!("Disconnect peer: {}, message: {}", peer_index, message);
        disconnect_with_message(&self.p2p_control, peer_index, message)?;
        Ok(())
    }

    fn get_peer(&self, peer_index: PeerIndex) -> Option<Peer> {
        self.network_state
            .with_peer_registry(|reg| reg.get_peer(peer_index).cloned())
    }
    fn with_peer_mut(&self, peer_index: PeerIndex, f: Box<dyn FnOnce(&mut Peer)>) {
        self.network_state.with_peer_registry_mut(|reg| {
            reg.get_peer_mut(peer_index).map(f);
        })
    }

    fn connected_peers(&self) -> Vec<PeerIndex> {
        self.network_state.with_peer_registry(|reg| {
            reg.peers()
                .iter()
                .filter_map(|(peer_index, peer)| {
                    if peer.protocols.contains_key(&self.proto_id) {
                        Some(peer_index)
                    } else {
                        None
                    }
                })
                .cloned()
                .collect()
        })
    }

    fn full_relay_connected_peers(&self) -> Vec<PeerIndex> {
        self.network_state.with_peer_registry(|reg| {
            reg.peers()
                .iter()
                .filter_map(|(peer_index, peer)| {
                    if peer.protocols.contains_key(&self.proto_id) && !peer.is_block_relay_only() {
                        Some(peer_index)
                    } else {
                        None
                    }
                })
                .cloned()
                .collect()
        })
    }

    fn report_peer(&self, peer_index: PeerIndex, behaviour: Behaviour) {
        self.network_state
            .report_session(&self.p2p_control, peer_index, behaviour);
    }
    fn ban_peer(&self, peer_index: PeerIndex, duration: Duration, reason: String) {
        self.network_state
            .ban_session(&self.p2p_control, peer_index, duration, reason);
    }

    fn protocol_id(&self) -> ProtocolId {
        self.proto_id
    }

    fn p2p_control(&self) -> Option<&ServiceControl> {
        Some(&self.p2p_control)
    }
}

pub(crate) struct BlockingFutureTask {
    task: BoxedFutureTask,
}

impl BlockingFutureTask {
    pub(crate) fn new(task: BoxedFutureTask) -> BlockingFutureTask {
        BlockingFutureTask { task }
    }
}

impl Future for BlockingFutureTask {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        p2p::runtime::block_in_place(|| self.task.poll_unpin(cx))
    }
}
