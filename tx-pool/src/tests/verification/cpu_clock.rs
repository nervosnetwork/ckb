use super::*;
use std::sync::mpsc;

#[test]
fn monitor_follows_its_target_and_the_final_receipt_survives_thread_exit() {
    let (monitor, received) = mpsc::channel();
    let (measured, receipt) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let limit = Duration::from_millis(20);
    let thread = std::thread::spawn(move || {
        let (start, target) = CpuTime::start_monitored().unwrap();
        monitor.send(target).unwrap();
        while start.elapsed().unwrap() < limit + Duration::from_millis(1) {
            std::hint::spin_loop();
        }
        measured.send(start.elapsed().unwrap()).unwrap();
        released.recv().unwrap();
    });
    let monitor = received.recv().unwrap();
    let elapsed = receipt.recv().unwrap();
    assert!(elapsed >= limit);
    // Observe the remote update itself; publishing the receipt does not
    // prove that the worker has already blocked or flushed its CPU counters.
    let watchdog = std::time::Instant::now();
    while monitor.observed().unwrap() < limit {
        assert!(watchdog.elapsed() < Duration::from_secs(3));
        std::thread::sleep(Duration::from_millis(1));
    }
    release.send(()).unwrap();
    thread.join().unwrap();
    // The monitor may now fail or retain a terminal reading. Neither can
    // change the already returned authoritative receipt.
    let _ = monitor.observed();
}

#[test]
fn lagging_monitor_and_backwards_precise_clock_are_distinct() {
    let (mut start, mut monitor) = CpuTime::start_monitored().unwrap();
    monitor.start = Duration::MAX;
    assert_eq!(monitor.observed().unwrap(), Duration::ZERO);
    start.total = Duration::MAX;
    assert!(start.elapsed().is_err());
}
