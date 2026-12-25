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

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
#[ignore = "repeat ten-node workloads in a dedicated process"]
fn ten_node_teardown() {
    // macOS can keep hundreds of MiB of unused large allocations resident.
    // Configure malloc at process startup for this test only.
    #[cfg(target_os = "macos")]
    if std::env::var_os("MallocLargeCache").is_none() {
        let thread = std::thread::current();
        let test = thread.name().expect("libtest test name");
        assert!(test.ends_with("::ten_node_teardown"));
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .env("MallocLargeCache", "0")
            .args(["--ignored", "--exact", test, "--nocapture"])
            .status()
            .unwrap();
        assert!(status.success(), "ten-node teardown failed: {status}");
        return;
    }
    let mut baseline = None;
    let mut samples = Vec::new();
    let mut rss_samples = [0; 10];
    for (seed, sample) in (7..).zip(&mut rss_samples) {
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
        let (threads, rss, locks) = resources();
        eprintln!("seed={seed} threads={threads} rss_kib={rss} locks={locks}");
        assert!(threads > 0 && rss > 0);
        assert_eq!(locks, 0, "database lock retained after teardown");
        samples.push(threads);
        *sample = rss;
        if samples.len() >= 6 {
            let last = &samples[samples.len() - 3..];
            assert!(
                median(last) <= median(&samples) + 2,
                "thread growth: {samples:?}"
            );
        }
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
    assert!(
        !sustained_rss_growth(&rss_samples),
        "sustained RSS growth: {rss_samples:?}"
    );
}

fn median(values: &[usize]) -> usize {
    let mut window = [values[0], values[1], values[2]];
    window.sort_unstable();
    window[1]
}

fn sustained_rss_growth(samples: &[usize; 10]) -> bool {
    // Allow two allocator warm-up rounds, then keep the full eight-sample
    // check. A brief spike can affect two overlapping trailing medians.
    let limit = median(&samples[2..5]) + 64 * 1024;
    samples[5..].windows(3).all(|window| median(window) > limit)
}

#[test]
fn rss_distinguishes_allocator_warmup_from_sustained_growth() {
    // Linux CI samples followed by two rounds at the final high-water mark.
    let plateau = [
        261680, 370532, 408964, 506968, 520744, 527748, 533468, 537124, 537124, 537124,
    ];
    assert!(!sustained_rss_growth(&plateau));
    let mut samples = [100 * 1024; 10];
    samples[5..7].fill(200 * 1024);
    assert!(!sustained_rss_growth(&samples));
    samples[5..].fill(164 * 1024);
    assert!(!sustained_rss_growth(&samples));
    samples[5..].fill(164 * 1024 + 1);
    assert!(sustained_rss_growth(&samples));
}

#[cfg(target_os = "linux")]
fn resources() -> (usize, usize, usize) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let field = |key: &str| {
        status
            .lines()
            .find_map(|s| s.strip_prefix(key))
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse::<usize>()
            .unwrap()
    };
    let locks = std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|fd| std::fs::read_link(fd.unwrap().path()).ok())
        .filter(|path| path.ends_with("LOCK") || path.ends_with("LOCK (deleted)"))
        .count();
    (field("Threads:"), field("VmRSS:"), locks)
}

#[cfg(target_os = "macos")]
fn resources() -> (usize, usize, usize) {
    let pid = std::process::id().to_string();
    let output = |tool: &str, args: &[&str]| {
        let result = std::process::Command::new(tool)
            .args(args)
            .output()
            .unwrap();
        assert!(result.status.success(), "{tool}: {result:?}");
        String::from_utf8(result.stdout).unwrap()
    };
    let threads = output("/bin/ps", &["-M", "-p", &pid])
        .lines()
        .skip(1)
        .count();
    let rss = output("/bin/ps", &["-p", &pid, "-o", "rss="])
        .trim()
        .parse()
        .unwrap();
    let files = output("/usr/sbin/lsof", &["-nP", "-p", &pid, "-Fn"]);
    let locks = files
        .lines()
        .filter(|line| line.ends_with("/LOCK") || line.ends_with("/LOCK (deleted)"))
        .count();
    (threads, rss, locks)
}
