//! Synthetic owner-state fixtures; mutations use production Store or membership
//! paths but do not establish canonical VM validity. `entry` constructs an owner,
//! `insert` commits that owner, and `accept` seeds membership using synthetic
//! verification data. Canonical validity needs separate checks with real chain
//! cells and the production verifier.
use super::super::{
    jobs::Verified,
    membership,
    model::{Entry, Error, OutPointKey, Phase, Premises, RemoteOrigin, Resolved, Source, Status},
    notice::{Batch, Endpoints},
    pool::{BackgroundHandles, Pool},
    relay::{RelayDrain, RelayReceiver, RelaySink},
    state::OwnerEdit,
    store::{Store, VerifyObserverHook},
};
use crate::{
    TxEntry,
    callback::Callbacks,
    error::Reject,
    service::{BoundedTransaction, ChainControl, TxVerificationResult},
    test_support::DummyTxPoolNetwork,
};
use ckb_app_config::{BlockAssemblerConfig, TxPoolConfig};
use ckb_async_runtime::Handle;
use ckb_chain_spec::consensus::{Consensus, ConsensusBuilder};
use ckb_fee_estimator::FeeEstimator;
use ckb_jsonrpc_types::ScriptHashType;
use ckb_network::PeerIndex;
use ckb_snapshot::Snapshot;
use ckb_store::{ChainStore, attach_block_cell};
use ckb_test_chain_utils::{
    MockStore, always_success_cell, always_success_consensus, create_always_success_out_point,
};
use ckb_types::{
    U256,
    bytes::Bytes,
    core::{
        BlockBuilder, BlockExt, BlockView, Capacity, FeeRate, TransactionBuilder, TransactionView,
        cell::{CellMeta, ResolvedTransaction},
    },
    h256,
    packed::{Byte32, CellDep, CellInput, CellOutput, OutPoint},
    prelude::*,
    utilities::merkle_mountain_range::ChainRootMMR,
};
use ckb_util::Mutex;
use ckb_verification::cache::init_cache;
use std::{
    collections::{BTreeSet, HashSet},
    future::Future,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Wake, Waker},
    time::{Duration, Instant},
};
use tokio::{
    sync::{RwLock, mpsc},
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

/// Nextest gives each caller its own process and logger. Keep the capture
/// bounded so a diagnostic loop fails instead of hiding unbounded retention.
pub(in crate::authority) fn capture_rejections() -> &'static ckb_util::Mutex<Vec<serde_json::Value>>
{
    use ckb_logger::internal::{LevelFilter, Log, Metadata, Record};
    static RECORDS: std::sync::OnceLock<ckb_util::Mutex<Vec<serde_json::Value>>> =
        std::sync::OnceLock::new();
    struct Capture;
    impl Log for Capture {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            metadata.target() == "ckb_tx_pool::rejection"
        }

        fn log(&self, record: &Record<'_>) {
            if self.enabled(record.metadata()) {
                let value = serde_json::from_str(&record.args().to_string())
                    .expect("rejection diagnostic is valid JSON");
                let mut records = RECORDS.get().unwrap().lock();
                assert!(records.len() < 128, "bounded rejection capture");
                records.push(value);
            }
        }

        fn flush(&self) {}
    }
    let records = RECORDS.get_or_init(|| ckb_util::Mutex::new(Vec::with_capacity(128)));
    ckb_logger::internal::set_logger(&Capture).expect("one logger per isolated test");
    ckb_logger::internal::set_max_level(LevelFilter::Debug);
    records
}

pub(in crate::authority) fn diagnostic_hash(hash: &Byte32) -> String {
    let hash: ckb_types::H256 = hash.unpack();
    format!("{hash:x}")
}

pub(in crate::authority) fn config() -> TxPoolConfig {
    TxPoolConfig {
        min_fee_rate: FeeRate::zero(),
        min_rbf_rate: FeeRate::zero(),
        max_tx_pool_size: 4_000_000,
        max_tx_verify_workers: 2,
        max_ancestors_count: 128,
        ..TxPoolConfig::default()
    }
}

pub(in crate::authority) fn rbf_config() -> TxPoolConfig {
    TxPoolConfig {
        min_rbf_rate: FeeRate::from_u64(1_000),
        ..config()
    }
}

pub(in crate::authority) fn store_with_config(configuration: &TxPoolConfig) -> Arc<Store> {
    Store::new(crate::test_support::genesis_snapshot(), configuration).unwrap()
}

pub(in crate::authority) fn store() -> Arc<Store> {
    store_with_pipeline_limit(
        crate::test_support::genesis_snapshot(),
        &config(),
        64_000_000,
    )
}

/// Exercise resource accounting with controlled fixture residency.
pub(in crate::authority) fn store_with_pipeline_limit(
    snapshot: Arc<Snapshot>,
    config: &TxPoolConfig,
    pipeline: usize,
) -> Arc<Store> {
    let runtime_workers = tokio::runtime::Handle::try_current()
        .ok()
        .map(|runtime| runtime.metrics().num_workers());
    let limits = super::super::budget::Limits::with_residency_for_runtime(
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

pub(in crate::authority) fn tx(nonce: u32) -> TransactionView {
    TransactionBuilder::default().version(nonce).build()
}

pub(in crate::authority) fn output_tx(nonce: u32) -> TransactionView {
    TransactionBuilder::default()
        .version(nonce)
        .output(CellOutput::default())
        .output_data(Bytes::new().pack())
        .build()
}

pub(in crate::authority) fn spend(
    nonce: u32,
    inputs: &[OutPoint],
    deps: &[OutPoint],
) -> TransactionView {
    TransactionBuilder::default()
        .version(nonce)
        .inputs(inputs.iter().cloned().map(|point| CellInput::new(point, 0)))
        .cell_deps(
            deps.iter()
                .cloned()
                .map(|point| CellDep::new_builder().out_point(point).build()),
        )
        .output(CellOutput::default())
        .output_data(Bytes::new().pack())
        .build()
}

pub(in crate::authority) fn out(hash: &Byte32) -> OutPoint {
    OutPoint::new(hash.clone(), 0)
}

pub(in crate::authority) fn fake_out(byte: u8) -> OutPoint {
    OutPoint::new(Byte32::new([byte; 32]), 0)
}

pub(in crate::authority) fn spend_in(nonce: u32, inputs: &[&Byte32]) -> TransactionView {
    let pts: Vec<_> = inputs.iter().map(|h| out(h)).collect();
    spend(nonce, &pts, &[])
}

pub(in crate::authority) fn spend_dep(nonce: u32, deps: &[&Byte32]) -> TransactionView {
    let pts: Vec<_> = deps.iter().map(|h| out(h)).collect();
    spend(nonce, &[], &pts)
}

pub(in crate::authority) fn block_with(
    txs: impl IntoIterator<Item = TransactionView>,
) -> BlockView {
    BlockBuilder::default()
        .transaction(tx(0))
        .transactions(txs)
        .build()
}

pub(in crate::authority) fn entry(
    store: &Store,
    transaction: TransactionView,
    source: Source,
) -> Arc<Entry> {
    Entry::try_new(
        Arc::new(transaction),
        store.next_arrival().unwrap(),
        source,
        Phase::Resolve,
    )
    .unwrap()
}

pub(in crate::authority) fn op_key(point: &OutPoint) -> OutPointKey {
    OutPointKey::from_out_point(point)
}

pub(in crate::authority) fn op_keys(
    points: impl IntoIterator<Item = OutPoint>,
) -> BTreeSet<OutPointKey> {
    points
        .into_iter()
        .map(|p| OutPointKey::from_out_point(&p))
        .collect()
}

pub(in crate::authority) fn commit_edits(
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
        tx.commit(edits, wake_keys, super::super::store::CommitNotice::None)
    })?;
    Ok(batch)
}

pub(in crate::authority) type OwnerTransition = (Option<Arc<Entry>>, Option<Arc<Entry>>);

pub(in crate::authority) fn commit_pairs(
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
        tx.commit(edits, Vec::new(), super::super::store::CommitNotice::None)
    })?;
    Ok(batch)
}

pub(in crate::authority) fn insert(store: &Store, entry: Arc<Entry>) {
    commit_edits(store, vec![OwnerEdit::insert(entry)], Vec::new()).unwrap();
}

pub(in crate::authority) fn replace(store: &Store, before: Arc<Entry>, phase: Phase) -> Arc<Entry> {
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

pub(in crate::authority) fn lifecycle_proposals_for_state(
    state: &crate::authority::state::AuthorityState,
    next: &Snapshot,
) -> super::super::state::LifecycleProposals {
    if let Some(iter) = state
        .snapshot
        .proposals()
        .status_changes_raw(next.proposals(), state.usage.accepted.items)
    {
        return super::super::state::LifecycleProposals::Raw(iter.collect());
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
    super::super::state::LifecycleProposals::Owners(owner_changes)
}

pub(in crate::authority) fn install_snapshot(
    store: &Store,
    next: Arc<Snapshot>,
    attached_blocks: Vec<Arc<ckb_types::core::BlockView>>,
) -> Result<Option<Arc<Batch>>, Error> {
    let (_, batch) = store.commit_with(|tx| {
        let proposals = lifecycle_proposals_for_state(tx.state(), &next);
        tx.commit_lifecycle(
            &mut Vec::new(),
            &mut Vec::new(),
            super::super::store::CommitNotice::None,
            next,
            &proposals,
            &attached_blocks,
        )
    })?;
    Ok(batch)
}

/// Declarative target-state parameters for direct single-commit test admission.
#[derive(Clone, Copy)]
pub(in crate::authority) struct AcceptSpec {
    pub(in crate::authority) fee: u64,
    pub(in crate::authority) cycles: u64,
    pub(in crate::authority) status: Option<Status>,
    pub(in crate::authority) size: Option<usize>,
    pub(in crate::authority) timestamp: u64,
    pub(in crate::authority) source: Source,
}

impl AcceptSpec {
    pub(in crate::authority) fn new(fee: u64, cycles: u64) -> Self {
        Self {
            fee,
            cycles,
            status: Some(Status::Pending),
            size: None,
            timestamp: 0,
            source: Source::Local,
        }
    }

    pub(in crate::authority) fn status(mut self, status: Status) -> Self {
        self.status = Some(status);
        self
    }

    pub(in crate::authority) fn forced(mut self, status: Option<Status>) -> Self {
        self.status = status;
        self
    }

    pub(in crate::authority) fn unforced(mut self) -> Self {
        self.status = None;
        self
    }

    pub(in crate::authority) fn live(mut self) -> Self {
        self.timestamp = ckb_systemtime::unix_time_as_millis();
        self
    }

    pub(in crate::authority) fn size(mut self, size: usize) -> Self {
        self.size = Some(size);
        self
    }

    pub(in crate::authority) fn timestamp(mut self, timestamp: u64) -> Self {
        self.timestamp = timestamp;
        self
    }
}

/// Supply cells, fees, cycles, timestamp, size, and optional status override
/// directly on `Verified` without post-commit rewrites.
pub(in crate::authority) fn verification_fixture_spec(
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
    super::super::pool::internal::verified_fixture(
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
pub(in crate::authority) fn verification_fixture(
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
pub(in crate::authority) fn accept_spec(
    store: &Store,
    transaction: TransactionView,
    spec: AcceptSpec,
) -> Byte32 {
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
pub(in crate::authority) fn commit_admission(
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
pub(in crate::authority) enum Admission {
    Commit,
    Preview,
    Plug,
}

/// Commit or preview an already-verified candidate in one shot.
pub(in crate::authority) fn commit_verified(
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
pub(in crate::authority) fn preview_admission(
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
pub(in crate::authority) fn accept(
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

pub(in crate::authority) fn chain_snapshot() -> Arc<Snapshot> {
    static CHAIN: OnceLock<(MockStore, Arc<Snapshot>)> = OnceLock::new();
    Arc::clone(
        &CHAIN
            .get_or_init(|| chain_store(Arc::new(always_success_consensus())))
            .1,
    )
}

/// A real genesis cell set, also usable by tests that attach and detach blocks.
pub(crate) fn chain_store(consensus: Arc<Consensus>) -> (MockStore, Arc<Snapshot>) {
    let store = MockStore::default();
    let genesis = consensus.genesis_block();
    let epoch_ext = consensus.genesis_epoch_ext().clone();
    {
        let db_txn = store.store().begin_transaction();
        let previous_epoch_hash = epoch_ext.last_block_hash_in_previous_epoch();
        db_txn
            .insert_block(genesis)
            .expect("the fixture stores genesis");
        db_txn
            .attach_block(genesis)
            .expect("the fixture attaches genesis");
        attach_block_cell(&db_txn, genesis).expect("the fixture stores genesis cells");
        db_txn
            .insert_block_epoch_index(&genesis.hash(), &previous_epoch_hash)
            .expect("the fixture stores the epoch index");
        db_txn
            .insert_epoch_ext(&previous_epoch_hash, &epoch_ext)
            .expect("the fixture stores the epoch extension");
        db_txn
            .insert_block_ext(
                &genesis.hash(),
                &BlockExt {
                    received_at: 0,
                    total_difficulty: U256::zero(),
                    total_uncles_count: 0,
                    verified: Some(true),
                    txs_fees: vec![],
                    cycles: None,
                    txs_sizes: None,
                },
            )
            .expect("the fixture stores the block extension");
        let mut mmr = ChainRootMMR::new(0, &db_txn);
        mmr.push(genesis.digest())
            .expect("the fixture appends the genesis digest");
        mmr.commit().expect("the fixture commits the chain root");
        db_txn.commit().expect("the fixture commits genesis");
    }
    let snapshot = Arc::new(Snapshot::new(
        genesis.header(),
        U256::zero(),
        epoch_ext,
        store.store().get_snapshot(),
        Default::default(),
        consensus,
    ));
    (store, snapshot)
}

pub(crate) fn funded_tx(input: OutPoint, output_capacity: u64) -> TransactionView {
    TransactionBuilder::default()
        .input(CellInput::new(input, 0))
        .output(
            CellOutput::new_builder()
                .capacity(Capacity::shannons(output_capacity))
                .lock(always_success_cell().2.clone())
                .build(),
        )
        .output_data(Bytes::new().pack())
        .cell_dep(
            CellDep::new_builder()
                .out_point(create_always_success_out_point())
                .build(),
        )
        .build()
}

pub(crate) fn funded_parent(nonce: u32, capacity: u64) -> TransactionView {
    TransactionBuilder::default()
        .version(nonce)
        .output(
            CellOutput::new_builder()
                .capacity(Capacity::shannons(capacity))
                .lock(always_success_cell().2.clone())
                .build(),
        )
        .output_data(Bytes::new().pack())
        .build()
}

pub(crate) fn template_config(update_interval_millis: u64) -> BlockAssemblerConfig {
    BlockAssemblerConfig {
        code_hash: h256!("0x0"),
        args: Default::default(),
        hash_type: ScriptHashType::Data,
        message: Default::default(),
        use_binary_version_as_message_prefix: true,
        binary_version: "TEST".to_string(),
        update_interval_millis,
        notify: vec![],
        notify_scripts: vec![],
        notify_timeout_millis: 800,
        notify_auth_token: None,
    }
}

pub(crate) fn template_snapshot_with_child(child_timestamp: Option<u64>) -> Arc<Snapshot> {
    template_snapshot_with_consensus(
        child_timestamp,
        Arc::new(ConsensusBuilder::default().build()),
    )
}

pub(in crate::authority) fn template_snapshot_with_consensus(
    child_timestamp: Option<u64>,
    consensus: Arc<Consensus>,
) -> Arc<Snapshot> {
    let (store, base) = chain_store(Arc::clone(&consensus));
    let genesis = consensus.genesis_block();
    let epoch_ext = base.epoch_ext().clone();
    let child = child_timestamp.map(|timestamp| {
        BlockBuilder::default()
            .number(1)
            .parent_hash(genesis.hash())
            .timestamp(timestamp)
            .compact_target(genesis.compact_target())
            .epoch(epoch_ext.number_with_fraction(1))
            .dao(genesis.dao())
            .build()
    });
    if let Some(child) = &child {
        store.insert_block(child, &epoch_ext);
        let db_txn = store.store().begin_transaction();
        // Genesis occupies the first MMR node; append the height-one tip.
        let mut mmr = ChainRootMMR::new(1, &db_txn);
        mmr.push(child.digest())
            .expect("the fixture appends the child digest");
        mmr.commit().expect("the fixture commits the child root");
        db_txn.commit().expect("the fixture commits the child MMR");
        for position in 0..3 {
            assert!(
                store.store().get_header_digest(position).is_some(),
                "the fixture stores child MMR position {position}"
            );
        }
    }
    let tip = child.map_or_else(|| genesis.header(), |child| child.header());
    Arc::new(Snapshot::new(
        tip,
        U256::zero(),
        epoch_ext,
        store.store().get_snapshot(),
        Default::default(),
        consensus,
    ))
}

pub(in crate::authority) fn remote(peer: usize, cycles: u64) -> Source {
    Source::Remote {
        origin: RemoteOrigin {
            peer: PeerIndex::from(peer),
            deadline: Instant::now() + Duration::from_secs(60),
        },
        cycles: Some(cycles),
    }
}

pub(in crate::authority) fn delete(
    store: &Store,
    entry: Arc<Entry>,
) -> Result<Option<Arc<Batch>>, Error> {
    commit_edits(store, vec![OwnerEdit::remove(entry)], Vec::new())
}

pub(in crate::authority) fn queued(
    store: &Store,
    nonce: u32,
    source: Source,
    fee: u64,
) -> Arc<Entry> {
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

pub(in crate::authority) fn accepted_hashes(store: &Store) -> BTreeSet<Byte32> {
    store
        .capture_accepted()
        .owners
        .into_iter()
        .map(|entry| entry.hash())
        .collect()
}

pub(in crate::authority) fn parents_of(store: &Store, hash: &Byte32) -> BTreeSet<Byte32> {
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
pub(in crate::authority) fn accept_live(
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
pub(in crate::authority) fn install_proposals(
    store: &Store,
    proposals: ckb_proposal_table::ProposalView,
) {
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
pub(in crate::authority) fn accept_unforced(
    store: &Store,
    transaction: TransactionView,
    fee: u64,
    cycles: u64,
) -> Byte32 {
    accept_spec(store, transaction, AcceptSpec::new(fee, cycles).unforced())
}

pub(in crate::authority) fn bounded(tx: TransactionView) -> BoundedTransaction {
    BoundedTransaction::try_new(tx).unwrap()
}

pub(crate) async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), future)
        .await
        .expect("bounded event completion")
}

pub(crate) async fn wait_until(mut ready: impl FnMut() -> bool) {
    within(async {
        while !ready() {
            tokio::task::yield_now().await;
        }
    })
    .await;
}

pub(crate) async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    within(tokio::task::spawn_blocking(f)).await.unwrap()
}

pub(in crate::authority) fn endpoints(sink: RelaySink, callbacks: Callbacks) -> Endpoints {
    Endpoints::new(
        Arc::new(DummyTxPoolNetwork),
        sink,
        Arc::new(callbacks),
        None,
        FeeEstimator::new_dummy(),
    )
}

pub(in crate::authority) fn pool_with_store(
    configuration: TxPoolConfig,
    store: Arc<Store>,
) -> (Arc<Pool>, RelaySink, RelayDrain, Handle) {
    let handle = Handle::new(tokio::runtime::Handle::current(), None);
    let (pool, sink, drain) = Pool::with_store(
        configuration,
        store,
        Arc::new(RwLock::new(init_cache())),
        None,
        None,
        FeeEstimator::new_dummy(),
    )
    .unwrap();
    (pool, sink, drain, handle)
}

pub(in crate::authority) fn pool_with_config(
    configuration: TxPoolConfig,
) -> (Arc<Pool>, RelaySink, RelayDrain, Handle) {
    let store = store_with_pipeline_limit(chain_snapshot(), &configuration, 64_000_000);
    pool_with_store(configuration, store)
}

pub(in crate::authority) fn pool_fixture() -> (Arc<Pool>, RelaySink, RelayDrain, Handle) {
    pool_with_config(config())
}

pub(in crate::authority) fn pool_with_pipeline(
    configuration: TxPoolConfig,
    pipeline: usize,
) -> (Arc<Pool>, RelaySink, RelayDrain, Handle) {
    let store = store_with_pipeline_limit(chain_snapshot(), &configuration, pipeline);
    pool_with_store(configuration, store)
}

pub(in crate::authority) fn spawn_publisher(
    pool: &Pool,
    sink: RelaySink,
    callbacks: Callbacks,
) -> JoinHandle<Result<(), Error>> {
    tokio::spawn(
        Arc::clone(&pool.store.outbox).run(endpoints(sink, callbacks), CancellationToken::new()),
    )
}

pub(in crate::authority) type BgHandles = (
    JoinSet<Result<(), Error>>,
    JoinHandle<Result<(), Error>>,
    mpsc::Sender<ChainControl>,
);

pub(in crate::authority) fn start_bg(
    pool: &Arc<Pool>,
    handle: &Handle,
    sink: RelaySink,
    callbacks: Callbacks,
) -> BgHandles {
    let (chain_tx, chain_rx) = mpsc::channel(2);
    let BackgroundHandles {
        workers, publisher, ..
    } = pool.start_background(
        handle,
        endpoints(sink, callbacks),
        chain_rx,
        &CancellationToken::new(),
    );
    (workers, publisher, chain_tx)
}

/// Build a successor `Snapshot` cloning total difficulty, epoch extension, and
/// consensus from `base`, paired with a fresh `MockStore` snapshot and `proposals`.
pub(crate) fn snapshot_with(
    base: &Snapshot,
    tip: ckb_types::core::HeaderView,
    proposals: ckb_proposal_table::ProposalView,
) -> Arc<Snapshot> {
    Arc::new(Snapshot::new(
        tip,
        base.total_difficulty().clone(),
        base.epoch_ext().clone(),
        crate::test_support::empty_store_snapshot(),
        proposals,
        base.cloned_consensus(),
    ))
}

/// Build an always-success consensus whose genesis block includes one funding
/// transaction with `output_count` identical outputs of `output_capacity` shannons.
pub(crate) fn funded_test_genesis(
    output_count: usize,
    output_capacity: u64,
) -> (Arc<Consensus>, Byte32) {
    let (_, _, always_success_script) = always_success_cell();
    let funding_cell = CellOutput::new_builder()
        .capacity(Capacity::shannons(output_capacity))
        .lock(always_success_script.clone())
        .build();
    let mut funding_builder = TransactionBuilder::default();
    for _ in 0..output_count {
        funding_builder = funding_builder
            .output(funding_cell.clone())
            .output_data(Bytes::new().pack());
    }
    let funding_tx = funding_builder.build();
    let funding_hash = funding_tx.hash();
    let genesis = always_success_consensus()
        .genesis_block()
        .as_advanced_builder()
        .transaction(funding_tx)
        .build();
    let consensus = Arc::new(
        ConsensusBuilder::default()
            .genesis_block(genesis)
            .max_block_bytes(2_000_000)
            .max_block_cycles(100_000_000_000)
            .build(),
    );
    (consensus, funding_hash)
}

pub(in crate::authority) async fn shutdown_pool(
    pool: &Pool,
    mut tasks: JoinSet<Result<(), Error>>,
    publisher: JoinHandle<Result<(), Error>>,
) {
    pool.stop();
    within(async {
        while let Some(result) = tasks.join_next().await {
            result.unwrap().unwrap();
        }
    })
    .await;
    pool.close_outbox();
    within(publisher).await.unwrap().unwrap();
    assert!(pool.persistence_eligible());
}

/// Reusable blocking rendezvous primitive shared by callback, commit, and
/// observer pauses. Unblocks any waiting thread on `release()` or drop.
struct Gate<T> {
    entered_rx: Mutex<std::sync::mpsc::Receiver<T>>,
    release: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl<T: Send + 'static> Gate<T> {
    fn pair() -> (Self, impl Fn(T) + Send + Sync + 'static) {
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

    fn wait(&self, label: &str) -> T {
        self.entered_rx
            .lock()
            .recv_timeout(Duration::from_secs(5))
            .expect(label)
    }

    fn release(&self) {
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

/// Deterministic blocking callback gate: signals once entered and blocks until `release()`.
pub(crate) struct CallbackGate(Gate<()>);

impl CallbackGate {
    pub(in crate::authority) fn on_pending(callbacks: &mut Callbacks) -> Self {
        Self::on_pending_when(callbacks, |_| true)
    }

    pub(in crate::authority) fn on_pending_when(
        callbacks: &mut Callbacks,
        pred: impl Fn(&crate::component::entry::TxEntrySnapshot) -> bool + Send + Sync + 'static,
    ) -> Self {
        let (gate, arrive) = Gate::pair();
        callbacks.register_pending(Box::new(move |entry| {
            if pred(entry) {
                arrive(());
            }
        }));
        Self(gate)
    }

    pub(in crate::authority) fn on_reject(callbacks: &mut Callbacks) -> Self {
        let (gate, arrive) = Gate::pair();
        callbacks.register_reject(Box::new(move |_, _| arrive(())));
        Self(gate)
    }

    pub(crate) fn wait_entered(&self) {
        self.0.wait("callback gate entered");
    }

    pub(crate) fn release(&self) {
        self.0.release();
    }
}

/// RAII pause installed on `Store::before_commit`. Releases and uninstalls on drop.
pub(crate) struct CommitPause {
    store: Arc<Store>,
    gate: Gate<()>,
}

impl CommitPause {
    pub(in crate::authority) fn on_hit(store: &Arc<Store>, target_hit: usize) -> Self {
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

    pub(crate) fn first_on_pool(pool: &Pool) -> Self {
        Self::on_hit(&pool.store, 1)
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

/// Enabled `tokio::sync::Notify` probe polled synchronously with `Waker::noop()`.
pub(in crate::authority) struct NotifiedProbe<'a>(
    std::pin::Pin<Box<tokio::sync::futures::Notified<'a>>>,
);

impl<'a> NotifiedProbe<'a> {
    pub(in crate::authority) fn new(notify: &'a tokio::sync::Notify) -> Self {
        let mut fut = Box::pin(notify.notified());
        fut.as_mut().enable();
        Self(fut)
    }

    pub(in crate::authority) fn is_ready(&mut self) -> bool {
        self.0
            .as_mut()
            .poll(&mut std::task::Context::from_waker(Waker::noop()))
            .is_ready()
    }
}

pub(in crate::authority) fn poll_now<F: Future + Unpin>(fut: &mut F) -> std::task::Poll<F::Output> {
    std::pin::Pin::new(fut).poll(&mut std::task::Context::from_waker(Waker::noop()))
}

pub(in crate::authority) fn sync_pool(store: Arc<Store>) -> Arc<Pool> {
    Pool::with_store(
        config(),
        store,
        Arc::new(RwLock::new(init_cache())),
        None,
        None,
        FeeEstimator::new_dummy(),
    )
    .unwrap()
    .0
}

/// Started `TxPoolServiceBuilder` fixture owning its temp dir, controller, pool,
/// relay receiver, and generation task.
pub(crate) struct ServiceHarness {
    pub(crate) _dir: tempfile::TempDir,
    pub(crate) controller: crate::service::TxPoolController,
    pub(crate) pool: Arc<Pool>,
    pub(crate) _relay: crate::service::TxVerificationResultReceiver,
    pub(crate) generation: JoinHandle<()>,
}

impl ServiceHarness {
    pub(crate) async fn start(
        configuration: TxPoolConfig,
        snapshot: Arc<Snapshot>,
        block_assembler: Option<BlockAssemblerConfig>,
    ) -> Self {
        Self::start_with(configuration, snapshot, block_assembler, |_| {}).await
    }

    pub(crate) async fn start_with(
        mut configuration: TxPoolConfig,
        snapshot: Arc<Snapshot>,
        block_assembler: Option<BlockAssemblerConfig>,
        configure: impl FnOnce(&mut crate::service::TxPoolServiceBuilder),
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        if configuration.persisted_data.as_os_str().is_empty() {
            configuration.persisted_data = dir.path().join("pool");
        }
        let handle = Handle::new(tokio::runtime::Handle::current(), None);
        let (mut builder, controller, relay) = crate::service::TxPoolServiceBuilder::new(
            configuration,
            snapshot,
            block_assembler,
            Arc::new(RwLock::new(init_cache())),
            &handle,
            FeeEstimator::new_dummy(),
        )
        .unwrap();
        configure(&mut builder);
        let pool = builder.pool_for_test();
        let generation = builder.start_with_handle(DummyTxPoolNetwork);
        wait_until(|| controller.service_started()).await;
        Self {
            _dir: dir,
            controller,
            pool,
            _relay: relay,
            generation,
        }
    }

    pub(crate) async fn funded(
        output_count: usize,
        output_capacity: u64,
        configuration: TxPoolConfig,
        block_assembler: Option<BlockAssemblerConfig>,
    ) -> (Self, MockStore, Arc<Snapshot>, Byte32) {
        let (consensus, funding_hash) = funded_test_genesis(output_count, output_capacity);
        let (chain, snapshot) = chain_store(consensus);
        let harness = Self::start(configuration, Arc::clone(&snapshot), block_assembler).await;
        (harness, chain, snapshot, funding_hash)
    }

    pub(crate) async fn stop(self) {
        self.controller.stop();
        within(self.generation).await.unwrap();
    }
}

/// Blocking rendezvous installed on a `verify_observer` / `preview_observer` hook.
pub(in crate::authority) struct ObserverRendezvous(Gate<Byte32>);

impl ObserverRendezvous {
    pub(in crate::authority) fn install(
        slot: &Mutex<Option<VerifyObserverHook>>,
        targets: impl IntoIterator<Item = Byte32>,
    ) -> Self {
        let targets: HashSet<Byte32> = targets.into_iter().collect();
        let (gate, arrive) = Gate::pair();
        *slot.lock() = Some(Arc::new(move |hash: &Byte32| {
            if targets.is_empty() || targets.contains(hash) {
                arrive(hash.clone());
            }
        }));
        Self(gate)
    }

    pub(in crate::authority) fn wait_count(&self, count: usize) -> Vec<Byte32> {
        (0..count)
            .map(|_| self.0.wait("observer rendezvous reached"))
            .collect()
    }

    pub(in crate::authority) fn release(&self) {
        self.0.release();
    }
}

/// Reusable `Wake` counter for polling futures deterministically.
#[derive(Default)]
pub(in crate::authority) struct WakeCounter(AtomicUsize);

impl WakeCounter {
    pub(in crate::authority) fn new() -> Arc<Self> {
        Arc::new(Self(AtomicUsize::new(0)))
    }

    pub(in crate::authority) fn wakes(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }

    pub(in crate::authority) fn take(&self) -> usize {
        self.0.swap(0, Ordering::SeqCst)
    }

    pub(in crate::authority) fn waker(self: &Arc<Self>) -> Waker {
        Waker::from(Arc::clone(self))
    }
}

impl Wake for WakeCounter {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// Drain `receiver` and assert it yields exactly `expected` rejected hashes in order.
pub(in crate::authority) fn assert_relayed_rejects(receiver: &RelayReceiver, expected: &[Byte32]) {
    let mut actual = Vec::with_capacity(expected.len());
    while let Some(result) = receiver.try_recv() {
        match result {
            TxVerificationResult::Reject { tx_hash } => actual.push(tx_hash),
            other => panic!("expected Reject relay result, got {other:?}"),
        }
    }
    assert_eq!(actual, expected);
}

pub(in crate::authority) fn arm_once_before_commit(
    pool: &Arc<Pool>,
    f: impl Fn(&Arc<Pool>) + Send + Sync + 'static,
) {
    let weak = Arc::downgrade(pool);
    *pool.store.before_commit.lock() = Some(Arc::new(move || {
        let p = weak.upgrade().unwrap();
        p.store.before_commit.lock().take();
        f(&p);
    }));
}

pub(in crate::authority) fn fund(pool: &Pool, nonce: u32) -> TransactionView {
    let parent = funded_parent(nonce, 20_000_000_000);
    accept_live(&pool.store, parent.clone(), 1, 1, Status::Pending);
    funded_tx(out(&parent.hash()), 19_999_999_000)
}

pub(in crate::authority) fn drain_relay(drain: &RelayDrain) -> Vec<TxVerificationResult> {
    std::iter::from_fn(|| drain.try_recv()).collect()
}

pub(in crate::authority) async fn drain_outbox(pool: &Pool, sink: RelaySink) {
    pool.close_outbox();
    within(
        Arc::clone(&pool.store.outbox)
            .run(endpoints(sink, Callbacks::new()), CancellationToken::new()),
    )
    .await
    .unwrap();
}

pub(in crate::authority) async fn observe(
    pool: &Pool,
    hash: &Byte32,
    check: impl Fn(&Entry) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let changed = pool.store.changed.notified();
            let accepted = pool.store.template_changed.notified();
            let completed = pool.store.budget.active_changed.notified();
            tokio::pin!(changed, accepted, completed);
            changed.as_mut().enable();
            accepted.as_mut().enable();
            if pool.store.point(hash).1.as_deref().is_some_and(&check) {
                break;
            }
            assert!(!pool.is_faulted());
            tokio::select! { _ = changed => {}, _ = accepted => {}, _ = completed => {} }
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "timed out observing {hash:x}: owner={:?}, queued={}, active_empty={}, faulted={}",
            pool.store.point(hash).1.map(|e| e.source),
            pool.store.has_queued_work(),
            pool.store.budget.active_is_empty_for_test(),
            pool.is_faulted(),
        );
    });
}

pub(in crate::authority) async fn observe_absent(pool: &Pool, hash: &Byte32) {
    within(async {
        loop {
            let changed = pool.store.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if pool.store.point(hash).1.is_none() {
                break;
            }
            assert!(!pool.is_faulted());
            changed.await;
        }
    })
    .await;
}

impl Store {
    pub(in crate::authority) fn owner_of(&self, hash: &Byte32) -> Option<Arc<Entry>> {
        self.point(hash).1
    }

    pub(in crate::authority) fn must_owner(&self, hash: &Byte32) -> Arc<Entry> {
        self.point(hash).1.unwrap()
    }

    pub(in crate::authority) fn is_accepted(&self, hash: &Byte32) -> bool {
        self.point(hash)
            .1
            .is_some_and(|entry| entry.accepted().is_some())
    }

    pub(in crate::authority) fn accept_pending(&self, tx: TransactionView) -> Byte32 {
        accept(self, tx, 1, 1, Status::Pending)
    }

    pub(in crate::authority) fn accept_proposed(&self, tx: TransactionView) -> Byte32 {
        accept(self, tx, 1, 1, Status::Proposed)
    }

    pub(in crate::authority) fn accept_fee(
        &self,
        tx: TransactionView,
        fee: u64,
        status: Status,
    ) -> Byte32 {
        accept(self, tx, fee, 1, status)
    }

    pub(in crate::authority) fn accept_status(
        &self,
        tx: TransactionView,
        status: Status,
    ) -> Byte32 {
        accept(self, tx, 1, 1, status)
    }
}

impl Pool {
    pub(in crate::authority) async fn local_ok(
        &self,
        tx: TransactionView,
    ) -> ckb_types::core::tx_pool::EntryCompleted {
        within(self.submit_local(bounded(tx)))
            .await
            .unwrap()
            .unwrap()
    }

    pub(in crate::authority) async fn local_err(&self, tx: TransactionView) -> Reject {
        within(self.submit_local(bounded(tx)))
            .await
            .unwrap()
            .unwrap_err()
    }

    pub(in crate::authority) async fn preview_ok(
        &self,
        tx: TransactionView,
    ) -> ckb_types::core::tx_pool::EntryCompleted {
        within(self.test_accept(bounded(tx)))
            .await
            .unwrap()
            .unwrap()
    }

    pub(in crate::authority) async fn preview_err(&self, tx: TransactionView) -> Reject {
        within(self.test_accept(bounded(tx)))
            .await
            .unwrap()
            .unwrap_err()
    }

    pub(in crate::authority) async fn remote_ok(
        &self,
        tx: TransactionView,
        cycles: ckb_types::core::Cycle,
        peer: usize,
    ) {
        within(self.submit_remote(bounded(tx), cycles, PeerIndex::from(peer)))
            .await
            .unwrap();
    }

    pub(in crate::authority) async fn observe_accepted(&self, hash: &Byte32) {
        observe(self, hash, |entry| entry.accepted().is_some()).await;
    }
}
