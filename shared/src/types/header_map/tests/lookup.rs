use super::*;

fn check_round_trip(
    other_header: Option<HeaderIndexView>,
    lookup: impl FnOnce(&HeaderMapKernel<PausableBackend>, &Byte32) -> bool,
) {
    let tmpdir = tempfile::tempdir().unwrap();
    let kernel = new_pausable_kernel(&tmpdir);
    let before_probe = if let Some(header) = other_header {
        kernel.insert(header);
        &kernel.backend.before_contains
    } else {
        &kernel.backend.before_len
    };
    let (hash, finish_promotion) = promote_after_memory_miss(&kernel, before_probe);
    let evictor = Arc::downgrade(&kernel);
    *kernel.backend.after_backend_miss.lock() = Some(Box::new(move || {
        let kernel = evictor.upgrade().unwrap();
        kernel.insert(new_view(3, 0));
        kernel.limit_memory();
    }));

    let found = lookup(&kernel, &hash);
    finish_promotion();
    // If the lookup has already found the header, finish the round trip here.
    run_hook(&kernel.backend.after_backend_miss);
    assert!(before_probe.lock().is_none());
    assert!(!kernel.memory.contains_key(&hash));
    assert!(kernel.backend.inner.contains_key(&hash));
    assert!(found, "missed a header that was never removed");
}

#[test]
fn get_finds_last_header_promoted_then_evicted() {
    check_round_trip(None, |kernel, hash| {
        kernel.get(hash) == Some(new_view(0, 0))
    });
}

#[test]
fn contains_key_finds_last_header_promoted_then_evicted() {
    check_round_trip(None, HeaderMapKernel::contains_key);
}

#[test]
fn contains_key_finds_header_promoted_then_evicted_with_nonempty_backend() {
    check_round_trip(Some(new_view(1, 0)), HeaderMapKernel::contains_key);
}

#[test]
fn hot_get_during_backend_probe() {
    let tmp = tempfile::tempdir().unwrap();
    let kernel = new_pausable_kernel(&tmp);
    kernel.insert(new_view(0, 0));
    let hot = new_view(1, 0);
    let hot_hash = hot.hash();
    kernel.insert(hot.clone());
    kernel.limit_memory();
    let observer = Arc::downgrade(&kernel);
    *kernel.backend.before_contains.lock() = Some(Box::new(move || {
        let kernel = observer.upgrade().unwrap();
        assert!(
            kernel.memory.can_write(),
            "a disk lookup is holding the memory lock"
        );
        assert_eq!(kernel.get(&hot_hash), Some(hot));
    }));
    assert!(!kernel.contains_key(&new_view(3, 0).hash()));
    assert!(kernel.backend.before_contains.lock().is_none());
}
