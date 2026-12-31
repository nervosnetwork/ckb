//! Peer registry
use crate::Flags;
use crate::network_group::Group;
use crate::peer_store::{PeerStore, base_addr};
use crate::{
    Peer, PeerId, SessionType,
    errors::{Error, PeerError},
    extract_peer_id,
};
use ckb_logger::debug;
use ckb_systemtime::{Duration, Instant};
use p2p::{
    SessionId,
    multiaddr::{Multiaddr, Protocol},
    service::SessionType as RawSessionType,
};
use rand::seq::SliceRandom;
use std::collections::{HashMap, HashSet};

pub(crate) const EVICTION_PROTECT_PEERS: usize = 8;

pub(crate) const MAX_OUTBOUND_BLOCK_RELAY: u32 = 2;

#[derive(Clone, Debug)]
enum FeelerState {
    Pending {
        created_at: Instant,
    },
    Active {
        session_id: SessionId,
        connected_at: Instant,
    },
}

#[derive(Clone, Debug)]
struct FeelerEntry {
    addr: Multiaddr,
    flags: Flags,
    state: FeelerState,
}

impl FeelerEntry {
    fn is_active_session(&self, session_id: SessionId) -> bool {
        matches!(
            self.state,
            FeelerState::Active {
                session_id: active_id,
                ..
            } if active_id == session_id
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BanTarget {
    Whitelisted,
    Peer(Multiaddr),
    Feeler(Multiaddr),
    Unregistered,
}

fn feeler_target_matches(dialed_addr: &Multiaddr, connected_addr: &Multiaddr) -> bool {
    let dialed_base = base_addr(dialed_addr);
    let connected_base = base_addr(connected_addr);
    if dialed_base == connected_base {
        return true;
    }
    // Tentacle currently preserves original DNS multiaddrs (`Dns4`/`Dns6`) on
    // `SessionOpen`, while `DialerError` or transport-resolved paths can report the
    // resolved IP address. When the pending feeler targeted a DNS address, allow a
    // resolved IP multiaddr on the same TCP port as a defensive fallback.
    let mut dialed_has_dns = false;
    let mut dialed_tcp_port = None;
    for proto in dialed_base.iter() {
        match proto {
            Protocol::Dns4(_) | Protocol::Dns6(_) => dialed_has_dns = true,
            Protocol::Tcp(port) => dialed_tcp_port = Some(port),
            _ => {}
        }
    }
    if !dialed_has_dns {
        return false;
    }
    let mut connected_has_ip = false;
    let mut connected_tcp_port = None;
    for proto in connected_base.iter() {
        match proto {
            Protocol::Ip4(_) | Protocol::Ip6(_) => connected_has_ip = true,
            Protocol::Tcp(port) => connected_tcp_port = Some(port),
            _ => {}
        }
    }
    connected_has_ip && dialed_tcp_port.is_some() && dialed_tcp_port == connected_tcp_port
}

/// Memory records of opened session information
pub struct PeerRegistry {
    peers: HashMap<SessionId, Peer>,
    // max inbound limitation
    max_inbound: u32,
    // max outbound limitation
    max_outbound: u32,
    // max block-relay only outbound limitation
    // We do not relay tx or addr messages with these peers
    max_outbound_block_relay: u32,
    // Only whitelist peers or allow all peers.
    whitelist_only: bool,
    whitelist_peers: HashSet<PeerId>,
    feeler_peers: HashMap<PeerId, FeelerEntry>,
    disable_block_relay_only_connection: bool,
}

#[cfg(all(test, feature = "simulation", not(target_family = "wasm")))]
mod simulation_tests {
    use super::*;

    #[test]
    fn seeded_eviction_is_independent_of_hash_map_order() {
        const CHILD: &str = "CKB_DST_EVICTION_CHILD";
        let run = || {
            crate::with_simulation_seed(7, || {
                let mut registry = PeerRegistry::new(64, 8, false, vec![], false);
                let time = crate::monotonic_now();
                for id in 0..36 {
                    let group = if id % 2 == 0 { 11 } else { 22 };
                    let addr = format!("/ip4/{group}.1.0.{}/tcp/8114", id + 1)
                        .parse()
                        .unwrap();
                    let mut peer = Peer::new(id.into(), SessionType::Inbound, addr, false);
                    peer.connected_time = time;
                    registry.peers.insert(id.into(), peer);
                }
                registry.try_evict_inbound_peer(&PeerStore::default())
            })
        };
        let expected = run().expect("an inbound peer can be evicted");
        if std::env::var_os(CHILD).is_some() {
            eprintln!("EVICTED={expected:?}");
            return;
        }
        for _ in 0..20 {
            assert_eq!(run(), Some(expected), "same seed must select the same peer");
        }
        for _ in 0..3 {
            let output = crate::simulation_test_process::run_trace_child(
                "peer_registry::simulation_tests::seeded_eviction_is_independent_of_hash_map_order",
                CHILD,
                "1",
                std::time::Duration::from_secs(30),
            )
            .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stderr)
                    .lines()
                    .any(|line| line == format!("EVICTED={expected:?}")),
                "different eviction in child process: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

/// Global network connection status
#[derive(Clone, Copy, Debug)]
pub struct ConnectionStatus {
    /// Total session number
    pub total: u32,
    /// Not whitelist inbound number
    pub non_whitelist_inbound: u32,
    /// Not whitelist outbound number
    pub non_whitelist_outbound: u32,
    ///BLOCK relay only outbound number
    pub block_relay_only_outbound_count: u32,
    /// Maximum number of inbound session
    pub max_inbound: u32,
    /// Maximum number of outbound session
    pub max_outbound: u32,
}

fn sort_then_drop<T, F>(list: &mut Vec<T>, n: usize, compare: F)
where
    F: FnMut(&T, &T) -> std::cmp::Ordering,
{
    list.sort_by(compare);
    if list.len() > n {
        list.truncate(list.len() - n);
    }
}

impl PeerRegistry {
    /// Init registry from config
    pub fn new(
        max_inbound: u32,
        max_outbound: u32,
        whitelist_only: bool,
        whitelist_peers: Vec<Multiaddr>,
        disable_block_relay_only_connection: bool,
    ) -> Self {
        PeerRegistry {
            peers: HashMap::with_capacity_and_hasher(20, Default::default()),
            whitelist_peers: whitelist_peers.iter().filter_map(extract_peer_id).collect(),
            feeler_peers: HashMap::default(),
            max_inbound,
            max_outbound,
            max_outbound_block_relay: MAX_OUTBOUND_BLOCK_RELAY,
            whitelist_only,
            disable_block_relay_only_connection,
        }
    }

    pub(crate) fn accept_peer(
        &mut self,
        remote_addr: Multiaddr,
        session_id: SessionId,
        raw_session_type: RawSessionType,
        peer_store: &mut PeerStore,
    ) -> Result<Option<Peer>, Error> {
        if self.peers.contains_key(&session_id) {
            return Err(PeerError::SessionExists(session_id).into());
        }
        let peer_id = extract_peer_id(&remote_addr).ok_or(PeerError::AddressWithoutPeerId)?;
        if self.get_key_by_peer_id(&peer_id).is_some() {
            return Err(PeerError::PeerIdExists(peer_id).into());
        }

        let is_whitelist = self.whitelist_peers.contains(&peer_id);
        let mut evicted_peer: Option<Peer> = None;

        let mut session_type: SessionType = raw_session_type.into();
        if !is_whitelist {
            if self.whitelist_only {
                return Err(PeerError::NonReserved.into());
            }
            if peer_store.is_addr_banned(&remote_addr) {
                return Err(PeerError::Banned.into());
            }

            let connection_status = self.connection_status();
            // check peers connection limitation
            if session_type.is_inbound() {
                if connection_status.non_whitelist_inbound >= self.max_inbound {
                    if let Some(evicted_session) = self.try_evict_inbound_peer(peer_store) {
                        evicted_peer = self.remove_peer(evicted_session);
                    } else {
                        return Err(PeerError::ReachMaxInboundLimit.into());
                    }
                }
            } else if connection_status.non_whitelist_outbound >= self.max_outbound {
                if self.disable_block_relay_only_connection
                    || connection_status.block_relay_only_outbound_count
                        >= self.max_outbound_block_relay
                {
                    return Err(PeerError::ReachMaxOutboundLimit.into());
                } else {
                    peer_store.add_anchors(remote_addr.clone());
                    session_type = SessionType::BlockRelayOnly;
                }
            }
        }
        peer_store.add_connected_peer(remote_addr.clone(), session_type);
        let peer = Peer::new(session_id, session_type, remote_addr, is_whitelist);
        self.peers.insert(session_id, peer);
        Ok(evicted_peer)
    }

    // try to evict an inbound peer
    fn try_evict_inbound_peer(&self, _peer_store: &PeerStore) -> Option<SessionId> {
        let mut candidate_peers = {
            self.peers
                .values()
                .filter(|peer| peer.is_inbound() && !peer.is_whitelist)
                .collect::<Vec<_>>()
        };
        if crate::seeded_network_rng_active() {
            candidate_peers.sort_by_key(|peer| peer.session_id);
        }
        // Protect peers based on characteristics that an attacker hard to simulate or manipulate
        // Protect peers which has the lowest ping
        sort_then_drop(
            &mut candidate_peers,
            EVICTION_PROTECT_PEERS,
            |peer1, peer2| {
                let peer1_ping = peer1
                    .ping_rtt
                    .map(|p| p.as_secs())
                    .unwrap_or_else(|| u64::MAX);
                let peer2_ping = peer2
                    .ping_rtt
                    .map(|p| p.as_secs())
                    .unwrap_or_else(|| u64::MAX);
                peer2_ping.cmp(&peer1_ping)
            },
        );

        // Protect peers which most recently sent messages
        sort_then_drop(
            &mut candidate_peers,
            EVICTION_PROTECT_PEERS,
            |peer1, peer2| {
                let now = crate::monotonic_now();
                let peer1_last_message = peer1
                    .last_ping_protocol_message_received_at
                    .map(|t| now.saturating_duration_since(t).as_secs())
                    .unwrap_or_else(|| u64::MAX);
                let peer2_last_message = peer2
                    .last_ping_protocol_message_received_at
                    .map(|t| now.saturating_duration_since(t).as_secs())
                    .unwrap_or_else(|| u64::MAX);
                peer2_last_message.cmp(&peer1_last_message)
            },
        );
        // Protect half peers which have the longest connection time
        let protect_peers = candidate_peers.len() >> 1;
        sort_then_drop(&mut candidate_peers, protect_peers, |peer1, peer2| {
            peer2.connected_time.cmp(&peer1.connected_time)
        });

        // Group peers by network group
        let groups = candidate_peers.into_iter().fold(
            HashMap::new(),
            |mut groups: HashMap<Group, Vec<&Peer>>, peer| {
                groups.entry(peer.network_group()).or_default().push(peer);
                groups
            },
        );
        let evict_group = if crate::seeded_network_rng_active() {
            groups
                .values()
                .max_by_key(|group| (group.len(), group.iter().map(|peer| peer.session_id).min()))
        } else {
            groups.values().max_by_key(|group| group.len())
        }
        .cloned()
        .unwrap_or_default();

        // randomly evict a peer
        crate::with_network_rng(|rng| evict_group.choose(rng)).map(|peer| {
            debug!("Disconnect inbound peer {:?}", peer.connected_addr);
            peer.session_id
        })
    }

    /// Add feeler dial task
    pub fn add_feeler(&mut self, addr: &Multiaddr) {
        if let Some(peer_id) = extract_peer_id(addr) {
            if self
                .feeler_peers
                .get(&peer_id)
                .is_some_and(|entry| matches!(entry.state, FeelerState::Active { .. }))
            {
                return;
            }
            self.feeler_peers.insert(
                peer_id,
                FeelerEntry {
                    addr: addr.clone(),
                    flags: Flags::COMPATIBILITY,
                    state: FeelerState::Pending {
                        created_at: crate::monotonic_now(),
                    },
                },
            );
        }
    }

    /// Register a pending feeler dial only if the peer is not already connected,
    /// has no active or pending feeler entry, and is allowed by `whitelist_only`.
    pub(crate) fn try_add_feeler(&mut self, addr: &Multiaddr) -> bool {
        let Some(peer_id) = extract_peer_id(addr) else {
            return false;
        };
        if self.whitelist_only && !self.whitelist_peers.contains(&peer_id) {
            return false;
        }
        if self.get_key_by_peer_id(&peer_id).is_some() || self.feeler_peers.contains_key(&peer_id) {
            return false;
        }
        self.feeler_peers.insert(
            peer_id,
            FeelerEntry {
                addr: addr.clone(),
                flags: Flags::COMPATIBILITY,
                state: FeelerState::Pending {
                    created_at: crate::monotonic_now(),
                },
            },
        );
        true
    }

    /// Bind an opened outbound session to a pending feeler dial matching both PeerId and target base address.
    pub(crate) fn open_feeler_session(
        &mut self,
        session_id: SessionId,
        addr: &Multiaddr,
        peer_store: &PeerStore,
    ) -> bool {
        let Some(peer_id) = extract_peer_id(addr) else {
            return false;
        };
        let matches_pending = self.feeler_peers.get(&peer_id).is_some_and(|entry| {
            matches!(entry.state, FeelerState::Pending { .. })
                && feeler_target_matches(&entry.addr, addr)
        });
        if !matches_pending {
            return false;
        }
        let is_whitelist = self.whitelist_peers.contains(&peer_id);
        if !is_whitelist && (self.whitelist_only || peer_store.is_addr_banned(addr)) {
            self.feeler_peers.remove(&peer_id);
            return false;
        }
        if let Some(entry) = self.feeler_peers.get_mut(&peer_id) {
            entry.addr = addr.clone();
            entry.state = FeelerState::Active {
                session_id,
                connected_at: crate::monotonic_now(),
            };
            true
        } else {
            false
        }
    }

    /// Identify change feeler flags
    pub fn change_feeler_flags(&mut self, addr: &Multiaddr, flags: Flags) -> bool {
        if let Some(peer_id) = extract_peer_id(addr)
            && let Some(entry) = self.feeler_peers.get_mut(&peer_id)
        {
            entry.flags = flags;
            return true;
        }
        false
    }

    /// Update flags only if `session_id` is the active feeler session for `addr`.
    pub(crate) fn change_feeler_flags_for_session(
        &mut self,
        session_id: SessionId,
        addr: &Multiaddr,
        flags: Flags,
    ) -> bool {
        if let Some(peer_id) = extract_peer_id(addr)
            && let Some(entry) = self.feeler_peers.get_mut(&peer_id)
            && entry.is_active_session(session_id)
        {
            entry.flags = flags;
            return true;
        }
        false
    }

    /// Get feeler session flags
    pub fn feeler_flags(&self, addr: &Multiaddr) -> Option<Flags> {
        extract_peer_id(addr).and_then(|peer_id| self.feeler_peers.get(&peer_id).map(|e| e.flags))
    }

    /// Get feeler flags only if `session_id` is the active feeler session for `addr`.
    pub(crate) fn feeler_flags_for_session(
        &self,
        session_id: SessionId,
        addr: &Multiaddr,
    ) -> Option<Flags> {
        extract_peer_id(addr).and_then(|peer_id| {
            self.feeler_peers
                .get(&peer_id)
                .filter(|entry| entry.is_active_session(session_id))
                .map(|entry| entry.flags)
        })
    }

    /// Remove feeler dial task on session disconnects or fails
    pub fn remove_feeler(&mut self, addr: &Multiaddr) {
        if let Some(peer_id) = extract_peer_id(addr) {
            self.feeler_peers.remove(&peer_id);
        }
    }

    /// Remove a pending (not yet opened) feeler dial when dialing fails.
    pub(crate) fn remove_pending_feeler(&mut self, addr: &Multiaddr) {
        if let Some(peer_id) = extract_peer_id(addr)
            && self.feeler_peers.get(&peer_id).is_some_and(|entry| {
                matches!(entry.state, FeelerState::Pending { .. })
                    && feeler_target_matches(&entry.addr, addr)
            })
        {
            self.feeler_peers.remove(&peer_id);
        }
    }

    fn find_active_feeler(&self, session_id: SessionId) -> Option<(PeerId, Multiaddr)> {
        self.feeler_peers
            .iter()
            .find(|(_, entry)| entry.is_active_session(session_id))
            .map(|(peer_id, entry)| (peer_id.clone(), entry.addr.clone()))
    }

    /// Look up and remove a non-whitelisted peer or active feeler session for banning.
    pub(crate) fn take_ban_target(&mut self, session_id: SessionId) -> BanTarget {
        if let Some(peer) = self.peers.get(&session_id) {
            if peer.is_whitelist {
                return BanTarget::Whitelisted;
            }
            let addr = peer.connected_addr.clone();
            self.peers.remove(&session_id);
            return BanTarget::Peer(addr);
        }

        if let Some((peer_id, addr)) = self.find_active_feeler(session_id) {
            if self.whitelist_peers.contains(&peer_id) {
                return BanTarget::Whitelisted;
            }
            self.feeler_peers.remove(&peer_id);
            return BanTarget::Feeler(addr);
        }

        BanTarget::Unregistered
    }

    /// Whether `session_id` belongs to a registered peer or an active feeler session.
    pub(crate) fn is_known_session(&self, session_id: SessionId) -> bool {
        self.peers.contains_key(&session_id) || self.find_active_feeler(session_id).is_some()
    }

    /// Whether `session_id` is currently bound to an active feeler session.
    pub(crate) fn is_active_feeler_session(&self, session_id: SessionId) -> bool {
        self.find_active_feeler(session_id).is_some()
    }

    /// Whether the registry only allows whitelisted peers.
    pub(crate) fn is_whitelist_only(&self) -> bool {
        self.whitelist_only
    }

    /// Whether `peer_id` is in the whitelist.
    pub(crate) fn is_whitelist(&self, peer_id: &PeerId) -> bool {
        self.whitelist_peers.contains(peer_id)
    }

    /// Remove the feeler entry bound to `session_id`, leaving any unrelated pending feeler intact.
    pub(crate) fn remove_feeler_session(&mut self, session_id: SessionId) -> bool {
        if let Some((peer_id, _)) = self.find_active_feeler(session_id) {
            self.feeler_peers.remove(&peer_id);
            true
        } else {
            false
        }
    }

    /// Remove pending (unopened) feeler dials older than `timeout` and return their PeerIds.
    pub(crate) fn remove_expired_pending_feelers(
        &mut self,
        now: Instant,
        timeout: Duration,
    ) -> Vec<PeerId> {
        let expired: Vec<PeerId> = self
            .feeler_peers
            .iter()
            .filter(|(_, entry)| {
                matches!(
                    entry.state,
                    FeelerState::Pending { created_at }
                        if now.saturating_duration_since(created_at) >= timeout
                )
            })
            .map(|(peer_id, _)| peer_id.clone())
            .collect();
        for peer_id in &expired {
            self.feeler_peers.remove(peer_id);
        }
        expired
    }

    /// Return active feeler sessions that have remained open for at least `timeout`.
    pub(crate) fn expired_feeler_sessions(
        &self,
        now: Instant,
        timeout: Duration,
    ) -> Vec<SessionId> {
        self.feeler_peers
            .values()
            .filter_map(|entry| match entry.state {
                FeelerState::Active {
                    session_id,
                    connected_at,
                } if now.saturating_duration_since(connected_at) >= timeout => Some(session_id),
                _ => None,
            })
            .collect()
    }

    /// Whether this session is feeler session
    pub fn is_feeler(&self, addr: &Multiaddr) -> bool {
        extract_peer_id(addr)
            .map(|peer_id| self.feeler_peers.contains_key(&peer_id))
            .unwrap_or_default()
    }

    /// Whether this session is anchor
    pub fn is_anchor(&self, session_id: SessionId) -> bool {
        self.get_peer(session_id)
            .map(|peer| peer.is_block_relay_only())
            .unwrap_or(false)
    }

    /// Get peer info
    pub fn get_peer(&self, session_id: SessionId) -> Option<&Peer> {
        self.peers.get(&session_id)
    }

    /// Get mut peer info
    pub fn get_peer_mut(&mut self, session_id: SessionId) -> Option<&mut Peer> {
        self.peers.get_mut(&session_id)
    }

    pub(crate) fn remove_peer(&mut self, session_id: SessionId) -> Option<Peer> {
        self.peers.remove(&session_id)
    }

    /// Get session id by peer id
    pub fn get_key_by_peer_id(&self, peer_id: &PeerId) -> Option<SessionId> {
        self.peers.iter().find_map(|(session_id, peer)| {
            extract_peer_id(&peer.connected_addr).and_then(|pid| {
                if &pid == peer_id {
                    Some(*session_id)
                } else {
                    None
                }
            })
        })
    }

    /// Get all connected peers' information
    pub fn peers(&self) -> &HashMap<SessionId, Peer> {
        &self.peers
    }

    /// Get all sessions' id
    pub fn connected_peers(&self) -> Vec<SessionId> {
        self.peers.keys().cloned().collect()
    }

    pub(crate) fn connection_status(&self) -> ConnectionStatus {
        let total = self.peers.len() as u32;
        let mut non_whitelist_inbound: u32 = 0;
        let mut non_whitelist_outbound: u32 = 0;
        let mut block_relay_only_outbound_count: u32 = 0;
        for peer in self.peers.values().filter(|peer| !peer.is_whitelist) {
            if peer.is_outbound() {
                non_whitelist_outbound += 1;
            } else if peer.is_block_relay_only() {
                block_relay_only_outbound_count += 1;
            } else {
                non_whitelist_inbound += 1;
            }
        }
        ConnectionStatus {
            total,
            non_whitelist_inbound,
            non_whitelist_outbound,
            block_relay_only_outbound_count,
            max_inbound: self.max_inbound,
            max_outbound: self.max_outbound,
        }
    }
}
