use super::*;
use std::time::Duration;

#[test]
fn keyed_hashers_mix_low_prefix_collisions_across_128bit_prefix() {
    let build = HashKeyBuildHasher::default();
    let mut k1 = [0u8; 32];
    let mut k2 = [0u8; 32];
    k2[8] = 1;
    // Identical low 64-bit prefix must not collide because bytes 8..16 are mixed.
    assert_ne!(build.hash_one(k1), build.hash_one(k2));

    // Zero-prefix digest does not hash to zero.
    k1[0] = 0;
    assert_ne!(build.hash_one(k1), 0);
}

#[test]
fn deadline_cache_returns_to_lock_free_fast_path_after_expiry_without_requery() {
    let cache = DeadlineCache::new(8);
    let now = Instant::now();
    let deadline = now + Duration::from_millis(50);
    cache.record(1u64, deadline);
    assert!(cache.has_active(now));
    assert!(cache.is_active(&1u64, now));

    // After expiry, even without ever querying key 1 again, the lock-free
    // horizon reports inactive.
    let after = deadline + Duration::from_millis(1);
    assert!(!cache.has_active(after));
    assert!(!cache.is_active(&2u64, after));
}

#[test]
fn deadline_cache_active_now_resets_expired_horizon() {
    let cache = DeadlineCache::new(8);
    let expired = Instant::now();
    cache.record(1u64, expired);
    assert!(cache.active_now().is_none());
    assert_eq!(cache.max_deadline_nanos.load(Ordering::Acquire), 0);
}

#[test]
fn deadline_cache_zero_capacity_never_latches_non_empty() {
    let cache = DeadlineCache::new(0);
    let now = Instant::now();
    cache.record(1u64, now + Duration::from_secs(10));
    cache.record_max(2u64, now + Duration::from_secs(10));
    assert!(cache.active_now().is_none());
    assert!(!cache.has_active(now));
}
