//! Bounded request admission, startup readiness synchronization, and graceful
//! shutdown drain barrier for direct `Pool` execution.
//!
//! Replaces the legacy `Message` enum, dual `mpsc` queues, `Mutex<Receiver>`,
//! and native `RequestWorker` OS threads while preserving fail-fast backpressure,
//! callback read isolation, pre-start waiting, and graceful shutdown drain.

use ckb_error::{AnyError, OtherError};
use std::sync::{
    Arc,
    atomic::{AtomicU8, AtomicUsize, Ordering},
};
use tokio::sync::Notify;

const STATE_STARTING: u8 = 0;
const STATE_OPEN: u8 = 1;
const STATE_CLOSED: u8 = 2;

/// Capacity lane enforced by `RequestGate`.
///
/// External reads and mutations are bounded independently; nested publication
/// and replay callbacks use their own bounded read lane so saturated external
/// pre-start readers can never starve a callback running on the publisher.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AdmissionLane {
    Ordinary,
    Read,
    CallbackRead,
}

impl AdmissionLane {
    pub(crate) fn for_read(in_callback: bool) -> Self {
        if in_callback {
            Self::CallbackRead
        } else {
            Self::Read
        }
    }

    pub(crate) fn for_ordinary(in_callback: bool) -> Self {
        if in_callback {
            Self::CallbackRead
        } else {
            Self::Ordinary
        }
    }
}

/// Shared lifecycle, backpressure, and drain boundary between
/// `TxPoolServiceBuilder` and every clone of `TxPoolController`.
pub(crate) struct RequestGate {
    state: AtomicU8,
    state_changed: Notify,
    ordinary: AtomicUsize,
    reads: AtomicUsize,
    callback_reads: AtomicUsize,
    callback_read_capacity: usize,
    inflight: AtomicUsize,
    drained: Notify,
}

/// RAII slot proving a direct request holds bounded admission capacity and is
/// tracked by the shutdown drain barrier.
pub(crate) struct RequestPermit {
    gate: Arc<RequestGate>,
    lane: AdmissionLane,
}

impl Drop for RequestPermit {
    fn drop(&mut self) {
        // Release the lane slot before decrementing `inflight` so LIFO
        // acquire/release ordering holds: any observer seeing `inflight`
        // reach zero (including `wait_drained()` and callers observing normal
        // completion) is guaranteed to see all lane slots already reclaimed.
        self.gate
            .lane_counter(self.lane)
            .fetch_add(1, Ordering::SeqCst);
        let remaining = self
            .gate
            .inflight
            .fetch_sub(1, Ordering::SeqCst)
            .saturating_sub(1);
        if remaining == 0 && self.gate.is_closed() {
            self.gate.drained.notify_waiters();
        }
        if ckb_metrics::handle().is_some() {
            crate::metrics::record_direct_gate_usage(remaining, self.gate.callback_read_inflight());
        }
    }
}

#[cfg(test)]
pub(crate) struct LaneReservation {
    gate: Arc<RequestGate>,
    lane: AdmissionLane,
}

#[cfg(test)]
impl Drop for LaneReservation {
    fn drop(&mut self) {
        self.gate
            .lane_counter(self.lane)
            .fetch_add(1, Ordering::SeqCst);
    }
}

// Preserve the legacy `TrySendError` message wording expected by external callers and tests.
pub(crate) fn closed_gate_error() -> AnyError {
    OtherError::new("TrySendError channel closed".to_owned()).into()
}

pub(crate) fn full_gate_error() -> AnyError {
    OtherError::new("TrySendError no available capacity".to_owned()).into()
}

impl RequestGate {
    pub(crate) fn new(ordinary_capacity: usize, read_capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            state: AtomicU8::new(STATE_STARTING),
            state_changed: Notify::new(),
            ordinary: AtomicUsize::new(ordinary_capacity),
            reads: AtomicUsize::new(read_capacity),
            callback_reads: AtomicUsize::new(read_capacity),
            callback_read_capacity: read_capacity,
            inflight: AtomicUsize::new(0),
            drained: Notify::new(),
        })
    }

    fn lane_counter(&self, lane: AdmissionLane) -> &AtomicUsize {
        match lane {
            AdmissionLane::Ordinary => &self.ordinary,
            AdmissionLane::Read => &self.reads,
            AdmissionLane::CallbackRead => &self.callback_reads,
        }
    }

    fn try_acquire_slot(&self, lane: AdmissionLane) -> bool {
        self.lane_counter(lane)
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |avail| {
                avail.checked_sub(1)
            })
            .is_ok()
    }

    pub(crate) fn is_open(&self) -> bool {
        self.state.load(Ordering::SeqCst) == STATE_OPEN
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.state.load(Ordering::SeqCst) == STATE_CLOSED
    }

    /// Transition `Starting -> Open` after persistence replay finishes, waking
    /// all pre-start callers. A previously closed gate never reopens.
    pub(crate) fn open(&self) {
        if self
            .state
            .compare_exchange(
                STATE_STARTING,
                STATE_OPEN,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
        {
            self.state_changed.notify_waiters();
        }
    }

    /// Permanently close request intake, release pre-start waiters, and notify
    /// the drain barrier immediately if no requests are currently in flight.
    pub(crate) fn close(&self) {
        self.state.store(STATE_CLOSED, Ordering::SeqCst);
        self.state_changed.notify_waiters();
        if self.inflight.load(Ordering::SeqCst) == 0 {
            self.drained.notify_waiters();
        }
    }

    /// Synchronously admit one direct request on its bounded lane.
    pub(crate) fn try_admit(
        self: &Arc<Self>,
        lane: AdmissionLane,
    ) -> Result<RequestPermit, AnyError> {
        if self.is_closed() {
            return Err(closed_gate_error());
        }
        if !self.try_acquire_slot(lane) {
            return Err(if self.is_closed() {
                closed_gate_error()
            } else {
                full_gate_error()
            });
        }
        let inflight = self
            .inflight
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
        let guard = RequestPermit {
            gate: Arc::clone(self),
            lane,
        };
        if self.is_closed() {
            drop(guard);
            return Err(closed_gate_error());
        }
        if ckb_metrics::handle().is_some() {
            crate::metrics::record_direct_gate_usage(inflight, self.callback_read_inflight());
        }
        Ok(guard)
    }

    /// Wait until the service has finished startup replay (or immediately
    /// proceed when `allow_prestart` is true for nested replay callbacks).
    pub(crate) async fn wait_ready(&self, allow_prestart: bool) -> Result<(), AnyError> {
        match self.state.load(Ordering::SeqCst) {
            STATE_OPEN => return Ok(()),
            STATE_CLOSED => return Err(closed_gate_error()),
            _ if allow_prestart => return Ok(()),
            _ => {}
        }
        loop {
            let notified = self.state_changed.notified();
            match self.state.load(Ordering::SeqCst) {
                STATE_OPEN => return Ok(()),
                STATE_CLOSED => return Err(closed_gate_error()),
                _ => notified.await,
            }
        }
    }

    /// Wait until every admitted direct request has exited and dropped its
    /// `RequestPermit`. Must be called after `close()`.
    pub(crate) async fn wait_drained(&self) {
        loop {
            let notified = self.drained.notified();
            if self.inflight.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }

    #[cfg(test)]
    pub(crate) fn ordinary_available(&self) -> usize {
        self.ordinary.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn read_available(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    #[cfg(any(test, feature = "internal"))]
    pub(crate) fn inflight(&self) -> usize {
        self.inflight.load(Ordering::SeqCst)
    }

    fn callback_read_inflight(&self) -> usize {
        self.callback_read_capacity
            .saturating_sub(self.callback_reads.load(Ordering::SeqCst))
    }

    #[cfg(test)]
    pub(crate) fn try_reserve_ordinary(self: &Arc<Self>) -> Option<LaneReservation> {
        self.try_acquire_slot(AdmissionLane::Ordinary)
            .then(|| LaneReservation {
                gate: Arc::clone(self),
                lane: AdmissionLane::Ordinary,
            })
    }

    #[cfg(test)]
    pub(crate) fn try_reserve_read(self: &Arc<Self>) -> Option<LaneReservation> {
        self.try_acquire_slot(AdmissionLane::Read)
            .then(|| LaneReservation {
                gate: Arc::clone(self),
                lane: AdmissionLane::Read,
            })
    }
}

#[cfg(test)]
#[path = "../tests/service/gate.rs"]
mod tests;
