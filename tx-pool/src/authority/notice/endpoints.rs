//! Side-effect endpoint dispatchers owned exclusively by the notice publisher.
//!
//! Each external endpoint (`recent_reject`, callbacks, peer bans, relay,
//! fee estimator) isolates panics and I/O errors so a failing observer never
//! stalls committed authority publication.

use super::{
    Batch,
    effect::{DiagnosticLog, Effect, Rejection, bounded_text},
};
use crate::{
    authority::relay::{RelayMailboxDisposition, RelaySink},
    callback::{CallbackEvent, Callbacks},
    component::recent_reject::RecentReject,
    constants::MAX_TX_POOL_REJECT_DESCRIPTION_BYTES,
    network::TxPoolNetworkHandle,
    service::TxVerificationResult,
    util::block_offload,
};
use ckb_fee_estimator::FeeEstimator;
use ckb_types::packed::Byte32;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

/// Suppress repeated `recent_reject` disk writes for one second after an I/O error.
const RECENT_REJECT_RETRY_COOLDOWN: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(super) enum RecentWrites {
    #[default]
    Available,
    CoolingDown(tokio::time::Instant),
    Disabled,
}

impl RecentWrites {
    pub(super) fn write(&mut self, operation: impl FnOnce() -> Result<(), ckb_error::AnyError>) {
        match self {
            Self::Disabled => return,
            Self::CoolingDown(failed) if failed.elapsed() < RECENT_REJECT_RETRY_COOLDOWN => return,
            _ => {}
        }
        match run_endpoint("recent_reject", operation) {
            Some(Ok(())) => {
                if matches!(self, Self::CoolingDown(_)) {
                    ckb_logger::info!(
                        "tx-pool recent_reject writes resumed; omitted records are not replayed"
                    );
                }
                *self = Self::Available;
            }
            Some(Err(error)) => {
                // Start at failure completion, even when the write itself was slow.
                *self = Self::CoolingDown(tokio::time::Instant::now());
                crate::metrics::record_failure(crate::metrics::FailureBoundary::EffectPublisher);
                ckb_logger::warn!(
                    "tx-pool recent_reject write failed; new writes omitted for one second: {}",
                    bounded_text(error.to_string(), MAX_TX_POOL_REJECT_DESCRIPTION_BYTES)
                );
            }
            None => *self = Self::Disabled,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecentWriteMode {
    Inline,
    AlreadyBatched,
}

pub(crate) struct Endpoints {
    network: TxPoolNetworkHandle,
    relay: RelaySink,
    callbacks: Arc<Callbacks>,
    pub(super) recent: Option<Arc<RecentReject>>,
    pub(super) recent_writes: RecentWrites,
    estimator: FeeEstimator,
    pub(super) callbacks_disabled: bool,
    ban_disabled: bool,
    relay_disabled: bool,
    pub(super) estimator_disabled: bool,
}

impl Endpoints {
    pub(crate) fn new(
        network: TxPoolNetworkHandle,
        relay: RelaySink,
        callbacks: Arc<Callbacks>,
        recent: Option<Arc<RecentReject>>,
        estimator: FeeEstimator,
    ) -> Self {
        Self {
            network,
            relay,
            callbacks,
            recent,
            recent_writes: RecentWrites::default(),
            estimator,
            callbacks_disabled: false,
            ban_disabled: false,
            relay_disabled: false,
            estimator_disabled: false,
        }
    }

    pub(super) fn callback_enabled(&self, event: &CallbackEvent) -> bool {
        !self.callbacks_disabled && self.callbacks.has_callback(event)
    }

    pub(super) fn blocking_callback_enabled(&self, event: &CallbackEvent) -> bool {
        !self.callbacks_disabled && self.callbacks.has_blocking_callback(event)
    }

    fn estimator_handles_event(&self, event: &CallbackEvent) -> bool {
        !self.estimator_disabled
            && !matches!(
                (&self.estimator, event),
                (FeeEstimator::Dummy, _)
                    | (_, CallbackEvent::Proposed(_))
                    | (FeeEstimator::WeightUnitsFlow(_), CallbackEvent::Reject(..))
            )
    }

    pub(super) fn batch_is_nonblocking(&self, batch: &Batch) -> bool {
        batch.effects.iter().all(|effect| match effect {
            Effect::Accepted { callback, .. } | Effect::Projected(callback) => {
                !self.blocking_callback_enabled(callback) && !self.estimator_handles_event(callback)
            }
            Effect::Relay(_) => true,
            Effect::Rejected(rejected) => {
                rejected.callback.as_ref().is_none_or(|event| {
                    !self.blocking_callback_enabled(event) && !self.estimator_handles_event(event)
                }) && (self.recent.is_none() || rejected.rejection.recent.is_none())
            }
            Effect::Blocks(_) | Effect::PeerBanned(_) => false,
        })
    }

    fn publish_callback(&mut self, event: &CallbackEvent) {
        if !self.callback_enabled(event) {
            return;
        }
        let call = || crate::callback::with_callback_context(|| self.callbacks.publish(event));
        let ok = if self.callbacks.has_blocking_callback(event) {
            run_endpoint("callbacks", call)
        } else {
            run_inline_endpoint("callbacks", call)
        };
        if ok.is_none() {
            self.callbacks_disabled = true;
        }
    }

    fn publish_estimator_event(&mut self, event: &CallbackEvent) {
        if !self.estimator_handles_event(event) {
            return;
        }
        let ok = match event {
            CallbackEvent::Pending(entry) => run_endpoint("fee_estimator", || {
                self.estimator
                    .accept_tx(entry.transaction().hash(), entry.to_info())
            }),
            CallbackEvent::Reject(entry, _) => run_endpoint("fee_estimator", || {
                self.estimator.reject_tx(entry.transaction().hash_ref())
            }),
            CallbackEvent::Proposed(_) => return,
        };
        if ok.is_none() {
            self.estimator_disabled = true;
        }
    }

    fn publish_relay(&mut self, result: &TxVerificationResult) {
        if !self.relay_disabled
            && matches!(
                self.relay.publish(result.clone()),
                RelayMailboxDisposition::Disconnected
            )
        {
            self.relay_disabled = true;
            crate::metrics::record_failure(crate::metrics::FailureBoundary::EffectPublisher);
            ckb_logger::warn!(
                "tx-pool relay receiver disconnected; relay disabled for publisher lifetime"
            );
        }
    }

    fn publish_rejection(
        &mut self,
        rejection: &Rejection,
        log_diagnostic: DiagnosticLog,
        recent_mode: RecentWriteMode,
    ) {
        rejection.class.record();
        if log_diagnostic == DiagnosticLog::Emit {
            rejection.log();
        }
        if recent_mode == RecentWriteMode::Inline
            && let (Some(store), Some(serialized)) = (&self.recent, rejection.recent.as_deref())
        {
            self.recent_writes
                .write(|| store.put_serialized(&rejection.hash, serialized));
        }
    }

    pub(super) fn publish_batch(&mut self, effects: &[Effect]) {
        let mut recent_mode = RecentWriteMode::Inline;
        if let Some(store) = &self.recent {
            let mut recent_count = 0usize;
            for effect in effects {
                if effect.recent().is_some() {
                    recent_count = recent_count.saturating_add(1);
                    if recent_count >= 2 {
                        break;
                    }
                }
            }
            if recent_count >= 2 {
                self.recent_writes.write(|| {
                    let pairs: Vec<(&Byte32, &str)> =
                        effects.iter().filter_map(Effect::recent).collect();
                    store.put_serialized_batch(&pairs)
                });
                recent_mode = RecentWriteMode::AlreadyBatched;
            }
        }
        for effect in effects {
            self.publish_effect(effect, recent_mode);
        }
    }

    fn publish_effect(&mut self, effect: &Effect, recent_mode: RecentWriteMode) {
        match effect {
            Effect::Accepted { callback, relay } => {
                self.publish_callback(callback);
                self.publish_estimator_event(callback);
                self.publish_relay(relay);
            }
            Effect::Projected(callback) => {
                self.publish_callback(callback);
                self.publish_estimator_event(callback);
            }
            Effect::Relay(result) => {
                self.publish_relay(result);
            }
            Effect::Blocks(blocks) => {
                if !self.estimator_disabled {
                    for block in blocks {
                        if run_endpoint("fee_estimator", || self.estimator.commit_block(block))
                            .is_none()
                        {
                            self.estimator_disabled = true;
                            break;
                        }
                    }
                }
            }
            Effect::Rejected(rejected) => {
                self.publish_rejection(&rejected.rejection, rejected.log_diagnostic, recent_mode);
                if let Some(event) = &rejected.callback {
                    self.publish_callback(event);
                    self.publish_estimator_event(event);
                }
                if let Some(result) = &rejected.relay {
                    self.publish_relay(result);
                }
            }
            Effect::PeerBanned(banned) => {
                self.publish_rejection(&banned.rejection, DiagnosticLog::Emit, recent_mode);
                if !self.ban_disabled
                    && run_endpoint("network_ban", || {
                        if let Some(duration) =
                            banned.deadline.checked_duration_since(Instant::now())
                        {
                            self.network
                                .ban_peer(banned.peer, duration, banned.reason.clone());
                        }
                    })
                    .is_none()
                {
                    self.ban_disabled = true;
                }
            }
        }
    }
}

fn run_inline_endpoint<T>(name: &'static str, operation: impl FnOnce() -> T) -> Option<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(operation))
        .map_err(|_| {
            crate::metrics::record_failure(crate::metrics::FailureBoundary::EffectPublisher);
            ckb_logger::error!("tx-pool {name} endpoint unwound; disabled for publisher lifetime");
        })
        .ok()
}

fn run_endpoint<T>(name: &'static str, operation: impl FnOnce() -> T) -> Option<T> {
    block_offload(|| run_inline_endpoint(name, operation))
}
