//! Run with cargo test --release -p ckb-shared --lib header_map_costs -- --ignored --nocapture
use super::{HeaderMapKernel, SledBackend};
use crate::types::HeaderIndexView;
use ckb_types::{U256, core::EpochNumberWithFraction, packed::Byte32};
use std::{
    hint::black_box,
    path::Path,
    sync::{Arc, Barrier, atomic::AtomicBool},
    thread,
    time::Instant,
};

#[test]
#[ignore = "manual HeaderMap microbenchmark"]
fn header_map_costs() {
    const N: usize = 32_768;
    const REPEATS: usize = 16;
    let key = |i: usize| {
        // Spread successive keys across stripes and Sled pages.
        let mut bytes = [0; 32];
        bytes[..8].copy_from_slice(&(i as u64).wrapping_mul(0x9e3779b97f4a7c15).to_le_bytes());
        Byte32::new(bytes)
    };
    let absent: Vec<_> = (N..2 * N).map(key).collect();
    let headers: Vec<_> = (0..N)
        .map(|i| {
            HeaderIndexView::new(
                key(i),
                1,
                EpochNumberWithFraction::new(0, 1, 10),
                0,
                Byte32::zero(),
                U256::one(),
            )
        })
        .collect();
    let keys: Vec<_> = headers.iter().map(HeaderIndexView::hash).collect();
    let map =
        HeaderMapKernel::<SledBackend>::new(None::<&Path>, 0, Arc::new(AtomicBool::new(false)));
    let measure = |label: &str, count: usize, f: &mut dyn FnMut()| {
        let start = Instant::now();
        f();
        println!(
            "{label} {:.2} ns/op",
            start.elapsed().as_nanos() as f64 / count as f64
        );
    };
    measure("insert", N, &mut || {
        for header in &headers {
            map.insert(header.clone());
        }
    });
    measure("contains_miss", N * REPEATS, &mut || {
        for key in absent.iter().cycle().take(N * REPEATS) {
            assert!(!map.contains_key(key));
        }
    });
    measure("get_miss", N * REPEATS, &mut || {
        for key in absent.iter().cycle().take(N * REPEATS) {
            assert!(map.get(key).is_none());
        }
    });
    measure("contains_hit", N * REPEATS, &mut || {
        for key in keys.iter().cycle().take(N * REPEATS) {
            assert!(map.contains_key(key));
        }
    });
    measure("hit", N * REPEATS, &mut || {
        for key in keys.iter().cycle().take(N * REPEATS) {
            black_box(map.get(key).unwrap());
        }
    });
    measure("evict", N, &mut || map.limit_memory());
    measure("promote", N, &mut || {
        for key in &keys {
            black_box(map.get(key).unwrap());
        }
    });
    // Sled is empty again, but misses must still synchronize with promotions.
    measure("contains_miss_after_drain", N * REPEATS, &mut || {
        for key in absent.iter().cycle().take(N * REPEATS) {
            assert!(!map.contains_key(key));
        }
    });
    measure("get_miss_after_drain", N * REPEATS, &mut || {
        for key in absent.iter().cycle().take(N * REPEATS) {
            assert!(map.get(key).is_none());
        }
    });
    map.limit_memory();
    measure("promote_4", N, &mut || {
        thread::scope(|scope| {
            for chunk in keys.chunks(N / 4) {
                let map = &map;
                scope.spawn(move || {
                    for key in chunk {
                        black_box(map.get(key).unwrap());
                    }
                });
            }
        });
    });
    measure("remove", N, &mut || {
        for key in &keys {
            map.remove(key);
        }
    });
    assert!(keys.iter().all(|key| !map.contains_key(key)));

    // Disjoint keys with the same stripe distribution. Measure per-delete
    // latency while another worker promotes headers from the same backend.
    for header in &headers {
        map.insert(header.clone());
    }
    map.limit_memory();
    let (read, delete) = keys.split_at(N / 2);
    let start = Barrier::new(2);
    let mut latency = Vec::with_capacity(delete.len());
    thread::scope(|scope| {
        scope.spawn(|| {
            start.wait();
            for key in read {
                black_box(map.get(key).unwrap());
            }
        });
        start.wait();
        for key in delete {
            let now = Instant::now();
            map.remove(key);
            latency.push(now.elapsed().as_nanos());
        }
    });
    latency.sort_unstable();
    for percentile in [50, 99] {
        let ns = latency[latency.len() * percentile / 100];
        println!("disk_remove_p{percentile} {ns} ns/op");
    }
    assert!(delete.iter().all(|key| !map.contains_key(key)));
}
