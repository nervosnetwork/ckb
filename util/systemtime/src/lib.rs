//! ckb_systemtime provide real system timestamp, and faketime when `enable_faketime` feature is enabled.
mod test_faketime;
mod test_realtime;

#[cfg(feature = "enable_faketime")]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(not(target_family = "wasm"))]
pub use std::time::{Duration, Instant, SystemTime};
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub use web_time::{Duration, Instant, SystemTime};

// Store faketime timestamp here
#[cfg(feature = "enable_faketime")]
static FAKETIME: AtomicU64 = AtomicU64::new(0);

// Indicate whether faketime is enabled
#[cfg(feature = "enable_faketime")]
static FAKETIME_ENABLED: AtomicBool = AtomicBool::new(false);

#[cfg(feature = "simulation")]
type SimulationClock = fn() -> Option<u64>;

#[cfg(feature = "simulation")]
thread_local! {
    static SIMULATION_CLOCK: std::cell::Cell<Option<SimulationClock>> = const { std::cell::Cell::new(None) };
}

/// Install a thread-local clock for the duration of a single-threaded simulation.
/// A clock returning `None` falls back to the normal system or fake time.
#[cfg(feature = "simulation")]
pub fn with_simulation_clock<T>(clock: fn() -> Option<u64>, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<SimulationClock>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SIMULATION_CLOCK.set(self.0);
        }
    }
    let _restore = Restore(SIMULATION_CLOCK.replace(Some(clock)));
    run()
}

/// Whether this thread is currently executing inside a simulated host.
#[cfg(feature = "simulation")]
pub fn simulation_clock_active() -> bool {
    SIMULATION_CLOCK.get().and_then(|clock| clock()).is_some()
}

#[cfg(all(test, feature = "simulation"))]
mod simulation_tests {
    use super::{simulation_clock_active, unix_time_as_millis, with_simulation_clock};

    #[test]
    fn clock_is_thread_local_and_restored_after_nested_panic() {
        with_simulation_clock(
            || Some(1_234_567_891_234),
            || {
                assert!(simulation_clock_active());
                assert_eq!(unix_time_as_millis(), 1_234_567_891_234);
                std::thread::spawn(|| {
                    assert_ne!(unix_time_as_millis(), 1_234_567_891_234);
                })
                .join()
                .unwrap();
                let result = std::panic::catch_unwind(|| {
                    with_simulation_clock(
                        || Some(456),
                        || {
                            assert_eq!(unix_time_as_millis(), 456);
                            panic!("exercise clock restoration");
                        },
                    );
                });
                assert!(result.is_err());
                assert_eq!(unix_time_as_millis(), 1_234_567_891_234);
                with_simulation_clock(|| None, || assert!(!simulation_clock_active()));
            },
        );
        assert!(!simulation_clock_active());
        assert_ne!(unix_time_as_millis(), 1_234_567_891_234);
    }
}

// Get real system's timestamp in millis
fn system_time_as_millis() -> u64 {
    let duration = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("SystemTime before UNIX EPOCH!");
    duration
        .as_secs()
        .saturating_mul(1000)
        .saturating_add(u64::from(duration.subsec_millis()))
}

/// Get system's timestamp in millis
#[cfg(not(feature = "enable_faketime"))]
pub fn unix_time_as_millis() -> u64 {
    #[cfg(feature = "simulation")]
    if let Some(now) = SIMULATION_CLOCK.get().and_then(|clock| clock()) {
        return now;
    }
    system_time_as_millis()
}

/// Return FaketimeGuard to set/disable faketime
#[cfg(feature = "enable_faketime")]
pub fn faketime() -> FaketimeGuard {
    FaketimeGuard {}
}

/// Get fake timestamp in millis, only available when `enable_faketime` feature is enabled
#[cfg(feature = "enable_faketime")]
pub fn unix_time_as_millis() -> u64 {
    #[cfg(feature = "simulation")]
    if let Some(now) = SIMULATION_CLOCK.get().and_then(|clock| clock()) {
        return now;
    }
    if FAKETIME_ENABLED.load(Ordering::SeqCst) {
        return FAKETIME.load(Ordering::SeqCst);
    }
    system_time_as_millis()
}

/// Get system's unix_time
pub fn unix_time() -> Duration {
    Duration::from_millis(unix_time_as_millis())
}

/// FaketimeGuard is used to set/disable faketime,
/// and will disable faketime when dropped
#[cfg(feature = "enable_faketime")]
pub struct FaketimeGuard {}

#[cfg(feature = "enable_faketime")]
impl FaketimeGuard {
    /// Set faketime
    #[cfg(feature = "enable_faketime")]
    pub fn set_faketime(&self, time: u64) {
        FAKETIME.store(time, Ordering::Release);
        FAKETIME_ENABLED.store(true, Ordering::SeqCst);
    }

    /// Disable faketime
    #[cfg(feature = "enable_faketime")]
    pub fn disable_faketime(&self) {
        FAKETIME_ENABLED.store(false, Ordering::Release);
    }
}

#[cfg(feature = "enable_faketime")]
impl Drop for FaketimeGuard {
    fn drop(&mut self) {
        self.disable_faketime()
    }
}
