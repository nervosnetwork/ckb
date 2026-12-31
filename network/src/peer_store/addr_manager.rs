//! Address manager
use crate::peer_store::{base_addr, types::AddrInfo};
use ckb_logger::debug;
use p2p::{
    multiaddr::{Multiaddr, Protocol},
    utils::multiaddr_to_socketaddr,
};
use rand::Rng;
use std::collections::{HashMap, HashSet};

/// Address manager
#[derive(Default)]
pub struct AddrManager {
    next_id: u64,
    addr_to_id: HashMap<Multiaddr, u64>,
    id_to_info: HashMap<u64, AddrInfo>,
    random_ids: Vec<u64>,
}

impl AddrManager {
    /// Add an address information to address manager
    pub fn add(&mut self, mut addr_info: AddrInfo) {
        // `AddrInfo::new` strips transport-only protocols (ws/wss/memory/tls), so an address
        // made only of them ends up empty. It is undialable and cannot be deserialized back,
        // which would make the whole persisted address list fail to load.
        if addr_info.addr.is_empty() {
            debug!("Ignore empty address");
            return;
        }
        if let Some(&id) = self.addr_to_id.get(&addr_info.addr) {
            if let Some(info) = self.id_to_info.get(&id) {
                let (exist_last_connected_at_ms, random_id_pos) =
                    (info.last_connected_at_ms, info.random_id_pos);
                // Get time earlier than record time, return directly
                if addr_info.last_connected_at_ms >= exist_last_connected_at_ms {
                    addr_info.random_id_pos = random_id_pos;
                    self.id_to_info.insert(id, addr_info);
                }
                return;
            }
            // The index entry has no matching info, drop it and add the address
            // again below instead of panicking.
            self.addr_to_id.remove(&addr_info.addr);
        }

        let id = self.next_id;
        self.addr_to_id.insert(addr_info.addr.clone(), id);
        addr_info.random_id_pos = self.random_ids.len();
        self.id_to_info.insert(id, addr_info);
        self.random_ids.push(id);
        self.next_id += 1;
    }

    /// Randomly return addrs that worth to try or connect.
    pub fn fetch_random<F>(&mut self, count: usize, filter: F) -> Vec<AddrInfo>
    where
        F: Fn(&AddrInfo) -> bool,
    {
        let mut duplicate_ips = HashSet::new();
        let mut addr_infos = Vec::with_capacity(count);
        let now_ms = ckb_systemtime::unix_time_as_millis();
        // Keep one native RNG per scan. Borrow the seeded RNG only for a draw,
        // since the caller's filter can itself use the simulation RNG.
        let mut native_rng = (!crate::seeded_network_rng_active()).then(rand::thread_rng);
        for i in 0..self.random_ids.len() {
            // reuse the for loop to shuffle random ids
            // https://en.wikipedia.org/wiki/Fisher%E2%80%93Yates_shuffle
            let range = i..self.random_ids.len();
            let j = match &mut native_rng {
                Some(rng) => rng.gen_range(range),
                None => crate::random_index(range),
            };
            self.swap_random_id(j, i);
            let Some(addr_info) = self.id_to_info.get(&self.random_ids[i]).cloned() else {
                debug!(
                    "address id {} has no matching info, skip it",
                    self.random_ids[i]
                );
                continue;
            };
            match multiaddr_to_socketaddr(&addr_info.addr) {
                Some(socket_addr) => {
                    let ip = socket_addr.ip();
                    let is_unique_ip = !duplicate_ips.contains(&ip);
                    // A trick to make our tests work
                    // TODO remove this after fix the network tests.
                    let is_test_ip = ip.is_unspecified() || ip.is_loopback();
                    if (is_test_ip || is_unique_ip)
                        && addr_info.is_connectable(now_ms)
                        && filter(&addr_info)
                    {
                        duplicate_ips.insert(ip);
                        addr_infos.push(addr_info);
                    }
                }
                None => {
                    if filter(&addr_info) {
                        if addr_info.is_connectable(now_ms)
                            || addr_info
                                .addr
                                .iter()
                                .any(|p| matches!(p, Protocol::Onion3(_)))
                        {
                            addr_infos.push(addr_info);
                        } else {
                            debug!(
                                "addr {:?} is not connectable and not an onion address",
                                addr_info.addr
                            );
                        }
                    }
                }
            }
            if addr_infos.len() == count {
                break;
            }
        }
        addr_infos
    }

    /// The count of address in address manager
    pub fn count(&self) -> usize {
        self.addr_to_id.len()
    }

    /// Addresses iterator
    pub fn addrs_iter(&self) -> impl Iterator<Item = &AddrInfo> {
        self.id_to_info.values()
    }

    fn remove_by_id(&mut self, id: u64) -> Option<AddrInfo> {
        let random_id_pos = self.id_to_info.get(&id)?.random_id_pos;
        if random_id_pos < self.random_ids.len() {
            // swap with last index, then remove the last index
            self.swap_random_id(random_id_pos, self.random_ids.len() - 1);
            self.random_ids.pop();
        } else {
            debug!(
                "address id {} has out-of-range random id position {}, skip swapping",
                id, random_id_pos
            );
        }
        self.id_to_info.remove(&id)
    }

    /// Remove an address by ip and port
    pub fn remove(&mut self, addr: &Multiaddr) -> Option<AddrInfo> {
        let base_addr = base_addr(addr);
        self.addr_to_id
            .remove(&base_addr)
            .and_then(|id| self.remove_by_id(id))
    }

    /// Retain only entries matching `f`, removing disallowed entries by their stored key.
    pub(crate) fn retain(&mut self, mut f: impl FnMut(&AddrInfo) -> bool) {
        let stale: Vec<(Multiaddr, u64)> = self
            .id_to_info
            .iter()
            .filter(|(_, info)| !f(info))
            .map(|(&id, info)| (info.addr.clone(), id))
            .collect();
        for (addr, id) in stale {
            if self.addr_to_id.get(&addr) == Some(&id) {
                self.addr_to_id.remove(&addr);
            }
            self.remove_by_id(id);
        }
    }

    /// Get an address information by ip and port
    pub fn get(&self, addr: &Multiaddr) -> Option<&AddrInfo> {
        let base_addr = base_addr(addr);
        self.addr_to_id
            .get(&base_addr)
            .and_then(|id| self.id_to_info.get(id))
    }

    /// Get a mutable address information by ip and port
    pub fn get_mut(&mut self, addr: &Multiaddr) -> Option<&mut AddrInfo> {
        let base_addr = base_addr(addr);
        if let Some(id) = self.addr_to_id.get(&base_addr) {
            self.id_to_info.get_mut(id)
        } else {
            None
        }
    }

    /// swap random_id i and j,
    /// this function keep random_id_pos in consistency
    fn swap_random_id(&mut self, i: usize, j: usize) {
        if i == j {
            return;
        }
        let (Some(&id_i), Some(&id_j)) = (self.random_ids.get(i), self.random_ids.get(j)) else {
            debug!(
                "random id positions {}, {} are out of range, skip swapping",
                i, j
            );
            return;
        };
        if let Some(info) = self.id_to_info.get_mut(&id_i) {
            info.random_id_pos = j;
        }
        if let Some(info) = self.id_to_info.get_mut(&id_j) {
            info.random_id_pos = i;
        }
        self.random_ids.swap(i, j);
    }
}
