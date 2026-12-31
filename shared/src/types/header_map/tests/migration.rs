use super::*;
use crate::types::header_map::SledBackend;
use ckb_types::{
    U256,
    core::{EpochNumberWithFraction, HeaderBuilder},
};
use std::{sync::mpsc::channel, thread, time::Duration};

fn map() -> HeaderMapKernel<SledBackend> {
    HeaderMapKernel::new(None::<&path::Path>, 0, Arc::new(AtomicBool::new(false)))
}

fn header() -> HeaderIndexView {
    let header = HeaderBuilder::default()
        .number(1u64)
        .epoch(EpochNumberWithFraction::new(0, 1, 10))
        .build();
    (header, U256::one()).into()
}

#[test]
fn remove_during_promotion() {
    const TIMEOUT: Duration = Duration::from_secs(10);
    let mut map = map();
    let view = header();
    let hash = view.hash();
    assert!(!map.contains_key(&hash));
    assert!(map.get(&hash).is_none());
    map.insert(view.clone());
    map.limit_memory();
    assert!(map.contains_key(&hash));

    // Stop after the Sled deletion but before the memory insertion.
    let (paused, ready) = channel();
    map.backend.after_take = Some(Box::new(move || {
        let (resume, wait) = channel();
        paused.send(resume).unwrap();
        wait.recv_timeout(TIMEOUT).expect("resume promotion");
    }));

    thread::scope(|scope| {
        let reader = scope.spawn(|| map.get(&hash));
        let resume = ready.recv_timeout(TIMEOUT).expect("pause promotion");
        assert!(map.backend.is_empty());
        assert!(map.eviction_started.load(Ordering::Acquire));
        assert!(!map.backend.contains_key(&hash));
        assert!(!map.memory.contains_key(&hash));
        // Probe exclusion synchronously instead of relying on the remover
        // being scheduled before the reader resumes.
        assert!(map.stripe(&hash).try_lock().is_none());
        let remover = scope.spawn(|| map.remove(&hash));
        resume.send(()).unwrap();
        assert_eq!(reader.join().unwrap(), Some(view));
        remover.join().unwrap();
    });
    assert!(!map.memory.contains_key(&hash));
    assert!(!map.backend.contains_key(&hash));
}

#[test]
fn remove_during_eviction() {
    let map = map();
    let view = header();
    let hash = view.hash();
    map.insert(view);
    let candidates = map.memory.front_n(map.memory_limit).unwrap();
    map.remove(&hash);
    map.evict(&candidates);
    assert!(!map.contains_key(&hash));
}

#[test]
fn eviction_preserves_replacement_and_promotes_it_on_read() {
    let map = map();
    let mut view = header();
    let hash = view.hash();
    map.insert(view.clone());
    let candidates = map.memory.front_n(map.memory_limit).unwrap();
    map.remove(&hash);
    view.skip_hash = Some(Byte32::zero());
    map.insert(view.clone());
    map.evict(&candidates);
    assert!(map.memory.contains_key(&hash));
    assert!(map.backend.is_empty());

    // A fresh snapshot can evict the replacement.
    map.limit_memory();
    assert!(!map.memory.contains_key(&hash));
    assert_eq!(map.backend.len(), 1);
    assert!(map.contains_key(&hash));
    assert_eq!(map.get(&hash), Some(view));
    assert!(map.memory.contains_key(&hash));
    assert!(map.backend.is_empty());
    map.limit_memory();
    map.remove(&hash);
    assert_eq!(map.get(&hash), None);
    assert!(map.backend.is_empty());
}
