//! Immutable owner facts, phase payloads, compact accepted resolution,
//! per-owner resource charges, and off-lock verification outcomes.

mod charge;
mod resolution;

pub(crate) use charge::{Amount, compute_accepted_base_amount, compute_unresolved_amount};
pub(in crate::core) use charge::{
    ENTRY_BYTES, INDEX_SLOT_BYTES, PIPELINE_ITEM_BASE_BYTES, adjust_parent_charge,
    compute_owner_amount, compute_resolved_amount, finish_accepted_amount,
};
pub(in crate::core) use resolution::ACCEPTED_ENTRY_INDEX_BASE_CHARGE;
pub(crate) use resolution::{AcceptedResolution, materialize_pool_cell};

use crate::error::Reject;
pub(crate) use crate::util::OutPointKey;
use crate::util::{FastHashMap, FastHashSet};
use ckb_chain_spec::consensus::Consensus;
use ckb_network::PeerIndex;
use ckb_snapshot::Snapshot;
use ckb_types::{
    core::{Capacity, Cycle, TransactionView, cell::ResolvedTransaction},
    packed::{Byte32, OutPoint, ProposalShortId},
    prelude::Unpack,
};
use ckb_verification::{
    CellDataProvider, ContextualTransactionVerifier, EpochProvider, ExtensionProvider,
    HeaderFieldsProvider, HeaderProvider, TxVerifyEnv,
    cache::{ScriptVerificationProof, TxVerificationCacheKey},
};
use std::{
    collections::BTreeSet,
    fmt,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

/// Inclusive causal-closure resource totals for an accepted transaction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Aggregate {
    pub(crate) count: usize,
    pub(crate) bytes: usize,
    pub(crate) cycles: u64,
    pub(crate) fee: u128,
}

/// Both neighborhoods include the accepted owner itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct NeighborhoodTotals {
    pub(crate) ancestors: Aggregate,
    pub(crate) descendants: Aggregate,
}

impl Aggregate {
    pub(crate) fn one(entry: &Accepted) -> Self {
        Self {
            count: 1,
            bytes: entry.size,
            cycles: entry.scripts.cycles(),
            fee: u128::from(entry.fee.as_u64()),
        }
    }

    pub(crate) fn checked_add(self, rhs: Self) -> Option<Self> {
        Some(Self {
            count: self.count.checked_add(rhs.count)?,
            bytes: self.bytes.checked_add(rhs.bytes)?,
            cycles: self.cycles.checked_add(rhs.cycles)?,
            fee: self.fee.checked_add(rhs.fee)?,
        })
    }

    pub(crate) fn checked_sub(self, rhs: Self) -> Option<Self> {
        Some(Self {
            count: self.count.checked_sub(rhs.count)?,
            bytes: self.bytes.checked_sub(rhs.bytes)?,
            cycles: self.cycles.checked_sub(rhs.cycles)?,
            fee: self.fee.checked_sub(rhs.fee)?,
        })
    }

    pub(crate) fn fee(self) -> Capacity {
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

/// Network provenance remains the same fact when a remote transaction becomes
/// a proposal and, if its proposal window expires, remote work again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RemoteOrigin {
    pub(crate) peer: PeerIndex,
    pub(crate) deadline: Instant,
}

/// Origin, retention and computation have different policies. Proposal work
/// retains its remote peer/deadline, but borrows trusted compute headroom and
/// drops the remote cycle declaration; consumers derive notification class and
/// verification time budgets from these pure provenance facts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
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
    pub(crate) fn promote_remote(self) -> Self {
        match self {
            Self::Remote { origin, .. } => Self::Proposal {
                remote: Some(origin),
            },
            source => source,
        }
    }

    /// An originless proposal has no network work to restore after expiry.
    pub(crate) fn after_proposal_window(self) -> Option<Self> {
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

    pub(crate) fn residency_peer(self) -> Option<PeerIndex> {
        match self {
            Self::Remote { origin, .. } => Some(origin.peer),
            Self::Proposal { remote } => remote.map(|origin| origin.peer),
            Self::Recovery | Self::Local => None,
        }
    }

    pub(crate) fn compute_peer(self) -> Option<PeerIndex> {
        match self {
            Self::Remote { origin, .. } => Some(origin.peer),
            _ => None,
        }
    }

    pub(crate) fn deadline(self) -> Option<Instant> {
        match self {
            Self::Remote { origin, .. } => Some(origin.deadline),
            Self::Proposal { remote } => remote.map(|origin| origin.deadline),
            Self::Recovery | Self::Local => None,
        }
    }

    pub(crate) fn declared_cycles(self) -> Option<Cycle> {
        match self {
            Self::Remote { cycles, .. } => cycles,
            _ => None,
        }
    }

    /// Locally recovered work needs a retained producer. Network work can arrive
    /// before its producer, independently of proposal or declared-cycle policy.
    pub(crate) fn requires_known_producer(self) -> bool {
        matches!(self, Self::Recovery | Self::Local)
    }

    pub(in crate::core) fn priority(self) -> u8 {
        match self {
            Self::Recovery | Self::Local => 0,
            Self::Proposal { .. } => 1,
            Self::Remote { .. } => 2,
        }
    }
}

pub(crate) use ckb_proposal_table::ProposalStatus as Status;

pub(crate) fn status(snapshot: &Snapshot, proposal: &ProposalShortId) -> Status {
    snapshot.proposals().status(proposal)
}

pub(crate) fn hash_key(hash: &Byte32) -> [u8; 32] {
    hash.unpack()
}

pub(crate) fn proposal_key(hash: &[u8; 32]) -> [u8; ProposalShortId::TOTAL_SIZE] {
    let mut id = [0u8; ProposalShortId::TOTAL_SIZE];
    id.copy_from_slice(&hash[..ProposalShortId::TOTAL_SIZE]);
    id
}

pub(in crate::core) fn matches_weak(
    expected: &Option<Weak<Entry>>,
    current: Option<&Arc<Entry>>,
) -> bool {
    expected.as_ref().map(Weak::as_ptr) == current.map(Arc::as_ptr)
}

/// Derive the canonical contextual verification environment for `status` at `snapshot`.
pub(crate) fn verify_env(status: Status, snapshot: &Snapshot) -> TxVerifyEnv {
    let tip = snapshot.tip_header();
    let closest = snapshot.consensus().tx_proposal_window().closest();
    // The oldest proposal in Gap can enter Proposed at the next tip.
    // A proposal cannot predate block one, even in a long custom window.
    let age = match status {
        Status::Pending => return TxVerifyEnv::new_submit(tip),
        Status::Gap => closest
            .saturating_sub(2)
            .min(tip.number().saturating_sub(1)),
        Status::Proposed => closest.saturating_sub(1),
    };
    TxVerifyEnv::new_proposed(tip, age)
}

/// Minimal off-lock read premises captured during resolution and checked under
/// the single-writer AuthorityState lock before committing an outcome.
///
/// Only producer/owner identity (including absence) and resolution-time spenders
/// need to cross the off-lock boundary; membership, RBF, late parents and
/// eviction read the live AuthorityState directly under one write guard.
#[derive(Clone, Debug, Default)]
pub(crate) struct Premises {
    owners: FastHashMap<[u8; 32], Option<Weak<Entry>>>,
    spenders: FastHashMap<OutPointKey, Option<[u8; 32]>>,
    has_spent: bool,
}

impl Premises {
    pub(in crate::core) fn reserve(&mut self, points: usize) {
        self.owners.reserve(points);
        self.spenders.reserve(points);
    }

    #[inline]
    pub(crate) fn has_spent(&self) -> bool {
        self.has_spent
    }

    pub(in crate::core) fn owners(
        &self,
    ) -> impl Iterator<Item = (&[u8; 32], &Option<Weak<Entry>>)> {
        self.owners.iter()
    }

    pub(in crate::core) fn spenders(
        &self,
    ) -> impl Iterator<Item = (&OutPointKey, &Option<[u8; 32]>)> {
        self.spenders.iter()
    }

    #[cfg(test)]
    pub(crate) fn observed_spender(&self, key: &OutPointKey) -> Option<Option<[u8; 32]>> {
        self.spenders.get(key).copied()
    }

    pub(in crate::core) fn observe_owner_key(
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

    pub(crate) fn observe_owner(
        &mut self,
        hash: &Byte32,
        entry: Option<&Arc<Entry>>,
    ) -> Result<(), Error> {
        self.observe_owner_key(hash_key(hash), entry)
    }

    pub(crate) fn check_owner(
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

    pub(in crate::core) fn observe_spender_key(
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
/// one store generation so fallback tests can prove heavy payloads never queue
/// unbudgeted across wait boundaries.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct LiveResolvedGuard(Arc<std::sync::atomic::AtomicUsize>);

#[cfg(test)]
impl LiveResolvedGuard {
    pub(in crate::core) fn new(counter: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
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
pub(crate) struct Resolved {
    pub(crate) transaction: Arc<ResolvedTransaction>,
    pub(crate) fee: Capacity,
    pub(crate) view: u64,
    pub(crate) premises: Premises,
    pub(crate) pool_cells: BTreeSet<OutPointKey>,
    charge: Amount,
    #[cfg(test)]
    _live_guard: Option<LiveResolvedGuard>,
}

impl Resolved {
    pub(crate) fn try_new(
        transaction: Arc<ResolvedTransaction>,
        fee: Capacity,
        view: u64,
        premises: Premises,
        pool_cells: BTreeSet<OutPointKey>,
        #[cfg(test)] live_guard: Option<LiveResolvedGuard>,
    ) -> Result<Arc<Self>, Error> {
        let charge = compute_resolved_amount(&transaction.transaction, &transaction)?;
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

    pub(crate) fn charge(&self) -> Amount {
        self.charge
    }
}

/// Off-lock resolution outcome consumed by ingress policy.
pub(crate) enum Resolution {
    Ready(Arc<Resolved>),
    Waiting(BTreeSet<OutPointKey>, Premises),
    Rejected(Reject, Premises),
}

/// Sealed post-verification outcome.
///
/// Only canonical contextual/VM verification supplying a matching opaque
/// [`ScriptVerificationProof`] from `ckb-verification` (or internal test
/// fixtures) may construct a [`Verified`] value.
#[derive(Clone)]
pub(crate) struct Verified {
    resolved: Arc<Resolved>,
    scripts: VerifiedScripts,
    timestamp: u64,
    spent_cpu: Duration,
    #[cfg(any(test, feature = "internal"))]
    fixture: Option<(Option<Status>, usize)>,
}

/// Sealed binding between one `Arc<Resolved>` and its canonical
/// [`ContextualTransactionVerifier`] cache key.
///
/// Computes `TxVerificationCacheKey::from_resolved` once inside verifier
/// construction and retains the exact bound identity so cache lookup, VM
/// execution, and [`Verified`] construction share one unforgeable binding
/// without recomputing cell-origin hashes.
pub(crate) struct VerificationContext {
    resolved: Arc<Resolved>,
    expected_key: TxVerificationCacheKey,
}

impl VerificationContext {
    /// Construct a canonical [`ContextualTransactionVerifier`] for `resolved`
    /// and bind its full semantic identity (`witness_hash`, `script_rules`, and
    /// visible `cell_origins`) in one pass.
    pub(crate) fn bind<DL>(
        resolved: Arc<Resolved>,
        consensus: Arc<Consensus>,
        data_loader: DL,
        tx_env: Arc<TxVerifyEnv>,
    ) -> (Self, ContextualTransactionVerifier<DL>)
    where
        DL: CellDataProvider
            + HeaderProvider
            + ExtensionProvider
            + HeaderFieldsProvider
            + EpochProvider
            + Send
            + Sync
            + Clone
            + 'static,
    {
        let verifier = ContextualTransactionVerifier::new(
            Arc::clone(&resolved.transaction),
            consensus,
            data_loader,
            tx_env,
        );
        let expected_key = *verifier.cache_key();
        (
            Self {
                resolved,
                expected_key,
            },
            verifier,
        )
    }

    pub(crate) fn resolved(&self) -> &Arc<Resolved> {
        &self.resolved
    }

    /// Seal a canonical [`ScriptVerificationProof`] against this pre-bound
    /// verification identity.
    pub(crate) fn seal(
        self,
        proof: ScriptVerificationProof,
        timestamp: u64,
        spent_cpu: Duration,
    ) -> Result<Verified, Error> {
        if proof.key() != self.expected_key {
            return Err(Error::Fault("verified proof identity mismatch"));
        }
        Ok(Verified {
            resolved: self.resolved,
            scripts: VerifiedScripts::Vm(proof),
            timestamp,
            spent_cpu,
            #[cfg(any(test, feature = "internal"))]
            fixture: None,
        })
    }
}

impl Verified {
    #[cfg(any(test, feature = "internal"))]
    pub(in crate::core) fn from_fixture(
        resolved: Arc<Resolved>,
        cycles: u64,
        timestamp: u64,
        forced_status: Option<Status>,
        size: usize,
    ) -> Self {
        Self {
            resolved,
            scripts: VerifiedScripts::Fixture(cycles),
            timestamp,
            spent_cpu: Duration::ZERO,
            fixture: Some((forced_status, size)),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_spent_cpu(mut self, spent_cpu: Duration) -> Self {
        self.spent_cpu = spent_cpu;
        self
    }

    pub(crate) fn resolved(&self) -> &Arc<Resolved> {
        &self.resolved
    }

    pub(crate) fn cycles(&self) -> u64 {
        self.scripts.cycles()
    }

    pub(crate) fn scripts(&self) -> VerifiedScripts {
        self.scripts
    }

    pub(crate) fn spent_cpu(&self) -> Duration {
        self.spent_cpu
    }

    #[cfg(any(test, feature = "internal"))]
    pub(crate) fn forced_status(&self) -> Option<Status> {
        self.fixture.and_then(|(status, _)| status)
    }

    pub(crate) fn serialized_size(&self) -> usize {
        #[cfg(any(test, feature = "internal"))]
        if let Some((_, size)) = self.fixture {
            return size;
        }
        self.resolved
            .transaction
            .transaction
            .data()
            .serialized_size_in_block()
    }

    pub(crate) fn timestamp(&self) -> u64 {
        self.timestamp
    }
}

/// Retain the canonical script proof for the lifetime of an accepted owner.
/// A bounded shared cache may evict it before the transaction reaches a block.
#[derive(Clone, Copy, Debug)]
pub(crate) enum VerifiedScripts {
    Vm(ScriptVerificationProof),
    #[cfg(any(test, feature = "internal"))]
    Fixture(Cycle),
}

impl VerifiedScripts {
    pub(crate) fn cycles(self) -> Cycle {
        match self {
            Self::Vm(proof) => proof.cycles(),
            #[cfg(any(test, feature = "internal"))]
            Self::Fixture(cycles) => cycles,
        }
    }

    pub(crate) fn proof(self) -> Option<ScriptVerificationProof> {
        match self {
            Self::Vm(proof) => Some(proof),
            #[cfg(any(test, feature = "internal"))]
            Self::Fixture(_) => None,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Accepted {
    pub(crate) resolution: Arc<AcceptedResolution>,
    pub(crate) scripts: VerifiedScripts,
    pub(crate) fee: Capacity,
    pub(crate) size: usize,
    pub(crate) timestamp: u64,
    pub(crate) parents: BTreeSet<[u8; 32]>,
    pub(crate) context_sensitive: bool,
    #[cfg(any(test, feature = "internal"))]
    pub(crate) forced_status: Option<Status>,
}

impl Accepted {
    pub(crate) fn dep_keys(&self) -> impl Iterator<Item = OutPointKey> + '_ {
        self.resolution.dep_keys()
    }

    pub(crate) fn status(&self, transaction: &TransactionView, snapshot: &Snapshot) -> Status {
        self.status_with(|| {
            snapshot
                .proposals()
                .status_reader(transaction.proposal_short_id_reader())
        })
    }

    /// A captured population can share one proposal lookup. Synthetic fixtures
    /// retain the same explicit override at every projection boundary.
    pub(crate) fn status_with(&self, canonical: impl FnOnce() -> Status) -> Status {
        #[cfg(any(test, feature = "internal"))]
        if let Some(status) = self.forced_status {
            return status;
        }
        canonical()
    }
}

/// Why a replaced owner can recover, including which availability changes matter.
#[derive(Clone, Debug)]
pub(crate) enum RecoveryTriggers {
    /// Every recorded dependency must be available again after replacement.
    BlockedDependencies(BTreeSet<OutPointKey>),
    /// Policy-only eviction retries when any original input becomes available.
    RetryInputs(BTreeSet<OutPointKey>),
}

impl RecoveryTriggers {
    pub(crate) fn keys(&self) -> &BTreeSet<OutPointKey> {
        match self {
            Self::BlockedDependencies(keys) | Self::RetryInputs(keys) => keys,
        }
    }

    pub(crate) fn is_ready(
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
    pub(in crate::core) fn defer_creation_event(&self, spent: bool) -> bool {
        match self {
            Self::BlockedDependencies(_) => spent,
            Self::RetryInputs(_) => true,
        }
    }
}

/// Projection rules and their independent oracle are indexed under
/// "Changing a rule safely" in docs/MAINTENANCE.md.
#[derive(Clone, Debug)]
pub(crate) enum Phase {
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
    pub(crate) transaction: Arc<TransactionView>,
    pub(crate) arrival: u64,
    pub(crate) source: Source,
    pub(crate) phase: Phase,
    charge: Amount,
}

impl Entry {
    pub(crate) fn try_new(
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

    pub(crate) fn try_with_phase(&self, phase: Phase) -> Result<Arc<Self>, Error> {
        Self::try_new(
            Arc::clone(&self.transaction),
            self.arrival,
            self.source,
            phase,
        )
    }

    /// Construct an accepted successor using a base charge precomputed off-lock,
    /// avoiding repeated cell/byte scans inside `state.write()`.
    pub(crate) fn try_with_accepted(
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
    pub(in crate::core) fn try_with_parents(
        &self,
        parents: BTreeSet<[u8; 32]>,
    ) -> Result<Arc<Self>, Error> {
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

    pub(crate) fn charge(&self) -> Amount {
        self.charge
    }

    pub(crate) fn hash(&self) -> Byte32 {
        self.transaction.hash()
    }

    pub(crate) fn hash_bytes(&self) -> [u8; 32] {
        hash_key(self.transaction.hash_ref())
    }

    pub(crate) fn proposal(&self) -> ProposalShortId {
        self.transaction.proposal_short_id()
    }

    pub(crate) fn accepted(&self) -> Option<&Accepted> {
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
    pub(crate) fn can_resubmit(&self) -> bool {
        matches!(
            self.phase,
            Phase::Replaced(RecoveryTriggers::RetryInputs(_))
        )
    }

    pub(crate) fn preaccepted(&self) -> bool {
        !matches!(self.phase, Phase::Accepted(_) | Phase::Replaced(_))
    }

    /// A trusted missing input can wait only for a known, not-yet-accepted
    /// producer with that exact output index.
    pub(crate) fn can_produce_pending(&self, key: OutPointKey) -> bool {
        self.preaccepted() && (key.index() as usize) < self.transaction.outputs().len()
    }

    /// The retained peer cohort excludes accepted owners and replacement history.
    pub(crate) fn preaccepted_peer(&self) -> Option<PeerIndex> {
        self.preaccepted()
            .then(|| self.source.residency_peer())
            .flatten()
    }

    pub(in crate::core) fn preaccepted_deadline(&self) -> Option<Instant> {
        self.preaccepted().then(|| self.source.deadline()).flatten()
    }

    pub(crate) fn wait_keys(&self) -> Option<&BTreeSet<OutPointKey>> {
        match &self.phase {
            Phase::Waiting(keys) => Some(keys),
            Phase::Replaced(triggers) => Some(triggers.keys()),
            _ => None,
        }
    }

    /// Find the first cell dependency of a live owner that appears in `spent`,
    /// returning a compact `OutPoint` suitable for rejection diagnostics.
    pub(crate) fn first_spent(&self, spent: &FastHashSet<OutPointKey>) -> Option<OutPoint> {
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

#[cfg(any(test, feature = "internal"))]
#[path = "../../tests/authority/entry_fixture.rs"]
pub(crate) mod fixture;

#[cfg(test)]
#[path = "../../tests/authority/model.rs"]
mod tests;
