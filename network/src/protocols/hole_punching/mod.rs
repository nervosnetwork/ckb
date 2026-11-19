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
const TIMEOUT: u64 = 5 * 60 * 1000; // 5 minutes
const FORWARD_RATE_LIMIT_INTERVAL: u64 = 1000;
pub(super) const MAX_FORWARD_RATE_LIMITER_KEYS: usize = 4096;
// The `pending_delivered` map is keyed by the message-controlled `from` peer id, so without a
// global cap a connected peer could rotate `from` ids (each carrying up to `ADDRS_COUNT_LIMIT`
// addresses) to grow it without bound during the retention window. Bound both the entry count
// and the retained address bytes.
const MAX_PENDING_DELIVERED_ENTRIES: usize = 1024;
const MAX_PENDING_DELIVERED_BYTES: usize = 8 * 1024 * 1024; // 8 MB
// A single session can only take a share of the entries and of the retained bytes, so it cannot
// keep requests relayed by other sessions out of the store.
const MAX_PENDING_DELIVERED_ENTRIES_PER_SESSION: usize = MAX_PENDING_DELIVERED_ENTRIES / 16;
const MAX_PENDING_DELIVERED_BYTES_PER_SESSION: usize = MAX_PENDING_DELIVERED_BYTES / 16;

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

    #[cfg(test)]
    fn len(&self) -> usize {
        self.keys.len()
    }
}

/// Bounded store of pending NAT-traversal delivery state.
///
/// Entries are keyed by the message-controlled `from` peer id, so without a
/// global cap a connected peer could rotate `from` ids to grow the map without
/// limit. Both the entry count and the retained address bytes are bounded, and
/// each entry is charged to the session that delivered the request, which can
/// only hold `max_entries_per_session` entries and `max_bytes_per_session`
/// bytes. The entries of a session are dropped when it disconnects, so
/// reconnecting does not give a peer a fresh share on top of the old one.
struct PendingDelivered {
    entries: HashMap<PeerId, (PendingDeliveredInfo, PeerIndex)>,
    session_usage: HashMap<PeerIndex, SessionUsage>,
    retained_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
    max_entries_per_session: usize,
    max_bytes_per_session: usize,
}

#[derive(Default, Clone, Copy)]
struct SessionUsage {
    entries: usize,
    bytes: usize,
}

impl PendingDelivered {
    fn new(
        max_entries: usize,
        max_bytes: usize,
        max_entries_per_session: usize,
        max_bytes_per_session: usize,
    ) -> Self {
        Self {
            entries: HashMap::new(),
            session_usage: HashMap::new(),
            retained_bytes: 0,
            max_entries,
            max_bytes,
            max_entries_per_session,
            max_bytes_per_session,
        }
    }

    fn addrs_bytes(addrs: &[Multiaddr]) -> usize {
        addrs.iter().map(|addr| addr.as_ref().len()).sum()
    }

    fn get(&self, key: &PeerId) -> Option<&PendingDeliveredInfo> {
        self.entries.get(key).map(|(info, _)| info)
    }

    fn session_usage(&self, session: PeerIndex) -> SessionUsage {
        self.session_usage
            .get(&session)
            .copied()
            .unwrap_or_default()
    }

    fn charge_session(&mut self, session: PeerIndex, bytes: usize) {
        let usage = self.session_usage.entry(session).or_default();
        usage.entries += 1;
        usage.bytes += bytes;
    }

    fn release_session(&mut self, session: PeerIndex, bytes: usize) {
        if let Some(usage) = self.session_usage.get_mut(&session) {
            usage.entries = usage.entries.saturating_sub(1);
            usage.bytes = usage.bytes.saturating_sub(bytes);
            if usage.entries == 0 {
                self.session_usage.remove(&session);
            }
        }
    }

    /// Insert a delivery entry for a request delivered by `session`, enforcing
    /// the global entry-count, retained-byte and per-session caps. Returns
    /// `false` without changing anything when a cap would otherwise be exceeded.
    fn insert(&mut self, key: PeerId, session: PeerIndex, addrs: Vec<Multiaddr>, now: u64) -> bool {
        let new_bytes = Self::addrs_bytes(&addrs);
        let old = self
            .entries
            .get(&key)
            .map(|((addrs, _), old_session)| (Self::addrs_bytes(addrs), *old_session));
        let old_bytes = old.map(|(bytes, _)| bytes).unwrap_or(0);
        let old_session = old.map(|(_, session)| session);

        if old.is_none() && self.entries.len() >= self.max_entries {
            return false;
        }
        // What the session would hold after the insert, not counting the entry
        // being replaced when it is already charged to this session.
        let mut usage = self.session_usage(session);
        if old_session == Some(session) {
            usage.bytes = usage.bytes.saturating_sub(old_bytes);
        } else {
            usage.entries += 1;
        }
        if usage.entries > self.max_entries_per_session
            || usage.bytes.saturating_add(new_bytes) > self.max_bytes_per_session
        {
            return false;
        }
        if self.retained_bytes.saturating_sub(old_bytes) + new_bytes > self.max_bytes {
            return false;
        }

        self.retained_bytes = self.retained_bytes.saturating_sub(old_bytes) + new_bytes;
        if let Some(old_session) = old_session {
            self.release_session(old_session, old_bytes);
        }
        self.charge_session(session, new_bytes);
        self.entries.insert(key, ((addrs, now), session));
        true
    }

    fn remove(&mut self, key: &PeerId) {
        if let Some(((addrs, _), session)) = self.entries.remove(key) {
            let bytes = Self::addrs_bytes(&addrs);
            self.retained_bytes = self.retained_bytes.saturating_sub(bytes);
            self.release_session(session, bytes);
        }
    }

    /// Drop the entries that match `remove`, keeping the byte and session counters in sync.
    fn remove_where(&mut self, mut remove: impl FnMut(&PendingDeliveredInfo, PeerIndex) -> bool) {
        let mut removed = Vec::new();
        self.entries.retain(|_, (info, session)| {
            let drop = remove(info, *session);
            if drop {
                removed.push((*session, Self::addrs_bytes(&info.0)));
            }
            !drop
        });
        for (session, bytes) in removed {
            self.retained_bytes = self.retained_bytes.saturating_sub(bytes);
            self.release_session(session, bytes);
        }
    }

    /// Drop entries older than `timeout`.
    fn retain_fresh(&mut self, now: u64, timeout: u64) {
        self.remove_where(|(_, timestamp), _| elapsed_millis(now, *timestamp) >= timeout);
    }

    /// Drop the entries charged to a session that disconnected. The
    /// `ConnectionSync` that completes a request is relayed back through the
    /// session that delivered it, so these entries can no longer be used.
    fn remove_session(&mut self, session: PeerIndex) {
        if self.session_usage.contains_key(&session) {
            self.remove_where(|_, entry_session| entry_session == session);
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn contains_key(&self, key: &PeerId) -> bool {
        self.entries.contains_key(key)
    }

    #[cfg(test)]
    fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }
}

/// Hole Punching Protocol
pub(crate) struct HolePunching {
    network_state: Arc<NetworkState>,
    bind_addr: Option<SocketAddr>,
    // Request timestamp recorded
    inflight_requests: HashMap<PeerId, u64>,
    // Delivered timestamp recorded
    pending_delivered: PendingDelivered,
    rate_limiter: RateLimiter<(PeerIndex, u32)>,
    forward_rate_limiter: ForwardRateLimiter,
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
        self.network_state.with_peer_registry_mut(|reg| {
            reg.get_peer_mut(context.session.id).map(|peer| {
                peer.protocols.insert(context.proto_id, version.to_owned());
            })
        });
    }

    async fn disconnected(&mut self, context: ProtocolContextMutRef<'_>) {
        self.pending_delivered.remove_session(context.session.id);
        self.cleanup_rate_limiters();
        debug!("HolePunching.disconnected session={}", context.session.id);
    }

    async fn received(&mut self, context: ProtocolContextMutRef<'_>, data: bytes::Bytes) {
        let session_id = context.session.id;
        trace!("HolePunching.received session={}", session_id);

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
            pending_delivered: PendingDelivered::new(
                MAX_PENDING_DELIVERED_ENTRIES,
                MAX_PENDING_DELIVERED_BYTES,
                MAX_PENDING_DELIVERED_ENTRIES_PER_SESSION,
                MAX_PENDING_DELIVERED_BYTES_PER_SESSION,
            ),
            inflight_requests: HashMap::new(),
            rate_limiter,
            forward_rate_limiter,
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

    #[cfg(test)]
    pub(super) fn forward_rate_limiter_len(&self) -> usize {
        self.forward_rate_limiter.len()
    }

    #[cfg(test)]
    pub(super) fn check_forward_rate_limit_at_for_test(
        &mut self,
        from: &PeerId,
        to: &PeerId,
        msg_item_id: u32,
        now: u64,
    ) -> bool {
        self.check_forward_rate_limit_at(from, to, msg_item_id, now)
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
mod tests {
    use super::{PendingDelivered, elapsed_millis};
    use crate::{PeerId, PeerIndex};
    use p2p::multiaddr::Multiaddr;

    #[test]
    fn elapsed_millis_saturates_when_clock_moves_backwards() {
        assert_eq!(elapsed_millis(100, 200), 0);
        assert_eq!(elapsed_millis(200, 100), 100);
    }

    fn one_addr() -> Vec<Multiaddr> {
        vec!["/ip4/1.2.3.4/tcp/80".parse().unwrap()]
    }

    const SESSION: PeerIndex = PeerIndex::new(1);
    const OTHER_SESSION: PeerIndex = PeerIndex::new(2);

    #[test]
    fn pending_delivered_bounds_entry_count() {
        let mut pending = PendingDelivered::new(2, usize::MAX, usize::MAX, usize::MAX);
        assert!(pending.insert(PeerId::random(), SESSION, one_addr(), 0));
        assert!(pending.insert(PeerId::random(), OTHER_SESSION, one_addr(), 0));
        // A third distinct key exceeds the entry cap and is dropped.
        assert!(!pending.insert(PeerId::random(), SESSION, one_addr(), 0));
        assert_eq!(pending.len(), 2);
    }

    #[test]
    fn pending_delivered_updating_existing_key_is_not_rejected_by_entry_cap() {
        let mut pending = PendingDelivered::new(1, usize::MAX, 1, usize::MAX);
        let key = PeerId::random();
        assert!(pending.insert(key.clone(), SESSION, one_addr(), 0));
        // Re-inserting an existing key does not count as a new entry.
        assert!(pending.insert(key, SESSION, one_addr(), 1));
        assert_eq!(pending.len(), 1);
    }

    #[test]
    fn pending_delivered_bounds_retained_bytes() {
        let addr: Multiaddr = "/ip4/1.2.3.4/tcp/80".parse().unwrap();
        let addr_bytes = addr.as_ref().len();
        let mut pending = PendingDelivered::new(usize::MAX, addr_bytes, usize::MAX, usize::MAX);
        assert!(pending.insert(PeerId::random(), SESSION, vec![addr.clone()], 0));
        assert_eq!(pending.retained_bytes(), addr_bytes);
        // Any further bytes would exceed the budget and are rejected.
        assert!(!pending.insert(PeerId::random(), SESSION, vec![addr], 0));
        assert_eq!(pending.len(), 1);
    }

    #[test]
    fn pending_delivered_bounds_entries_per_session() {
        let mut pending = PendingDelivered::new(usize::MAX, usize::MAX, 2, usize::MAX);
        assert!(pending.insert(PeerId::random(), SESSION, one_addr(), 0));
        assert!(pending.insert(PeerId::random(), SESSION, one_addr(), 0));
        // The session used up its share, another session is still admitted.
        assert!(!pending.insert(PeerId::random(), SESSION, one_addr(), 0));
        assert!(pending.insert(PeerId::random(), OTHER_SESSION, one_addr(), 0));
        assert_eq!(pending.len(), 3);
    }

    #[test]
    fn pending_delivered_bounds_bytes_per_session() {
        let addr_bytes = PendingDelivered::addrs_bytes(&one_addr());
        let mut pending = PendingDelivered::new(usize::MAX, usize::MAX, usize::MAX, 2 * addr_bytes);
        assert!(pending.insert(PeerId::random(), SESSION, one_addr(), 0));
        assert!(pending.insert(PeerId::random(), SESSION, one_addr(), 0));
        // The session used up its byte share, another session is still admitted.
        assert!(!pending.insert(PeerId::random(), SESSION, one_addr(), 0));
        assert!(pending.insert(PeerId::random(), OTHER_SESSION, one_addr(), 0));
        assert_eq!(pending.len(), 3);

        // Replacing an entry of the session only counts the bytes of the new addresses.
        let key = PeerId::random();
        let mut pending = PendingDelivered::new(usize::MAX, usize::MAX, usize::MAX, 2 * addr_bytes);
        assert!(pending.insert(key.clone(), SESSION, one_addr(), 0));
        assert!(pending.insert(key.clone(), SESSION, [one_addr(), one_addr()].concat(), 1));
        assert!(!pending.insert(PeerId::random(), SESSION, one_addr(), 1));
        assert!(pending.insert(key, SESSION, one_addr(), 2));
        assert!(pending.insert(PeerId::random(), SESSION, one_addr(), 2));
    }

    #[test]
    fn pending_delivered_remove_session_releases_its_entries() {
        let mut pending = PendingDelivered::new(4, usize::MAX, 2, usize::MAX);
        let kept = PeerId::random();
        assert!(pending.insert(PeerId::random(), SESSION, one_addr(), 0));
        assert!(pending.insert(PeerId::random(), SESSION, one_addr(), 0));
        assert!(pending.insert(kept.clone(), OTHER_SESSION, one_addr(), 0));
        let other_bytes = PendingDelivered::addrs_bytes(&one_addr());

        pending.remove_session(SESSION);
        assert_eq!(pending.len(), 1);
        assert!(pending.contains_key(&kept));
        assert_eq!(pending.retained_bytes(), other_bytes);
        assert!(!pending.session_usage.contains_key(&SESSION));
        // Removing a session without entries changes nothing.
        pending.remove_session(SESSION);
        assert_eq!(pending.len(), 1);
    }

    #[test]
    fn pending_delivered_moves_updated_key_to_the_new_session() {
        let mut pending = PendingDelivered::new(usize::MAX, usize::MAX, 1, usize::MAX);
        let key = PeerId::random();
        assert!(pending.insert(key.clone(), SESSION, one_addr(), 0));
        // The other session is full, so it cannot take over the key.
        assert!(pending.insert(PeerId::random(), OTHER_SESSION, one_addr(), 0));
        assert!(!pending.insert(key.clone(), OTHER_SESSION, one_addr(), 1));

        let mut pending = PendingDelivered::new(usize::MAX, usize::MAX, 1, usize::MAX);
        assert!(pending.insert(key.clone(), SESSION, one_addr(), 0));
        assert!(pending.insert(key, OTHER_SESSION, one_addr(), 1));
        // The key is charged to the other session now, so the first one has room again.
        assert!(pending.insert(PeerId::random(), SESSION, one_addr(), 1));
        assert_eq!(pending.len(), 2);
    }

    #[test]
    fn pending_delivered_remove_releases_the_session_share() {
        let mut pending = PendingDelivered::new(usize::MAX, usize::MAX, 1, usize::MAX);
        let key = PeerId::random();
        assert!(pending.insert(key.clone(), SESSION, one_addr(), 0));
        pending.remove(&key);
        assert_eq!(pending.len(), 0);
        assert_eq!(pending.retained_bytes(), 0);
        assert!(pending.insert(PeerId::random(), SESSION, one_addr(), 0));
    }

    #[test]
    fn pending_delivered_retain_fresh_updates_counters() {
        let mut pending = PendingDelivered::new(usize::MAX, usize::MAX, 1, usize::MAX);
        let fresh = PeerId::random();
        assert!(pending.insert(PeerId::random(), SESSION, one_addr(), 0));
        assert!(pending.insert(fresh.clone(), OTHER_SESSION, one_addr(), 100));
        let total = pending.retained_bytes();
        assert!(total > 0);

        // Drop entries older than 50ms as of now=120; only the stale one is removed.
        pending.retain_fresh(120, 50);
        assert_eq!(pending.len(), 1);
        assert!(pending.contains_key(&fresh));
        assert_eq!(pending.retained_bytes(), total / 2);
        // The expired entry no longer counts against its session.
        assert!(pending.insert(PeerId::random(), SESSION, one_addr(), 120));

        // After everything expires the counters return to zero.
        pending.retain_fresh(1_000, 50);
        assert_eq!(pending.len(), 0);
        assert_eq!(pending.retained_bytes(), 0);
        assert!(pending.session_usage.is_empty());
    }
}
