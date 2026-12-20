//! Fast hash collections for locally computed digest keys, verified outpoints,
//! and bounded TTL deadline caches.
//!
//! - [`FastHashMap`] / [`FastHashSet`] use [`HashKeyBuildHasher`], intended
//!   exclusively for locally computed cryptographic digests (`[u8; 32]`) and
//!   their proposal short-ID prefixes (`[u8; 10]`).
//! - [`OutPointMap`] / [`OutPointSet`] use [`OutPointBuildHasher`], intended
//!   exclusively for verified live / committed `OutPointKey`s
//!   (`[tx_hash(32B) | index_le(4B)]`), mixing the unforgeable blake2b prefix
//!   with a bijective Fibonacci-multiplied output index. Standard randomized
//!   `HashMap` / `HashSet` remain the default for unverified wire inputs (such
//!   as `waiters` and off-lock `Premises`).
//! - [`DeadlineCache`] pairs a bounded `LruCache<K, Instant>` with an
//!   `AtomicBool` empty fast path for short-TTL cooldowns and peer pacing.

use ckb_util::parking_lot::Mutex;
use lru::LruCache;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// Zero-overhead hasher for locally computed cryptographic digest keys and
/// their prefixes. Never use for unverified or attacker-chosen keys.
#[derive(Clone, Copy, Default)]
pub(crate) struct HashKeyBuildHasher;

pub(crate) struct HashKeyHasher(u64);

impl BuildHasher for HashKeyBuildHasher {
    type Hasher = HashKeyHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        HashKeyHasher(0)
    }
}

impl Hasher for HashKeyHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        if let Some(prefix) = bytes.first_chunk::<8>() {
            self.0 ^= u64::from_le_bytes(*prefix);
        } else {
            let mut buf = [0u8; 8];
            if let Some(dst) = buf.get_mut(..bytes.len()) {
                dst.copy_from_slice(bytes);
            }
            self.0 ^= u64::from_le_bytes(buf);
        }
    }
}

/// Fast `HashMap` keyed by pre-hashed cryptographic digests or proposal prefixes.
pub(crate) type FastHashMap<K, V> = HashMap<K, V, HashKeyBuildHasher>;

/// Fast `HashSet` keyed by pre-hashed cryptographic digests or proposal prefixes.
pub(crate) type FastHashSet<K> = HashSet<K, HashKeyBuildHasher>;

/// Allocate a [`FastHashMap`] with pre-reserved `capacity`.
#[inline]
pub(crate) fn fast_hash_map<K, V>(capacity: usize) -> FastHashMap<K, V> {
    FastHashMap::with_capacity_and_hasher(capacity, HashKeyBuildHasher)
}

/// Allocate a [`FastHashSet`] with pre-reserved `capacity`.
#[inline]
pub(crate) fn fast_hash_set<K>(capacity: usize) -> FastHashSet<K> {
    FastHashSet::with_capacity_and_hasher(capacity, HashKeyBuildHasher)
}

/// 64-bit golden-ratio multiplicative hashing constant (`floor(2^64 / phi)`),
/// used in Knuth's Fibonacci hashing to disperse sequential output indices
/// evenly across hash buckets without losing bijectivity over `u32`.
const FIBONACCI_HASH_MULTIPLIER_U64: u64 = 0x9e37_79b9_7f4a_7c15;

/// Fast hasher for verified live / committed `OutPointKey`s
/// (`[tx_hash(32B) | index_le(4B)]`).
///
/// Mixes the unforgeable 64-bit blake2b digest prefix with the bijective
/// Fibonacci-multiplied output index (`index * FIBONACCI_HASH_MULTIPLIER_U64`),
/// guaranteeing zero hash collisions across outputs of the same transaction
/// while preserving blake2b uniformity across distinct verified transactions.
/// Never use for unverified or attacker-chosen outpoints.
#[derive(Clone, Copy, Default)]
pub(crate) struct OutPointBuildHasher;

pub(crate) struct OutPointHasher(u64);

impl BuildHasher for OutPointBuildHasher {
    type Hasher = OutPointHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        OutPointHasher(0)
    }
}

impl Hasher for OutPointHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        if bytes.len() == 36
            && let (Some(head), Some(tail)) = (bytes.first_chunk::<8>(), bytes.last_chunk::<4>())
        {
            let h = u64::from_le_bytes(*head);
            let idx = u64::from(u32::from_le_bytes(*tail));
            self.0 ^= h ^ idx.wrapping_mul(FIBONACCI_HASH_MULTIPLIER_U64);
        } else {
            for &b in bytes {
                self.0 = self.0.rotate_left(8) ^ u64::from(b);
            }
        }
    }
}

/// Fast `HashMap` keyed exclusively by verified live / committed `OutPointKey`s.
pub(crate) type OutPointMap<K, V> = HashMap<K, V, OutPointBuildHasher>;

/// Fast `HashSet` keyed exclusively by verified live / committed `OutPointKey`s.
pub(crate) type OutPointSet<K> = HashSet<K, OutPointBuildHasher>;

/// Allocate an [`OutPointMap`] with pre-reserved `capacity`.
#[inline]
pub(crate) fn out_point_map<K, V>(capacity: usize) -> OutPointMap<K, V> {
    OutPointMap::with_capacity_and_hasher(capacity, OutPointBuildHasher)
}

/// Bounded, non-persistent TTL cache with a lock-free empty fast path.
///
/// All `non_empty` transitions happen while holding the inner mutex so
/// concurrent `record` and `clear` calls cannot leave a live entry hidden
/// behind `non_empty == false`.
pub(crate) struct DeadlineCache<K: Eq + Hash> {
    non_empty: AtomicBool,
    entries: Mutex<LruCache<K, Instant>>,
}

impl<K: Eq + Hash> DeadlineCache<K> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            non_empty: AtomicBool::new(false),
            entries: Mutex::new(LruCache::new(capacity)),
        }
    }

    #[inline]
    pub(crate) fn is_non_empty(&self) -> bool {
        self.non_empty.load(Ordering::SeqCst)
    }

    pub(crate) fn record(&self, key: K, deadline: Instant) {
        let mut entries = self.entries.lock();
        entries.put(key, deadline);
        self.non_empty.store(true, Ordering::SeqCst);
    }

    pub(crate) fn record_max(&self, key: K, deadline: Instant) {
        let mut entries = self.entries.lock();
        let next = entries
            .peek(&key)
            .copied()
            .map_or(deadline, |existing| existing.max(deadline));
        entries.put(key, next);
        self.non_empty.store(true, Ordering::SeqCst);
    }

    pub(crate) fn is_active(&self, key: &K, now: Instant) -> bool {
        if !self.is_non_empty() {
            return false;
        }
        let mut entries = self.entries.lock();
        match entries.peek(key).copied() {
            Some(deadline) if now < deadline => true,
            Some(_) => {
                entries.pop(key);
                if entries.is_empty() {
                    self.non_empty.store(false, Ordering::SeqCst);
                }
                false
            }
            None => false,
        }
    }

    pub(crate) fn clear(&self) {
        if !self.is_non_empty() {
            return;
        }
        let mut entries = self.entries.lock();
        entries.clear();
        self.non_empty.store(false, Ordering::SeqCst);
    }
}
