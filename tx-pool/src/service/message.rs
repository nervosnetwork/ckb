//! Bounded ingress payloads and ordered chain-control protocol definitions.

use crate::constants::ResidencyLimits;
use crate::util::FixedSizePackedEntity;
use ckb_app_config::TxPoolConfig;
use ckb_channel::oneshot;
use ckb_error::AnyError;
use ckb_snapshot::Snapshot;
use ckb_types::{
    bytes::Bytes,
    core::{BlockView, Cycle, TransactionView, tx_pool::TRANSACTION_SIZE_LIMIT},
};
use std::collections::VecDeque;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[derive(Debug)]
pub(crate) struct BoundedTransaction {
    transaction: Arc<TransactionView>,
}

#[derive(Debug)]
pub(crate) enum BoundedTransactionError {
    TooLarge { actual: u64, maximum: u64 },
    Allocation,
}

impl BoundedTransaction {
    pub(crate) fn try_new(transaction: TransactionView) -> Result<Self, BoundedTransactionError> {
        let actual = u64::try_from(transaction.data().serialized_size_in_block())
            .map_err(|_| BoundedTransactionError::Allocation)?;
        if actual > TRANSACTION_SIZE_LIMIT {
            return Err(BoundedTransactionError::TooLarge {
                actual,
                maximum: TRANSACTION_SIZE_LIMIT,
            });
        }
        let transaction = transaction
            .try_into_compact()
            .map_err(|_| BoundedTransactionError::Allocation)?;
        Ok(Self {
            transaction: Arc::new(transaction),
        })
    }

    pub(crate) fn into_transaction(self) -> Arc<TransactionView> {
        self.transaction
    }

    pub(crate) fn as_transaction(&self) -> &Arc<TransactionView> {
        &self.transaction
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BoundedIdentifierSequenceError {
    TooMany { actual: usize, maximum: usize },
    Arithmetic,
    Allocation,
}

impl std::fmt::Display for BoundedIdentifierSequenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooMany { actual, maximum } => {
                write!(
                    f,
                    "identifier request has {actual} items; maximum is {maximum}"
                )
            }
            Self::Arithmetic => f.write_str("identifier request size is not representable"),
            Self::Allocation => f.write_str("identifier request allocation unavailable"),
        }
    }
}

impl std::error::Error for BoundedIdentifierSequenceError {}

/// Normalize a finite fixed-size packed identifier sequence into one shared
/// exact backing buffer, rejecting oversized caller containers before copying.
fn bound_fixed_ids_with_limit<T: FixedSizePackedEntity + Ord>(
    ids: impl ExactSizeIterator<Item = T>,
    maximum: usize,
    sort: bool,
) -> Result<Vec<T>, BoundedIdentifierSequenceError> {
    let count = ids.len();
    if count > maximum {
        return Err(BoundedIdentifierSequenceError::TooMany {
            actual: count,
            maximum,
        });
    }
    let item_bytes = T::TOTAL_SIZE;
    let total_bytes = count
        .checked_mul(item_bytes)
        .ok_or(BoundedIdentifierSequenceError::Arithmetic)?;

    let mut backing = Vec::new();
    backing
        .try_reserve_exact(total_bytes)
        .map_err(|_| BoundedIdentifierSequenceError::Allocation)?;
    for value in ids {
        if value.as_slice().len() != item_bytes {
            return Err(BoundedIdentifierSequenceError::Arithmetic);
        }
        backing.extend_from_slice(value.as_slice());
    }
    if backing.len() != total_bytes {
        return Err(BoundedIdentifierSequenceError::Arithmetic);
    }

    let mut backing = Bytes::from(backing);
    let mut compact = Vec::new();
    compact
        .try_reserve_exact(count)
        .map_err(|_| BoundedIdentifierSequenceError::Allocation)?;
    // The checked total and fixed entity size prove every split is in bounds.
    for _ in 0..count {
        compact.push(T::new_unchecked(backing.split_to(item_bytes)));
    }
    if sort {
        compact.sort_unstable();
    }
    Ok(compact)
}

pub(crate) fn bound_fixed_ids<T: FixedSizePackedEntity + Ord>(
    ids: impl ExactSizeIterator<Item = T>,
    sort: bool,
) -> Result<Vec<T>, BoundedIdentifierSequenceError> {
    bound_fixed_ids_with_limit(ids, ckb_constant::sync::MAX_RELAY_TXS_NUM_PER_BATCH, sort)
}

#[derive(Debug, PartialEq, Eq)]
enum RelayTxBatchError {
    TooMany { actual: usize, maximum: usize },
    TooLarge { actual: usize, maximum: usize },
    TransactionTooLarge { actual: u64, maximum: u64 },
    SizeOverflow,
    Allocation,
}

impl std::fmt::Display for RelayTxBatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooMany { actual, maximum } => {
                write!(
                    f,
                    "relay transaction batch has {actual} items; maximum is {maximum}"
                )
            }
            Self::TooLarge { actual, maximum } => {
                write!(
                    f,
                    "relay transaction batch has {actual} bytes; maximum is {maximum}"
                )
            }
            Self::TransactionTooLarge { actual, maximum } => {
                write!(
                    f,
                    "relay transaction has {actual} serialized bytes; maximum is {maximum}"
                )
            }
            Self::SizeOverflow => f.write_str("relay transaction batch size overflowed"),
            Self::Allocation => f.write_str("relay transaction batch allocation unavailable"),
        }
    }
}

impl std::error::Error for RelayTxBatchError {}

impl From<BoundedTransactionError> for RelayTxBatchError {
    fn from(error: BoundedTransactionError) -> Self {
        match error {
            BoundedTransactionError::TooLarge { actual, maximum } => {
                Self::TransactionTooLarge { actual, maximum }
            }
            BoundedTransactionError::Allocation => Self::Allocation,
        }
    }
}

fn bound_relay_batch<T, U>(
    items: Vec<T>,
    tx_ref: impl Fn(&T) -> &TransactionView,
    convert: impl Fn(T) -> Result<U, RelayTxBatchError>,
) -> Result<Vec<U>, AnyError> {
    let max_count = ckb_constant::sync::MAX_RELAY_TXS_NUM_PER_BATCH;
    let max_bytes = ckb_constant::sync::MAX_RELAY_TXS_BYTES_PER_BATCH;
    if items.len() > max_count {
        return Err(RelayTxBatchError::TooMany {
            actual: items.len(),
            maximum: max_count,
        }
        .into());
    }
    let bytes = items.iter().try_fold(0usize, |total, item| {
        total
            .checked_add(tx_ref(item).data().total_size())
            .ok_or(RelayTxBatchError::SizeOverflow)
    })?;
    if bytes > max_bytes {
        return Err(RelayTxBatchError::TooLarge {
            actual: bytes,
            maximum: max_bytes,
        }
        .into());
    }
    let mut bounded = Vec::new();
    bounded
        .try_reserve_exact(items.len())
        .map_err(|_| RelayTxBatchError::Allocation)?;
    for item in items {
        bounded.push(convert(item)?);
    }
    Ok(bounded)
}

pub(crate) fn bound_notify_txs(
    txs: Vec<TransactionView>,
) -> Result<Vec<BoundedTransaction>, AnyError> {
    bound_relay_batch(txs, |tx| tx, |tx| Ok(BoundedTransaction::try_new(tx)?))
}

pub(crate) fn bound_remote_txs(
    submissions: Vec<(TransactionView, Cycle)>,
) -> Result<Vec<(BoundedTransaction, Cycle)>, AnyError> {
    bound_relay_batch(
        submissions,
        |(tx, _)| tx,
        |(tx, cycles)| Ok((BoundedTransaction::try_new(tx)?, cycles)),
    )
}

/// Total result of handing one bounded network batch to tx-pool authority.
///
/// `completed` counts the canonical input prefix whose ingress handling finished,
/// including published rejection notices. It does not count verified or accepted
/// transactions. Release relayer known marks for the remaining suffix without
/// synthesizing transaction rejections; an interrupted/faulted operation does not
/// provide that suffix with a successful outcome.
#[derive(Debug)]
pub struct RemoteTxBatchOutcome {
    offered: usize,
    completed: usize,
    error: Option<AnyError>,
}

impl RemoteTxBatchOutcome {
    pub(crate) fn complete(offered: usize) -> Self {
        Self {
            offered,
            completed: offered,
            error: None,
        }
    }

    pub(crate) fn failed(offered: usize, completed: usize, error: AnyError) -> Self {
        Self {
            offered,
            completed,
            error: Some(error),
        }
    }

    /// Number of transactions in the bounded network batch.
    pub fn offered(&self) -> usize {
        self.offered
    }

    /// Number of inputs with completed ingress handling, including rejections.
    pub fn completed(&self) -> usize {
        self.completed
    }

    /// Consume the outcome into offered count, completed-input count and the
    /// optional operation failure for the remaining suffix.
    pub fn into_parts(self) -> (usize, usize, Option<AnyError>) {
        (self.offered, self.completed, self.error)
    }
}

/// Shared public-administration gate across every cloneable controller.
#[derive(Clone)]
pub(crate) struct AdministrationGate {
    occupied: Arc<AtomicBool>,
}

impl AdministrationGate {
    pub(crate) fn new() -> Self {
        Self {
            occupied: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(in crate::service) fn try_acquire(&self) -> Option<AdminAdmission> {
        self.occupied
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| AdminAdmission(self.clone()))
    }
}

/// Unique public-administration capability moved into `ChainControl::Clear`.
#[must_use = "an admitted administration must be sent or released"]
pub(crate) struct AdminAdmission(AdministrationGate);

impl Drop for AdminAdmission {
    fn drop(&mut self) {
        self.0.occupied.store(false, Ordering::SeqCst);
    }
}

/// Maximum logical fork charge in one ordered reorg command.
///
/// Larger forks request snapshot-based generation replacement.
#[derive(Clone, Copy)]
pub(crate) struct ChainReorgPayloadLimit(usize);

impl ChainReorgPayloadLimit {
    pub(crate) fn from_config(config: &TxPoolConfig) -> Option<Self> {
        let residency = ResidencyLimits::from_pool_size(config.max_tx_pool_size)?;
        residency.accepted.checked_add(residency.pipeline).map(Self)
    }
}

/// Sealed ordered chain input. Oversize, overflow or allocation failure
/// carries only the snapshot needed for safe empty-generation replacement.
pub(crate) struct ChainReorgArgs {
    snapshot: Arc<Snapshot>,
    // Some(empty) is an exact empty delta; only None requests generation replacement.
    fork: Option<ChainFork>,
}

pub(crate) struct ChainFork {
    pub(crate) detached_blocks: VecDeque<BlockView>,
    pub(crate) attached_blocks: VecDeque<BlockView>,
}

impl ChainReorgArgs {
    pub(crate) fn snapshot(&self) -> &Arc<Snapshot> {
        &self.snapshot
    }

    pub(crate) fn fork(&self) -> Option<&ChainFork> {
        self.fork.as_ref()
    }

    pub(crate) fn bounded(
        detached_blocks: VecDeque<BlockView>,
        attached_blocks: VecDeque<BlockView>,
        snapshot: Arc<Snapshot>,
        limit: ChainReorgPayloadLimit,
    ) -> Self {
        let charge = detached_blocks
            .iter()
            .chain(attached_blocks.iter())
            .try_fold(std::mem::size_of::<Arc<Snapshot>>(), |total, block| {
                total
                    .checked_add(std::mem::size_of::<BlockView>())?
                    .checked_add(block.data().total_size())
            });
        if charge.is_none_or(|charge| charge > limit.0) {
            return Self {
                snapshot,
                fork: None,
            };
        }

        let mut normalized_detached = VecDeque::new();
        let mut normalized_attached = VecDeque::new();
        if normalized_detached
            .try_reserve_exact(detached_blocks.len())
            .is_err()
            || normalized_attached
                .try_reserve_exact(attached_blocks.len())
                .is_err()
        {
            return Self {
                snapshot,
                fork: None,
            };
        }
        normalized_detached.extend(detached_blocks);
        normalized_attached.extend(attached_blocks);
        Self {
            snapshot,
            fork: Some(ChainFork {
                detached_blocks: normalized_detached,
                attached_blocks: normalized_attached,
            }),
        }
    }
}

/// Ordered chain completion and administration commands on one bounded lane.
pub(crate) enum ChainControl {
    Reconcile {
        args: ChainReorgArgs,
        reply: oneshot::Sender<()>,
    },
    UpdateIBDState {
        in_ibd: bool,
        reply: oneshot::Sender<()>,
    },
    Clear {
        // Declared before `reply` so dropping an unexecuted command on
        // shutdown releases the gate before waking the caller.
        admission: AdminAdmission,
        scope: ClearScope,
        reply: oneshot::Sender<()>,
    },
}

/// Ordinary administration acts on the tip installed when the command runs.
/// Only explicit snapshot replacement may change that tip.
#[derive(Clone)]
pub(crate) enum ClearScope {
    All,
    Unaccepted,
    ResetTo(Arc<Snapshot>),
}

#[cfg(test)]
#[path = "../tests/service/support.rs"]
mod test_support;

#[cfg(test)]
#[path = "../tests/service/message.rs"]
mod tests;
