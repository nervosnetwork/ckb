//! Synthetic owner-state fixtures; mutations use production Store or membership
//! paths but do not establish canonical VM validity. `entry` constructs an owner,
//! `insert` commits that owner, and `accept` seeds membership using synthetic
//! verification data. Canonical validity needs separate checks with real chain
//! cells and the production verifier.
use super::super::{
    jobs::{self, Verified},
    membership::{self, Admission},
    model::{Entry, Error, OutPointKey, Phase, Premises, RemoteOrigin, Resolved, Source, Status},
    notice::{Batch, Class, Endpoints},
    relay::{RelayDrain, RelayReceiver, RelaySink},
    service::{BackgroundHandles, Pool},
    state::OwnerEdit,
    store::{Store, VerifyObserverHook},
};
use crate::{
    TxEntry,
    callback::Callbacks,
    error::Reject,
    network::DummyTxPoolNetwork,
    service::{BoundedTransaction, ChainControl, TxVerificationResult},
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
        BlockBuilder, BlockExt, Capacity, FeeRate, TransactionBuilder, TransactionView,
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
        Arc,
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

pub(in crate::authority) fn commit_edits(
    store: &Store,
    edits: Vec<OwnerEdit>,
    extra_wakes: Vec<OutPoint>,
) -> Result<Option<Arc<Batch>>, Error> {
    let (_, batch) = store.commit_with(|tx| {
        for edit in &edits {
            let current = tx.state.owner(&edit.hash);
            let matches = match (&edit.before, current) {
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
        tx.commit_edits(edits, wake_keys, Vec::new(), Class::Trusted)
    })?;
    Ok(batch)
}

pub(in crate::authority) type OwnerTransition = (Option<Arc<Entry>>, Option<Arc<Entry>>);

pub(in crate::authority) fn commit_pairs(
    store: &Store,
    pairs: Vec<OwnerTransition>,
) -> Result<Option<Arc<Batch>>, Error> {
    let edits = pairs
        .into_iter()
        .map(|(before, after)| {
            let hash = before
                .as_ref()
                .or(after.as_ref())
                .expect("pair must name an owner")
                .hash_bytes();
            OwnerEdit::new(hash, before, after)
        })
        .collect();
    commit_edits(store, edits, Vec::new())
}

pub(in crate::authority) fn insert(store: &Store, entry: Arc<Entry>) {
    commit_edits(
        store,
        vec![OwnerEdit::insert(entry.hash_bytes(), entry)],
        Vec::new(),
    )
    .unwrap();
}

pub(in crate::authority) fn replace(store: &Store, before: Arc<Entry>, phase: Phase) -> Arc<Entry> {
    let after = before.with_phase(phase);
    commit_edits(
        store,
        vec![OwnerEdit::new(
            before.hash_bytes(),
            Some(before),
            Some(Arc::clone(&after)),
        )],
        Vec::new(),
    )
    .unwrap();
    after
}

pub(in crate::authority) fn install_snapshot(
    store: &Store,
    next: Arc<Snapshot>,
    attached_blocks: Vec<Arc<ckb_types::core::BlockView>>,
) -> Result<Option<Arc<Batch>>, Error> {
    let (_, batch) = store.commit_with(|tx| {
        let proposals: Option<Vec<_>> = tx
            .state
            .snapshot
            .proposals()
            .status_changes_raw(next.proposals(), tx.state.usage.accepted.items)
            .map(Iterator::collect);
        tx.apply_lifecycle(next, proposals.as_deref(), &attached_blocks);
        Ok(())
    })?;
    Ok(batch)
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
            pool_cells.insert(point.clone());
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
    let size = candidate.transaction.data().serialized_size_in_block();
    let projection =
        TxEntry::new_with_timestamp(Arc::new(resolved), cycles, Capacity::shannons(fee), size, 0);
    jobs::fixture(
        store.snapshot().0,
        &projection,
        Arc::clone(&candidate.transaction),
        premises,
        pool_cells,
        status,
    )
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
    membership::commit_admission(
        store,
        candidate,
        before,
        &verified,
        config,
        Admission::Commit,
    )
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
    let (_, reject) = membership::commit_admission(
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
    chain_store(Arc::new(always_success_consensus())).1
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
    commit_edits(
        store,
        vec![OwnerEdit::remove(entry.hash_bytes(), entry)],
        Vec::new(),
    )
}

pub(in crate::authority) fn queued(
    store: &Store,
    nonce: u32,
    source: Source,
    fee: u64,
) -> Arc<Entry> {
    let owner = entry(store, tx(nonce), source);
    owner.with_phase(Phase::Verify(Arc::new(Resolved {
        transaction: Arc::new(ResolvedTransaction {
            transaction: owner.transaction.as_ref().clone(),
            resolved_inputs: vec![],
            resolved_cell_deps: vec![],
            resolved_dep_groups: vec![],
        }),
        fee: Capacity::shannons(fee),
        view: store.snapshot().0,
        premises: Premises::default(),
        pool_cells: BTreeSet::new(),
    })))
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

/// Seed an accepted transaction stamped with the current wall-clock timestamp so
/// maintenance expiry tasks treat it as live.
pub(in crate::authority) fn accept_live(
    store: &Store,
    transaction: TransactionView,
    fee: u64,
    cycles: u64,
    status: Status,
) -> Byte32 {
    let hash = accept(store, transaction, fee, cycles, status);
    let owner = store.point(&hash).1.unwrap();
    let mut accepted = owner.accepted().unwrap().clone();
    accepted.timestamp = ckb_systemtime::unix_time_as_millis();
    replace(store, owner, Phase::Accepted(accepted));
    hash
}

/// Clear `forced_status` on an accepted fixture so its phase follows the live `ProposalView`.
pub(in crate::authority) fn clear_forced_status(store: &Store, hash: &Byte32) -> Arc<Entry> {
    let owner = store.point(hash).1.unwrap();
    let mut accepted = owner.accepted().unwrap().clone();
    accepted.forced_status = None;
    replace(store, owner, Phase::Accepted(accepted))
}

/// Accept a fixture transaction whose proposal status follows the live `ProposalView`.
pub(in crate::authority) fn accept_unforced(
    store: &Store,
    transaction: TransactionView,
    fee: u64,
    cycles: u64,
) -> Byte32 {
    let hash = accept(store, transaction, fee, cycles, Status::Pending);
    clear_forced_status(store, &hash);
    hash
}

pub(in crate::authority) fn bounded(tx: TransactionView) -> BoundedTransaction {
    BoundedTransaction::try_new(tx).unwrap()
}

pub(in crate::authority) async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), future)
        .await
        .expect("bounded event completion")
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
        MockStore::default().store().get_snapshot(),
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

/// Deterministic blocking callback gate: signals once entered and blocks until `release()`.
pub(in crate::authority) struct CallbackGate {
    entered_rx: Mutex<std::sync::mpsc::Receiver<()>>,
    release_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

impl CallbackGate {
    fn channel_pair() -> (
        Self,
        std::sync::mpsc::Sender<()>,
        Mutex<std::sync::mpsc::Receiver<()>>,
    ) {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        (
            Self {
                entered_rx: Mutex::new(entered_rx),
                release_tx: Mutex::new(Some(release_tx)),
            },
            entered_tx,
            Mutex::new(release_rx),
        )
    }

    pub(in crate::authority) fn on_pending(callbacks: &mut Callbacks) -> Self {
        let (gate, entered_tx, release_rx) = Self::channel_pair();
        callbacks.register_pending(Box::new(move |_| {
            let _ = entered_tx.send(());
            let _ = release_rx.lock().recv();
        }));
        gate
    }

    pub(in crate::authority) fn wait_entered(&self) {
        self.entered_rx
            .lock()
            .recv_timeout(Duration::from_secs(5))
            .expect("callback gate entered");
    }

    pub(in crate::authority) fn release(&self) {
        if let Some(tx) = self.release_tx.lock().take() {
            let _ = tx.send(());
        }
    }
}

/// Blocking rendezvous installed on a `verify_observer` / `preview_observer` hook.
pub(in crate::authority) struct ObserverRendezvous {
    entered_rx: Mutex<std::sync::mpsc::Receiver<Byte32>>,
    release: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl ObserverRendezvous {
    pub(in crate::authority) fn install(
        slot: &Mutex<Option<VerifyObserverHook>>,
        targets: impl IntoIterator<Item = Byte32>,
    ) -> Self {
        let targets: HashSet<Byte32> = targets.into_iter().collect();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let release_wait = Arc::clone(&release);
        *slot.lock() = Some(Arc::new(move |hash: &Byte32| {
            if !targets.is_empty() && !targets.contains(hash) {
                return;
            }
            let _ = entered_tx.send(hash.clone());
            let (lock, cond) = &*release_wait;
            let mut open = lock.lock().expect("rendezvous lock");
            while !*open {
                open = cond.wait(open).expect("rendezvous wait");
            }
        }));
        Self {
            entered_rx: Mutex::new(entered_rx),
            release,
        }
    }

    pub(in crate::authority) fn wait_count(&self, count: usize) -> Vec<Byte32> {
        let rx = self.entered_rx.lock();
        (0..count)
            .map(|_| {
                rx.recv_timeout(Duration::from_secs(5))
                    .expect("observer rendezvous reached")
            })
            .collect()
    }

    pub(in crate::authority) fn release(&self) {
        let (lock, cond) = &*self.release;
        *lock.lock().expect("rendezvous lock") = true;
        cond.notify_all();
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
