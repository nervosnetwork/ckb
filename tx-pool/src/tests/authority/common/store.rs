//! Layer 1/2 `core::store::Store` and `policy` admission/commit fixtures
//! with zero `Pool` or `Service` runtime coupling.

use super::txs::{config, snapshot_with, tx};
use crate::{
    TxEntry,
    core::{
        entry::{Entry, Error, OutPointKey, Phase, Premises, Resolved, Source, Status, Verified},
        limits::Limits,
        outbox::{Batch, RelayReceiver, TxVerificationResult},
        state::{AuthorityState, LifecycleProposals, OwnerEdit},
        store::{CommitNotice, Store},
    },
    error::Reject,
    policy::membership,
};
use ckb_app_config::TxPoolConfig;
use ckb_snapshot::Snapshot;
use ckb_types::{
    core::{
        Capacity, TransactionView,
        cell::{CellMeta, ResolvedTransaction},
    },
    packed::{Byte32, OutPoint},
};
use ckb_util::Mutex;
use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

pub(crate) fn store_with_config(configuration: &TxPoolConfig) -> Arc<Store> {
    Store::new(crate::test_support::genesis_snapshot(), configuration).unwrap()
}

pub(crate) fn store() -> Arc<Store> {
    store_with_pipeline_limit(
        crate::test_support::genesis_snapshot(),
        &config(),
        64_000_000,
    )
}

/// Exercise resource accounting with controlled fixture residency.
pub(crate) fn store_with_pipeline_limit(
    snapshot: Arc<Snapshot>,
    config: &TxPoolConfig,
    pipeline: usize,
) -> Arc<Store> {
    let runtime_workers = tokio::runtime::Handle::try_current()
        .ok()
        .map(|runtime| runtime.metrics().num_workers());
    let limits = Limits::with_residency_for_runtime(
        config,
        snapshot.consensus(),
        crate::constants::ResidencyLimits {
            accepted: 32_000_000,
            pipeline,
        },
        runtime_workers,
    )
    .expect("fixture residency limits are usable");
    Store::with_limits(snapshot, config, limits).expect("fixture store initializes")
}

pub(crate) fn entry(store: &Store, transaction: TransactionView, source: Source) -> Arc<Entry> {
    Entry::try_new(
        Arc::new(transaction),
        store.next_arrival().unwrap(),
        source,
        Phase::Resolve,
    )
    .unwrap()
}

pub(crate) fn commit_edits(
    store: &Store,
    edits: Vec<OwnerEdit>,
    extra_wakes: Vec<OutPoint>,
) -> Result<Option<Arc<Batch>>, Error> {
    let (_, batch) = store.commit_with(|tx| {
        for edit in &edits {
            let current = tx.state().owner(&edit.hash);
            let matches = match (edit.before_arc(), current) {
                (Some(expected), Some(actual)) => Arc::ptr_eq(expected, actual),
                (None, None) => true,
                _ => false,
            };
            if !matches {
                return Err(Error::Stale);
            }
        }
        let wake_keys = extra_wakes
            .iter()
            .map(OutPointKey::from_out_point)
            .collect();
        tx.commit(edits, wake_keys, CommitNotice::None)
    })?;
    Ok(batch)
}

pub(crate) type OwnerTransition = (Option<Arc<Entry>>, Option<Arc<Entry>>);

pub(crate) fn commit_pairs(
    store: &Store,
    pairs: Vec<OwnerTransition>,
) -> Result<Option<Arc<Batch>>, Error> {
    let mut checks = Vec::with_capacity(pairs.len());
    let mut edits = Vec::with_capacity(pairs.len());
    for (before, after) in pairs {
        let hash = before
            .as_ref()
            .or(after.as_ref())
            .expect("pair must name an owner")
            .hash_bytes();
        checks.push((hash, before.clone()));
        let edit = match (before, after) {
            (Some(old), Some(new)) if Arc::ptr_eq(&old, &new) => None,
            (before, after) => OwnerEdit::from_pair(before, after)?,
        };
        if let Some(edit) = edit {
            edits.push(edit);
        }
    }
    let (_, batch) = store.commit_with(|tx| {
        for (hash, expected) in &checks {
            let matches = match (expected.as_ref(), tx.state().owner(hash)) {
                (Some(expected), Some(actual)) => Arc::ptr_eq(expected, actual),
                (None, None) => true,
                _ => false,
            };
            if !matches {
                return Err(Error::Stale);
            }
        }
        tx.commit(edits, Vec::new(), CommitNotice::None)
    })?;
    Ok(batch)
}

pub(crate) fn insert(store: &Store, entry: Arc<Entry>) {
    commit_edits(store, vec![OwnerEdit::insert(entry)], Vec::new()).unwrap();
}

pub(crate) fn replace(store: &Store, before: Arc<Entry>, phase: Phase) -> Arc<Entry> {
    let hash = before.hash_bytes();
    let after = before.with_phase(phase);
    if before.accepted().is_some() && after.accepted().is_some() {
        assert!(
            !store.state_read().children.contains_key(&hash),
            "test fixture accepted rewrite requires a leaf owner"
        );
        commit_edits(store, vec![OwnerEdit::remove(before)], Vec::new()).unwrap();
        commit_edits(
            store,
            vec![OwnerEdit::insert(Arc::clone(&after))],
            Vec::new(),
        )
        .unwrap();
        return after;
    }
    commit_edits(
        store,
        vec![OwnerEdit::replace(before, Arc::clone(&after)).unwrap()],
        Vec::new(),
    )
    .unwrap();
    after
}

pub(crate) fn lifecycle_proposals_for_state(
    state: &AuthorityState,
    next: &Snapshot,
) -> LifecycleProposals {
    if let Some(iter) = state
        .snapshot
        .proposals()
        .status_changes_raw(next.proposals(), state.usage.accepted.items)
    {
        return LifecycleProposals::Raw(iter.collect());
    }
    let owner_changes = state
        .owners
        .iter()
        .filter_map(|(&hash, entry)| {
            let accepted = entry.accepted()?;
            let before = accepted.status(&entry.transaction, &state.snapshot);
            let after = accepted.status(&entry.transaction, next);
            (before != after).then_some((hash, before, after))
        })
        .collect();
    LifecycleProposals::Owners(owner_changes)
}

pub(crate) fn install_snapshot(
    store: &Store,
    next: Arc<Snapshot>,
    attached_blocks: Vec<Arc<ckb_types::core::BlockView>>,
) -> Result<Option<Arc<Batch>>, Error> {
    let (_, batch) = store.commit_with(|tx| {
        let proposals = lifecycle_proposals_for_state(tx.state(), &next);
        tx.commit_lifecycle(
            &mut Vec::new(),
            &mut Vec::new(),
            CommitNotice::None,
            next,
            &proposals,
            &attached_blocks,
        )
    })?;
    Ok(batch)
}

/// Declarative target-state parameters for direct single-commit test admission.
#[derive(Clone, Copy)]
pub(crate) struct AcceptSpec {
    pub(crate) fee: u64,
    pub(crate) cycles: u64,
    pub(crate) status: Option<Status>,
    pub(crate) size: Option<usize>,
    pub(crate) timestamp: u64,
    pub(crate) source: Source,
}

impl AcceptSpec {
    pub(crate) fn new(fee: u64, cycles: u64) -> Self {
        Self {
            fee,
            cycles,
            status: Some(Status::Pending),
            size: None,
            timestamp: 0,
            source: Source::Local,
        }
    }

    pub(crate) fn status(mut self, status: Status) -> Self {
        self.status = Some(status);
        self
    }

    pub(crate) fn forced(mut self, status: Option<Status>) -> Self {
        self.status = status;
        self
    }

    pub(crate) fn unforced(mut self) -> Self {
        self.status = None;
        self
    }

    pub(crate) fn live(mut self) -> Self {
        self.timestamp = ckb_systemtime::unix_time_as_millis();
        self
    }

    pub(crate) fn size(mut self, size: usize) -> Self {
        self.size = Some(size);
        self
    }

    pub(crate) fn timestamp(mut self, timestamp: u64) -> Self {
        self.timestamp = timestamp;
        self
    }
}

/// Supply cells, fees, cycles, timestamp, size, and optional status override
/// directly on `Verified` without post-commit rewrites.
pub(crate) fn verification_fixture_spec(
    store: &Store,
    candidate: &Entry,
    spec: AcceptSpec,
) -> Verified {
    let mut premises = Premises::default();
    let mut pool_cells = BTreeSet::new();
    let mut resolve_cell = |point: OutPoint, check_spender: bool| {
        if check_spender {
            store.spender(&point, &mut premises).unwrap();
        }
        if store
            .get(&point.tx_hash(), &mut premises)
            .unwrap()
            .is_some_and(|entry| entry.accepted().is_some())
        {
            pool_cells.insert(OutPointKey::from_out_point(&point));
        }
        CellMeta {
            out_point: point,
            ..CellMeta::default()
        }
    };
    let resolved_inputs = candidate
        .transaction
        .input_pts_iter()
        .map(|point| resolve_cell(point, true))
        .collect();
    let resolved = ResolvedTransaction {
        transaction: candidate.transaction.as_ref().clone(),
        resolved_inputs,
        resolved_cell_deps: candidate
            .transaction
            .cell_deps_iter()
            .map(|dep| resolve_cell(dep.out_point(), false))
            .collect(),
        resolved_dep_groups: Vec::new(),
    };
    let size = spec
        .size
        .unwrap_or_else(|| candidate.transaction.data().serialized_size_in_block());
    let projection = TxEntry::new_with_timestamp(
        Arc::new(resolved),
        spec.cycles,
        Capacity::shannons(spec.fee),
        size,
        spec.timestamp,
    );
    crate::runtime::pool::internal::verified_fixture(
        store.snapshot().0,
        &projection,
        Arc::clone(&candidate.transaction),
        premises,
        pool_cells,
        spec.status,
    )
    .unwrap()
}

/// Supply cells, fees and cycles for owner-state tests without running resolution
/// or script verification. Canonical verification tests use real chain cells.
pub(crate) fn verification_fixture(
    store: &Store,
    candidate: &Entry,
    fee: u64,
    cycles: u64,
    status: Status,
) -> Verified {
    verification_fixture_spec(
        store,
        candidate,
        AcceptSpec::new(fee, cycles).status(status),
    )
}

/// Seed accepted ownership with exact target metadata in one single commit.
pub(crate) fn accept_spec(store: &Store, transaction: TransactionView, spec: AcceptSpec) -> Byte32 {
    let arrival = store.next_arrival().unwrap();
    let candidate =
        Entry::try_new(Arc::new(transaction), arrival, spec.source, Phase::Resolve).unwrap();
    let before = store.point(&candidate.hash()).1;
    let verified = verification_fixture_spec(store, &candidate, spec);
    let receipt = membership::PreparedAdmissionInput::new(&candidate, &verified, &config())
        .unwrap()
        .commit(store, before)
        .unwrap();
    assert!(
        receipt.verdict.is_ok(),
        "fixture admission rejected: {:?}",
        receipt.verdict.err()
    );
    candidate.hash()
}

/// Commit admission with synthetic verification; membership policy is production code.
pub(crate) fn commit_admission(
    store: &Store,
    candidate: &Arc<Entry>,
    fee: u64,
    cycles: u64,
    status: Status,
    config: &TxPoolConfig,
) -> Result<(Option<Arc<Batch>>, Option<Reject>), Error> {
    let before = store.point(&candidate.hash()).1;
    let verified = verification_fixture(store, candidate, fee, cycles, status);
    let receipt = membership::PreparedAdmissionInput::new(candidate, &verified, config)?
        .commit(store, before)?;
    Ok((receipt.notice, receipt.verdict.err()))
}

/// Test selector for [`commit_verified`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admission {
    Commit,
    Preview,
    Plug,
}

/// Commit or preview an already-verified candidate in one shot.
pub(crate) fn commit_verified(
    store: &Store,
    candidate: &Arc<Entry>,
    before: Option<Arc<Entry>>,
    verified: &Verified,
    config: &TxPoolConfig,
    admission: Admission,
) -> Result<(Option<Arc<Batch>>, Option<Reject>), Error> {
    let mut prepared = membership::PreparedAdmissionInput::new(candidate, verified, config)?;
    match admission {
        Admission::Commit => {
            let receipt = prepared.commit(store, before)?;
            Ok((receipt.notice, receipt.verdict.err()))
        }
        Admission::Preview => Ok((None, prepared.preview(store, before)?.err())),
        Admission::Plug => {
            let receipt = prepared.plug(store, before)?;
            Ok((receipt.notice, receipt.verdict.err()))
        }
    }
}

/// Preview admission without mutating live pool state or queuing effects.
pub(crate) fn preview_admission(
    store: &Store,
    candidate: &Arc<Entry>,
    fee: u64,
    cycles: u64,
    status: Status,
    config: &TxPoolConfig,
) -> Result<Option<Reject>, Error> {
    let before = store.point(&candidate.hash()).1;
    let verified = verification_fixture(store, candidate, fee, cycles, status);
    let (_, reject) = commit_verified(
        store,
        candidate,
        before,
        &verified,
        config,
        Admission::Preview,
    )?;
    Ok(reject)
}

/// Seed accepted ownership through the real admission and commit paths.
pub(crate) fn accept(
    store: &Store,
    transaction: TransactionView,
    fee: u64,
    cycles: u64,
    status: Status,
) -> Byte32 {
    let candidate = entry(store, transaction, Source::Local);
    let (_, reject) = commit_admission(store, &candidate, fee, cycles, status, &config()).unwrap();
    assert!(reject.is_none(), "fixture admission rejected: {reject:?}");
    candidate.hash()
}

pub(crate) fn delete(store: &Store, entry: Arc<Entry>) -> Result<Option<Arc<Batch>>, Error> {
    commit_edits(store, vec![OwnerEdit::remove(entry)], Vec::new())
}

pub(crate) fn queued(store: &Store, nonce: u32, source: Source, fee: u64) -> Arc<Entry> {
    let owner = entry(store, tx(nonce), source);
    let rtx = Arc::new(ResolvedTransaction {
        transaction: owner.transaction.as_ref().clone(),
        resolved_inputs: vec![],
        resolved_cell_deps: vec![],
        resolved_dep_groups: vec![],
    });
    let resolved = Resolved::try_new(
        rtx,
        Capacity::shannons(fee),
        store.snapshot().0,
        Premises::default(),
        BTreeSet::new(),
        None,
    )
    .unwrap();
    owner.with_phase(Phase::Verify(resolved))
}

pub(crate) fn accepted_hashes(store: &Store) -> BTreeSet<Byte32> {
    store
        .capture_accepted()
        .owners
        .into_iter()
        .map(|entry| entry.hash())
        .collect()
}

pub(crate) fn parents_of(store: &Store, hash: &Byte32) -> BTreeSet<Byte32> {
    store
        .point(hash)
        .1
        .unwrap()
        .accepted()
        .unwrap()
        .parents
        .iter()
        .copied()
        .map(Byte32::new)
        .collect()
}

/// Seed an accepted transaction stamped with the current wall-clock timestamp
/// in one single commit so maintenance expiry tasks treat it as live.
pub(crate) fn accept_live(
    store: &Store,
    transaction: TransactionView,
    fee: u64,
    cycles: u64,
    status: Status,
) -> Byte32 {
    accept_spec(
        store,
        transaction,
        AcceptSpec::new(fee, cycles).status(status).live(),
    )
}

/// Install a new `ProposalView` on the current tip header.
pub(crate) fn install_proposals(store: &Store, proposals: ckb_proposal_table::ProposalView) {
    let (_, base) = store.snapshot();
    install_snapshot(
        store,
        snapshot_with(&base, base.tip_header().clone(), proposals),
        Vec::new(),
    )
    .unwrap();
}

/// Accept a fixture transaction in one commit whose proposal status follows the
/// live `ProposalView` (no forced status override).
pub(crate) fn accept_unforced(
    store: &Store,
    transaction: TransactionView,
    fee: u64,
    cycles: u64,
) -> Byte32 {
    accept_spec(store, transaction, AcceptSpec::new(fee, cycles).unforced())
}

/// Reusable blocking rendezvous primitive shared by callback, commit, and
/// observer pauses. Unblocks any waiting thread on `release()` or drop.
pub(super) struct Gate<T> {
    entered_rx: Mutex<std::sync::mpsc::Receiver<T>>,
    release: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl<T: Send + 'static> Gate<T> {
    pub(super) fn pair() -> (Self, impl Fn(T) + Send + Sync + 'static) {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let wait_release = Arc::clone(&release);
        let gate = Self {
            entered_rx: Mutex::new(entered_rx),
            release,
        };
        let arrive = move |value: T| {
            let _ = entered_tx.send(value);
            let (lock, cond) = &*wait_release;
            let mut open = lock.lock().expect("gate lock");
            while !*open {
                open = cond.wait(open).expect("gate wait");
            }
        };
        (gate, arrive)
    }

    pub(super) fn wait(&self, label: &str) -> T {
        self.entered_rx
            .lock()
            .recv_timeout(Duration::from_secs(5))
            .expect(label)
    }

    pub(super) fn release(&self) {
        let (lock, cond) = &*self.release;
        *lock.lock().expect("gate lock") = true;
        cond.notify_all();
    }
}

impl<T> Drop for Gate<T> {
    fn drop(&mut self) {
        let (lock, cond) = &*self.release;
        *lock.lock().expect("gate lock") = true;
        cond.notify_all();
    }
}

/// RAII pause installed on `Store::before_commit`. Releases and uninstalls on drop.
pub(crate) struct CommitPause {
    store: Arc<Store>,
    gate: Gate<()>,
}

impl CommitPause {
    pub(crate) fn on_hit(store: &Arc<Store>, target_hit: usize) -> Self {
        let (gate, arrive) = Gate::pair();
        let hits = AtomicUsize::new(0);
        *store.before_commit.lock() = Some(Arc::new(move || {
            if hits.fetch_add(1, Ordering::SeqCst) + 1 == target_hit {
                arrive(());
            }
        }));
        Self {
            store: Arc::clone(store),
            gate,
        }
    }

    pub(crate) fn wait(&self) {
        self.gate.wait("commit pause entered");
    }

    pub(crate) fn release(&self) {
        *self.store.before_commit.lock() = None;
        self.gate.release();
    }
}

impl Drop for CommitPause {
    fn drop(&mut self) {
        self.release();
    }
}

/// Drain `receiver` and assert it yields exactly `expected` rejected hashes in order.
pub(crate) fn assert_relayed_rejects(receiver: &RelayReceiver, expected: &[Byte32]) {
    let mut actual = Vec::with_capacity(expected.len());
    while let Some(result) = receiver.try_recv() {
        match result {
            TxVerificationResult::Reject { tx_hash } => actual.push(tx_hash),
            other => panic!("expected Reject relay result, got {other:?}"),
        }
    }
    assert_eq!(actual, expected);
}

pub(crate) fn commit_wake_sync(
    store: &Store,
    cursor: &mut Option<OutPointKey>,
) -> Result<bool, Error> {
    use ckb_types::core::cell::{CellProvider, CellStatus};
    crate::policy::waiting::commit_wake(store, cursor, |snapshot, point| {
        matches!(snapshot.cell(point, false), CellStatus::Live(_))
    })
}

impl Store {
    pub(crate) fn owner_of(&self, hash: &Byte32) -> Option<Arc<Entry>> {
        self.point(hash).1
    }

    pub(crate) fn must_owner(&self, hash: &Byte32) -> Arc<Entry> {
        self.point(hash).1.unwrap()
    }

    pub(crate) fn is_accepted(&self, hash: &Byte32) -> bool {
        self.point(hash)
            .1
            .is_some_and(|entry| entry.accepted().is_some())
    }

    pub(crate) fn accept_pending(&self, tx: TransactionView) -> Byte32 {
        accept(self, tx, 1, 1, Status::Pending)
    }

    pub(crate) fn accept_proposed(&self, tx: TransactionView) -> Byte32 {
        accept(self, tx, 1, 1, Status::Proposed)
    }

    pub(crate) fn accept_fee(&self, tx: TransactionView, fee: u64, status: Status) -> Byte32 {
        accept(self, tx, fee, 1, status)
    }

    pub(crate) fn accept_status(&self, tx: TransactionView, status: Status) -> Byte32 {
        accept(self, tx, 1, 1, status)
    }
}
