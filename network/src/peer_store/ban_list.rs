//! Ban list
use crate::peer_store::types::{BannedAddr, ip_to_network};
use crate::peer_store::{Multiaddr, base_addr};
use ckb_systemtime::unix_time_as_millis;
use ipnetwork::{IpNetwork, Ipv4Network, Ipv6Network};
use p2p::utils::multiaddr_to_socketaddr;
use std::collections::HashMap;
use std::net::IpAddr;

pub(crate) const CLEAR_INTERVAL_COUNTER: usize = 1024;

/// Normalize CIDR networks by clearing host bits and converting IPv4-mapped IPv6
/// networks fully contained within `::ffff:0:0/96` to their equivalent IPv4 CIDR
/// so legacy, manual, and auto bans share one canonical key.
pub(crate) fn canonicalize_ip_network(network: IpNetwork) -> IpNetwork {
    match network {
        IpNetwork::V4(v4) => {
            IpNetwork::V4(Ipv4Network::new(v4.network(), v4.prefix()).expect("valid v4 prefix"))
        }
        IpNetwork::V6(v6) => {
            let net_ip = v6.network();
            if v6.prefix() >= 96
                && let Some(v4) = net_ip.to_ipv4_mapped()
            {
                IpNetwork::V4(Ipv4Network::new(v4, v6.prefix() - 96).expect("prefix - 96 <= 32"))
            } else {
                IpNetwork::V6(Ipv6Network::new(net_ip, v6.prefix()).expect("valid v6 prefix"))
            }
        }
    }
}

/// Ban list
pub struct BanList {
    inner: HashMap<IpNetwork, BannedAddr>,
    insert_count: usize,
}

impl Default for BanList {
    fn default() -> Self {
        Self::new()
    }
}

impl BanList {
    /// Init
    pub fn new() -> Self {
        BanList {
            inner: HashMap::default(),
            insert_count: 0,
        }
    }

    /// Ban address
    pub fn ban(&mut self, mut banned_addr: BannedAddr) {
        banned_addr.address = canonicalize_ip_network(banned_addr.address);
        self.inner.insert(banned_addr.address, banned_addr);
        let (insert_count, _) = self.insert_count.overflowing_add(1);
        self.insert_count = insert_count;
        if self.insert_count.is_multiple_of(CLEAR_INTERVAL_COUNTER) {
            self.clear_expires();
        }
    }

    /// Insert a persisted ban record, keeping the longer expiry when legacy IPv4
    /// and IPv4-mapped IPv6 entries collapse to the same canonical network.
    pub(crate) fn insert_loaded(&mut self, mut banned_addr: BannedAddr) {
        banned_addr.address = canonicalize_ip_network(banned_addr.address);
        match self.inner.get(&banned_addr.address) {
            Some(existing) if existing.ban_until >= banned_addr.ban_until => return,
            _ => {}
        }
        self.ban(banned_addr);
    }

    /// Unban address
    pub fn unban_network(&mut self, ip_network: &IpNetwork) {
        let canonical = canonicalize_ip_network(*ip_network);
        self.inner.remove(&canonical);
    }

    fn is_ip_banned_until(&self, ip: IpAddr, now_ms: u64) -> bool {
        let check = |addr: IpAddr| {
            let ip_network = ip_to_network(addr);
            if let Some(banned_addr) = self.inner.get(&ip_network)
                && banned_addr.ban_until.gt(&now_ms)
            {
                return true;
            }

            self.inner.iter().any(|(ip_network, banned_addr)| {
                banned_addr.ban_until.gt(&now_ms) && ip_network.contains(addr)
            })
        };
        let canonical = ip.to_canonical();
        check(canonical) || (canonical != ip && check(ip))
    }

    /// Whether the ip is banned
    pub fn is_ip_banned(&self, ip: &IpAddr) -> bool {
        let now_ms = unix_time_as_millis();
        self.is_ip_banned_until(ip.to_owned(), now_ms)
    }

    /// Whether the address is banned
    pub fn is_addr_banned(&self, addr: &Multiaddr) -> bool {
        let base = base_addr(addr);
        multiaddr_to_socketaddr(&base)
            .is_some_and(|socket_addr| self.is_ip_banned(&socket_addr.ip()))
            || multiaddr_to_socketaddr(addr)
                .is_some_and(|socket_addr| self.is_ip_banned(&socket_addr.ip()))
    }

    /// Get banned address list
    pub fn get_banned_addrs(&self) -> Vec<BannedAddr> {
        self.inner.values().map(ToOwned::to_owned).collect()
    }

    fn clear_expires(&mut self) {
        let now = unix_time_as_millis();
        self.inner
            .retain(|_, banned_addr| banned_addr.ban_until.gt(&now));
    }

    /// Get the numbers of banned address
    pub fn count(&self) -> usize {
        self.inner.len()
    }
}
