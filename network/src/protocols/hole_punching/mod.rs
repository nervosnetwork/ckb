use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration};

use ckb_logger::{debug, error, trace, warn};
use ckb_systemtime::unix_time_as_millis;
use ckb_types::{packed, prelude::*};
use p2p::{
    async_trait, bytes,
    context::{ProtocolContext, ProtocolContextMutRef},
    multiaddr::Multiaddr,
    service::TargetSession,
    traits::ServiceProtocol,
    utils::extract_peer_id,
};

use crate::{
    PeerId, PeerIndex, SupportProtocols, network::NetworkState,
    protocols::hole_punching::status::BAD_MESSAGE_BAN_TIME,
};

mod component;
pub(crate) mod status;

pub(crate) const MAX_HOPS: u8 = 6;
pub(crate) const HOLE_PUNCHING_INTERVAL: u64 = 2 * 60 * 1000; // 2 minutes
const CHECK_INTERVAL: Duration = Duration::from_secs(5 * 60);
const CHECK_TOKEN: u64 = 0;
const ADDRS_COUNT_LIMIT: usize = 24;
const MAX_CONCURRENT_NAT_TRAVERSALS: usize = 16;
const MAX_TRAVERSAL_TARGETS: usize = 4;
const TIMEOUT: u64 = 5 * 60 * 1000; // 5 minutes
const FORWARD_RATE_LIMIT_INTERVAL: u64 = 1000;
pub(super) const MAX_FORWARD_RATE_LIMITER_KEYS: usize = 4096;
// The `pending_delivered` map is keyed by the message-controlled `from` peer id, so without a
// global cap a connected peer could rotate `from` ids (each carrying up to `ADDRS_COUNT_LIMIT`
// addresses) to grow it without bound during the retention window. Bound both the entry count
// and the retained address bytes.
const MAX_PENDING_DELIVERED_ENTRIES: usize = 1024;
const MAX_PENDING_DELIVERED_BYTES: usize = 8 * 1024 * 1024; // 8 MB
// A single relay peer can only take a share of the entries and of the retained bytes, so it
// cannot keep requests relayed by other peers out of the store.
const MAX_PENDING_DELIVERED_ENTRIES_PER_RELAY: usize = MAX_PENDING_DELIVERED_ENTRIES / 16;
const MAX_PENDING_DELIVERED_BYTES_PER_RELAY: usize = MAX_PENDING_DELIVERED_BYTES / 16;

fn elapsed_millis(now: u64, timestamp: u64) -> u64 {
    now.saturating_sub(timestamp)
}

type PendingDeliveredInfo = (Vec<Multiaddr>, u64);
type RateLimiter<T> = governor::RateLimiter<
    T,
    governor::state::keyed::HashMapStateStore<T>,
    governor::clock::DefaultClock,
>;
type ForwardRateLimiterKey = (PeerId, PeerId, u32);

struct ForwardRateLimiter {
    keys: HashMap<ForwardRateLimiterKey, u64>,
    max_keys: usize,
}

impl ForwardRateLimiter {
    fn new(max_keys: usize) -> Self {
        Self {
            keys: HashMap::new(),
            max_keys,
        }
    }

    fn check_key(&mut self, key: ForwardRateLimiterKey, now: u64) -> bool {
        self.retain_recent(now);
        if let Some(last_seen) = self.keys.get_mut(&key) {
            if now.saturating_sub(*last_seen) < FORWARD_RATE_LIMIT_INTERVAL {
                return false;
            }
            *last_seen = now;
            true
        } else if self.keys.len() >= self.max_keys {
            false
        } else {
            self.keys.insert(key, now);
            true
        }
    }

    fn retain_recent(&mut self, now: u64) {
        self.keys
            .retain(|_, last_seen| now.saturating_sub(*last_seen) < FORWARD_RATE_LIMIT_INTERVAL);
    }

    fn shrink_to_fit(&mut self) {
        self.keys.shrink_to_fit();
    }
}

/// Bounded store of pending NAT-traversal delivery state.
///
/// Entries are keyed by the message-controlled `from` peer id, so without a
/// global cap a connected peer could rotate `from` ids to grow the map without
/// limit. Both the entry count and the retained address bytes are bounded, and
/// each entry is charged to the authenticated peer id of the relay that
/// delivered the request, which can only hold `max_entries_per_relay` entries
/// and `max_bytes_per_relay` bytes.
///
/// The share is tied to the peer id rather than to the session, so a relay
/// that reconnects keeps its old share instead of getting a fresh one, and
/// the entries stay until they expire. They are still needed after a
/// reconnect: `ConnectionSync` is forwarded by peer id, so it can reach this
/// node through the new session of the same relay.
struct PendingDelivered {
    entries: HashMap<PeerId, (PendingDeliveredInfo, PeerId)>,
    relay_usage: HashMap<PeerId, RelayUsage>,
    retained_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
    max_entries_per_relay: usize,
    max_bytes_per_relay: usize,
}

#[derive(Default, Clone, Copy)]
struct RelayUsage {
    entries: usize,
    bytes: usize,
}

impl PendingDelivered {
    fn new(
        max_entries: usize,
        max_bytes: usize,
        max_entries_per_relay: usize,
        max_bytes_per_relay: usize,
    ) -> Self {
        Self {
            entries: HashMap::new(),
            relay_usage: HashMap::new(),
            retained_bytes: 0,
            max_entries,
            max_bytes,
            max_entries_per_relay,
            max_bytes_per_relay,
        }
    }

    fn addrs_bytes(addrs: &[Multiaddr]) -> usize {
        addrs.iter().map(|addr| addr.as_ref().len()).sum()
    }

    fn get(&self, key: &PeerId) -> Option<&PendingDeliveredInfo> {
        self.entries.get(key).map(|(info, _)| info)
    }

    fn relay_usage(&self, relay: &PeerId) -> RelayUsage {
        self.relay_usage.get(relay).copied().unwrap_or_default()
    }

    fn charge_relay(&mut self, relay: PeerId, bytes: usize) {
        let usage = self.relay_usage.entry(relay).or_default();
        usage.entries += 1;
        usage.bytes += bytes;
    }

    fn release_relay(&mut self, relay: &PeerId, bytes: usize) {
        if let Some(usage) = self.relay_usage.get_mut(relay) {
            usage.entries = usage.entries.saturating_sub(1);
            usage.bytes = usage.bytes.saturating_sub(bytes);
            if usage.entries == 0 {
                self.relay_usage.remove(relay);
            }
        }
    }

    /// Insert a delivery entry for a request delivered by the authenticated
    /// peer `relay`, enforcing the global entry-count, retained-byte and
    /// per-relay caps. Returns `false` without changing anything when a cap
    /// would otherwise be exceeded.
    fn insert(&mut self, key: PeerId, relay: PeerId, addrs: Vec<Multiaddr>, now: u64) -> bool {
        let new_bytes = Self::addrs_bytes(&addrs);
        let old = self
            .entries
            .get(&key)
            .map(|((addrs, _), old_relay)| (Self::addrs_bytes(addrs), old_relay.clone()));
        let old_bytes = old.as_ref().map(|(bytes, _)| *bytes).unwrap_or(0);
        let old_relay = old.map(|(_, relay)| relay);

        if old_relay.is_none() && self.entries.len() >= self.max_entries {
            return false;
        }
        // What the relay would hold after the insert, not counting the entry
        // being replaced when it is already charged to this relay.
        let mut usage = self.relay_usage(&relay);
        if old_relay.as_ref() == Some(&relay) {
            usage.bytes = usage.bytes.saturating_sub(old_bytes);
        } else {
            usage.entries += 1;
        }
        if usage.entries > self.max_entries_per_relay
            || usage.bytes.saturating_add(new_bytes) > self.max_bytes_per_relay
        {
            return false;
        }
        if self.retained_bytes.saturating_sub(old_bytes) + new_bytes > self.max_bytes {
            return false;
        }

        self.retained_bytes = self.retained_bytes.saturating_sub(old_bytes) + new_bytes;
        if let Some(old_relay) = old_relay {
            self.release_relay(&old_relay, old_bytes);
        }
        self.charge_relay(relay.clone(), new_bytes);
        self.entries.insert(key, ((addrs, now), relay));
        true
    }

    fn remove(&mut self, key: &PeerId) {
        if let Some(((addrs, _), relay)) = self.entries.remove(key) {
            let bytes = Self::addrs_bytes(&addrs);
            self.retained_bytes = self.retained_bytes.saturating_sub(bytes);
            self.release_relay(&relay, bytes);
        }
    }

    /// Drop entries older than `timeout`, keeping the byte and relay counters in sync.
    fn retain_fresh(&mut self, now: u64, timeout: u64) {
        let mut removed = Vec::new();
        self.entries.retain(|_, ((addrs, timestamp), relay)| {
            let expired = elapsed_millis(now, *timestamp) >= timeout;
            if expired {
                removed.push((relay.clone(), Self::addrs_bytes(addrs)));
            }
            !expired
        });
        for (relay, bytes) in removed {
            self.retained_bytes = self.retained_bytes.saturating_sub(bytes);
            self.release_relay(&relay, bytes);
        }
    }
}

/// Hole Punching Protocol
pub(crate) struct HolePunching {
    network_state: Arc<NetworkState>,
    bind_addr: Option<SocketAddr>,
    // Only use globally reachable addresses as NAT traversal targets
    global_ip_only: bool,
    // Request timestamp recorded
    inflight_requests: HashMap<PeerId, u64>,
    // Delivered timestamp recorded
    pending_delivered: PendingDelivered,
    rate_limiter: RateLimiter<(PeerIndex, u32)>,
    forward_rate_limiter: ForwardRateLimiter,
    nat_traversal_permits: Arc<tokio::sync::Semaphore>,
}

#[async_trait]
impl ServiceProtocol for HolePunching {
    async fn init(&mut self, context: &mut ProtocolContext) {
        context
            .set_service_notify(context.proto_id, CHECK_INTERVAL, CHECK_TOKEN)
            .await
            .expect("set discovery notify fail")
    }

    async fn connected(&mut self, context: ProtocolContextMutRef<'_>, version: &str) {
        let is_registered = self.network_state.with_peer_registry_mut(|reg| {
            if let Some(peer) = reg.get_peer_mut(context.session.id) {
                peer.protocols.insert(context.proto_id, version.to_owned());
                true
            } else {
                false
            }
        });
        if !is_registered {
            debug!(
                "Disconnect unregistered session {:?} attempting to open hole punching protocol",
                context.session.id
            );
            let _ = context.disconnect(context.session.id).await;
        }
    }

    async fn disconnected(&mut self, context: ProtocolContextMutRef<'_>) {
        self.cleanup_rate_limiters();
        debug!("HolePunching.disconnected session={}", context.session.id);
    }

    async fn received(&mut self, context: ProtocolContextMutRef<'_>, data: bytes::Bytes) {
        let session_id = context.session.id;
        trace!("HolePunching.received session={}", session_id);
        if self
            .network_state
            .with_peer_registry(|reg| reg.get_peer(session_id).is_none())
        {
            debug!(
                "Ignore hole punching message from unregistered session {:?}",
                session_id
            );
            return;
        }

        let msg = match packed::HolePunchingMessageReader::from_slice(&data) {
            Ok(msg) => msg.to_enum(),
            _ => {
                warn!(
                    "HolePunching.received a malformed message from {}",
                    session_id
                );
                self.network_state.ban_session(
                    &context.control().clone().into(),
                    session_id,
                    BAD_MESSAGE_BAN_TIME,
                    String::from("send us a malformed message"),
                );
                return;
            }
        };

        let item_name = msg.item_name();

        if self
            .rate_limiter
            .check_key(&(session_id, msg.item_id()))
            .is_err()
        {
            debug!(
                "process {} from {}; result is {}",
                item_name,
                session_id,
                status::StatusCode::TooManyRequests.with_context(msg.item_name())
            );
            return;
        }

        let status = match msg {
            packed::HolePunchingMessageUnionReader::ConnectionRequest(reader) => {
                component::ConnectionRequestProcess::new(
                    reader,
                    self,
                    context.session.id,
                    context.control(),
                    msg.item_id(),
                )
                .execute()
                .await
            }
            packed::HolePunchingMessageUnionReader::ConnectionRequestDelivered(reader) => {
                component::ConnectionRequestDeliveredProcess::new(
                    reader,
                    self,
                    context.control(),
                    context.session.id,
                    self.bind_addr,
                    msg.item_id(),
                )
                .execute()
                .await
            }
            packed::HolePunchingMessageUnionReader::ConnectionSync(reader) => {
                component::ConnectionSyncProcess::new(
                    reader,
                    self,
                    context.control(),
                    self.bind_addr,
                    msg.item_id(),
                )
                .execute()
                .await
            }
        };
        if let Some(ban_time) = status.should_ban() {
            error!(
                "process {} from {}; ban {:?} since result is {}",
                item_name, session_id, ban_time, status
            );
            self.network_state.ban_session(
                &context.control().clone().into(),
                session_id,
                ban_time,
                status.to_string(),
            );
        } else if status.should_warn() {
            warn!(
                "process {} from {}; result is {}",
                item_name, session_id, status
            );
        } else if !status.is_ok() {
            debug!(
                "process {} from {}; result is {}",
                item_name, session_id, status
            );
        }
    }

    async fn notify(&mut self, context: &mut ProtocolContext, _token: u64) {
        let status = self.network_state.connection_status();

        let now = unix_time_as_millis();
        self.pending_delivered.retain_fresh(now, TIMEOUT);
        self.inflight_requests
            .retain(|_, t| elapsed_millis(now, *t) < TIMEOUT);
        self.cleanup_rate_limiters();

        if status.non_whitelist_outbound < status.max_outbound && status.total > 0 {
            let target = &self.network_state.required_flags;
            let addrs = self.network_state.with_peer_store_mut(|p| {
                p.fetch_nat_addrs(
                    (status.max_outbound - status.non_whitelist_outbound) as usize,
                    *target,
                )
            });

            let from_peer_id = self.network_state.local_peer_id();
            let listen_addrs = {
                let public_addr = self.network_state.public_addrs(ADDRS_COUNT_LIMIT);
                if public_addr.len() < ADDRS_COUNT_LIMIT {
                    let observed_addrs = self
                        .network_state
                        .observed_addrs(ADDRS_COUNT_LIMIT - public_addr.len());
                    let iter = public_addr
                        .iter()
                        .chain(observed_addrs.iter())
                        .map(Multiaddr::to_vec)
                        .map(|v| packed::Address::new_builder().bytes(v).build());
                    packed::AddressVec::new_builder().extend(iter).build()
                } else {
                    let iter = public_addr
                        .iter()
                        .map(Multiaddr::to_vec)
                        .map(|v| packed::Address::new_builder().bytes(v).build());
                    packed::AddressVec::new_builder().extend(iter).build()
                }
            };
            if listen_addrs.is_empty() {
                debug!("Skip hole punching broadcast: no local listen address available");
                return;
            }

            let mut inflight = Vec::new();
            for i in addrs {
                if let Some(to_peer_id) = extract_peer_id(&i.addr) {
                    let conn_req = {
                        let content = component::init_request(
                            from_peer_id,
                            &to_peer_id,
                            listen_addrs.clone(),
                        );
                        packed::HolePunchingMessage::new_builder()
                            .set(content)
                            .build()
                    };
                    let proto_id = SupportProtocols::HolePunching.protocol_id();

                    // Broadcast to a number of nodes equal to the square root of the total connection count using gossip.
                    let mut total = status.total.isqrt();
                    let _ignore = context
                        .filter_broadcast(
                            TargetSession::Filter(Box::new(move |_| {
                                total = total.saturating_sub(1);
                                total != 0
                            })),
                            proto_id,
                            conn_req.as_bytes(),
                        )
                        .await;
                    inflight.push(to_peer_id);
                }
            }

            let now = unix_time_as_millis();
            for peer_id in inflight {
                self.inflight_requests.insert(peer_id, now);
            }
        }
    }
}

impl HolePunching {
    pub(crate) fn new(network_state: Arc<NetworkState>) -> Self {
        // setup a rate limiter keyed by peer and message type that lets through 30 requests per second
        // current max rps is 10 (CHECK_TOKEN), 30 is a flexible hard cap with buffer
        let quota = governor::Quota::per_second(std::num::NonZeroU32::new(30).unwrap());
        let rate_limiter = RateLimiter::hashmap(quota);

        // In the request forwarding process, the same group of from/to should not be received by
        // the same node more than once within one second. Keep the original from/to/message-keyed
        // semantics, but bound the message-controlled key space.
        let forward_rate_limiter = ForwardRateLimiter::new(MAX_FORWARD_RATE_LIMITER_KEYS);

        Self {
            #[cfg(not(target_os = "linux"))]
            bind_addr: None,
            #[cfg(target_os = "linux")]
            bind_addr: {
                let mut bind_addr = None;
                if network_state.config.reuse_port_on_linux {
                    for multi_addr in &network_state.config.listen_addresses {
                        if let crate::network::TransportType::Tcp =
                            crate::network::find_type(multi_addr)
                            && let Some(addr) = p2p::utils::multiaddr_to_socketaddr(multi_addr)
                        {
                            bind_addr = Some(addr);
                            break;
                        }
                    }
                }
                bind_addr
            },
            network_state,
            global_ip_only: true,
            pending_delivered: PendingDelivered::new(
                MAX_PENDING_DELIVERED_ENTRIES,
                MAX_PENDING_DELIVERED_BYTES,
                MAX_PENDING_DELIVERED_ENTRIES_PER_RELAY,
                MAX_PENDING_DELIVERED_BYTES_PER_RELAY,
            ),
            inflight_requests: HashMap::new(),
            rate_limiter,
            forward_rate_limiter,
            nat_traversal_permits: Arc::new(tokio::sync::Semaphore::new(
                MAX_CONCURRENT_NAT_TRAVERSALS,
            )),
        }
    }

    pub(super) fn check_forward_rate_limit(
        &mut self,
        from: &PeerId,
        to: &PeerId,
        msg_item_id: u32,
    ) -> bool {
        self.check_forward_rate_limit_at(from, to, msg_item_id, unix_time_as_millis())
    }

    fn check_forward_rate_limit_at(
        &mut self,
        from: &PeerId,
        to: &PeerId,
        msg_item_id: u32,
        now: u64,
    ) -> bool {
        self.forward_rate_limiter
            .check_key((from.clone(), to.clone(), msg_item_id), now)
    }

    fn cleanup_rate_limiters(&mut self) {
        self.rate_limiter.retain_recent();
        self.rate_limiter.shrink_to_fit();
        self.forward_rate_limiter
            .retain_recent(unix_time_as_millis());
        self.forward_rate_limiter.shrink_to_fit();
    }
}

#[cfg(test)]
mod tests;
