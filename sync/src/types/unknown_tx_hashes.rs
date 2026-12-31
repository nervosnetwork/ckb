use super::UnknownTxHashPriority;
use ckb_network::PeerIndex;
use ckb_types::packed::Byte32;
use keyed_priority_queue::{Entry, KeyedPriorityQueue};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    time::Instant,
};

/// Pending transaction requests and their candidates, protected by one SyncState lock.
/// Every candidate (including backups) has exactly one reverse entry for the hash.
#[derive(Default)]
pub struct UnknownTxHashes {
    queue: KeyedPriorityQueue<Byte32, UnknownTxHashPriority>,
    // Iterating a removed set costs only its live entries, even after a large backlog.
    by_peer: HashMap<PeerIndex, BTreeSet<Byte32>>,
}

// Keep the queue's read API. Mutable access must also update the peer index.
impl std::ops::Deref for UnknownTxHashes {
    type Target = KeyedPriorityQueue<Byte32, UnknownTxHashPriority>;

    fn deref(&self) -> &Self::Target {
        &self.queue
    }
}

impl UnknownTxHashes {
    pub(super) fn hash_count_for_peer(&self, peer: PeerIndex) -> usize {
        self.by_peer.get(&peer).map_or(0, BTreeSet::len)
    }

    pub(super) fn add_candidate(&mut self, peer: PeerIndex, hash: Byte32) {
        let hashes = self.by_peer.entry(peer).or_default();
        match self.queue.entry(hash) {
            Entry::Occupied(entry) => {
                // Share the queue's existing hash allocation across announcing peers.
                if !hashes.insert(entry.get_key().clone()) {
                    return;
                }
                let mut priority = entry.get_priority().clone();
                priority.push_peer(peer);
                entry.set_priority(priority);
            }
            Entry::Vacant(entry) => {
                hashes.insert(entry.get_key().clone());
                entry.set_priority(UnknownTxHashPriority::new(peer, Instant::now()));
            }
        }
    }

    fn unlink(&mut self, peer: PeerIndex, hash: &Byte32) {
        let hashes = self.by_peer.get_mut(&peer).expect("indexed candidate");
        let removed = hashes.remove(hash);
        debug_assert!(removed);
        if hashes.is_empty() {
            self.by_peer.remove(&peer);
        }
    }

    pub fn remove(&mut self, hash: &Byte32) -> Option<UnknownTxHashPriority> {
        let priority = self.queue.remove(hash)?;
        for &peer in &priority.peers {
            self.unlink(peer, hash);
        }
        Some(priority)
    }

    pub(super) fn remove_peer(&mut self, peer: PeerIndex) {
        let Some(hashes) = self.by_peer.remove(&peer) else {
            return;
        };
        for hash in hashes {
            let mut priority = self.queue.remove(&hash).expect("indexed transaction");
            if priority.requesting_peer() == Some(peer) {
                // Match timeout ordering, but leave ownership to the next sweep.
                priority.requested = false;
                priority.peers.swap_remove(0);
            } else {
                priority.peers.retain(|candidate| *candidate != peer);
            }
            if !priority.peers.is_empty() {
                self.queue.push(hash, priority);
            }
        }
    }

    pub(super) fn pop_due(
        &mut self,
        now: Instant,
        connected: impl FnOnce() -> Option<HashSet<PeerIndex>>,
    ) -> HashMap<PeerIndex, Vec<Byte32>> {
        let mut requests: HashMap<PeerIndex, Vec<Byte32>> = HashMap::new();
        if !self
            .queue
            .peek()
            .is_some_and(|(_, priority)| priority.should_request(now))
        {
            return requests;
        }
        // Take the Relay snapshot under the queue lock, only when requests are due.
        let connected = connected();
        let mut requested = Vec::new();
        while self
            .queue
            .peek()
            .is_some_and(|(_, priority)| priority.should_request(now))
        {
            let (hash, mut priority) = self.queue.pop().expect("peeked transaction");
            let previous = priority.requesting_peer();
            if let Some(connected) = &connected {
                // next_request_peer removes the expired owner in retry order.
                priority.peers.retain(|peer| {
                    if Some(*peer) == previous || connected.contains(peer) {
                        return true;
                    }
                    self.unlink(*peer, &hash);
                    false
                });
            }
            if let Some(peer) = previous {
                self.unlink(peer, &hash);
            }
            if let Some(peer) = priority.next_request_peer() {
                requests.entry(peer).or_default().push(hash.clone());
                requested.push((hash, priority));
            }
        }
        let request_time = Instant::now().max(now);
        for (hash, mut priority) in requested {
            priority.request_time = request_time;
            self.queue.push(hash, priority);
        }
        requests
    }

    #[cfg(test)]
    pub(crate) fn push(&mut self, hash: Byte32, priority: UnknownTxHashPriority) {
        assert!(self.queue.get_priority(&hash).is_none());
        for peer in &priority.peers {
            assert!(self.by_peer.entry(*peer).or_default().insert(hash.clone()));
        }
        self.queue.push(hash, priority);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ckb_constant::sync::RETRY_ASK_TX_TIMEOUT_INCREASE;
    use std::time::Duration;

    fn assert_index_matches_queue(pending: &UnknownTxHashes) {
        let mut expected = HashMap::<PeerIndex, BTreeSet<Byte32>>::new();
        for (hash, priority) in pending.queue.iter() {
            assert!(!priority.peers.is_empty());
            for &peer in &priority.peers {
                assert!(expected.entry(peer).or_default().insert(hash.clone()));
            }
        }
        assert_eq!(pending.by_peer, expected);
    }

    #[test]
    fn index_tracks_duplicate_announcements_and_disconnects() {
        let mut pending = UnknownTxHashes::default();
        let [a, b, c] = [1, 2, 3].map(PeerIndex::from);
        let [shared, single, unrelated] = [1, 2, 3].map(|n| Byte32::from([n; 32]));
        for peer in [a, b, a, c] {
            pending.add_candidate(peer, shared.clone());
        }
        pending.add_candidate(a, single.clone());
        pending.add_candidate(c, unrelated.clone());
        assert_index_matches_queue(&pending);
        assert_eq!(pending.hash_count_for_peer(a), 2);

        pending.remove_peer(a);
        pending.remove_peer(a);
        assert_index_matches_queue(&pending);
        assert!(pending.get_priority(&single).is_none());
        assert_eq!(pending.get_priority(&shared).unwrap().peers, [b, c]);
        assert_eq!(pending.get_priority(&unrelated).unwrap().peers, [c]);

        pending.add_candidate(a, shared.clone());
        pending.remove(&shared);
        assert_index_matches_queue(&pending);
        assert_eq!(pending.hash_count_for_peer(c), 1);
        pending.remove_peer(c);
        assert!(pending.queue.is_empty());
        assert!(pending.by_peer.is_empty());
    }

    #[test]
    fn timeout_unlinks_only_the_expired_owner() {
        let mut pending = UnknownTxHashes::default();
        let [a, b] = [1, 2].map(PeerIndex::from);
        let expired = Instant::now() - RETRY_ASK_TX_TIMEOUT_INCREASE - Duration::from_secs(1);
        let single = Byte32::zero();
        let retry = Byte32::from([1; 32]);
        pending.push(
            single.clone(),
            UnknownTxHashPriority::for_test(a, expired, true),
        );
        pending.push(
            retry.clone(),
            UnknownTxHashPriority::for_test(a, expired, true),
        );
        pending.add_candidate(b, retry.clone());
        let requests = pending.pop_due(Instant::now(), || None);
        assert_eq!(requests.get(&b), Some(&vec![retry.clone()]));
        assert!(pending.get_priority(&single).is_none());
        assert_index_matches_queue(&pending);
        assert_eq!(pending.hash_count_for_peer(a), 0);

        pending.add_candidate(a, retry.clone());
        pending.remove_peer(b);
        assert_index_matches_queue(&pending);
        let priority = pending.get_priority(&retry).unwrap();
        assert_eq!(priority.requesting_peer(), None);
        assert_eq!(priority.peers, [a]);
    }
}
