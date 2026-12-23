//! Public controller protocol and the unified tx-pool service boundary.

pub(crate) mod builder;
pub(in crate::service) mod controller;
pub(in crate::service) mod gate;
pub(in crate::service) mod message;

#[cfg(any(test, feature = "internal"))]
#[path = "tests/service/internal.rs"]
mod internal;

#[cfg(test)]
#[path = "tests/service/execution.rs"]
mod execution_tests;

#[cfg(test)]
#[path = "tests/authority/stability.rs"]
mod stability;

pub use crate::core::outbox::TxVerificationResult;
pub use crate::policy::query::TxPoolInputSnapshot;
pub use crate::runtime::pool::LocalRemovalCompetingProgress;
pub use builder::TxPoolServiceBuilder;
pub use controller::TxPoolController;
pub(in crate::service) use gate::AdmissionLane;
pub(crate) use gate::RequestGate;
pub use message::RemoteTxBatchOutcome;
pub(in crate::service) use message::{AdministrationGate, bound_fixed_ids};
pub(crate) use message::{
    BoundedTransaction, BoundedTransactionError, ChainControl, ChainReorgArgs,
    ChainReorgPayloadLimit, bound_notify_txs, bound_remote_txs,
};

use ckb_types::packed::Byte32;

/// Bounded controller admission capacity for ordinary operations. Backpressure
/// begins here before entering `Pool`.
pub(crate) const ORDINARY_REQUEST_CAPACITY: usize = 512;

/// Reserved controller read capacity so saturated ordinary admission cannot
/// block pure queries or nested publisher callbacks.
pub(in crate::service) const READ_REQUEST_CAPACITY: usize = 16;

/// Ordered chain/generation controls are never dropped and retain at most one
/// queued command beyond the generation-owned consumer.
pub(in crate::service) const CHAIN_CONTROL_CHANNEL_SIZE: usize = 1;

/// Sole nonblocking receiver for the bounded committed relay projection.
pub struct TxVerificationResultReceiver(crate::runtime::relay::RelayDrain);

impl TxVerificationResultReceiver {
    pub(crate) fn from_authority(receiver: crate::runtime::relay::RelayDrain) -> Self {
        Self(receiver)
    }

    /// Keep only hashes whose pending announcements no longer have an
    /// accepted owner. A disconnected pool cannot back an announcement.
    pub fn retain_stale_announcements(&self, hashes: &mut Vec<Byte32>) {
        self.0.retain_stale_announcements(hashes);
    }

    /// Receives one committed result without waiting.
    pub fn try_recv(&self) -> Option<TxVerificationResult> {
        self.0.try_recv()
    }

    /// Waits until the bounded producer asks the sole consumer to drain.
    ///
    /// The signal carries no transaction data and coalesces while a drain is
    /// already pending. The periodic relayer tick remains the sparse-flow
    /// liveness fallback. An unfinished reset rebuild is immediately ready.
    pub async fn wait_for_drain(&self) {
        self.0.wait_for_drain().await;
    }

    /// Receives at most `limit` committed results without waiting.
    ///
    /// Allocation pressure returns the successfully reserved prefix and leaves
    /// every remaining result in the bounded authority-owned channel.
    /// Missing-parent reconstruction advances in bounded pages across calls.
    pub fn drain(&self, limit: usize) -> Vec<TxVerificationResult> {
        self.0.drain(limit)
    }
}
