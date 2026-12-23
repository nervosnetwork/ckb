use super::budget::{Amount, adjust_parent_charge, compute_owner_amount, finish_accepted_amount};
use super::notice::Class;
use super::residency::AcceptedResolution;
use crate::error::Reject;
pub(super) use crate::util::OutPointKey;
use crate::util::{FastHashMap, FastHashSet};
use ckb_network::PeerIndex;
use ckb_snapshot::Snapshot;
use ckb_types::{
    core::{Capacity, Cycle, TransactionView, cell::ResolvedTransaction},
    packed::{Byte32, OutPoint, ProposalShortId},
    prelude::Unpack,
};
use ckb_verification::cache::ScriptVerificationProof;
use std::{
    collections::BTreeSet,
    fmt,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

/// Inclusive causal-closure resource totals for an accepted transaction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::authority) struct Aggregate {
    pub(in crate::authority) count: usize,
    pub(in crate::authority) bytes: usize,
    pub(in crate::authority) cycles: u64,
    pub(in crate::authority) fee: u128,
}

/// Both neighborhoods include the accepted owner itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::authority) struct NeighborhoodTotals {
    pub(in crate::authority) ancestors: Aggregate,
    pub(in crate::authority) descendants: Aggregate,
}

impl Aggregate {
    pub(in crate::authority) fn one(entry: &Accepted) -> Self {
        Self {
            count: 1,
            bytes: entry.size,
            cycles: entry.scripts.cycles(),
            fee: u128::from(entry.fee.as_u64()),
        }
    }

    pub(in crate::authority) fn checked_add(self, rhs: Self) -> Option<Self> {
        Some(Self {
            count: self.count.checked_add(rhs.count)?,
            bytes: self.bytes.checked_add(rhs.bytes)?,
            cycles: self.cycles.checked_add(rhs.cycles)?,
            fee: self.fee.checked_add(rhs.fee)?,
        })
    }

    pub(in crate::authority) fn checked_sub(self, rhs: Self) -> Option<Self> {
        Some(Self {
            count: self.count.checked_sub(rhs.count)?,
            bytes: self.bytes.checked_sub(rhs.bytes)?,
            cycles: self.cycles.checked_sub(rhs.cycles)?,
            fee: self.fee.checked_sub(rhs.fee)?,
        })
    }

    pub(in crate::authority) fn fee(self) -> Capacity {
        Capacity::shannons(self.fee.min(u128::from(u64::MAX)) as u64)
    }
}

/// Resource failures that select distinct retry policies have named reasons.
/// Other limits carry diagnostic text; wording never selects control flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FullReason {
    Accepted,
    Pipeline,
    History,
    NoticeOutbox,
    Active,
    Other(&'static str),
}
impl From<&'static str> for FullReason {
    fn from(reason: &'static str) -> Self {
        Self::Other(reason)
    }
}
impl fmt::Display for FullReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Accepted => "accepted pool",
            Self::Pipeline => "pipeline",
            Self::History => "replacement history",
            Self::NoticeOutbox => "notice outbox",
            Self::Active => "active work",
            Self::Other(reason) => reason,
        })
    }
}

/// Expected operation outcomes share one route through the store/service.
/// A structural fault is distinct from input, stale work and resource pressure.
#[derive(Debug, Clone)]
pub(crate) enum Error {
    Stale,
    Full(FullReason),
    Rejected(Reject),
    Closed,
    Fault(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stale => f.write_str("tx-pool observation changed"),
            Self::Full(reason) => write!(f, "tx-pool resource unavailable: {reason}"),
            Self::Rejected(reason) => fmt::Display::fmt(reason, f),
            Self::Closed => f.write_str("tx-pool is closed"),
            Self::Fault(reason) => write!(f, "tx-pool invariant failed: {reason}"),
        }
    }
}
impl std::error::Error for Error {}
impl From<Reject> for Error {
    fn from(value: Reject) -> Self {
        Self::Rejected(value)
    }
}
impl From<crate::compute::ComputeError> for Error {
    fn from(value: crate::compute::ComputeError) -> Self {
        match value {
            crate::compute::ComputeError::Closed => Self::Closed,
            crate::compute::ComputeError::WorkerSpawnFailed => {
                Self::Full("compute worker unavailable".into())
            }
        }
    }
}

/// Network provenance remains the same fact when a remote transaction becomes
/// a proposal and, if its proposal window expires, remote work again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RemoteOrigin {
    pub(super) peer: PeerIndex,
    pub(super) deadline: Instant,
}

/// Origin, retention and computation have different policies. Proposal work
/// retains its remote peer/deadline, but borrows trusted compute headroom and
/// drops the remote cycle declaration; the methods below own those decisions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Source {
    Remote {
        origin: RemoteOrigin,
        cycles: Option<Cycle>,
    },
    Proposal {
        remote: Option<RemoteOrigin>,
    },
    Recovery,
    Local,
}

impl Source {
    /// Proposal priority drops the remote cycle declaration while retaining
    /// the peer and original deadline for a later return to remote policy.
    pub(super) fn promote_remote(self) -> Self {
        match self {
            Self::Remote { origin, .. } => Self::Proposal {
                remote: Some(origin),
            },
            source => source,
        }
    }

    /// An originless proposal has no network work to restore after expiry.
    pub(super) fn after_proposal_window(self) -> Option<Self> {
        match self {
            Self::Proposal {
                remote: Some(origin),
            } => Some(Self::Remote {
                origin,
                cycles: None,
            }),
            Self::Proposal { remote: None } => None,
            source => Some(source),
        }
    }

    pub(super) fn residency_peer(self) -> Option<PeerIndex> {
        match self {
            Self::Remote { origin, .. } => Some(origin.peer),
            Self::Proposal { remote } => remote.map(|origin| origin.peer),
            Self::Recovery | Self::Local => None,
        }
    }

    pub(super) fn compute_peer(self) -> Option<PeerIndex> {
        match self {
            Self::Remote { origin, .. } => Some(origin.peer),
            _ => None,
        }
    }

    pub(super) fn deadline(self) -> Option<Instant> {
        match self {
            Self::Remote { origin, .. } => Some(origin.deadline),
            Self::Proposal { remote } => remote.map(|origin| origin.deadline),
            Self::Recovery | Self::Local => None,
        }
    }

    pub(super) fn declared_cycles(self) -> Option<Cycle> {
        match self {
            Self::Remote { cycles, .. } => cycles,
            _ => None,
        }
    }

    /// Locally recovered work needs a retained producer. Network work can arrive
    /// before its producer, independently of proposal or declared-cycle policy.
    pub(super) fn requires_known_producer(self) -> bool {
        matches!(self, Self::Recovery | Self::Local)
    }

    pub(super) fn priority(self) -> u8 {
        match self {
            Self::Recovery | Self::Local => 0,
            Self::Proposal { .. } => 1,
            Self::Remote { .. } => 2,
        }
    }

    pub(super) fn notice_class(self) -> Class {
        if matches!(self, Self::Remote { .. }) {
            Class::Remote
        } else {
            Class::Trusted
        }
    }

    /// Derive the optional VM CPU-time budget, evaluating `script_groups` only
    /// for remote transactions with declared cycles that actually scale by
    /// script-group count.
    pub(super) fn verification_time_limit_for_groups(
        self,
        config: &ckb_app_config::TxPoolConfig,
        script_groups: impl FnOnce() -> usize,
    ) -> Option<Duration> {
        let cap = config.max_tx_verify_time();
        Some(match self {
            Self::Local | Self::Recovery => return None,
            Self::Remote {
                cycles: Some(cycles),
                ..
            } => crate::verification::calibration::for_workload(cycles, script_groups(), cap),
            Self::Remote { cycles: None, .. } | Self::Proposal { .. } => cap,
        })
    }
}

pub(super) use ckb_proposal_table::ProposalStatus as Status;

pub(super) fn status(snapshot: &Snapshot, proposal: &ProposalShortId) -> Status {
    snapshot.proposals().status(proposal)
}

pub(super) fn hash_key(hash: &Byte32) -> [u8; 32] {
    hash.unpack()
}

pub(super) fn proposal_key(hash: &[u8; 32]) -> [u8; ProposalShortId::TOTAL_SIZE] {
    let mut id = [0u8; ProposalShortId::TOTAL_SIZE];
    id.copy_from_slice(&hash[..ProposalShortId::TOTAL_SIZE]);
    id
}

pub(super) fn matches_weak(expected: &Option<Weak<Entry>>, current: Option<&Arc<Entry>>) -> bool {
    expected.as_ref().map(Weak::as_ptr) == current.map(Arc::as_ptr)
}

/// Minimal off-lock read premises captured during resolution and checked under
/// the single-writer AuthorityState lock before committing an outcome.
///
/// Only producer/owner identity (including absence) and resolution-time spenders
/// need to cross the off-lock boundary; membership, RBF, late parents and
/// eviction read the live AuthorityState directly under one write guard.
#[derive(Clone, Debug, Default)]
pub(in crate::authority) struct Premises {
    owners: FastHashMap<[u8; 32], Option<Weak<Entry>>>,
    spenders: FastHashMap<OutPointKey, Option<[u8; 32]>>,
    has_spent: bool,
}

impl Premises {
    pub(super) fn reserve(&mut self, points: usize) {
        self.owners.reserve(points);
        self.spenders.reserve(points);
    }

    #[inline]
    pub(super) fn has_spent(&self) -> bool {
        self.has_spent
    }

    pub(super) fn owners(&self) -> impl Iterator<Item = (&[u8; 32], &Option<Weak<Entry>>)> {
        self.owners.iter()
    }

    pub(super) fn spenders(&self) -> impl Iterator<Item = (&OutPointKey, &Option<[u8; 32]>)> {
        self.spenders.iter()
    }

    #[cfg(test)]
    pub(super) fn observed_spender(&self, key: &OutPointKey) -> Option<Option<[u8; 32]>> {
        self.spenders.get(key).copied()
    }

    pub(super) fn observe_owner_key(
        &mut self,
        key: [u8; 32],
        entry: Option<&Arc<Entry>>,
    ) -> Result<(), Error> {
        match self.owners.entry(key) {
            std::collections::hash_map::Entry::Occupied(existing) => {
                if !matches_weak(existing.get(), entry) {
                    return Err(Error::Stale);
                }
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(entry.map(Arc::downgrade));
            }
        }
        Ok(())
    }

    pub(in crate::authority) fn observe_owner(
        &mut self,
        hash: &Byte32,
        entry: Option<&Arc<Entry>>,
    ) -> Result<(), Error> {
        self.observe_owner_key(hash_key(hash), entry)
    }

    pub(in crate::authority) fn check_owner(
        &self,
        hash: &Byte32,
        entry: Option<&Arc<Entry>>,
    ) -> Result<(), Error> {
        let key = hash_key(hash);
        if self
            .owners
            .get(&key)
            .is_some_and(|expected| !matches_weak(expected, entry))
        {
            return Err(Error::Stale);
        }
        Ok(())
    }

    pub(super) fn observe_spender_key(
        &mut self,
        key: OutPointKey,
        spender: Option<[u8; 32]>,
    ) -> Result<(), Error> {
        match self.spenders.entry(key) {
            std::collections::hash_map::Entry::Occupied(existing) => {
                if *existing.get() != spender {
                    return Err(Error::Stale);
                }
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                if spender.is_some() {
                    self.has_spent = true;
                }
                slot.insert(spender);
            }
        }
        Ok(())
    }
}

/// Test-only RAII counter tracking live off-lock [`Resolved`] allocations for
/// one [`super::store::Store`] generation so fallback tests can prove heavy
/// payloads never queue unbudgeted across wait boundaries.
#[cfg(test)]
#[derive(Debug)]
pub(super) struct LiveResolvedGuard(Arc<std::sync::atomic::AtomicUsize>);

#[cfg(test)]
impl LiveResolvedGuard {
    pub(super) fn new(counter: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self(Arc::clone(counter))
    }
}

#[cfg(test)]
impl Clone for LiveResolvedGuard {
    fn clone(&self) -> Self {
        Self::new(&self.0)
    }
}

#[cfg(test)]
impl Drop for LiveResolvedGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Resolution retains compact cell content, weak producer observations, and a
/// resident charge computed once in [`Resolved::try_new`] (read in O(1) via
/// [`Resolved::charge`]). The snapshot is held only by bounded active work,
/// never by queued entries.
#[derive(Clone, Debug)]
pub(super) struct Resolved {
    pub(super) transaction: Arc<ResolvedTransaction>,
    pub(super) fee: Capacity,
    pub(super) view: u64,
    pub(super) premises: Premises,
    pub(super) pool_cells: BTreeSet<OutPointKey>,
    charge: Amount,
    #[cfg(test)]
    _live_guard: Option<LiveResolvedGuard>,
}

impl Resolved {
    pub(super) fn try_new(
        transaction: Arc<ResolvedTransaction>,
        fee: Capacity,
        view: u64,
        premises: Premises,
        pool_cells: BTreeSet<OutPointKey>,
        #[cfg(test)] live_guard: Option<LiveResolvedGuard>,
    ) -> Result<Arc<Self>, Error> {
        let charge =
            super::budget::compute_resolved_amount(&transaction.transaction, &transaction)?;
        Ok(Arc::new(Self {
            transaction,
            fee,
            view,
            premises,
            pool_cells,
            charge,
            #[cfg(test)]
            _live_guard: live_guard,
        }))
    }

    pub(super) fn charge(&self) -> Amount {
        self.charge
    }
}

/// Retain the canonical script proof for the lifetime of an accepted owner.
/// A bounded shared cache may evict it before the transaction reaches a block.
#[derive(Clone, Copy, Debug)]
pub(super) enum VerifiedScripts {
    Vm(ScriptVerificationProof),
    #[cfg(any(test, feature = "internal"))]
    Fixture(Cycle),
}

impl VerifiedScripts {
    pub(super) fn cycles(self) -> Cycle {
        match self {
            Self::Vm(proof) => proof.cycles(),
            #[cfg(any(test, feature = "internal"))]
            Self::Fixture(cycles) => cycles,
        }
    }

    pub(super) fn proof(self) -> Option<ScriptVerificationProof> {
        match self {
            Self::Vm(proof) => Some(proof),
            #[cfg(any(test, feature = "internal"))]
            Self::Fixture(_) => None,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Accepted {
    pub(super) resolution: Arc<AcceptedResolution>,
    pub(super) scripts: VerifiedScripts,
    pub(super) fee: Capacity,
    pub(super) size: usize,
    pub(super) timestamp: u64,
    pub(super) parents: BTreeSet<[u8; 32]>,
    pub(super) context_sensitive: bool,
    #[cfg(any(test, feature = "internal"))]
    pub(super) forced_status: Option<Status>,
}

impl Accepted {
    pub(super) fn dep_keys(&self) -> impl Iterator<Item = OutPointKey> + '_ {
        self.resolution.dep_keys()
    }

    pub(super) fn status(&self, transaction: &TransactionView, snapshot: &Snapshot) -> Status {
        self.status_with(|| {
            snapshot
                .proposals()
                .status_reader(transaction.proposal_short_id_reader())
        })
    }

    /// A captured population can share one proposal lookup. Synthetic fixtures
    /// retain the same explicit override at every projection boundary.
    pub(super) fn status_with(&self, canonical: impl FnOnce() -> Status) -> Status {
        #[cfg(any(test, feature = "internal"))]
        if let Some(status) = self.forced_status {
            return status;
        }
        canonical()
    }
}

/// Why a replaced owner can recover, including which availability changes matter.
#[derive(Clone, Debug)]
pub(super) enum RecoveryTriggers {
    /// Every recorded dependency must be available again after replacement.
    BlockedDependencies(BTreeSet<OutPointKey>),
    /// Policy-only eviction retries when any original input becomes available.
    RetryInputs(BTreeSet<OutPointKey>),
}

impl RecoveryTriggers {
    pub(super) fn keys(&self) -> &BTreeSet<OutPointKey> {
        match self {
            Self::BlockedDependencies(keys) | Self::RetryInputs(keys) => keys,
        }
    }

    pub(super) fn is_ready(
        &self,
        mut available: impl FnMut(OutPointKey) -> Result<bool, Error>,
    ) -> Result<bool, Error> {
        let (keys, require_all) = match self {
            Self::BlockedDependencies(keys) => (keys, true),
            Self::RetryInputs(keys) => (keys, false),
        };
        for &key in keys {
            if available(key)? != require_all {
                return Ok(!require_all);
            }
        }
        Ok(require_all)
    }

    /// Creating policy-only history is not a retry reason. A blocked owner
    /// can use that event only if the dependency has no final spender.
    pub(super) fn defer_creation_event(&self, spent: bool) -> bool {
        match self {
            Self::BlockedDependencies(_) => spent,
            Self::RetryInputs(_) => true,
        }
    }
}

/// Projection rules and their independent oracle are indexed under
/// "Changing a rule safely" in docs/MAINTENANCE.md.
#[derive(Clone, Debug)]
pub(super) enum Phase {
    Resolve,
    Verify(Arc<Resolved>),
    Waiting(BTreeSet<OutPointKey>),
    Accepted(Accepted),
    Replaced(RecoveryTriggers),
}

/// Immutable owner fact; every phase or metadata change constructs a fresh Arc.
/// Its exact resource charge is computed once at construction.
#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub(super) transaction: Arc<TransactionView>,
    pub(super) arrival: u64,
    pub(super) source: Source,
    pub(super) phase: Phase,
    charge: Amount,
}

impl Entry {
    pub(super) fn try_new(
        transaction: Arc<TransactionView>,
        arrival: u64,
        source: Source,
        phase: Phase,
    ) -> Result<Arc<Self>, Error> {
        let charge = compute_owner_amount(&transaction, &phase)?;
        Ok(Arc::new(Self {
            transaction,
            arrival,
            source,
            phase,
            charge,
        }))
    }

    pub(super) fn try_with_phase(&self, phase: Phase) -> Result<Arc<Self>, Error> {
        Self::try_new(
            Arc::clone(&self.transaction),
            self.arrival,
            self.source,
            phase,
        )
    }

    /// Construct an accepted successor using a base charge precomputed off-lock,
    /// avoiding repeated cell/byte scans inside `state.write()`.
    pub(super) fn try_with_accepted(
        &self,
        accepted: Accepted,
        base_charge: Amount,
    ) -> Result<Arc<Self>, Error> {
        let charge = finish_accepted_amount(base_charge, accepted.parents.len())?;
        Ok(Arc::new(Self {
            transaction: Arc::clone(&self.transaction),
            arrival: self.arrival,
            source: self.source,
            phase: Phase::Accepted(accepted),
            charge,
        }))
    }

    /// Construct an accepted successor with an updated live pool parent set in
    /// O(1), preserving every other field and its resolved cell charge without
    /// cloning the previous parent set.
    pub(super) fn try_with_parents(&self, parents: BTreeSet<[u8; 32]>) -> Result<Arc<Self>, Error> {
        let accepted = self
            .accepted()
            .ok_or(Error::Fault("parent update requires accepted owner"))?;
        let charge = adjust_parent_charge(self.charge, accepted.parents.len(), parents.len())?;
        let next = Accepted {
            resolution: Arc::clone(&accepted.resolution),
            scripts: accepted.scripts,
            fee: accepted.fee,
            size: accepted.size,
            timestamp: accepted.timestamp,
            parents,
            context_sensitive: accepted.context_sensitive,
            #[cfg(any(test, feature = "internal"))]
            forced_status: accepted.forced_status,
        };
        Ok(Arc::new(Self {
            transaction: Arc::clone(&self.transaction),
            arrival: self.arrival,
            source: self.source,
            phase: Phase::Accepted(next),
            charge,
        }))
    }

    pub(super) fn charge(&self) -> Amount {
        self.charge
    }

    pub(super) fn hash(&self) -> Byte32 {
        self.transaction.hash()
    }

    pub(super) fn hash_bytes(&self) -> [u8; 32] {
        hash_key(self.transaction.hash_ref())
    }

    pub(super) fn proposal(&self) -> ProposalShortId {
        self.transaction.proposal_short_id()
    }

    pub(super) fn accepted(&self) -> Option<&Accepted> {
        match &self.phase {
            Phase::Accepted(entry) => Some(entry),
            _ => None,
        }
    }

    pub(crate) fn resolved_for_template(&self) -> Option<ResolvedTransaction> {
        self.accepted().map(|accepted| {
            accepted
                .resolution
                .to_resolved_transaction(&self.transaction)
        })
    }

    pub(crate) fn template_tx(&self) -> (&TransactionView, Cycle) {
        (
            &self.transaction,
            self.accepted()
                .map_or(0, |accepted| accepted.scripts.cycles()),
        )
    }

    /// Capacity eviction has no blocking conflict. A new submission may
    /// retry under normal ingress limits without waiting for an input change.
    pub(super) fn can_resubmit(&self) -> bool {
        matches!(
            self.phase,
            Phase::Replaced(RecoveryTriggers::RetryInputs(_))
        )
    }

    pub(super) fn preaccepted(&self) -> bool {
        !matches!(self.phase, Phase::Accepted(_) | Phase::Replaced(_))
    }

    /// The retained peer cohort excludes accepted owners and replacement history.
    pub(super) fn preaccepted_peer(&self) -> Option<PeerIndex> {
        self.preaccepted()
            .then(|| self.source.residency_peer())
            .flatten()
    }

    pub(super) fn preaccepted_deadline(&self) -> Option<Instant> {
        self.preaccepted().then(|| self.source.deadline()).flatten()
    }

    pub(super) fn wait_keys(&self) -> Option<&BTreeSet<OutPointKey>> {
        match &self.phase {
            Phase::Waiting(keys) => Some(keys),
            Phase::Replaced(triggers) => Some(triggers.keys()),
            _ => None,
        }
    }

    /// Find the first cell dependency of a live owner that appears in `spent`,
    /// returning a compact `OutPoint` suitable for rejection diagnostics.
    pub(super) fn first_spent(&self, spent: &FastHashSet<OutPointKey>) -> Option<OutPoint> {
        match &self.phase {
            Phase::Accepted(value) => value
                .resolution
                .inputs
                .iter()
                .map(|cell| OutPointKey::from_out_point(&cell.out_point))
                .chain(value.dep_keys())
                .find(|key| spent.contains(key))
                .map(OutPointKey::to_out_point),
            Phase::Replaced(_) => None,
            Phase::Resolve | Phase::Verify(_) | Phase::Waiting(_) => {
                if let Some(key) = self
                    .transaction
                    .input_pts_iter()
                    .chain(self.transaction.cell_deps_iter().map(|dep| dep.out_point()))
                    .map(|point| OutPointKey::from_out_point(&point))
                    .find(|key| spent.contains(key))
                {
                    return Some(key.to_out_point());
                }
                match &self.phase {
                    // Declared inputs and dep-group containers were checked above;
                    // `resolved_cell_deps` covers expanded dep-group members.
                    Phase::Verify(resolved) => resolved
                        .transaction
                        .resolved_cell_deps
                        .iter()
                        .map(|cell| OutPointKey::from_out_point(&cell.out_point))
                        .find(|key| spent.contains(key))
                        .map(OutPointKey::to_out_point),
                    Phase::Waiting(keys) => keys
                        .iter()
                        .copied()
                        .find(|key| spent.contains(key))
                        .map(OutPointKey::to_out_point),
                    _ => None,
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/authority/model.rs"]
mod tests;
