//! Observe ownership after complete teardown, outside simulated time.
use super::*;
use std::{cell::RefCell, sync::Weak};

thread_local! {
    // Turmoil runs all client futures on this thread. Counting registrations
    // also detects a change in that assumption.
    static PROBES: RefCell<Option<Vec<Weak<crate::SyncShared>>>> = const { RefCell::new(None) };
}

pub(super) fn watch(shared: &Arc<crate::SyncShared>) {
    PROBES.with_borrow_mut(|probes| {
        if let Some(nodes) = probes {
            nodes.push(Arc::downgrade(shared));
        }
    });
}

#[test]
#[ignore = "repeat ten-node workloads in a dedicated process"]
fn ten_node_teardown() {
    let mut baseline = None;
    for seed in 7..15 {
        PROBES.set(Some(Vec::new()));
        let schedule = Schedule::resolve(None, seed, 4, 10, false);
        run_continuous(seed, 4, schedule, None);
        let nodes = PROBES.take().unwrap();
        assert_eq!(nodes.len(), 20, "ten nodes per stage");
        let start = std::time::Instant::now();
        while nodes.iter().any(|node| node.strong_count() > 0) {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "seed={seed} retained SyncShared counts: {:?}",
                nodes.iter().map(Weak::strong_count).collect::<Vec<_>>()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(200));
        let path = if cfg!(target_os = "linux") {
            "/proc/self/fd"
        } else {
            "/dev/fd"
        };
        let descriptors = std::fs::read_dir(path)
            .unwrap()
            .map(|entry| entry.map(|_| 1usize))
            .sum::<std::io::Result<usize>>()
            .unwrap();
        let initial = *baseline.get_or_insert(descriptors);
        eprintln!(
            "seed={seed} released={} descriptors={descriptors}",
            nodes.len()
        );
        assert!(
            descriptors <= initial + 2,
            "descriptor growth from {initial} to {descriptors}"
        );
    }
}
