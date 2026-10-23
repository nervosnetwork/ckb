use super::{HeaderMapKernel, SledBackend};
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

fn insert_to_backend(kernel: &HeaderMapKernel<SledBackend>, number: u64) -> Byte32 {
    let mut raw = [0u8; 32];
    raw[..8].copy_from_slice(&number.to_le_bytes());
    let hash = Byte32::new(raw);
    let view = HeaderIndexView::new(
        hash.clone(),
        number,
        EpochNumberWithFraction::new(0, 0, 1),
        0,
        Byte32::zero(),
        U256::zero(),
    );
    kernel.insert(view);
    kernel.limit_memory();
    assert!(!kernel.memory.contains_key(&hash));
    hash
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
