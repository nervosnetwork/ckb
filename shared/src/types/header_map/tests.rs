use super::{HeaderMapKernel, KeyValueBackend, SledBackend};
use crate::types::HeaderIndexView;
use ckb_types::{U256, core::EpochNumberWithFraction, packed::Byte32};
use ckb_util::Mutex;
use std::path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Barrier, Weak};
use std::thread;

mod lookup;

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

type Hook = Mutex<Option<Box<dyn FnOnce() + Send>>>;

fn run_hook(hook: &Hook) {
    let action = hook.lock().take();
    if let Some(action) = action {
        action();
    }
}

struct PausableBackend {
    inner: SledBackend,
    after_insert_batch: Hook,
    before_len: Hook,
    before_contains: Hook,
    after_backend_miss: Hook,
}

impl KeyValueBackend for PausableBackend {
    fn new<P>(tmpdir: Option<P>) -> Self
    where
        P: AsRef<path::Path>,
    {
        Self {
            inner: SledBackend::new(tmpdir),
            after_insert_batch: Mutex::new(None),
            before_len: Mutex::new(None),
            before_contains: Mutex::new(None),
            after_backend_miss: Mutex::new(None),
        }
    }

    fn len(&self) -> usize {
        run_hook(&self.before_len);
        let len = self.inner.len();
        if len == 0 {
            run_hook(&self.after_backend_miss);
        }
        len
    }

    fn contains_key(&self, key: &Byte32) -> bool {
        run_hook(&self.before_contains);
        let found = self.inner.contains_key(key);
        if !found {
            run_hook(&self.after_backend_miss);
        }
        found
    }

    fn get(&self, key: &Byte32) -> Option<HeaderIndexView> {
        self.inner.get(key)
    }

    fn insert(&self, value: &HeaderIndexView) -> Option<()> {
        self.inner.insert(value)
    }

    fn insert_batch(&self, values: &[HeaderIndexView]) {
        self.inner.insert_batch(values);
        run_hook(&self.after_insert_batch);
    }

    fn remove(&self, key: &Byte32) -> Option<HeaderIndexView> {
        self.inner.remove(key)
    }

    fn remove_no_return(&self, key: &Byte32) {
        self.inner.remove_no_return(key)
    }
}

#[test]
fn removed_entry_is_not_visible_during_eviction() {
    let tmpdir = tempfile::tempdir().unwrap();
    let kernel: Arc<HeaderMapKernel<PausableBackend>> = Arc::new(HeaderMapKernel::new(
        Some(tmpdir.path()),
        0,
        Arc::new(AtomicBool::new(false)),
    ));
    let removed = new_view(0, 0).hash();
    let kept = new_view(1, 0).hash();
    kernel.insert(new_view(0, 0));
    kernel.insert(new_view(1, 0));

    // `remove` returns after `limit_memory` takes the snapshot, before it is evicted
    let values = kernel.memory.front_n(0).unwrap();
    kernel.remove(&removed);

    // pause `evict` between the backend write and the memory cleanup
    let written = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    {
        let (written, resume) = (Arc::clone(&written), Arc::clone(&resume));
        *kernel.backend.after_insert_batch.lock() = Some(Box::new(move || {
            written.wait();
            resume.wait();
        }));
    }
    let evicting = {
        let kernel = Arc::clone(&kernel);
        thread::spawn(move || kernel.evict(&values))
    };
    written.wait();

    assert!(kernel.backend.contains_key(&kept));
    assert!(!kernel.backend.contains_key(&removed));
    assert!(!kernel.contains_key(&removed));

    resume.wait();
    evicting.join().unwrap();
    assert!(!kernel.contains_key(&removed));
    assert!(kernel.get(&removed).is_none());
    assert!(kernel.get(&kept).is_some());
}

fn new_pausable_kernel(tmpdir: &tempfile::TempDir) -> Arc<HeaderMapKernel<PausableBackend>> {
    Arc::new(HeaderMapKernel::new(
        Some(tmpdir.path()),
        1,
        Arc::new(AtomicBool::new(false)),
    ))
}

// Let a competing get run first whenever the reader's locks permit it.
fn promote_after_memory_miss(
    kernel: &Arc<HeaderMapKernel<PausableBackend>>,
    before_probe: &Hook,
) -> (Byte32, impl FnOnce()) {
    let view = new_view(0, 0);
    let hash = view.hash();
    kernel.insert(view);
    kernel.insert(new_view(2, 0)); // keep a newer header in the one-entry cache
    kernel.limit_memory();
    assert!(!kernel.memory.contains_key(&hash));
    assert!(kernel.backend.inner.contains_key(&hash));

    let promoter = Arc::downgrade(kernel);
    let promoted = hash.clone();
    let pending = Arc::new(Mutex::new(None));
    let worker = Arc::clone(&pending);
    *before_probe.lock() = Some(Box::new(move || {
        let kernel = Weak::upgrade(&promoter).unwrap();
        let can_promote = kernel.can_promote();
        let promote = thread::spawn(move || assert!(kernel.get(&promoted).is_some()));
        if can_promote {
            promote.join().unwrap();
        } else {
            // The lookup holds a lock the promoter needs. Join after it returns.
            *worker.lock() = Some(promote);
        }
    }));
    (hash, move || {
        if let Some(worker) = pending.lock().take() {
            worker.join().unwrap();
        }
    })
}

#[test]
fn get_finds_last_entry_promoted_after_memory_miss() {
    let tmpdir = tempfile::tempdir().unwrap();
    let kernel = new_pausable_kernel(&tmpdir);
    let (hash, finish_promotion) = promote_after_memory_miss(&kernel, &kernel.backend.before_len);

    assert!(kernel.get(&hash).is_some());
    finish_promotion();
    assert!(kernel.backend.before_len.lock().is_none());
    assert!(kernel.backend.is_empty());
}

#[test]
fn contains_key_finds_last_entry_promoted_after_memory_miss() {
    let tmpdir = tempfile::tempdir().unwrap();
    let kernel = new_pausable_kernel(&tmpdir);
    let (hash, finish_promotion) = promote_after_memory_miss(&kernel, &kernel.backend.before_len);

    assert!(kernel.contains_key(&hash));
    finish_promotion();
    assert!(kernel.backend.before_len.lock().is_none());
    assert!(kernel.backend.is_empty());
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
