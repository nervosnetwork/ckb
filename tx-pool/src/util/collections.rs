//! Fast keyed hash collections for cryptographic digests and outpoints, plus
//! bounded TTL deadline caches.
//!
//! - [`FastHashMap`] / [`FastHashSet`] and [`OutPointMap`] / [`OutPointSet`]
//!   share [`HashKeyBuildHasher`], mixing up to 128 bits of digest/prefix bytes
//!   (and Fibonacci-multiplied output indices for 36-byte outpoints) with a
//!   per-process CSPRNG-initialized key via 128-bit folded multiplication so
//!   offline cross-node collision grinding cannot target either unverified wire
//!   maps or accepted pool indexes.
//! - [`DeadlineCache`] pairs a bounded `LruCache<K, Instant>` with a lock-free
//!   maximum-deadline horizon (`AtomicU64`) so expired entries never keep
//!   hot callers pinned on the mutex slow path.

use ckb_types::{packed::OutPoint, prelude::Entity};
use ckb_util::parking_lot::Mutex;
use lru::LruCache;
use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hash, Hasher};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// 64-bit golden-ratio multiplicative hashing constant (`floor(2^64 / phi)`),
/// used to disperse sequential output indices evenly across 64 bits.
const FIBONACCI_HASH_MULTIPLIER_U64: u64 = 0x9e37_79b9_7f4a_7c15;

/// Distinct domain constants derived from pi's fractional digits (Blowfish
/// P-array initial words) used to extract two independent 64-bit keys from
/// `RandomState` once per process.
const SEED_DOMAIN_0: u64 = 0x243f_6a88_85a3_08d3;
const SEED_DOMAIN_1: u64 = 0x1319_8a2e_0370_7344;

/// Process-local random 128-bit key initialized once from `RandomState`.
/// Stored by value in each `BuildHasher` so lookups incur zero atomic loads.
#[inline]
fn process_hash_keys() -> [u64; 2] {
    static KEYS: OnceLock<[u64; 2]> = OnceLock::new();
    *KEYS.get_or_init(|| {
        let state = RandomState::new();
        let k0 = state.hash_one(SEED_DOMAIN_0);
        let k1 = state.hash_one(SEED_DOMAIN_1) | 1;
        [k0, k1]
    })
}

/// 64x64->128-bit folded multiply mixing both inputs across all 64 output bits
/// (covering both SwissTable's low-bit bucket index `h1` and top-7-bit `h2`).
#[inline]
fn folded_multiply(a: u64, b: u64) -> u64 {
    let wide = u128::from(a).wrapping_mul(u128::from(b));
    (wide as u64) ^ ((wide >> 64) as u64)
}

/// Read up to 8 bytes from `bytes` as a little-endian `u64`, zero-padding any
/// trailing bytes if `bytes.len() < 8`.
#[inline]
fn read_le_u64_padded(bytes: &[u8]) -> u64 {
    if let Some(chunk) = bytes.first_chunk::<8>() {
        u64::from_le_bytes(*chunk)
    } else {
        let mut buf = [0u8; 8];
        if let Some(dst) = buf.get_mut(..bytes.len()) {
            dst.copy_from_slice(bytes);
        }
        u64::from_le_bytes(buf)
    }
}

/// Per-process randomized fast hasher for cryptographic digest keys (`[u8; 32]`)
/// and proposal short-ID prefixes (`[u8; 10]`).
#[derive(Clone, Copy)]
pub(crate) struct HashKeyBuildHasher {
    k0: u64,
    k1: u64,
}

impl Default for HashKeyBuildHasher {
    #[inline]
    fn default() -> Self {
        let [k0, k1] = process_hash_keys();
        Self { k0, k1 }
    }
}

pub(crate) struct HashKeyHasher {
    state: u64,
    k0: u64,
    k1: u64,
}

impl BuildHasher for HashKeyBuildHasher {
    type Hasher = HashKeyHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        HashKeyHasher {
            state: 0,
            k0: self.k0,
            k1: self.k1,
        }
    }
}

impl Hasher for HashKeyHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.state
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let lo = read_le_u64_padded(bytes);
        let mut hi = bytes.get(8..).map_or(0, read_le_u64_padded);
        if bytes.len() == 36
            && let Some(tail) = bytes.last_chunk::<4>()
        {
            hi ^= u64::from(u32::from_le_bytes(*tail)).wrapping_mul(FIBONACCI_HASH_MULTIPLIER_U64);
        }
        self.state ^= folded_multiply(lo ^ self.k0, hi ^ self.k1);
    }
}

/// Fast per-process-seeded `HashMap` keyed by cryptographic digests or proposal prefixes.
pub(crate) type FastHashMap<K, V> = HashMap<K, V, HashKeyBuildHasher>;

/// Fast per-process-seeded `HashSet` keyed by cryptographic digests or proposal prefixes.
pub(crate) type FastHashSet<K> = HashSet<K, HashKeyBuildHasher>;

/// Conservative upper bound on `std::collections::HashSet` capacity for `len`
/// items under hashbrown's 7/8 load factor without allocating a temporary set.
#[inline]
pub(crate) fn hash_set_max_capacity(len: usize) -> Option<usize> {
    if len == 0 {
        return Some(0);
    }
    let buckets = len
        .checked_mul(8)?
        .div_ceil(7)
        .max(4)
        .checked_next_power_of_two()?;
    Some(buckets.saturating_sub(buckets / 8))
}

/// Allocate a [`FastHashMap`] with pre-reserved `capacity`.
#[inline]
pub(crate) fn fast_hash_map<K, V>(capacity: usize) -> FastHashMap<K, V> {
    FastHashMap::with_capacity_and_hasher(capacity, HashKeyBuildHasher::default())
}

/// Allocate a [`FastHashSet`] with pre-reserved `capacity`.
#[inline]
pub(crate) fn fast_hash_set<K>(capacity: usize) -> FastHashSet<K> {
    FastHashSet::with_capacity_and_hasher(capacity, HashKeyBuildHasher::default())
}

/// Compact stack-owned 36-byte outpoint key (`tx_hash[0..32] || index_le[32..36]`).
///
/// Owns all bytes inline without retaining any transaction or block `Bytes` buffer.
/// [`Ord`] matches [`ckb_types::packed::OutPoint::cmp`] (`tx_hash` bytes, then
/// numeric `u32` index) rather than raw little-endian byte order so ordered
/// collections (`missing`, `Waiting`, `pool_cells`, `dirty_wakes`) preserve
/// identical external error selection and traversal order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct OutPointKey([u8; OutPoint::TOTAL_SIZE]);

impl Ord for OutPointKey {
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.tx_hash()
            .cmp(other.tx_hash())
            .then_with(|| self.index().cmp(&other.index()))
    }
}

impl PartialOrd for OutPointKey {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl OutPointKey {
    #[inline]
    pub(crate) fn from_out_point(point: &OutPoint) -> Self {
        let bytes = point
            .as_slice()
            .first_chunk::<{ OutPoint::TOTAL_SIZE }>()
            .copied()
            .unwrap_or([0u8; OutPoint::TOTAL_SIZE]);
        Self(bytes)
    }

    #[inline]
    pub(crate) fn from_parts(tx_hash: [u8; 32], index: u32) -> Self {
        let mut bytes = [0u8; OutPoint::TOTAL_SIZE];
        let (head, tail) = bytes.split_at_mut(32);
        head.copy_from_slice(&tx_hash);
        tail.copy_from_slice(&index.to_le_bytes());
        Self(bytes)
    }

    #[inline]
    pub(crate) fn tx_hash(&self) -> &[u8; 32] {
        self.0.first_chunk::<32>().unwrap_or(&[0u8; 32])
    }

    #[inline]
    pub(crate) fn index(&self) -> u32 {
        let bytes = self.0.last_chunk::<4>().copied().unwrap_or([0u8; 4]);
        u32::from_le_bytes(bytes)
    }

    #[inline]
    pub(crate) fn to_out_point(self) -> OutPoint {
        // `self.0` was captured directly from validated `OutPoint` bytes or parts.
        OutPoint::new_unchecked(ckb_types::bytes::Bytes::copy_from_slice(&self.0))
    }
}

/// Fast per-process-seeded `HashMap` keyed by packed `OutPointKey`s.
pub(crate) type OutPointMap<K, V> = FastHashMap<K, V>;

/// Fast per-process-seeded `HashSet` keyed by packed `OutPointKey`s.
pub(crate) type OutPointSet<K> = FastHashSet<K>;

/// Allocate an [`OutPointMap`] with pre-reserved `capacity`.
#[inline]
pub(crate) fn out_point_map<K, V>(capacity: usize) -> OutPointMap<K, V> {
    fast_hash_map(capacity)
}

/// Allocate an [`OutPointSet`] with pre-reserved `capacity`.
#[inline]
pub(crate) fn out_point_set<K>(capacity: usize) -> OutPointSet<K> {
    fast_hash_set(capacity)
}

/// Bounded, non-persistent TTL cache with a lock-free expiry horizon fast path.
///
/// `max_deadline_nanos` stores `0` when empty or `1 + deadline_nanos_since_origin`
/// (monotonic maximum over all inserted deadlines since the last `clear`/empty
/// drain). Recording raises the horizon under `entries.lock()` via `fetch_max`;
/// `active_now` may CAS an expired horizon back to `0` once real time has
/// passed it, so steady-state callers skip both `Instant::now()` and the mutex.
pub(crate) struct DeadlineCache<K: Eq + Hash> {
    origin: Instant,
    max_deadline_nanos: AtomicU64,
    entries: Mutex<LruCache<K, Instant>>,
}

impl<K: Eq + Hash> DeadlineCache<K> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            origin: Instant::now(),
            max_deadline_nanos: AtomicU64::new(0),
            entries: Mutex::new(LruCache::new(capacity)),
        }
    }

    #[inline]
    fn elapsed_nanos(&self, instant: Instant) -> u64 {
        u64::try_from(instant.saturating_duration_since(self.origin).as_nanos())
            .unwrap_or(u64::MAX - 1)
            .min(u64::MAX - 1)
    }

    /// Return `Some(Instant::now())` iff the lock-free horizon indicates at
    /// least one entry could still be active right now. Resets an expired
    /// horizon to `0` via CAS so subsequent calls avoid `Instant::now()`.
    #[inline]
    pub(crate) fn active_now(&self) -> Option<Instant> {
        let horizon = self.max_deadline_nanos.load(Ordering::Acquire);
        if horizon == 0 {
            return None;
        }
        let now = Instant::now();
        if self.elapsed_nanos(now) < horizon.saturating_sub(1) {
            Some(now)
        } else {
            let _ = self.max_deadline_nanos.compare_exchange(
                horizon,
                0,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            None
        }
    }

    /// Lock-free check whether any recorded entry could still be active at `now`.
    #[inline]
    pub(crate) fn has_active(&self, now: Instant) -> bool {
        let horizon = self.max_deadline_nanos.load(Ordering::Acquire);
        horizon != 0 && self.elapsed_nanos(now) < horizon.saturating_sub(1)
    }

    fn raise_horizon(&self, deadline: Instant) {
        let encoded = self.elapsed_nanos(deadline).saturating_add(1);
        self.max_deadline_nanos.fetch_max(encoded, Ordering::AcqRel);
    }

    fn record_deadline(&self, key: K, deadline: Instant, keep_max: bool) {
        let mut entries = self.entries.lock();
        if entries.cap() == 0 {
            return;
        }
        let next = if keep_max {
            entries
                .peek(&key)
                .copied()
                .map_or(deadline, |existing| existing.max(deadline))
        } else {
            deadline
        };
        entries.put(key, next);
        self.raise_horizon(next);
    }

    pub(crate) fn record(&self, key: K, deadline: Instant) {
        self.record_deadline(key, deadline, false);
    }

    pub(crate) fn record_max(&self, key: K, deadline: Instant) {
        self.record_deadline(key, deadline, true);
    }

    pub(crate) fn is_active(&self, key: &K, now: Instant) -> bool {
        if !self.has_active(now) {
            return false;
        }
        let mut entries = self.entries.lock();
        match entries.peek(key).copied() {
            Some(deadline) if now < deadline => true,
            Some(_) => {
                entries.pop(key);
                if entries.is_empty() {
                    self.max_deadline_nanos.store(0, Ordering::Release);
                }
                false
            }
            None => false,
        }
    }

    pub(crate) fn clear(&self) {
        let mut entries = self.entries.lock();
        entries.clear();
        self.max_deadline_nanos.store(0, Ordering::Release);
    }
}

#[cfg(test)]
#[path = "../tests/collections.rs"]
mod tests;
