//! Bounded request admission, startup readiness synchronization, and graceful
//! shutdown drain barrier for direct `Pool` execution.
//!
//! Enforces fail-fast backpressure, callback read isolation, pre-start waiting,
//! and graceful shutdown draining across every `TxPoolController` clone.

use ckb_async_runtime::Handle;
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
pub(in crate::service) enum AdmissionLane {
    Ordinary,
    Read,
    CallbackRead,
}

impl AdmissionLane {
    pub(in crate::service) fn for_read() -> Self {
        if crate::callback::in_callback() {
            Self::CallbackRead
        } else {
            Self::Read
        }
    }

    pub(in crate::service) fn for_ordinary() -> Self {
        if crate::callback::in_callback() {
            Self::CallbackRead
        } else {
            Self::Ordinary
        }
    }

    /// Nested replay/publication callbacks may execute read-only work before
    /// external intake opens; external lanes always wait for `STATE_OPEN`.
    pub(in crate::service) fn allows_prestart(self) -> bool {
        matches!(self, Self::CallbackRead)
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
    pub(in crate::service) inflight: AtomicUsize,
    drained: Notify,
}

/// RAII slot proving a direct request holds bounded admission capacity and is
/// tracked by the shutdown drain barrier.
pub(in crate::service) struct RequestPermit {
    gate: Arc<RequestGate>,
    lane: AdmissionLane,
}

impl RequestPermit {
    pub(in crate::service) fn lane(&self) -> AdmissionLane {
        self.lane
    }

    pub(in crate::service) async fn wait_ready(&self) -> Result<(), AnyError> {
        self.gate.wait_ready(self.lane).await
    }

    pub(in crate::service) fn wait_ready_blocking(&self, handle: &Handle) -> Result<(), AnyError> {
        if let Some(ready) = self.gate.poll_ready(self.lane) {
            return ready;
        }
        crate::util::block_on_offload(handle, self.gate.wait_ready(self.lane))
    }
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

// Preserve the legacy `TrySendError` message wording expected by external callers and tests.
pub(in crate::service) fn closed_gate_error() -> AnyError {
    OtherError::new("TrySendError channel closed".to_owned()).into()
}

pub(in crate::service) fn full_gate_error() -> AnyError {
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

    pub(in crate::service) fn is_open(&self) -> bool {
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
    pub(in crate::service) fn close(&self) {
        self.state.store(STATE_CLOSED, Ordering::SeqCst);
        self.state_changed.notify_waiters();
        if self.inflight.load(Ordering::SeqCst) == 0 {
            self.drained.notify_waiters();
        }
    }

    /// Synchronously admit one direct request on its bounded lane.
    pub(in crate::service) fn try_admit(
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

    fn poll_ready(&self, lane: AdmissionLane) -> Option<Result<(), AnyError>> {
        match self.state.load(Ordering::SeqCst) {
            STATE_OPEN => Some(Ok(())),
            STATE_CLOSED => Some(Err(closed_gate_error())),
            _ if lane.allows_prestart() => Some(Ok(())),
            _ => None,
        }
    }

    /// Wait until the service has finished startup replay (or immediately
    /// proceed when `lane.allows_prestart()` holds for nested replay callbacks).
    pub(in crate::service) async fn wait_ready(&self, lane: AdmissionLane) -> Result<(), AnyError> {
        loop {
            let notified = self.state_changed.notified();
            if let Some(ready) = self.poll_ready(lane) {
                return ready;
            }
            notified.await;
        }
    }

    /// Wait until every admitted direct request has exited and dropped its
    /// `RequestPermit`. Must be called after `close()`.
    pub(in crate::service) async fn wait_drained(&self) {
        loop {
            let notified = self.drained.notified();
            if self.inflight.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }

    fn callback_read_inflight(&self) -> usize {
        self.callback_read_capacity
            .saturating_sub(self.callback_reads.load(Ordering::SeqCst))
    }
}

#[cfg(test)]
#[path = "../tests/service/gate.rs"]
mod tests;
