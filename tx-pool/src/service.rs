//! Public controller protocol and the unified tx-pool service boundary.

pub(crate) mod builder;
pub(crate) mod controller;
pub(crate) mod gate;
pub(crate) mod message;

pub use builder::TxPoolServiceBuilder;
pub use controller::TxPoolController;
pub(crate) use gate::{AdmissionLane, RequestGate};
pub use message::RemoteTxBatchOutcome;
pub(crate) use message::{
    AdministrationGate, AdmittedAdministration, BoundedProposalIds, BoundedTransaction,
    BoundedTransactionError, BoundedTransactionHashes, ChainControl, ChainReorgArgs,
    ChainReorgPayloadLimit, NotifyTxBatch, RemoteTxSubmissionBatch, TestAcceptTxResult,
};
pub(crate) use message::{
    BlockTemplateResult, FeeEstimatesResult, FetchTxsWithCyclesResult,
    GetTransactionWithStatusResult, GetTxStatusResult, SubmitTxResult,
};

use ckb_channel::oneshot;
use ckb_network::PeerIndex;
use ckb_types::packed::{Byte32, OutPoint};
use std::{collections::HashSet, fmt};

/// Inputs consumed by accepted transactions at one coherent pool and chain cut.
/// Waiting and replacement history do not consume cells. The snapshot owns only
/// compact outpoints, so consumers do not retain transaction or VM payloads.
#[derive(Clone)]
pub struct TxPoolInputSnapshot {
    /// Chain tip paired with these accepted transactions.
    pub tip_hash: Byte32,
    /// Unique inputs consumed by pending, gap and proposed transactions.
    pub inputs: std::sync::Arc<HashSet<OutPoint>>,
}

impl fmt::Debug for TxPoolInputSnapshot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TxPoolInputSnapshot")
            .field("tip_hash", &self.tip_hash)
            .field("inputs", &self.inputs.len())
            .finish()
    }
}

/// The requested owner existed at the public linearization point, but another
/// committed authority transition changed its exact removal cut before commit.
/// Callers may retry only as a new explicit operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalRemovalCompetingProgress;

impl fmt::Display for LocalRemovalCompetingProgress {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("tx-pool local removal lost to competing progress")
    }
}

impl std::error::Error for LocalRemovalCompetingProgress {}

/// Bounded controller admission capacity for ordinary operations. Backpressure
/// begins here before entering `Pool`.
pub(crate) const ORDINARY_REQUEST_CAPACITY: usize = 512;

/// Reserved controller read capacity so saturated ordinary admission cannot
/// block pure queries or nested publisher callbacks.
pub(crate) const READ_REQUEST_CAPACITY: usize = 16;

/// Ordered chain/generation controls are never dropped and retain at most one
/// queued command beyond the generation-owned consumer.
pub(crate) const CHAIN_CONTROL_CHANNEL_SIZE: usize = 1;

pub(crate) fn respond<R: fmt::Debug>(
    responder: oneshot::Sender<R>,
    value: R,
    message: &'static str,
) {
    if let Err(error) = responder.send(value) {
        ckb_logger::error!("Responder sending {message} failed {error:?}");
    }
}

pub(crate) struct Request<R, A> {
    pub responder: R,
    pub arguments: A,
}

impl<R, A> Request<R, A> {
    pub(crate) fn call(arguments: A, responder: R) -> Self {
        Self {
            responder,
            arguments,
        }
    }
}

/// Committed verification and membership outcome consumed by sync's
/// known-transaction and pending-announcement projections.
#[derive(Clone, Debug)]
pub enum TxVerificationResult {
    /// Verification completed and the transaction became accepted and eligible for announcement.
    Ok {
        /// Remote peer that originally supplied the transaction, when any.
        original_peer: Option<PeerIndex>,
        /// Canonical hash of the verified transaction.
        tx_hash: Byte32,
    },
    /// Verification cannot proceed until the listed parents are available.
    UnknownParents {
        /// Peer that supplied the transaction with missing parents.
        peer: PeerIndex,
        /// Canonical hashes of the unavailable parent transactions.
        parents: HashSet<Byte32>,
    },
    /// Verification or pool policy rejected the transaction; clear known-tx
    /// tracking and cancel any pending announcement.
    Reject {
        /// Canonical hash of the rejected transaction.
        tx_hash: Byte32,
    },
    /// A previously accepted transaction exited broadcast-eligible membership
    /// without a rejection verdict (such as manual removal or reorg demotion);
    /// cancel any pending announcement while preserving known-tx history.
    Withdraw {
        /// Canonical hash of the withdrawn transaction.
        tx_hash: Byte32,
    },
    /// Invalidate known hashes and recheck pending announcements against
    /// accepted membership after committed detail was lost or superseded.
    GenerationReset,
}

/// Sole nonblocking receiver for the bounded committed relay projection.
pub struct TxVerificationResultReceiver(crate::authority::service::RelayDrain);

impl TxVerificationResultReceiver {
    pub(crate) fn from_authority(receiver: crate::authority::service::RelayDrain) -> Self {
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
