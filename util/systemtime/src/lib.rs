//! ckb_systemtime provide real system timestamp, and faketime when `enable_faketime` feature is enabled.
mod test_faketime;
mod test_monotonic;
mod test_realtime;

#[cfg(feature = "enable_faketime")]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(not(target_family = "wasm"))]
pub use std::time::{Duration, Instant, SystemTime};
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub use web_time::{Duration, Instant, SystemTime};

use std::sync::{Arc, Mutex};

/// Source of monotonic time used by timeout-driven state machines.
///
/// This is deliberately separate from [`unix_time_as_millis`]: the latter is
/// wall-clock time and can be controlled by the existing `faketime` test
/// support, while protocol timeouts must use a monotonic clock.
pub trait MonoClock: Send + Sync + 'static {
    /// Return the current monotonic instant.
    fn now(&self) -> Instant;
}

/// Shared monotonic clock handle used at P2P state-machine boundaries.
pub type SharedMonoClock = Arc<dyn MonoClock>;

/// The production monotonic clock.
#[derive(Default)]
pub struct SystemMonoClock;

impl MonoClock for SystemMonoClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// A monotonic clock whose time advances only when requested by the caller.
///
/// It is intended for deterministic tests and simulation. It has no effect on
/// [`unix_time_as_millis`] or the `faketime` facility.
#[derive(Clone)]
pub struct ManualMonoClock {
    now: Arc<Mutex<Instant>>,
}

impl ManualMonoClock {
    /// Create a manual clock starting at the current monotonic instant.
    pub fn new() -> Self {
        Self::with_now(Instant::now())
    }

    /// Create a manual clock starting at `now`.
    pub fn with_now(now: Instant) -> Self {
        Self {
            now: Arc::new(Mutex::new(now)),
        }
    }

    /// Move the clock forward by `duration`.
    pub fn advance(&self, duration: Duration) {
        let mut now = self
            .now
            .lock()
            .expect("manual monotonic clock lock poisoned");
        *now += duration;
    }
}

impl Default for ManualMonoClock {
    fn default() -> Self {
        Self::new()
    }
}

impl MonoClock for ManualMonoClock {
    fn now(&self) -> Instant {
        *self
            .now
            .lock()
            .expect("manual monotonic clock lock poisoned")
    }
}

// Store faketime timestamp here
#[cfg(feature = "enable_faketime")]
static FAKETIME: AtomicU64 = AtomicU64::new(0);

// Indicate whether faketime is enabled
#[cfg(feature = "enable_faketime")]
static FAKETIME_ENABLED: AtomicBool = AtomicBool::new(false);

// Get real system's timestamp in millis
fn system_time_as_millis() -> u64 {
    let duration = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("SystemTime before UNIX EPOCH!");
    duration.as_secs() * 1000 + u64::from(duration.subsec_millis())
}

/// Get system's timestamp in millis
#[cfg(not(feature = "enable_faketime"))]
pub fn unix_time_as_millis() -> u64 {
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
