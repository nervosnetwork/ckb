use super::*;
use ckb_chain_spec::consensus::ConsensusBuilder;
use ckb_db::RocksDB;
use ckb_script::{ScriptVersion, TransactionScriptsVerifier};
use ckb_store::ChainDB;
use ckb_types::{
    H256, U256,
    bytes::Bytes,
    core::{
        Capacity, ScriptHashType, TransactionBuilder, capacity_bytes,
        cell::{CellMetaBuilder, ResolvedTransaction},
        hardfork::HardForks,
    },
    packed::{Byte32, CellDep, CellInput, CellOutput, OutPoint, Script},
    prelude::*,
};
use std::time::Duration;
use tempfile::TempDir;

pub(crate) fn test_compute_pool() -> &'static ComputePool {
    static POOL: std::sync::OnceLock<ComputePool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| ComputePool::new(2))
}

pub(crate) async fn verify_rtx(
    snapshot: Arc<Snapshot>,
    rtx: Arc<ResolvedTransaction>,
    tx_env: Arc<TxVerifyEnv>,
    cache: &RwLock<TxVerificationCache>,
    max_cycles: Cycle,
    command_rx: &mut watch::Receiver<ChunkCommand>,
    cpu_time: Option<Duration>,
) -> Result<(ScriptVerificationOutcome, u64), Reject> {
    verify_rtx_with_compute(
        snapshot,
        rtx,
        tx_env,
        max_cycles,
        cpu_time,
        VerifyRuntime::new(cache, command_rx, test_compute_pool()),
    )
    .await
    .map(|(outcome, timestamp, _)| (outcome, timestamp))
}

const ALWAYS_SUCCESS: &[u8] = include_bytes!("../../../../script/testdata/always_success");
const ALWAYS_FAILURE: &[u8] = include_bytes!("../../../../script/testdata/always_failure");

pub(crate) fn snapshot(consensus: Arc<ckb_chain_spec::consensus::Consensus>) -> Arc<Snapshot> {
    let tmp = TempDir::new().unwrap();
    let store = ChainDB::new(RocksDB::open_in(&tmp, 1), Default::default());
    Arc::new(Snapshot::new(
        consensus.genesis_block().header(),
        U256::zero(),
        Default::default(),
        store.get_snapshot(),
        Default::default(),
        consensus,
    ))
}

fn dev_snapshot() -> Arc<Snapshot> {
    snapshot(Arc::new(
        ConsensusBuilder::default()
            .hardfork_switch(HardForks::new_dev())
            .build(),
    ))
}

fn make_runner(
    command: &mut watch::Receiver<ChunkCommand>,
    remaining: Option<Duration>,
) -> execution::VmRunner<'_> {
    execution::VmRunner {
        command,
        remaining,
        compute: test_compute_pool(),
        permit: None,
    }
}

pub(crate) fn program_transaction(
    version: ScriptVersion,
    programs: &[&'static [u8]],
) -> Arc<ResolvedTransaction> {
    let lock = Script::new_builder()
        .code_hash(CellOutput::calc_data_hash(&Bytes::from_static(programs[0])))
        .hash_type(version.data_hash_type())
        .build();
    transaction(lock, programs)
}

fn transaction(lock: Script, programs: &[&'static [u8]]) -> Arc<ResolvedTransaction> {
    let input = OutPoint::new(H256([1; 32]).into(), 0);
    let cells: Vec<_> = programs
        .iter()
        .enumerate()
        .map(|(index, program)| {
            CellMetaBuilder::from_cell_output(CellOutput::default(), Bytes::from_static(program))
                .out_point(OutPoint::new(H256([2; 32]).into(), index as u32))
                .build()
        })
        .collect();
    let tx = TransactionBuilder::default()
        .input(CellInput::new(input.clone(), 0))
        .cell_deps(cells.iter().map(|cell| {
            CellDep::new_builder()
                .out_point(cell.out_point.clone())
                .build()
        }))
        .output(
            CellOutput::new_builder()
                .capacity(capacity_bytes!(100))
                .lock(lock.clone())
                .build(),
        )
        .output_data(Bytes::new())
        .build();
    Arc::new(ResolvedTransaction {
        transaction: tx,
        resolved_cell_deps: cells,
        resolved_inputs: vec![
            CellMetaBuilder::from_cell_output(
                CellOutput::new_builder()
                    .capacity(capacity_bytes!(200))
                    .lock(lock)
                    .build(),
                Bytes::new(),
            )
            .out_point(input)
            .build(),
        ],
        resolved_dep_groups: vec![],
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopped_verification_is_retryable_without_a_persistent_rejection() {
    let rtx = program_transaction(ScriptVersion::V0, &[ALWAYS_SUCCESS]);
    let snap = snapshot(Arc::new(ConsensusBuilder::default().build()));
    let env = Arc::new(TxVerifyEnv::new_submit(snap.tip_header()));
    let (_commands, mut command_rx) = watch::channel(ChunkCommand::Stop);
    let reject = verify_rtx(
        snap,
        rtx,
        env,
        &RwLock::new(ckb_verification::cache::init_cache()),
        u64::MAX,
        &mut command_rx,
        Some(Duration::from_secs(1)),
    )
    .await
    .unwrap_err();
    assert!(reject.is_verification_interrupted(), "{reject:?}");
    assert!(!reject.is_malformed_tx() && reject.is_allowed_relay() && !reject.should_recorded());
    assert!(ckb_jsonrpc_types::PoolTransactionReject::try_from(reject).is_err());
}

#[tokio::test]
async fn runner_external_errors_preserve_interruption_and_script_attribution() {
    use ckb_script::{
        SchedulerRunner, ScriptError, VM_INTERRUPTED_MESSAGE, types::TerminatedResult,
    };

    struct ExternalError(&'static str);
    impl<S: Send> SchedulerRunner<S> for ExternalError {
        async fn run(&mut self, _: S, _: Cycle) -> Result<Option<TerminatedResult>, ckb_vm::Error> {
            Err(ckb_vm::Error::External(self.0.into()))
        }
    }

    let snap = snapshot(Arc::new(ConsensusBuilder::default().build()));
    let verifier = TransactionScriptsVerifier::new(
        program_transaction(ScriptVersion::V0, &[ALWAYS_SUCCESS]),
        snap.as_data_loader(),
        snap.cloned_consensus(),
        Arc::new(TxVerifyEnv::new_submit(snap.tip_header())),
    );
    for (message, interrupted) in [
        (VM_INTERRUPTED_MESSAGE, true),
        ("stopped", true),
        ("ordinary VM failure", false),
        ("stopped ", false),
    ] {
        let error = verifier
            .verify_with_runner(u64::MAX, &mut ExternalError(message))
            .await
            .unwrap_err();
        let expected: ckb_error::Error = if interrupted {
            ScriptError::Interrupts
        } else {
            ScriptError::VMInternalError(ckb_vm::Error::External(message.into()))
        }
        .input_lock_script(0)
        .into();
        assert_eq!(error.kind(), expected.kind(), "{message:?}");
        ckb_error::assert_error_eq!(error, expected, "{message:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_and_budgeted_verification_preserve_vm_versions_cycles_and_errors() {
    let snap = dev_snapshot();
    let env = Arc::new(TxVerifyEnv::new_submit(snap.tip_header()));
    let (_commands, mut commands) = watch::channel(ChunkCommand::Resume);
    for version in [ScriptVersion::V0, ScriptVersion::V1, ScriptVersion::V2] {
        for program in [ALWAYS_SUCCESS, ALWAYS_FAILURE] {
            let rtx = program_transaction(version, &[program]);
            let verifier = TransactionScriptsVerifier::new(
                Arc::clone(&rtx),
                snap.as_data_loader(),
                snap.cloned_consensus(),
                Arc::clone(&env),
            );
            let expected = verifier.verify(u64::MAX);
            let local = verify_rtx(
                Arc::clone(&snap),
                Arc::clone(&rtx),
                Arc::clone(&env),
                &RwLock::new(ckb_verification::cache::init_cache()),
                u64::MAX,
                &mut commands,
                None,
            )
            .await;
            let mut runner = make_runner(&mut commands, Some(Duration::from_secs(2)));
            let actual = verifier.verify_with_runner(u64::MAX, &mut runner).await;
            match expected {
                Ok(cycles) => {
                    assert_eq!(local.unwrap().0.cycles(), cycles);
                    assert_eq!(actual.unwrap(), Some(cycles));
                    ckb_error::assert_error_eq!(
                        verifier
                            .verify_with_runner(cycles - 1, &mut runner)
                            .await
                            .unwrap_err(),
                        verifier.verify(cycles - 1).unwrap_err(),
                    );
                }
                Err(error) => {
                    let Reject::Verification(local) = local.unwrap_err() else {
                        panic!("local verification lost the canonical script error");
                    };
                    assert_eq!(local.to_string(), error.to_string());
                    ckb_error::assert_error_eq!(actual.unwrap_err(), error);
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn real_spawned_vm_cannot_outlive_its_budget() {
    let snap = dev_snapshot();
    let rtx = program_transaction(
        ScriptVersion::V2,
        &[
            include_bytes!("../../../../script/testdata/spawn_caller_exec"),
            include_bytes!("../../../../script/testdata/infinite_loop"),
        ],
    );
    let verifier = TransactionScriptsVerifier::new(
        rtx,
        snap.as_data_loader(),
        snap.cloned_consensus(),
        Arc::new(TxVerifyEnv::new_submit(snap.tip_header())),
    );
    let (_commands, mut commands) = watch::channel(ChunkCommand::Resume);
    let mut runner = make_runner(&mut commands, Some(Duration::from_millis(20)));
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        verifier.verify_with_runner(u64::MAX, &mut runner),
    )
    .await
    .unwrap();
    assert!(result.unwrap().is_none() && runner.remaining == Some(Duration::ZERO));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn type_id_cached_proofs_and_prepared_verification_enforce_bounds_and_keys() {
    let snap = dev_snapshot();
    let env = Arc::new(TxVerifyEnv::new_submit(snap.tip_header()));
    let make_verifier = |rtx| {
        ContextualTransactionVerifier::new(
            rtx,
            snap.cloned_consensus(),
            snap.as_data_loader(),
            Arc::clone(&env),
        )
    };
    let type_id_script = Script::new_builder()
        .code_hash(ckb_chain_spec::consensus::TYPE_ID_CODE_HASH)
        .hash_type(ScriptHashType::Type)
        .args(Bytes::from_static(&[1; 32]))
        .build();
    let (_stop_tx, mut stop_rx) = watch::channel(ChunkCommand::Stop);
    let mut stopped_runner = make_runner(&mut stop_rx, Some(Duration::ZERO));
    let type_id = make_verifier(transaction(type_id_script, &[]));
    assert_eq!(
        type_id
            .verify_with_runner(u64::MAX, None, &mut stopped_runner)
            .await
            .unwrap()
            .unwrap()
            .cycles(),
        type_id.verify_scripts(u64::MAX, None).unwrap().cycles()
    );

    let rtx = program_transaction(ScriptVersion::V0, &[ALWAYS_SUCCESS]);
    let ordinary = make_verifier(Arc::clone(&rtx));
    assert!(
        ordinary
            .verify_with_runner(u64::MAX, None, &mut stopped_runner)
            .await
            .unwrap()
            .is_none()
    );
    let exact_cycles = ordinary.verify_scripts(u64::MAX, None).unwrap().cycles();
    let (_resume_tx, mut resume_rx) = watch::channel(ChunkCommand::Resume);
    let mut active_runner = make_runner(&mut resume_rx, Some(Duration::from_secs(2)));
    let executed = ordinary
        .prepare_for_runner(exact_cycles, None)
        .unwrap()
        .verify_with_runner(&mut active_runner)
        .await
        .unwrap()
        .expect("exact cycle cap succeeds");
    assert!(!executed.was_reused());
    let proof = executed.executed_proof().unwrap();
    assert_eq!(
        (proof.key(), proof.cycles()),
        (*ordinary.cache_key(), exact_cycles)
    );

    // Cached reuse bypasses exhausted budget, enforces max_cycles, and still validates capacity/since.
    let reused = ordinary
        .verify_with_runner(proof.cycles(), Some(proof), &mut stopped_runner)
        .await
        .unwrap()
        .unwrap();
    assert!(reused.was_reused() && reused.cycles() == proof.cycles());
    for err in [
        ordinary
            .verify_with_runner(exact_cycles - 1, Some(proof), &mut stopped_runner)
            .await
            .unwrap_err(),
        ordinary
            .prepare_for_runner(exact_cycles - 1, Some(proof))
            .err()
            .unwrap(),
    ] {
        ckb_error::assert_error_eq!(
            err,
            ckb_script::ScriptError::ExceededMaximumCycles(exact_cycles - 1).unknown_source(),
        );
    }

    // Tight max_cycles or mismatched proof key falls through to VM execution under bound cap.
    let mut other_rtx = (*rtx).clone();
    other_rtx.transaction = other_rtx
        .transaction
        .as_advanced_builder()
        .witness(Bytes::from_static(b"different-witness").pack())
        .build();
    let other_proof = make_verifier(Arc::new(other_rtx))
        .verify_scripts(u64::MAX, None)
        .unwrap()
        .executed_proof()
        .unwrap();
    assert_ne!(other_proof.key(), *ordinary.cache_key());
    for candidate_proof in [None, Some(other_proof)] {
        let err = ordinary
            .prepare_for_runner(exact_cycles - 1, candidate_proof)
            .unwrap()
            .verify_with_runner(&mut active_runner)
            .await
            .unwrap_err();
        ckb_error::assert_error_eq!(
            err,
            ckb_script::ScriptError::ExceededMaximumCycles(exact_cycles - 1).input_lock_script(0),
        );
    }

    // Non-script checks (capacity overflow and maturity) still reject even with a valid proof.
    let mut invalid = (*rtx).clone();
    invalid.resolved_inputs[0].cell_output = invalid.resolved_inputs[0]
        .cell_output
        .clone()
        .as_builder()
        .capacity(capacity_bytes!(99))
        .build();
    ckb_error::assert_error_eq!(
        make_verifier(Arc::new(invalid.clone()))
            .verify_with_runner(0, Some(proof), &mut stopped_runner)
            .await
            .unwrap_err(),
        ckb_verification::TransactionError::OutputsSumOverflow {
            inputs_sum: capacity_bytes!(99),
            outputs_sum: capacity_bytes!(100)
        },
    );
    invalid.transaction = invalid
        .transaction
        .as_advanced_builder()
        .set_inputs(vec![
            invalid
                .transaction
                .inputs()
                .get(0)
                .unwrap()
                .as_builder()
                .since(1_000u64)
                .build(),
        ])
        .build();
    ckb_error::assert_error_eq!(
        make_verifier(Arc::new(invalid))
            .verify_with_runner(0, Some(proof), &mut stopped_runner)
            .await
            .unwrap_err(),
        ckb_verification::TransactionError::Immature { index: 0 },
    );
}

#[test]
fn script_group_count_excludes_type_id_and_deduplicates_groups() {
    let mk_script = |byte, args: &[u8]| {
        Script::new_builder()
            .code_hash(H256([byte; 32]))
            .args(Bytes::copy_from_slice(args).pack())
            .build()
    };
    let lock_a = mk_script(0x11, b"a");
    let lock_b = mk_script(0x11, b"b");
    let type_custom = mk_script(0x22, b"t");
    let type_id = Script::new_builder()
        .code_hash(ckb_chain_spec::consensus::TYPE_ID_CODE_HASH)
        .hash_type(ScriptHashType::Type)
        .args(Bytes::from_static(&[1; 32]).pack())
        .build();
    let cell = |lock: Script, ty: Option<Script>| {
        CellOutput::new_builder()
            .capacity(capacity_bytes!(100))
            .lock(lock)
            .type_(ty.pack())
            .build()
    };
    let tx = TransactionBuilder::default()
        .output(cell(lock_a.clone(), Some(type_custom.clone())))
        .output(cell(lock_b.clone(), Some(type_id.clone())))
        .output_data(Bytes::new().pack())
        .output_data(Bytes::new().pack())
        .build();
    let rtx = ResolvedTransaction {
        transaction: tx,
        resolved_cell_deps: vec![],
        resolved_dep_groups: vec![],
        resolved_inputs: [
            cell(lock_a.clone(), Some(type_custom)),
            cell(lock_a, Some(type_id)),
            cell(lock_b, None),
        ]
        .into_iter()
        .map(|out| CellMetaBuilder::from_cell_output(out, Bytes::new()).build())
        .collect(),
    };
    assert_eq!(script_group_count(&rtx), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn single_worker_script_preparation_keeps_tokio_control_task_runnable() {
    use ckb_types::core::{BlockExt, BlockNumber, EpochExt, HeaderView};
    use ckb_verification::{
        CellDataProvider, EpochProvider, ExtensionProvider, HeaderFields, HeaderFieldsProvider,
        HeaderProvider,
    };
    use std::sync::{Mutex as StdMutex, mpsc as std_mpsc};

    #[derive(Clone)]
    struct BlockingPrepLoader<DL> {
        inner: DL,
        target_dep: OutPoint,
        target_data_hash: Byte32,
        entered: std_mpsc::Sender<()>,
        release: Arc<StdMutex<std_mpsc::Receiver<()>>>,
    }

    impl<DL: CellDataProvider> CellDataProvider for BlockingPrepLoader<DL> {
        fn get_cell_data(&self, op: &OutPoint) -> Option<Bytes> {
            self.inner.get_cell_data(op)
        }
        fn get_cell_data_hash(&self, op: &OutPoint) -> Option<Byte32> {
            if *op == self.target_dep {
                self.entered.send(()).unwrap();
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
                return Some(self.target_data_hash.clone());
            }
            self.inner.get_cell_data_hash(op)
        }
    }
    impl<DL: HeaderProvider> HeaderProvider for BlockingPrepLoader<DL> {
        fn get_header(&self, h: &Byte32) -> Option<HeaderView> {
            self.inner.get_header(h)
        }
    }
    impl<DL: ExtensionProvider> ExtensionProvider for BlockingPrepLoader<DL> {
        fn get_block_extension(&self, h: &Byte32) -> Option<ckb_types::packed::Bytes> {
            self.inner.get_block_extension(h)
        }
    }
    impl<DL: HeaderFieldsProvider> HeaderFieldsProvider for BlockingPrepLoader<DL> {
        fn get_header_fields(&self, h: &Byte32) -> Option<HeaderFields> {
            self.inner.get_header_fields(h)
        }
    }
    impl<DL: EpochProvider> EpochProvider for BlockingPrepLoader<DL> {
        fn get_epoch_ext(&self, h: &HeaderView) -> Option<EpochExt> {
            self.inner.get_epoch_ext(h)
        }
        fn get_block_hash(&self, n: BlockNumber) -> Option<Byte32> {
            self.inner.get_block_hash(n)
        }
        fn get_block_ext(&self, h: &Byte32) -> Option<BlockExt> {
            self.inner.get_block_ext(h)
        }
        fn get_block_header(&self, h: &Byte32) -> Option<HeaderView> {
            self.inner.get_block_header(h)
        }
    }

    let snap = dev_snapshot();
    let mut rtx = (*program_transaction(ScriptVersion::V0, &[ALWAYS_SUCCESS])).clone();
    let target_data_hash = rtx.resolved_cell_deps[0].mem_cell_data_hash.take().unwrap();
    let target_dep = rtx.resolved_cell_deps[0].out_point.clone();
    let (entered_tx, entered_rx) = std_mpsc::channel();
    let (release_tx, release_rx) = std_mpsc::channel();
    let loader = BlockingPrepLoader {
        inner: snap.as_data_loader(),
        target_dep,
        target_data_hash,
        entered: entered_tx,
        release: Arc::new(StdMutex::new(release_rx)),
    };
    let consensus = snap.cloned_consensus();
    let env = Arc::new(TxVerifyEnv::new_submit(snap.tip_header()));
    let cache = Arc::new(RwLock::new(ckb_verification::cache::init_cache()));
    let compute = Arc::new(ComputePool::new(1));

    let verify_task = tokio::spawn({
        let (rtx, cache, compute) = (Arc::new(rtx), Arc::clone(&cache), Arc::clone(&compute));
        async move {
            let (_tx, mut commands) = watch::channel(ChunkCommand::Resume);
            verify_rtx_with_loader(
                consensus,
                loader,
                rtx,
                env,
                u64::MAX,
                Some(Duration::from_secs(2)),
                VerifyRuntime::new(&cache, &mut commands, &compute),
            )
            .await
        }
    });
    tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(5)).unwrap())
        .await
        .unwrap();

    let control_done = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::spawn(async {
            tokio::task::yield_now().await;
            42usize
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(control_done, 42);
    assert!(!verify_task.is_finished());

    release_tx.send(()).unwrap();
    let (outcome, _, _) = tokio::time::timeout(Duration::from_secs(5), verify_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(outcome.cycles() > 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cached_hit_under_positive_budget_records_one_zero_ratio_sample_on_both_backends() {
    let _ = ckb_metrics::METRICS_SERVICE_ENABLED.set(true);
    let histogram = &ckb_metrics::handle()
        .unwrap()
        .ckb_tx_pool_verify_cpu_budget_ratio;
    let snap = dev_snapshot();
    let rtx = program_transaction(ScriptVersion::V0, &[ALWAYS_SUCCESS]);
    let env = Arc::new(TxVerifyEnv::new_submit(snap.tip_header()));
    let proof = ContextualTransactionVerifier::new(
        Arc::clone(&rtx),
        snap.cloned_consensus(),
        snap.as_data_loader(),
        Arc::clone(&env),
    )
    .verify_scripts(u64::MAX, None)
    .unwrap()
    .executed_proof()
    .unwrap();
    let cache = RwLock::new(ckb_verification::cache::init_cache());
    cache.read().await.insert_concurrent(proof);
    let compute = ComputePool::new(1);
    let (_tx, mut commands) = watch::channel(ChunkCommand::Resume);
    let before = (histogram.get_sample_count(), histogram.get_sample_sum());
    let (outcome, _, spent) = verify_rtx_with_compute(
        snap,
        rtx,
        env,
        u64::MAX,
        Some(Duration::from_secs(1)),
        VerifyRuntime::new(&cache, &mut commands, &compute),
    )
    .await
    .unwrap();
    assert!(outcome.was_reused() && spent == Duration::ZERO);
    assert_eq!(histogram.get_sample_count(), before.0 + 1);
    assert_eq!(histogram.get_sample_sum(), before.1);
}
