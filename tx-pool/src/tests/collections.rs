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

#[test]
fn out_point_key_ordering_matches_packed_out_point_across_byte_boundaries() {
    use ckb_types::packed::Byte32;

    let hash_a = Byte32::new([0x11; 32]);
    let hash_b = Byte32::new([0x12; 32]);
    for (left, right) in [
        (
            OutPoint::new(hash_a.clone(), 1),
            OutPoint::new(hash_a.clone(), 256),
        ),
        (
            OutPoint::new(hash_a.clone(), 255),
            OutPoint::new(hash_a.clone(), 256),
        ),
        (
            OutPoint::new(hash_a.clone(), 65_535),
            OutPoint::new(hash_a.clone(), 65_536),
        ),
        (
            OutPoint::new(hash_a.clone(), u32::MAX - 1),
            OutPoint::new(hash_a.clone(), u32::MAX),
        ),
        (
            OutPoint::new(hash_a.clone(), 256),
            OutPoint::new(hash_b.clone(), 1),
        ),
    ] {
        let key_l = OutPointKey::from_out_point(&left);
        let key_r = OutPointKey::from_out_point(&right);
        assert_eq!(key_l.cmp(&key_r), left.cmp(&right));
        assert_eq!(key_r.cmp(&key_l), right.cmp(&left));
    }

    let points: Vec<OutPoint> = (0..=512u32)
        .map(|i| OutPoint::new(hash_a.clone(), i))
        .collect();
    let keys: Vec<OutPointKey> = points.iter().map(OutPointKey::from_out_point).collect();
    for i in 0..points.len() {
        for j in (i + 1)..points.len() {
            assert_eq!(keys[i].cmp(&keys[j]), points[i].cmp(&points[j]));
        }
    }
}
