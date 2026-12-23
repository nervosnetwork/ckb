//! Dedicated OS publisher and cooperative inline non-blocking flusher over the
//! single authoritative [`Outbox`] FIFO queue.
//!
//! Blocking external callbacks, `recent_reject` disk writes, peer bans, and
//! fee-estimator block updates stay isolated on `TxPoolPublisher`; pure
//! in-memory non-blocking prefixes may flat-combine inline on local fast-path
//! commits without waking the background thread.

mod endpoints;

pub(crate) use endpoints::Endpoints;
#[cfg(test)]
use endpoints::RecentWrites;

use crate::{
    core::{
        entry::Error,
        outbox::{ActivatedBatch, Batch, Effect, Outbox, OutboxHead},
    },
    util::{OnDrop, block_offload},
};
use ckb_util::parking_lot::{Mutex, MutexGuard};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio_util::sync::CancellationToken;

/// Bound one endpoint handoff; each batch still settles and releases separately.
const PUBLISH_BATCH_LIMIT: usize = 32;

#[cfg(test)]
#[path = "../../tests/authority/notice.rs"]
mod tests;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DrainMode {
    /// Dedicated background publisher draining a bounded ready FIFO prefix.
    Background,
    /// Inline fast-path submitter draining only non-blocking in-memory batches.
    InlineNonBlocking,
}

enum PublishStep {
    /// Publish this ready FIFO head next.
    Publish(Arc<Batch>),
    /// No ready work remains at the FIFO head (queue empty or head unready).
    Idle,
    /// Remaining ready work, blocking head, shutdown close, or pass limit needs the publisher.
    WakeBackground,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DrainOutcome {
    progress: bool,
    wake_background: bool,
}

/// Runtime owner of external effect [`Endpoints`] and the dedicated OS
/// publisher thread sharing one [`Outbox`] FIFO queue.
pub(crate) struct Publisher {
    outbox: Arc<Outbox>,
    // Only the publisher runs blocking endpoints. Inline activation shares
    // this lease solely to drain a non-blocking, in-memory prefix.
    endpoints: Mutex<Option<Endpoints>>,
    // Set when a caller sees `endpoints` busy so the current holder wakes the
    // background owner upon release even if the queue looked empty earlier.
    contended: AtomicBool,
}

impl Publisher {
    pub(crate) fn new(outbox: Arc<Outbox>) -> Arc<Self> {
        Arc::new(Self {
            outbox,
            endpoints: Mutex::new(None),
            contended: AtomicBool::new(false),
        })
    }

    fn next_ready_head(
        head_view: OutboxHead<'_>,
        endpoints: &Endpoints,
        mode: DrainMode,
        can_continue: bool,
    ) -> PublishStep {
        let inline = mode == DrainMode::InlineNonBlocking;
        if inline && head_view.is_closed() {
            return PublishStep::WakeBackground;
        }
        let Some(head) = head_view.ready_head() else {
            return PublishStep::Idle;
        };
        if !can_continue || (inline && !endpoints.batch_is_nonblocking(head)) {
            return PublishStep::WakeBackground;
        }
        PublishStep::Publish(Arc::clone(head))
    }

    /// Drain a bounded leading ready FIFO prefix under the held `endpoints`
    /// lease. Under [`DrainMode::InlineNonBlocking`], stops before any blocking
    /// batch, shutdown close, or `PUBLISH_BATCH_LIMIT`.
    fn drain_ready(
        &self,
        endpoints: &mut Endpoints,
        mode: DrainMode,
    ) -> Result<DrainOutcome, Error> {
        let (mut next, limit, offload) = {
            let inspected = self.outbox.inspect_head(|head_view| {
                let head = match Self::next_ready_head(head_view, endpoints, mode, true) {
                    PublishStep::Publish(head) => head,
                    PublishStep::Idle => {
                        return Err(DrainOutcome {
                            progress: false,
                            wake_background: false,
                        });
                    }
                    PublishStep::WakeBackground => {
                        return Err(DrainOutcome {
                            progress: false,
                            wake_background: true,
                        });
                    }
                };
                let limit = match mode {
                    DrainMode::InlineNonBlocking => PUBLISH_BATCH_LIMIT,
                    DrainMode::Background => head_view.ready_prefix_len(PUBLISH_BATCH_LIMIT),
                };
                let offload = mode == DrainMode::Background
                    && limit > 1
                    && head
                        .effects()
                        .iter()
                        .filter_map(Effect::callback)
                        .any(|event| endpoints.blocking_callback_enabled(event));
                Ok((head, limit, offload))
            });
            match inspected {
                Ok(plan) => plan,
                Err(early) => return Ok(early),
            }
        };
        let run = || -> Result<bool, Error> {
            for drained in 1..=limit {
                let batch = next;
                endpoints.publish_batch(batch.effects());
                let step = self.outbox.settle_head(&batch, |head_view| {
                    if mode == DrainMode::Background && drained == limit {
                        if head_view.is_closed() || !head_view.is_empty() {
                            PublishStep::WakeBackground
                        } else {
                            PublishStep::Idle
                        }
                    } else {
                        Self::next_ready_head(head_view, endpoints, mode, drained < limit)
                    }
                })?;
                match step {
                    PublishStep::Publish(following) => next = following,
                    PublishStep::Idle => return Ok(false),
                    PublishStep::WakeBackground => return Ok(true),
                }
            }
            Ok(false)
        };
        let wake_background = if offload { block_offload(run)? } else { run()? };
        Ok(DrainOutcome {
            progress: true,
            wake_background,
        })
    }

    /// Non-blocking SeqCst Dekker acquisition of the exclusive `endpoints`
    /// lease: sets `contended` before one final retry so an active holder
    /// cannot release the lease without noticing a waiting caller.
    fn try_lock_endpoints(
        &self,
        publish_contention: bool,
    ) -> Option<MutexGuard<'_, Option<Endpoints>>> {
        if let Some(guard) = self.endpoints.try_lock() {
            return Some(guard);
        }
        if !publish_contention {
            return None;
        }
        self.contended.store(true, Ordering::SeqCst);
        self.endpoints.try_lock()
    }

    /// Publish a ready prefix unless inline activation already holds the lease.
    fn try_publish(&self) -> Result<bool, Error> {
        let Some(mut publisher) = self.try_lock_endpoints(true) else {
            return Ok(false);
        };
        let Some(endpoints) = publisher.as_mut() else {
            return Ok(false);
        };
        let mut fault_guard = OnDrop::new(|| self.outbox.publication_failed());
        let outcome = self.drain_ready(endpoints, DrainMode::Background)?;
        fault_guard.disarm();
        drop(publisher);
        if outcome.wake_background || self.contended.swap(false, Ordering::SeqCst) {
            self.outbox.notify_publisher();
        }
        Ok(outcome.progress)
    }

    /// Borrow the exclusive publisher without blocking and drain a leading
    /// ready non-blocking FIFO prefix, flat-combining contended callers onto
    /// the active holder without waking `TxPoolPublisher` unless needed.
    pub(crate) fn publish_nonblocking_or_defer(&self, activated: ActivatedBatch) -> Arc<Batch> {
        let batch = activated.into_disarmed_batch();
        self.drain_nonblocking_or_defer();
        batch
    }

    fn drain_nonblocking_or_defer(&self) {
        for attempt in 0..2 {
            let Some(mut publisher) = self.try_lock_endpoints(attempt == 0) else {
                if attempt > 0 {
                    self.outbox.notify_publisher();
                }
                return;
            };
            let Some(endpoints) = publisher.as_mut() else {
                drop(publisher);
                self.outbox.notify_publisher();
                return;
            };
            self.contended.store(false, Ordering::SeqCst);
            let mut fault_guard = OnDrop::new(|| self.outbox.publication_failed());
            let outcome = self.drain_ready(endpoints, DrainMode::InlineNonBlocking);
            if outcome.is_ok() {
                fault_guard.disarm();
            }
            drop(fault_guard);
            drop(publisher);
            match outcome {
                Ok(DrainOutcome {
                    wake_background: true,
                    ..
                }) => {
                    self.outbox.notify_publisher();
                    return;
                }
                Ok(DrainOutcome {
                    wake_background: false,
                    ..
                }) => {
                    if !self.contended.swap(false, Ordering::SeqCst) {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
        self.outbox.notify_publisher();
    }

    fn run_dedicated_loop(self: Arc<Self>, signal: CancellationToken) -> Result<(), Error> {
        let mut shutdown = OnDrop::new({
            let publisher = Arc::clone(&self);
            move || {
                signal.cancel();
                drop(publisher.endpoints.lock().take());
                publisher.outbox.publication_failed();
            }
        });
        loop {
            let observed = self.outbox.wake_epoch();
            if self.try_publish()? {
                continue;
            }
            if self.outbox.drained() {
                shutdown.disarm();
                drop(self.endpoints.lock().take());
                return Ok(());
            }
            if self.outbox.is_faulted() {
                return Err(Error::Fault("notice publisher"));
            }
            self.outbox.wait_for_wake(observed);
        }
    }

    /// Run the sole publisher on one dedicated OS thread (falling back to
    /// Tokio's blocking pool if OS thread creation fails) so synchronous
    /// endpoints never stall async runtime workers.
    pub(crate) fn spawn_dedicated(
        self: Arc<Self>,
        handle: &ckb_async_runtime::Handle,
        endpoints: Endpoints,
        signal: CancellationToken,
    ) -> (
        tokio::task::JoinHandle<Result<(), Error>>,
        tokio::sync::oneshot::Receiver<()>,
    ) {
        // Only the native thread owns this sender; a failed spawn drops it immediately.
        let (lifetime, exited) = tokio::sync::oneshot::channel();
        {
            let mut publisher = self.endpoints.lock();
            if publisher.is_some() {
                return (
                    handle.spawn(async { Err(Error::Fault("duplicate notice publisher")) }),
                    exited,
                );
            }
            *publisher = Some(endpoints);
        }
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let worker_publisher = Arc::clone(&self);
        let worker_signal = signal.clone();
        let spawned = std::thread::Builder::new()
            .name("TxPoolPublisher".to_owned())
            .spawn(move || {
                let _lifetime = lifetime;
                let _ = done_tx.send(worker_publisher.run_dedicated_loop(worker_signal));
            });
        // Arm before spawning so cancellation before the first poll also wakes
        // the publisher; a timed-out callback keeps endpoints until it returns.
        let mut abort_guard = OnDrop::new({
            let outbox = Arc::clone(&self.outbox);
            let signal = signal.clone();
            move || {
                signal.cancel();
                outbox.publication_failed();
            }
        });
        let task = match spawned {
            Ok(thread_handle) => handle.spawn(async move {
                let result = done_rx
                    .await
                    .unwrap_or(Err(Error::Fault("notice publisher")));
                abort_guard.disarm();
                let _ = tokio::task::spawn_blocking(move || thread_handle.join()).await;
                result
            }),
            Err(_) => handle.spawn(async move {
                let result = tokio::task::spawn_blocking(move || self.run_dedicated_loop(signal))
                    .await
                    .unwrap_or(Err(Error::Fault("notice publisher")));
                abort_guard.disarm();
                result
            }),
        };
        (task, exited)
    }
}
