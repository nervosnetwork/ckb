use super::*;
use std::sync::mpsc;

#[test]
fn clock_is_thread_local_and_detects_backwards_time() {
    let mut clock = match CpuTime::now() {
        Ok(clock) => clock,
        Err(error) => {
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            return;
        }
    };
    clock.total = Duration::MAX;
    assert!(clock.elapsed().is_err());

    let (started, start) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        let clock = CpuTime::now().unwrap();
        started.send(()).unwrap();
        released.recv_timeout(Duration::from_secs(3)).unwrap();
        clock.elapsed().unwrap()
    });
    start.recv().unwrap();
    let clock = CpuTime::now().unwrap();
    let limit = Duration::from_millis(50);
    while clock.elapsed().unwrap() < limit {
        std::hint::spin_loop();
    }
    release.send(()).unwrap();
    assert!(
        thread.join().unwrap() < limit,
        "another thread's CPU was charged"
    );
}
