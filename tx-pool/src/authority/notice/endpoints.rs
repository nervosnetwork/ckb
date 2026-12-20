//! Side-effect endpoint dispatchers owned exclusively by the notice publisher.
//!
//! Each external endpoint (`recent_reject`, callbacks, peer bans, relay,
//! fee estimator) isolates panics and I/O errors so a failing observer never
//! stalls committed authority publication.

use super::{
    Batch,
    effect::{Effect, Rejection, bounded_text},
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
    estimator_disabled: bool,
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

    pub(super) fn batch_is_nonblocking(&self, batch: &Batch) -> bool {
        batch.effects.iter().all(|effect| match effect {
            Effect::Accepted { callback, .. } | Effect::Projected(callback) => {
                !self.callback_enabled(callback)
            }
            Effect::Relay(_) => true,
            Effect::Rejected {
                rejection,
                callback,
                ..
            } => {
                callback
                    .as_ref()
                    .is_none_or(|event| !self.callback_enabled(event))
                    && (self.recent.is_none() || rejection.recent.is_none())
            }
            Effect::Blocks(_) | Effect::PeerBanned { .. } => false,
        })
    }

    fn publish_callback(&mut self, event: &CallbackEvent) {
        if self.callback_enabled(event)
            && run_endpoint("callbacks", || {
                crate::callback::with_callback_context(|| self.callbacks.publish(event))
            })
            .is_none()
        {
            self.callbacks_disabled = true;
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
        log_diagnostic: bool,
        write_recent: bool,
    ) {
        rejection.class.record();
        if log_diagnostic {
            rejection.log();
        }
        if write_recent
            && let (Some(store), Some(serialized)) = (&self.recent, rejection.recent.as_deref())
        {
            self.recent_writes
                .write(|| store.put_serialized(&rejection.hash, serialized));
        }
    }

    #[cfg(test)]
    pub(super) fn publish(&mut self, effect: &Effect) {
        self.publish_effect(effect, true);
    }

    pub(super) fn publish_batch(&mut self, effects: &[Effect]) {
        let mut batched_recent = false;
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
                let pairs: Vec<(&Byte32, &str)> =
                    effects.iter().filter_map(Effect::recent).collect();
                self.recent_writes
                    .write(|| store.put_serialized_batch(&pairs));
                batched_recent = true;
            }
        }
        for effect in effects {
            self.publish_effect(effect, !batched_recent);
        }
    }

    fn publish_effect(&mut self, effect: &Effect, write_recent: bool) {
        #[cfg(feature = "profiling")]
        let _span = tracing::trace_span!(target: "ckb_tx_pool_profile", "tx_pool.effects.publish")
            .entered();
        match effect {
            Effect::Accepted { callback, relay } => {
                self.publish_callback(callback);
                self.publish_relay(relay);
            }
            Effect::Projected(callback) => {
                self.publish_callback(callback);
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
            Effect::Rejected {
                rejection,
                callback,
                relay,
                log_diagnostic,
            } => {
                self.publish_rejection(rejection, *log_diagnostic, write_recent);
                if let Some(event) = callback {
                    self.publish_callback(event);
                }
                if let Some(result) = relay {
                    self.publish_relay(result);
                }
            }
            Effect::PeerBanned {
                rejection,
                peer,
                deadline,
                reason,
            } => {
                self.publish_rejection(rejection, true, write_recent);
                if !self.ban_disabled
                    && run_endpoint("network_ban", || {
                        if let Some(duration) = deadline.checked_duration_since(Instant::now()) {
                            self.network.ban_peer(*peer, duration, reason.clone());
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

fn run_endpoint<T>(name: &'static str, operation: impl FnOnce() -> T) -> Option<T> {
    block_offload(|| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(operation))
            .map_err(|_| {
                crate::metrics::record_failure(crate::metrics::FailureBoundary::EffectPublisher);
                ckb_logger::error!(
                    "tx-pool {name} endpoint unwound; disabled for publisher lifetime"
                );
            })
            .ok()
    })
}
