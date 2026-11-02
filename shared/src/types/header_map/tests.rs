use super::{HeaderMapKernel, KeyValueBackend, SledBackend};
use crate::types::HeaderIndexView;
use ckb_types::{U256, core::EpochNumberWithFraction, packed::Byte32};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Barrier};
use std::thread;

const THREADS: usize = 4;
const ROUNDS: u64 = 500;

fn new_kernel(tmpdir: &tempfile::TempDir) -> Arc<HeaderMapKernel<SledBackend>> {
    // memory_limit = 0: every `limit_memory` call moves all entries to the backend
    Arc::new(HeaderMapKernel::new(
        Some(tmpdir.path()),
        0,
        Arc::new(AtomicBool::new(false)),
    ))
}

fn new_view(number: u64, timestamp: u64) -> HeaderIndexView {
    let mut raw = [0u8; 32];
    raw[..8].copy_from_slice(&number.to_le_bytes());
    HeaderIndexView::new(
        Byte32::new(raw),
        number,
        EpochNumberWithFraction::new(0, 0, 1),
        timestamp,
        Byte32::zero(),
        U256::zero(),
    )
}

fn insert_to_backend(kernel: &HeaderMapKernel<SledBackend>, number: u64) -> Byte32 {
    let view = new_view(number, 0);
    let hash = view.hash();
    kernel.insert(view);
    kernel.limit_memory();
    assert!(!kernel.memory.contains_key(&hash));
    hash
}

#[test]
fn eviction_does_not_resurrect_removed_entry() {
    let tmpdir = tempfile::tempdir().unwrap();
    let kernel = new_kernel(&tmpdir);
    let view = new_view(0, 0);
    let hash = view.hash();
    kernel.insert(view);

    // `remove` runs after `limit_memory` takes the snapshot, before it is evicted
    let values = kernel.memory.front_n(0).unwrap();
    kernel.remove(&hash);
    kernel.evict(&values);

    assert!(!kernel.contains_key(&hash));
    assert!(kernel.get(&hash).is_none());
}

#[test]
fn eviction_keeps_entry_replaced_in_memory() {
    let tmpdir = tempfile::tempdir().unwrap();
    let kernel = new_kernel(&tmpdir);
    kernel.insert(new_view(0, 0));

    // `insert` replaces the entry after `limit_memory` takes the snapshot
    let values = kernel.memory.front_n(0).unwrap();
    let updated = new_view(0, 1);
    kernel.insert(updated.clone());
    kernel.evict(&values);

    let hash = updated.hash();
    assert!(kernel.memory.contains_key(&hash));
    assert!(!kernel.backend.contains_key(&hash));
    assert_eq!(kernel.get(&hash), Some(updated));
}

#[test]
fn concurrent_get_never_misses_backend_entry() {
    let tmpdir = tempfile::tempdir().unwrap();
    let kernel = new_kernel(&tmpdir);
    for number in 0..ROUNDS {
        let hash = insert_to_backend(&kernel, number);
        let barrier = Arc::new(Barrier::new(THREADS * 2));
        let getters = (0..THREADS).map(|_| {
            let (kernel, barrier, hash) = (Arc::clone(&kernel), Arc::clone(&barrier), hash.clone());
            thread::spawn(move || {
                barrier.wait();
                kernel.get(&hash).is_some()
            })
        });
        let checkers = (0..THREADS).map(|_| {
            let (kernel, barrier, hash) = (Arc::clone(&kernel), Arc::clone(&barrier), hash.clone());
            thread::spawn(move || {
                barrier.wait();
                kernel.contains_key(&hash)
            })
        });
        let handles: Vec<_> = getters.chain(checkers).collect();
        for handle in handles {
            assert!(handle.join().unwrap(), "header {number} missed");
        }
    }
}

#[test]
fn concurrent_get_does_not_resurrect_removed_entry() {
    let tmpdir = tempfile::tempdir().unwrap();
    let kernel = new_kernel(&tmpdir);
    for number in 0..ROUNDS {
        let hash = insert_to_backend(&kernel, number);
        let barrier = Arc::new(Barrier::new(THREADS + 1));
        let getters: Vec<_> = (0..THREADS)
            .map(|_| {
                let (kernel, barrier, hash) =
                    (Arc::clone(&kernel), Arc::clone(&barrier), hash.clone());
                thread::spawn(move || {
                    barrier.wait();
                    kernel.get(&hash);
                })
            })
            .collect();
        barrier.wait();
        kernel.remove(&hash);
        for getter in getters {
            getter.join().unwrap();
        }
        assert!(!kernel.contains_key(&hash), "header {number} resurrected");
    }
}
