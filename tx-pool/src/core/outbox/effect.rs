//! Committed post-lock effect payloads, bounded rejection diagnostics, and
//! shared memory-accounting constants for the ordered notice outbox.

use super::{
    super::{
        entry::{Amount, Entry, Error, FullReason, Phase, Source, Status},
        limits::AccountSnapshot,
    },
    mailbox::{TxVerificationResult, unknown_parents},
};
use crate::{
    callback::CallbackEvent, component::entry::TxEntrySnapshot,
    constants::MAX_TX_POOL_REJECT_DESCRIPTION_BYTES, error::Reject, util::compact_packed,
};
use ckb_jsonrpc_types::PoolTransactionReject;
use ckb_network::PeerIndex;
use ckb_types::{core::BlockView, packed::Byte32, prelude::Unpack};
use std::{mem::size_of, sync::Arc, time::Instant};

/// Fixed envelope overhead charged per effect in `Effect::bytes()`.
pub(super) const EFFECT_BASE_OVERHEAD: usize = 256;
/// Fixed overhead charged for a `Rejection` record in `Effect::bytes()`.
pub(super) const REJECTION_OVERHEAD: usize = 128;
/// Fixed overhead charged for a boxed `RejectionContext` in `Effect::bytes()`.
pub(super) const REJECTION_CONTEXT_OVERHEAD: usize = 128;
/// Per-slot overhead charged for `UnknownParents` parent-hash entries.
pub(super) const UNKNOWN_PARENT_OVERHEAD: usize = 128;
/// Extra per-effect envelope margin reserved when sizing `Outbox` batch budgets.
const EFFECT_BUDGET_SLACK: usize = 256;

/// Conservative per-effect byte bound used to size `Outbox` quotas from
/// `Limits`, derived from the same overhead constants as `Effect::bytes()`.
pub(super) const PER_EFFECT_BUDGET_BYTES: usize = size_of::<Effect>()
    + size_of::<RejectedEffect>()
    + size_of::<CallbackEvent>()
    + EFFECT_BASE_OVERHEAD
    + REJECTION_OVERHEAD
    + REJECTION_CONTEXT_OVERHEAD
    + EFFECT_BUDGET_SLACK
    + MAX_TX_POOL_REJECT_DESCRIPTION_BYTES * 3;

/// Reserve 128 bytes of JSON wrapper slack inside `MAX_TX_POOL_REJECT_DESCRIPTION_BYTES`
/// so bounded rejection text still encodes inside the recent-reject byte limit.
pub(crate) const MAX_DYNAMIC_REJECT_TEXT_BYTES: usize = MAX_TX_POOL_REJECT_DESCRIPTION_BYTES - 128;

/// Controls whether a candidate refusal or rejection may emit a hash-keyed
/// relay `Reject` when the source came from a remote peer.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RelayRejectPolicy {
    /// Emit `TxVerificationResult::Reject` if the source is remote and the
    /// rejection kind permits re-relaying.
    EmitIfRemote,
    /// Suppress relay `Reject` because an accepted owner remains live at the
    /// same hash and its pending announcement must stay intact.
    Suppress,
}

#[derive(Clone)]
pub(crate) struct RejectedEffect {
    pub(crate) rejection: Rejection,
    pub(crate) callback: Option<CallbackEvent>,
    pub(crate) relay: Option<TxVerificationResult>,
    pub(crate) log_diagnostic: bool,
}

#[derive(Clone)]
pub(crate) struct PeerBannedEffect {
    pub(crate) rejection: Rejection,
    pub(crate) peer: PeerIndex,
    pub(crate) deadline: Instant,
    pub(crate) reason: String,
}

/// Closed domain set of committed post-lock effects.
///
/// Each variant carries only the payloads legal for that outcome; endpoint
/// order is recent rejection, callback, ban, relay, chain observation.
/// Large rare payloads are boxed so every `Vec<Effect>` stays compact.
/// These values are fully built before commit and never consult live owners.
#[derive(Clone)]
pub(crate) enum Effect {
    Accepted {
        callback: Box<CallbackEvent>,
        relay: TxVerificationResult,
    },
    Projected(Box<CallbackEvent>),
    Relay(TxVerificationResult),
    Blocks(Vec<Arc<BlockView>>),
    Rejected(Box<RejectedEffect>),
    PeerBanned(Box<PeerBannedEffect>),
}

/// One bounded reason feeds diagnostics, metrics and optional recent storage.
/// Transient refusals retain their reason through publication without becoming
/// a persistent transaction status. Accepted-victim callbacks own their copy.
#[derive(Clone)]
pub(crate) struct Rejection {
    pub(crate) hash: Byte32,
    pub(crate) reason: Reject,
    pub(crate) class: crate::metrics::RejectionClass,
    pub(crate) recent: Option<String>,
    context: Option<Box<RejectionContext>>,
}

/// Only refused candidates allocate this context; successful replacements do
/// not attach it to every victim. No owner or transaction payload is retained.
#[derive(Clone)]
struct RejectionContext {
    stage: &'static str,
    source: &'static str,
    peer: Option<PeerIndex>,
    accounts: [Option<AccountSnapshot>; 5],
}

impl Rejection {
    fn new(hash: &Byte32, reason: Reject) -> Self {
        Self {
            hash: compact_packed(hash),
            class: crate::metrics::RejectionClass::from_reject(&reason),
            reason: bound_reject_diagnostic(reason, MAX_DYNAMIC_REJECT_TEXT_BYTES),
            recent: None,
            context: None,
        }
    }

    fn with_recent(hash: &Byte32, reason: Reject) -> Result<Self, Error> {
        let record = reason.should_recorded();
        let mut rejection = Self::new(hash, reason);
        if record {
            rejection.recent = Some(serialized_recent_reject(&rejection.reason)?);
        }
        Ok(rejection)
    }

    fn with_context(
        mut self,
        source: Source,
        before: Option<&Entry>,
        accounts: impl FnOnce() -> [Option<AccountSnapshot>; 5],
    ) -> Self {
        let peer = source.residency_peer();
        self.context = Some(Box::new(RejectionContext {
            stage: match before.map(|entry| &entry.phase) {
                None if matches!(source, Source::Local) => "direct_submission",
                None => "ingress",
                Some(Phase::Resolve) => "resolve",
                Some(Phase::Verify(_)) => "verify",
                Some(Phase::Waiting(_)) => "waiting",
                Some(Phase::Accepted(_)) => "accepted",
                Some(Phase::Replaced(_)) => "replaced",
            },
            source: match source {
                Source::Remote { .. } => "remote",
                Source::Proposal { .. } => "proposal",
                Source::Recovery => "recovery",
                Source::Local => "local",
            },
            peer,
            accounts: if matches!(self.reason, Reject::Full(_)) {
                accounts()
            } else {
                [None; 5]
            },
        }));
        self
    }

    fn bytes(&self) -> Option<usize> {
        let mut bytes = REJECTION_OVERHEAD.checked_add(MAX_TX_POOL_REJECT_DESCRIPTION_BYTES)?;
        if let Some(serialized) = &self.recent {
            bytes = bytes.checked_add(serialized.capacity())?;
        }
        if self.context.is_some() {
            bytes = bytes
                .checked_add(size_of::<RejectionContext>())?
                .checked_add(REJECTION_CONTEXT_OVERHEAD)?;
        }
        Some(bytes)
    }

    pub(crate) fn log(&self) {
        if !ckb_logger::log_enabled_target!("ckb_tx_pool::rejection", ckb_logger::Level::Debug) {
            return;
        }
        let context = self.context.as_deref();
        let hash: ckb_types::H256 = self.hash.unpack();
        let amount = |amount: Amount| {
            serde_json::json!({
                "items": amount.items, "bytes": amount.bytes, "edges": amount.edges,
                "serialized": amount.serialized, "cycles": amount.cycles,
            })
        };
        let accounts = context
            .into_iter()
            .flat_map(|context| context.accounts.iter().flatten())
            .map(|account| {
                serde_json::json!({
                    "account": account.account,
                    "usage": amount(account.usage), "limit": amount(account.limit),
                })
            })
            .collect::<Vec<_>>();
        // The retained snapshot predates this rejection's commit. It identifies
        // the budget and observed pressure, not the exact refusing reservation.
        ckb_logger::debug_target!(
            "ckb_tx_pool::rejection",
            "{}",
            serde_json::json!({
                "schema": 1, "event": "committed_rejection", "hash": format!("{hash:x}"),
                "reason": format!("{:?}", self.reason),
                "stage": context.map(|context| context.stage).unwrap_or("policy"),
                "source": context.map(|context| context.source),
                "peer": context.and_then(|context| context.peer).map(|peer| peer.value()),
                "resource_observation": "rejection_preparation",
                "accounts": accounts,
            })
        );
    }
}

/// Single mapping from proposal-window status to public callback event:
/// `Pending` and `Gap` share the public `Pending` notification.
fn callback_for_status(entry: TxEntrySnapshot, status: Status) -> CallbackEvent {
    match status {
        Status::Proposed => CallbackEvent::Proposed(entry),
        Status::Pending | Status::Gap => CallbackEvent::Pending(entry),
    }
}

impl Effect {
    pub(crate) fn accepted_with_hash(
        entry: TxEntrySnapshot,
        compact_hash: Byte32,
        status: Status,
        peer: Option<PeerIndex>,
    ) -> Self {
        Self::Accepted {
            callback: Box::new(callback_for_status(entry, status)),
            relay: TxVerificationResult::Ok {
                original_peer: peer,
                tx_hash: compact_hash,
            },
        }
    }

    #[cfg(test)]
    pub(crate) fn accepted(
        entry: TxEntrySnapshot,
        status: Status,
        peer: Option<PeerIndex>,
    ) -> Self {
        let hash = compact_packed(&entry.transaction.hash());
        Self::accepted_with_hash(entry, hash, status, peer)
    }

    #[cfg(test)]
    pub(crate) fn relay(result: TxVerificationResult) -> Self {
        Self::Relay(result)
    }

    pub(crate) fn projected(entry: TxEntrySnapshot, status: Status) -> Self {
        Self::Projected(Box::new(callback_for_status(entry, status)))
    }

    /// Emit a compact relay acceptance acknowledgement using an owned 32-byte
    /// hash buffer (never pinning a full `TransactionView` backing buffer).
    pub(crate) fn relay_ok(original_peer: Option<PeerIndex>, hash: [u8; 32]) -> Self {
        Self::Relay(TxVerificationResult::Ok {
            original_peer,
            tx_hash: Byte32::new(hash),
        })
    }

    /// Emit a compact relay rejection using an owned 32-byte hash buffer.
    pub(crate) fn relay_reject(hash: [u8; 32]) -> Self {
        Self::Relay(TxVerificationResult::Reject {
            tx_hash: Byte32::new(hash),
        })
    }

    /// Withdraw any pending relay announcement for an accepted owner exiting
    /// broadcast-eligible membership without a rejection verdict.
    pub(crate) fn withdrawn(hash: [u8; 32]) -> Self {
        Self::Relay(TxVerificationResult::Withdraw {
            tx_hash: Byte32::new(hash),
        })
    }

    pub(crate) fn waiting(entry: &Entry) -> Option<Self> {
        unknown_parents(entry).map(Self::Relay)
    }

    pub(crate) fn blocks(blocks: Vec<Arc<BlockView>>) -> Self {
        Self::Blocks(blocks)
    }

    pub(crate) fn banned(
        hash: &Byte32,
        reject: Reject,
        peer: PeerIndex,
        deadline: Instant,
    ) -> Result<Self, Error> {
        let reason = bounded_ban_reason(&reject);
        let mut rejection = Rejection::with_recent(hash, reject)?;
        rejection.context = Some(Box::new(RejectionContext {
            stage: "peer_revocation",
            source: "remote",
            peer: Some(peer),
            accounts: [None; 5],
        }));
        Ok(Self::PeerBanned(Box::new(PeerBannedEffect {
            rejection,
            peer,
            deadline,
            reason,
        })))
    }

    pub(crate) fn callback(&self) -> Option<&CallbackEvent> {
        match self {
            Self::Accepted { callback, .. } | Self::Projected(callback) => Some(callback),
            Self::Rejected(rejected) => rejected.callback.as_ref(),
            Self::Relay(_) | Self::Blocks(_) | Self::PeerBanned(_) => None,
        }
    }

    /// Retire an accepted owner with its pre-removal callback snapshot.
    /// Accepted removals always reconcile relay announcements (`Reject` when
    /// re-relayable, `Withdraw` otherwise).
    pub(crate) fn removed_accepted(
        entry: &Entry,
        reject: Reject,
        snapshot: TxEntrySnapshot,
    ) -> Result<Self, Error> {
        debug_assert!(entry.accepted().is_some());
        Self::rejected(entry.transaction.hash_ref(), reject, Some(snapshot), true)
    }

    /// Retire a preaccepted (non-accepted) owner. Emits relay `Reject` only
    /// when backed by a remote origin and carries no accepted callback.
    pub(crate) fn removed_preaccepted(entry: &Entry, reject: Reject) -> Result<Self, Error> {
        debug_assert!(entry.accepted().is_none());
        Self::rejected(
            entry.transaction.hash_ref(),
            reject,
            None,
            entry.source.residency_peer().is_some(),
        )
    }

    pub(crate) fn rejected(
        hash: &Byte32,
        reject: Reject,
        accepted: Option<TxEntrySnapshot>,
        relay: bool,
    ) -> Result<Self, Error> {
        Self::rejected_with_context(
            hash,
            reject,
            accepted,
            relay,
            None::<(Source, Option<&Entry>, fn() -> [Option<AccountSnapshot>; 5])>,
        )
    }

    fn rejected_with_context<F: FnOnce() -> [Option<AccountSnapshot>; 5]>(
        hash: &Byte32,
        reject: Reject,
        accepted: Option<TxEntrySnapshot>,
        relay: bool,
        context: Option<(Source, Option<&Entry>, F)>,
    ) -> Result<Self, Error> {
        // Preserve policy bits before detaching dynamically owned diagnostics.
        let allow_relay = reject.is_allowed_relay() && !matches!(reject, Reject::Duplicated(_));
        let log_diagnostic = !(accepted.is_some() && matches!(reject, Reject::RBFRejected(_)));
        let mut rejection = Rejection::with_recent(hash, reject)?;
        if let Some((source, before, accounts)) = context {
            rejection = rejection.with_context(source, before, accounts);
        }
        let relay_result = if !relay {
            None
        } else if allow_relay {
            Some(TxVerificationResult::Reject {
                tx_hash: rejection.hash.clone(),
            })
        } else if accepted.is_some() {
            Some(TxVerificationResult::Withdraw {
                tx_hash: rejection.hash.clone(),
            })
        } else {
            None
        };
        let callback = accepted.map(|entry| CallbackEvent::Reject(entry, rejection.reason.clone()));
        Ok(Self::Rejected(Box::new(RejectedEffect {
            rejection,
            callback,
            relay: relay_result,
            log_diagnostic,
        })))
    }

    pub(crate) fn candidate_rejected(
        hash: &Byte32,
        reject: Reject,
        source: Source,
        before: Option<&Entry>,
        accounts: impl FnOnce() -> [Option<AccountSnapshot>; 5],
        relay_policy: RelayRejectPolicy,
    ) -> Result<Self, Error> {
        let emit_relay =
            relay_policy == RelayRejectPolicy::EmitIfRemote && source.residency_peer().is_some();
        Self::rejected_with_context(
            hash,
            reject,
            None,
            emit_relay,
            Some((source, before, accounts)),
        )
    }

    /// Refusing ingress does not decide transaction validity or retire an owner.
    /// Diagnose the pressure and release relay tracking without writing status
    /// unless an accepted owner remains live at this hash.
    pub(crate) fn capacity_refused(
        hash: &Byte32,
        reason: FullReason,
        source: Source,
        accounts: [Option<AccountSnapshot>; 5],
        relay_policy: RelayRejectPolicy,
    ) -> Self {
        let emit_relay =
            relay_policy == RelayRejectPolicy::EmitIfRemote && source.residency_peer().is_some();
        let rejection = Rejection::new(hash, Reject::Full(reason.to_string())).with_context(
            source,
            None,
            || accounts,
        );
        let relay = emit_relay.then(|| TxVerificationResult::Reject {
            tx_hash: rejection.hash.clone(),
        });
        Self::Rejected(Box::new(RejectedEffect {
            rejection,
            callback: None,
            relay,
            log_diagnostic: true,
        }))
    }

    fn rejection(&self) -> Option<&Rejection> {
        match self {
            Self::Rejected(rejected) => Some(&rejected.rejection),
            Self::PeerBanned(banned) => Some(&banned.rejection),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn relay_result(&self) -> Option<&TxVerificationResult> {
        match self {
            Self::Accepted { relay, .. } | Self::Relay(relay) => Some(relay),
            Self::Rejected(rejected) => rejected.relay.as_ref(),
            _ => None,
        }
    }

    pub(crate) fn recent(&self) -> Option<(&Byte32, &str)> {
        let rejection = self.rejection()?;
        rejection
            .recent
            .as_deref()
            .map(|encoded| (&rejection.hash, encoded))
    }

    pub(crate) fn reset() -> Self {
        Self::Relay(TxVerificationResult::GenerationReset)
    }

    pub(super) fn bytes(&self) -> Option<usize> {
        const CALLBACK_METADATA_BYTES: usize =
            size_of::<CallbackEvent>() + MAX_TX_POOL_REJECT_DESCRIPTION_BYTES;
        let callback_bytes = |event: &CallbackEvent| -> Option<usize> {
            let entry = match event {
                CallbackEvent::Pending(e)
                | CallbackEvent::Proposed(e)
                | CallbackEvent::Reject(e, _) => e,
            };
            entry
                .transaction
                .data()
                .total_size()
                .checked_add(CALLBACK_METADATA_BYTES)
        };
        let relay_bytes = |relay: &TxVerificationResult| -> Option<usize> {
            match relay {
                TxVerificationResult::UnknownParents { parents, .. } => {
                    parents.capacity().checked_mul(UNKNOWN_PARENT_OVERHEAD)
                }
                _ => Some(0),
            }
        };
        let base = size_of::<Self>().checked_add(EFFECT_BASE_OVERHEAD)?;
        match self {
            Self::Accepted { callback, relay } => base
                .checked_add(callback_bytes(callback)?)?
                .checked_add(relay_bytes(relay)?),
            Self::Projected(callback) => base.checked_add(callback_bytes(callback)?),
            Self::Relay(relay) => base.checked_add(relay_bytes(relay)?),
            Self::Blocks(blocks) => {
                let mut bytes =
                    base.checked_add(blocks.capacity().checked_mul(size_of::<Arc<BlockView>>())?)?;
                for block in blocks {
                    bytes = bytes.checked_add(block.data().total_size())?;
                }
                Some(bytes)
            }
            Self::Rejected(rejected) => {
                let mut bytes = base
                    .checked_add(size_of::<RejectedEffect>())?
                    .checked_add(rejected.rejection.bytes()?)?;
                if let Some(callback) = &rejected.callback {
                    bytes = bytes.checked_add(callback_bytes(callback)?)?;
                }
                if let Some(relay) = &rejected.relay {
                    bytes = bytes.checked_add(relay_bytes(relay)?)?;
                }
                Some(bytes)
            }
            Self::PeerBanned(banned) => base
                .checked_add(size_of::<PeerBannedEffect>())?
                .checked_add(banned.rejection.bytes()?)?
                .checked_add(banned.reason.capacity()),
        }
    }
}

fn bounded_ban_reason(reject: &Reject) -> String {
    bounded_text(
        format!("reject {reject}"),
        MAX_TX_POOL_REJECT_DESCRIPTION_BYTES,
    )
}

fn serialized_recent_reject(reject: &Reject) -> Result<String, Error> {
    let encode = |reject| {
        let public = PoolTransactionReject::try_from(reject)
            .map_err(|_| Error::Fault("internal rejection cannot be recorded"))?;
        serde_json::to_string(&public).map_err(|_| Error::Fault("recent rejection encoding"))
    };
    let mut encoded = encode(reject.clone())?;
    if encoded.len() > MAX_TX_POOL_REJECT_DESCRIPTION_BYTES {
        // A control byte can expand to six JSON bytes. Bound the description
        // more tightly without changing the rejection's public type.
        let bounded = bound_reject_diagnostic(reject.clone(), MAX_DYNAMIC_REJECT_TEXT_BYTES / 6);
        encoded = encode(bounded)?;
    }
    if encoded.len() > MAX_TX_POOL_REJECT_DESCRIPTION_BYTES {
        return Err(Error::Fault("recent rejection encoding bound"));
    }
    Ok(encoded)
}

pub(crate) fn bounded_text(text: String, limit: usize) -> String {
    let boundary = text.floor_char_boundary(text.len().min(limit));
    if boundary == text.len() && text.capacity() <= limit {
        text
    } else {
        text[..boundary].to_owned()
    }
}

pub(crate) fn bound_reject_diagnostic(reject: Reject, limit: usize) -> Reject {
    match reject {
        Reject::Full(message) => Reject::Full(bounded_text(message, limit)),
        Reject::Malformed(kind, message) => {
            let half = limit / 2;
            Reject::Malformed(bounded_text(kind, half), bounded_text(message, half))
        }
        // Never retain a foreign dynamic error graph in the committed
        // outbox, even when its Display text happens to be short. Preserve
        // the established public shape by detaching the direct inner
        // diagnostic and letting the typed kind add its prefix exactly once.
        // Detaching `error.to_string()` would duplicate the top-level kind;
        // detaching `root_cause()` would instead erase any meaningful
        // intermediate error context.
        Reject::Verification(error) => {
            let kind = error.kind();
            let detached = match error.downcast_ref::<ckb_error::InternalError>() {
                // Keep interruption distinguishable from a transaction verdict
                // after detaching the diagnostic's owned error graph.
                Some(internal) => {
                    let detached = match internal.cause() {
                        Some(cause) => internal
                            .kind()
                            .other(bounded_text(cause.to_string(), limit)),
                        None => internal.kind().into(),
                    };
                    kind.because(detached)
                }
                None => match error.cause() {
                    Some(cause) => kind.other(bounded_text(cause.to_string(), limit)),
                    None => kind.into(),
                },
            };
            Reject::Verification(detached)
        }
        Reject::RBFRejected(message) => Reject::RBFRejected(bounded_text(message, limit)),
        Reject::Invalidated(message) => Reject::Invalidated(bounded_text(message, limit)),
        Reject::Resolve(error) => {
            use ckb_types::core::error::OutPointError;
            Reject::Resolve(match error {
                OutPointError::Dead(point) => OutPointError::Dead(compact_packed(&point)),
                OutPointError::Unknown(point) => OutPointError::Unknown(compact_packed(&point)),
                OutPointError::OutOfOrder(point) => {
                    OutPointError::OutOfOrder(compact_packed(&point))
                }
                OutPointError::InvalidDepGroup(point) => {
                    OutPointError::InvalidDepGroup(compact_packed(&point))
                }
                OutPointError::InvalidHeader(hash) => {
                    OutPointError::InvalidHeader(compact_packed(&hash))
                }
                OutPointError::OverMaxDepExpansionLimit => OutPointError::OverMaxDepExpansionLimit,
            })
        }
        fixed @ (Reject::LowFeeRate(..)
        | Reject::ExceededMaximumAncestorsCount
        | Reject::ExceededTransactionSizeLimit(..)
        | Reject::Duplicated(_)
        | Reject::DeclaredWrongCycles(..)
        | Reject::ExcessiveVerifyTime
        | Reject::Expiry(_)) => fixed,
    }
}
