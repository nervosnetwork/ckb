use super::{ForwardRateLimiter, HolePunching, PendingDelivered, elapsed_millis};
use crate::PeerId;
use p2p::multiaddr::Multiaddr;

impl ForwardRateLimiter {
    fn len(&self) -> usize {
        self.keys.len()
    }
}

impl PendingDelivered {
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn contains_key(&self, key: &PeerId) -> bool {
        self.entries.contains_key(key)
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }
}

impl HolePunching {
    pub(crate) fn set_global_ip_only(&mut self, only: bool) {
        self.global_ip_only = only;
    }

    pub(in crate::protocols) fn forward_rate_limiter_len(&self) -> usize {
        self.forward_rate_limiter.len()
    }

    pub(in crate::protocols) fn check_forward_rate_limit_at_for_test(
        &mut self,
        from: &PeerId,
        to: &PeerId,
        msg_item_id: u32,
        now: u64,
    ) -> bool {
        self.check_forward_rate_limit_at(from, to, msg_item_id, now)
    }
}

#[test]
fn elapsed_millis_saturates_when_clock_moves_backwards() {
    assert_eq!(elapsed_millis(100, 200), 0);
    assert_eq!(elapsed_millis(200, 100), 100);
}

fn one_addr() -> Vec<Multiaddr> {
    vec!["/ip4/1.2.3.4/tcp/80".parse().unwrap()]
}

fn relays() -> (PeerId, PeerId) {
    (PeerId::random(), PeerId::random())
}

#[test]
fn pending_delivered_bounds_entry_count() {
    let (relay, other_relay) = relays();
    let mut pending = PendingDelivered::new(2, usize::MAX, usize::MAX, usize::MAX);
    assert!(pending.insert(PeerId::random(), relay.clone(), one_addr(), 0));
    assert!(pending.insert(PeerId::random(), other_relay, one_addr(), 0));
    // A third distinct key exceeds the entry cap and is dropped.
    assert!(!pending.insert(PeerId::random(), relay, one_addr(), 0));
    assert_eq!(pending.len(), 2);
}

#[test]
fn pending_delivered_updating_existing_key_is_not_rejected_by_entry_cap() {
    let (relay, _) = relays();
    let mut pending = PendingDelivered::new(1, usize::MAX, 1, usize::MAX);
    let key = PeerId::random();
    assert!(pending.insert(key.clone(), relay.clone(), one_addr(), 0));
    // Re-inserting an existing key does not count as a new entry.
    assert!(pending.insert(key, relay, one_addr(), 1));
    assert_eq!(pending.len(), 1);
}

#[test]
fn pending_delivered_bounds_retained_bytes() {
    let (relay, _) = relays();
    let addr: Multiaddr = "/ip4/1.2.3.4/tcp/80".parse().unwrap();
    let addr_bytes = addr.as_ref().len();
    let mut pending = PendingDelivered::new(usize::MAX, addr_bytes, usize::MAX, usize::MAX);
    assert!(pending.insert(PeerId::random(), relay.clone(), vec![addr.clone()], 0));
    assert_eq!(pending.retained_bytes(), addr_bytes);
    // Any further bytes would exceed the budget and are rejected.
    assert!(!pending.insert(PeerId::random(), relay, vec![addr], 0));
    assert_eq!(pending.len(), 1);
}

#[test]
fn pending_delivered_bounds_entries_per_relay() {
    let (relay, other_relay) = relays();
    let mut pending = PendingDelivered::new(usize::MAX, usize::MAX, 2, usize::MAX);
    assert!(pending.insert(PeerId::random(), relay.clone(), one_addr(), 0));
    assert!(pending.insert(PeerId::random(), relay.clone(), one_addr(), 0));
    // The relay used up its share, another relay is still admitted.
    assert!(!pending.insert(PeerId::random(), relay, one_addr(), 0));
    assert!(pending.insert(PeerId::random(), other_relay, one_addr(), 0));
    assert_eq!(pending.len(), 3);
}

#[test]
fn pending_delivered_bounds_bytes_per_relay() {
    let (relay, other_relay) = relays();
    let addr_bytes = PendingDelivered::addrs_bytes(&one_addr());
    let mut pending = PendingDelivered::new(usize::MAX, usize::MAX, usize::MAX, 2 * addr_bytes);
    assert!(pending.insert(PeerId::random(), relay.clone(), one_addr(), 0));
    assert!(pending.insert(PeerId::random(), relay.clone(), one_addr(), 0));
    // The relay used up its byte share, another relay is still admitted.
    assert!(!pending.insert(PeerId::random(), relay.clone(), one_addr(), 0));
    assert!(pending.insert(PeerId::random(), other_relay, one_addr(), 0));
    assert_eq!(pending.len(), 3);

    // Replacing an entry of the relay only counts the bytes of the new addresses.
    let key = PeerId::random();
    let mut pending = PendingDelivered::new(usize::MAX, usize::MAX, usize::MAX, 2 * addr_bytes);
    assert!(pending.insert(key.clone(), relay.clone(), one_addr(), 0));
    assert!(pending.insert(
        key.clone(),
        relay.clone(),
        [one_addr(), one_addr()].concat(),
        1
    ));
    assert!(!pending.insert(PeerId::random(), relay.clone(), one_addr(), 1));
    assert!(pending.insert(key, relay.clone(), one_addr(), 2));
    assert!(pending.insert(PeerId::random(), relay, one_addr(), 2));
}

#[test]
fn pending_delivered_moves_updated_key_to_the_new_relay() {
    let (relay, other_relay) = relays();
    let mut pending = PendingDelivered::new(usize::MAX, usize::MAX, 1, usize::MAX);
    let key = PeerId::random();
    assert!(pending.insert(key.clone(), relay.clone(), one_addr(), 0));
    // The other relay is full, so it cannot take over the key.
    assert!(pending.insert(PeerId::random(), other_relay.clone(), one_addr(), 0));
    assert!(!pending.insert(key.clone(), other_relay.clone(), one_addr(), 1));

    let mut pending = PendingDelivered::new(usize::MAX, usize::MAX, 1, usize::MAX);
    assert!(pending.insert(key.clone(), relay.clone(), one_addr(), 0));
    assert!(pending.insert(key, other_relay, one_addr(), 1));
    // The key is charged to the other relay now, so the first one has room again.
    assert!(pending.insert(PeerId::random(), relay, one_addr(), 1));
    assert_eq!(pending.len(), 2);
}

#[test]
fn pending_delivered_remove_releases_the_relay_share() {
    let (relay, _) = relays();
    let mut pending = PendingDelivered::new(usize::MAX, usize::MAX, 1, usize::MAX);
    let key = PeerId::random();
    assert!(pending.insert(key.clone(), relay.clone(), one_addr(), 0));
    pending.remove(&key);
    assert_eq!(pending.len(), 0);
    assert_eq!(pending.retained_bytes(), 0);
    assert!(pending.insert(PeerId::random(), relay, one_addr(), 0));
}

#[test]
fn pending_delivered_retain_fresh_updates_counters() {
    let (relay, other_relay) = relays();
    let mut pending = PendingDelivered::new(usize::MAX, usize::MAX, 1, usize::MAX);
    let fresh = PeerId::random();
    assert!(pending.insert(PeerId::random(), relay.clone(), one_addr(), 0));
    assert!(pending.insert(fresh.clone(), other_relay, one_addr(), 100));
    let total = pending.retained_bytes();
    assert!(total > 0);

    // Drop entries older than 50ms as of now=120; only the stale one is removed.
    pending.retain_fresh(120, 50);
    assert_eq!(pending.len(), 1);
    assert!(pending.contains_key(&fresh));
    assert_eq!(pending.retained_bytes(), total / 2);
    // The expired entry no longer counts against its relay.
    assert!(pending.insert(PeerId::random(), relay, one_addr(), 120));

    // After everything expires the counters return to zero.
    pending.retain_fresh(1_000, 50);
    assert_eq!(pending.len(), 0);
    assert_eq!(pending.retained_bytes(), 0);
    assert!(pending.relay_usage.is_empty());
}
