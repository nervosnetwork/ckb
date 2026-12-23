use super::*;
use crate::{
    core::entry::{
        OutPointKey, Phase, RemoteOrigin, Resolution, Source, Status, verify_env as environment,
    },
    runtime::{
        compute::ComputePermit,
        verification::tests::{test_compute_pool, verify_rtx},
    },
    tests::common::{policy::*, store::*, txs::*},
};

fn resolve(store: &Store, entry: &Entry, config: &TxPoolConfig) -> Result<Resolution, Error> {
    super::resolve(store, entry, config, None).map(|(_, resolution)| resolution)
}

fn verification_time_limit(source: Source, config: &TxPoolConfig) -> Option<Duration> {
    crate::runtime::verification::verification_time_limit_for_groups(source, config, || 1)
}

pub(crate) async fn verify(
    store: &Store,
    entry: &Entry,
    resolved: Arc<Resolved>,
    config: &TxPoolConfig,
    cache: &RwLock<TxVerificationCache>,
    commands: &mut watch::Receiver<ChunkCommand>,
    _compute: &ComputePermit,
) -> Result<Verified, Error> {
    super::verify(
        store,
        None,
        entry,
        resolved,
        config,
        VerifyRuntime::new(cache, commands, test_compute_pool()),
    )
    .await
}
use ckb_chain_spec::consensus::ConsensusBuilder;
use ckb_test_chain_utils::MockStore;
use ckb_types::{
    U256,
    bytes::Bytes,
    core::{
        Capacity, DepType, EpochNumberWithFraction, FeeRate, ScriptHashType, TransactionBuilder,
        cell::{CellMetaBuilder, ResolvedTransaction},
        error::{OutPointError, TransactionError},
    },
    packed::{CellDep, CellInput, CellOutput, OutPoint, OutPointVec, Script},
    prelude::*,
};
use ckb_verification::cache::{ScriptVerificationRules, TxVerificationCacheKey, init_cache};
use std::time::Duration;

fn fixture() -> (Arc<Store>, Arc<Entry>, Arc<Snapshot>) {
    let snapshot = chain_snapshot();
    let store = Store::new(Arc::clone(&snapshot), &config()).unwrap();
    let parent = funded_parent(1000, 20_000_000_000);
    store.accept_pending(parent.clone());
    let candidate = entry(
        &store,
        funded_tx(out(&parent.hash()), 19_999_999_000),
        Source::Local,
    );
    (store, candidate, snapshot)
}

fn resolved(store: &Store, candidate: &Entry, cfg: &TxPoolConfig) -> Arc<Resolved> {
    match resolve(store, candidate, cfg).unwrap() {
        Resolution::Ready(r) => r,
        _ => panic!("canonical fixture did not resolve"),
    }
}

async fn run_verify(
    store: &Store,
    candidate: &Entry,
    backing: Arc<Resolved>,
    cfg: &TxPoolConfig,
    cache: &RwLock<TxVerificationCache>,
) -> Result<Verified, Error> {
    let (_tx, mut commands) = watch::channel(ChunkCommand::Resume);
    verify(
        store,
        candidate,
        backing,
        cfg,
        cache,
        &mut commands,
        &ComputePermit::for_test(),
    )
    .await
}

fn key(candidate: &Entry, snapshot: &Snapshot) -> TxVerificationCacheKey {
    TxVerificationCacheKey::from_resolved(
        &ResolvedTransaction::dummy_resolve(candidate.transaction.as_ref().clone()),
        ScriptVerificationRules::from_env(
            snapshot.consensus(),
            &environment(Status::Pending, snapshot),
        ),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn time_budget_policy_applies_only_to_network_sources_and_never_caches_refusals() {
    let (store, candidate, snapshot) = fixture();
    let mut cfg = config();
    let cap = Duration::from_millis(u64::from(cfg.max_tx_verify_time_ms));
    let peer = ckb_network::PeerIndex::from(1);
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let origin = RemoteOrigin { peer, deadline };

    // 1. Source selection rules.
    assert_eq!(verification_time_limit(Source::Local, &cfg), None);
    assert_eq!(verification_time_limit(Source::Recovery, &cfg), None);
    assert_eq!(
        verification_time_limit(Source::Proposal { remote: None }, &cfg),
        Some(cap)
    );
    assert_eq!(
        verification_time_limit(
            Source::Remote {
                origin,
                cycles: None
            },
            &cfg,
        ),
        Some(cap)
    );
    let bounded = verification_time_limit(
        Source::Remote {
            origin,
            cycles: Some(1),
        },
        &cfg,
    )
    .unwrap();
    assert!(!bounded.is_zero() && bounded <= cap);

    // 2. Local & Recovery ignore zero network time limit.
    let backing = resolved(&store, &candidate, &cfg);
    cfg.max_tx_verify_time_ms = 0;
    for source in [Source::Local, Source::Recovery] {
        let cache = RwLock::new(init_cache());
        let v = run_verify(
            &store,
            &candidate.with_source(source),
            Arc::clone(&backing),
            &cfg,
            &cache,
        )
        .await
        .unwrap();
        assert!(v.cycles() > 0);
    }

    // 3. Network sources refuse at zero budget, leave cache empty, and succeed once restored.
    let cache = RwLock::new(init_cache());
    let remote_cand = candidate.with_source(Source::Remote {
        origin,
        cycles: None,
    });
    for source in [
        remote_cand.source,
        Source::Remote {
            origin,
            cycles: Some(1),
        },
        Source::Proposal { remote: None },
        Source::Proposal {
            remote: Some(origin),
        },
    ] {
        let res = run_verify(
            &store,
            &candidate.with_source(source),
            Arc::clone(&backing),
            &cfg,
            &cache,
        )
        .await;
        assert!(
            matches!(res, Err(Error::Rejected(Reject::ExcessiveVerifyTime))),
            "{source:?}"
        );
        assert!(
            cache
                .read()
                .await
                .lookup(&key(&candidate, &snapshot))
                .is_none()
        );
    }
    cfg.max_tx_verify_time_ms = 8_000;
    assert!(
        run_verify(&store, &remote_cand, backing, &cfg, &cache)
            .await
            .is_ok()
    );
    assert!(!store.is_faulted());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dao_lock_size_is_checked_before_local_and_network_script_execution() {
    let snapshot = chain_snapshot();
    let dao = Script::new_builder()
        .code_hash(snapshot.consensus().dao_type_hash())
        .hash_type(ScriptHashType::Type)
        .build();
    let deposit = CellOutput::new_builder()
        .capacity(20_000_000_000u64)
        .type_(Some(dao).pack())
        .build();
    let withdrawing = deposit
        .clone()
        .as_builder()
        .lock(
            Script::new_builder()
                .args(Bytes::from_static(b"longer lock").pack())
                .build(),
        )
        .build();
    let rtx = Arc::new(ResolvedTransaction {
        transaction: TransactionBuilder::default()
            .input(CellInput::new(out(&tx(9600).hash()), 0))
            .output(withdrawing)
            .output_data(Bytes::from_static(&[1; 8]).pack())
            .build(),
        resolved_inputs: vec![
            CellMetaBuilder::from_cell_output(deposit, Bytes::from_static(&[0; 8])).build(),
        ],
        resolved_cell_deps: vec![],
        resolved_dep_groups: vec![],
    });
    let env = Arc::new(environment(Status::Pending, &snapshot));
    for cpu_time in [None, Some(Duration::from_secs(1))] {
        let (_tx, mut commands) = watch::channel(ChunkCommand::Resume);
        let Reject::Verification(err) = verify_rtx(
            Arc::clone(&snapshot),
            Arc::clone(&rtx),
            Arc::clone(&env),
            &RwLock::new(init_cache()),
            0,
            &mut commands,
            cpu_time,
        )
        .await
        .unwrap_err() else {
            panic!("expected DAO verification error");
        };
        ckb_error::assert_error_eq!(err, TransactionError::DaoLockSizeMismatch { index: 0 });
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accepted_timestamp_starts_after_waiting_for_cached_scripts() {
    let (store, candidate, _) = fixture();
    let cfg = config();
    let backing = resolved(&store, &candidate, &cfg);
    let cache = RwLock::new(init_cache());
    let held = cache.write().await;
    let (_tx, mut commands) = watch::channel(ChunkCommand::Resume);
    let permit = ComputePermit::for_test();
    let clock = ckb_systemtime::faketime();
    clock.set_faketime(1_000);
    let fut = verify(
        &store,
        &candidate,
        backing,
        &cfg,
        &cache,
        &mut commands,
        &permit,
    );
    tokio::pin!(fut);
    assert!(futures_util::poll!(fut.as_mut()).is_pending());
    clock.set_faketime(2_000);
    drop(held);
    assert_eq!(fut.await.unwrap().timestamp(), 2_000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canonical_vm_proof_witness_binding_cycle_check_and_producer_reentry() {
    let (store, candidate, snapshot) = fixture();
    let cfg = config();
    let backing = resolved(&store, &candidate, &cfg);
    assert_eq!(backing.fee, Capacity::shannons(1000));
    let cache = RwLock::new(init_cache());

    // 1. Witness-bound cache proof + cache hit.
    let first = run_verify(&store, &candidate, Arc::clone(&backing), &cfg, &cache)
        .await
        .unwrap();
    assert!(first.cycles() > 0);
    assert_eq!(
        cache
            .read()
            .await
            .lookup(&key(&candidate, &snapshot))
            .unwrap()
            .cycles(),
        first.cycles()
    );
    let second = run_verify(&store, &candidate, Arc::clone(&backing), &cfg, &cache)
        .await
        .unwrap();
    assert_eq!(
        (second.cycles(), second.scripts().proof()),
        (first.cycles(), first.scripts().proof())
    );
    let changed = candidate
        .transaction
        .as_ref()
        .clone()
        .as_advanced_builder()
        .witness(Bytes::from_static(b"changed witness").pack())
        .build();
    assert_eq!(changed.hash(), candidate.hash());
    assert_ne!(changed.witness_hash(), candidate.transaction.witness_hash());
    assert!(
        cache
            .read()
            .await
            .lookup(&key(&entry(&store, changed, Source::Local), &snapshot))
            .is_none()
    );

    // 2. Remote cycle declaration is exact even on cache hit.
    let wrong = candidate.with_source(Source::Remote {
        origin: RemoteOrigin {
            peer: ckb_network::PeerIndex::from(1),
            deadline: std::time::Instant::now() + Duration::from_secs(30),
        },
        cycles: Some(first.cycles() + 1),
    });
    assert!(matches!(
        run_verify(&store, &wrong, Arc::clone(&backing), &cfg, &cache).await,
        Err(Error::Rejected(Reject::DeclaredWrongCycles(_, _)))
    ));

    // 3. Producer re-entry invalidates queued resolution before VM or cache publication.
    let parent = candidate
        .transaction
        .input_pts_iter()
        .next()
        .unwrap()
        .tx_hash();
    let before = store.must_owner(&parent);
    replace(&store, Arc::clone(&before), before.phase.clone());
    let fresh_cache = RwLock::new(init_cache());
    assert!(matches!(
        run_verify(&store, &candidate, backing, &cfg, &fresh_cache).await,
        Err(Error::Stale)
    ));
    assert!(
        fresh_cache
            .read()
            .await
            .lookup(&key(&candidate, &snapshot))
            .is_none()
    );
}

#[test]
fn resolution_rejects_low_fee_and_shares_one_detached_cell_across_roles() {
    let (store, candidate, _) = fixture();
    let high_fee = TxPoolConfig {
        min_fee_rate: FeeRate::from_u64(1_000_000),
        ..config()
    };
    assert!(matches!(
        resolve(&store, &candidate, &high_fee).unwrap(),
        Resolution::Rejected(Reject::LowFeeRate(_, _, _), _)
    ));

    let parent = funded_parent(1005, 20_000_000_000)
        .as_advanced_builder()
        .set_outputs_data(vec![Bytes::from_static(b"shared cell data").pack()])
        .build();
    store.accept_pending(parent.clone());
    let point = out(&parent.hash());
    let tx = funded_tx(point.clone(), 19_999_999_000)
        .as_advanced_builder()
        .cell_dep(CellDep::new_builder().out_point(point.clone()).build())
        .build();
    let cand = entry(&store, tx, Source::Local);
    let backing = resolved(&store, &cand, &config());
    let input = &backing.transaction.resolved_inputs[0];
    let dep = backing
        .transaction
        .resolved_cell_deps
        .iter()
        .find(|c| c.out_point == point)
        .unwrap();
    assert_eq!(input, dep);
    assert_eq!(
        input.cell_output.as_slice().as_ptr(),
        dep.cell_output.as_slice().as_ptr()
    );
    let input_data = input.mem_cell_data.as_ref().unwrap();
    assert_eq!(input_data.as_ref(), b"shared cell data");
    assert_eq!(
        input_data.as_ptr(),
        dep.mem_cell_data.as_ref().unwrap().as_ptr()
    );
    let prod = parent.data();
    let range = (prod.as_slice().as_ptr() as usize)
        ..(prod.as_slice().as_ptr() as usize + prod.total_size());
    assert!(!range.contains(&(input.cell_output.as_slice().as_ptr() as usize)));
    assert!(!range.contains(&(input_data.as_ptr() as usize)));
    assert_eq!(backing.fee, Capacity::shannons(1000));
    assert!(backing.pool_cells.contains(&op_key(&point)));
    store
        .check_premises(backing.view, &backing.premises)
        .unwrap();
    store
        .budget
        .limits
        .fits_per_job(&cand.with_phase(Phase::Verify(backing)))
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dependency_spent_after_verification_cannot_commit_the_old_live_observation() {
    let (store, original, _) = fixture();
    let dependency = funded_parent(1003, 20_000_000_000);
    store.accept_pending(dependency.clone());
    let tx = original
        .transaction
        .as_ref()
        .clone()
        .as_advanced_builder()
        .cell_dep(
            CellDep::new_builder()
                .out_point(out(&dependency.hash()))
                .build(),
        )
        .build();
    let candidate = entry(&store, tx, Source::Local);
    let cfg = config();
    let backing = resolved(&store, &candidate, &cfg);
    let proof = run_verify(
        &store,
        &candidate,
        backing,
        &cfg,
        &RwLock::new(init_cache()),
    )
    .await
    .unwrap();
    store.accept_pending(spend_in(1004, &[&dependency.hash()]));
    let before = store.capture_all().owners;
    let usage = store.owner_usage();
    let outcome = commit_verified(&store, &candidate, None, &proof, &cfg, Admission::Commit);
    assert!(matches!(outcome, Err(Error::Stale) | Ok((_, Some(_)))));
    assert!(store.owner_of(&candidate.hash()).is_none());
    assert_eq!(
        (store.capture_all().owners.len(), store.owner_usage()),
        (before.len(), usage)
    );
    for owner in before {
        assert!(Arc::ptr_eq(&store.must_owner(&owner.hash()), &owner));
    }
    assert!(!store.is_faulted());
}

#[test]
fn missing_frontiers_cover_dep_groups_trusted_bounds_network_sources_and_envelope_limits() {
    // 1. Dep-group expansion retains original producer read premises.
    {
        let (store, candidate, _) = fixture();
        let missing = fake_out(89);
        let group = TransactionBuilder::default()
            .version(1001u32)
            .output(CellOutput::default())
            .output_data(
                OutPointVec::new_builder()
                    .push(missing.clone())
                    .build()
                    .as_bytes()
                    .pack(),
            )
            .build();
        let group_hash = store.accept_pending(group.clone());
        let tx = candidate
            .transaction
            .as_ref()
            .clone()
            .as_advanced_builder()
            .cell_dep(
                CellDep::new_builder()
                    .out_point(out(&group.hash()))
                    .dep_type(DepType::DepGroup)
                    .build(),
            )
            .build();
        let cand = entry(
            &store,
            tx,
            crate::policy::ingress::remote_source(91.into(), 1).unwrap(),
        );
        let Resolution::Waiting(keys, premises) = resolve(&store, &cand, &config()).unwrap() else {
            panic!("missing expanded member must wait");
        };
        assert_eq!(keys, op_keys([missing]));
        let before = store.must_owner(&group_hash);
        replace(&store, Arc::clone(&before), before.phase.clone());
        assert!(matches!(
            store.check_premises(store.snapshot().0, &premises),
            Err(Error::Stale)
        ));
    }

    // 2. Trusted missing waits only for a known producer with valid output index.
    {
        let store = Store::new(chain_snapshot(), &config()).unwrap();
        let parent = entry(
            &store,
            funded_parent(9012, 20_000_000_000),
            Source::Recovery,
        );
        insert(&store, Arc::clone(&parent));
        let oob = parent.transaction.outputs().len() as u32;
        for (index, may_wait) in [(0, true), (oob, false), (9, false)] {
            let cand = entry(
                &store,
                funded_tx(OutPoint::new(parent.hash(), index), 19_999_999_000),
                Source::Recovery,
            );
            let res = resolve(&store, &cand, &config()).unwrap();
            assert_eq!(matches!(res, Resolution::Waiting(_, _)), may_wait);
            if !may_wait {
                assert!(matches!(
                    res,
                    Resolution::Rejected(Reject::Resolve(OutPointError::Unknown(_)), _)
                ));
            }
        }
    }

    // 3. Network sources wait regardless of proposal/cycles on both input and cell_dep.
    {
        let store = Store::new(chain_snapshot(), &config()).unwrap();
        let remote = crate::policy::ingress::remote_source(98.into(), 1).unwrap();
        let Source::Remote { origin, .. } = remote else {
            unreachable!()
        };
        let absent = out(&tx(1804).hash());
        let parent = funded_parent(1805, 20_000_000_000);
        store.accept_pending(parent.clone());
        for source in [
            remote,
            Source::Remote {
                origin,
                cycles: None,
            },
            Source::Proposal {
                remote: Some(origin),
            },
            Source::Proposal { remote: None },
        ] {
            for is_dep in [false, true] {
                let tx = if is_dep {
                    funded_tx(out(&parent.hash()), 19_999_999_000)
                        .as_advanced_builder()
                        .cell_dep(CellDep::new_builder().out_point(absent.clone()).build())
                        .build()
                } else {
                    funded_tx(absent.clone(), 19_999_999_000)
                };
                let Resolution::Waiting(keys, _) =
                    resolve(&store, &entry(&store, tx, source), &config()).unwrap()
                else {
                    panic!("network missing frontier must wait");
                };
                assert_eq!(keys, op_keys([absent.clone()]));
            }
        }
    }

    // 4. Expanded missing dep-group frontier fits per-job envelope or returns Full without retention.
    let cfg = config();
    for count in [32u32, 128] {
        let store = store_with_pipeline_limit(chain_snapshot(), &cfg, 1_000_000);
        let parent = funded_parent(1100, 20_000_000_000);
        store.accept_pending(parent.clone());
        let members: OutPointVec = (0..count)
            .map(|i| out(&tx(1101 + i).hash()))
            .collect::<Vec<_>>()
            .pack();
        let group = TransactionBuilder::default()
            .version(1400u32)
            .output(CellOutput::default())
            .output_data(members.as_bytes().pack())
            .build();
        store.accept_pending(group.clone());
        let tx = funded_tx(out(&parent.hash()), 19_999_999_000)
            .as_advanced_builder()
            .cell_dep(
                CellDep::new_builder()
                    .out_point(out(&group.hash()))
                    .dep_type(DepType::DepGroup)
                    .build(),
            )
            .build();
        let cand = entry(
            &store,
            tx,
            crate::policy::ingress::remote_source(96.into(), 1).unwrap(),
        );
        let before = store.accepted_usage();
        let res = resolve(&store, &cand, &cfg);
        if count == 32 {
            let Resolution::Waiting(keys, _) = res.unwrap() else {
                panic!("bounded frontier waits")
            };
            assert_eq!(keys.len(), 32);
            store
                .budget
                .limits
                .fits_per_job(&cand.with_phase(Phase::Waiting(keys)))
                .unwrap();
        } else {
            assert!(matches!(res, Err(Error::Full(_))));
        }
        assert!(
            store.owner_of(&cand.hash()).is_none()
                && store.accepted_usage() == before
                && !store.is_faulted()
        );
    }

    // 5. Oversized direct edges refuse before resolution; unknown input is never fabricated by RBF.
    let rbf_cfg = TxPoolConfig {
        min_rbf_rate: FeeRate::from_u64(1000),
        ..config()
    };
    let store = store_with_pipeline_limit(chain_snapshot(), &rbf_cfg, 1_000_000);
    let oversized = spend(
        1500,
        &(0..128)
            .map(|n| out(&tx(1501 + n).hash()))
            .collect::<Vec<_>>(),
        &[],
    );
    assert!(matches!(
        resolve(&store, &entry(&store, oversized, Source::Local), &rbf_cfg),
        Err(Error::Full(_))
    ));
    let absent = out(&tx(1700).hash());
    let cand = entry(
        &store,
        funded_tx(absent.clone(), 20_000_000_000),
        Source::Local,
    );
    assert!(matches!(
        resolve(&store, &cand, &rbf_cfg).unwrap(),
        Resolution::Rejected(Reject::Resolve(OutPointError::Unknown(p)), _) if p == absent
    ));
    assert!(store.capture_all().owners.is_empty() && !store.is_faulted());
}

#[test]
fn verification_environment_obeys_phase_owned_commit_bounds() {
    for closest in 1..=4 {
        let consensus = Arc::new(
            ConsensusBuilder::default()
                .tx_proposal_window(ckb_chain_spec::consensus::ProposalWindow(
                    closest,
                    closest + 2,
                ))
                .build(),
        );
        for (status, tip) in [
            (Status::Pending, 41),
            (Status::Gap, 42),
            (Status::Proposed, 43),
        ] {
            let store = MockStore::default();
            let header = consensus
                .genesis_block()
                .header()
                .as_advanced_builder()
                .number(tip)
                .epoch(EpochNumberWithFraction::new(
                    tip / 1_000,
                    tip % 1_000,
                    1_000,
                ))
                .build();
            let snap = Snapshot::new(
                header,
                U256::zero(),
                consensus.genesis_epoch_ext().clone(),
                store.store().get_snapshot(),
                Default::default(),
                Arc::clone(&consensus),
            );
            let window = consensus.tx_proposal_window();
            let production = environment(status, &snap).block_number(window);
            let expected = match status {
                Status::Pending => tip + 1 + closest,
                Status::Gap => tip + closest.min(2),
                Status::Proposed => tip + 1,
            };
            assert_eq!(production, expected);
            if status == Status::Gap && closest >= 2 {
                let id = tx(440).proposal_short_id();
                let mut table = ckb_proposal_table::ProposalTable::new(window).unwrap();
                let height = tip + 2 - closest;
                table.insert(height, [id.clone()]);
                let view = table.finalize(&Default::default(), tip);
                assert_eq!(view.status(&id), Status::Gap);
                assert_eq!(table.finalize(&view, tip + 1).status(&id), Status::Proposed);
                assert_eq!(production, height + closest);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canonical_conflicting_input_obeys_replacement_policy_and_preserves_resolution_errors() {
    let (store, original, _) = fixture();
    let input = original.transaction.input_pts_iter().next().unwrap();
    let incumbent = store.accept_fee(original.transaction.as_ref().clone(), 1000, Status::Pending);

    // 1. Missing + conflicting input waits with spender premise; duplicate & invalid dep-group reject.
    let absent = out(&tx(1800).hash());
    for inputs in [
        [absent.clone(), input.clone()],
        [input.clone(), absent.clone()],
    ] {
        let cand = entry(
            &store,
            spend(1801, &inputs, &[]),
            crate::policy::ingress::remote_source(97.into(), 1).unwrap(),
        );
        let Resolution::Waiting(keys, premises) = resolve(&store, &cand, &config()).unwrap() else {
            panic!("missing input must remain wakeable");
        };
        assert_eq!(keys, op_keys([absent.clone()]));
        assert_eq!(
            premises.observed_spender(&OutPointKey::from_out_point(&input)),
            Some(Some(incumbent.unpack()))
        );
    }
    let dup = entry(
        &store,
        spend(1802, &[input.clone(), input.clone()], &[]),
        Source::Local,
    );
    assert!(
        matches!(resolve(&store, &dup, &config()).unwrap(), Resolution::Rejected(Reject::Resolve(OutPointError::Dead(p)), _) if p == input)
    );
    let bad_group = TransactionBuilder::default()
        .version(1803u32)
        .output(CellOutput::default())
        .output_data(Bytes::from_static(b"invalid group").pack())
        .build();
    store.accept_pending(bad_group.clone());
    let gp = out(&bad_group.hash());
    let bad_cand = entry(
        &store,
        funded_tx(input.clone(), 19_999_998_000)
            .as_advanced_builder()
            .cell_dep(
                CellDep::new_builder()
                    .out_point(gp.clone())
                    .dep_type(DepType::DepGroup)
                    .build(),
            )
            .build(),
        Source::Local,
    );
    assert!(
        matches!(resolve(&store, &bad_cand, &config()).unwrap(), Resolution::Rejected(Reject::Resolve(OutPointError::InvalidDepGroup(p)), _) if p == gp)
    );

    // 2. Same verified proof rejects with Dead when RBF disabled, replaces when RBF enabled.
    let cand = entry(
        &store,
        funded_tx(input.clone(), 19_999_998_000),
        Source::Local,
    );
    let mut cfg = config();
    let backing = resolved(&store, &cand, &cfg);
    assert_eq!(backing.fee, Capacity::shannons(2000));
    let proof = run_verify(&store, &cand, backing, &cfg, &RwLock::new(init_cache()))
        .await
        .unwrap();
    let (_, rej) = commit_verified(&store, &cand, None, &proof, &cfg, Admission::Commit).unwrap();
    assert!(matches!(rej, Some(Reject::Resolve(OutPointError::Dead(p))) if p == input));
    assert!(store.is_accepted(&incumbent) && store.owner_of(&cand.hash()).is_none());

    cfg.min_rbf_rate = FeeRate::from_u64(1000);
    let (_, rej) = commit_verified(&store, &cand, None, &proof, &cfg, Admission::Commit).unwrap();
    assert!(rej.is_none());
    assert!(
        store
            .owner_of(&incumbent)
            .is_none_or(|o| o.accepted().is_none())
    );
    assert!(store.is_accepted(&cand.hash()) && !store.is_faulted());
}

#[tokio::test]
async fn verified_from_vm_rejects_mismatched_script_rules_and_cell_origins() {
    use ckb_types::core::{
        EpochNumberWithFraction, HeaderBuilder, TransactionInfo, cell::ResolvedTransaction,
    };
    use ckb_verification::{
        TxVerifyEnv,
        cache::{ScriptVerificationRules, TxVerificationCacheKey},
    };

    let (consensus, funding_hash) = funded_test_genesis(2, 20_000_000_000);
    let (_chain, snapshot) = chain_store(Arc::clone(&consensus));
    let genesis_hash = snapshot.tip_header().hash();
    let store = Store::new(Arc::clone(&snapshot), &config()).unwrap();

    // Include genesis as a header_dep so the confirmed input cell's origin is
    // visible to header/extension syscalls and bound into `cell_origins`.
    let tx_with_header = funded_tx(OutPoint::new(funding_hash, 0), 19_999_998_000)
        .as_advanced_builder()
        .header_dep(genesis_hash.clone())
        .build();
    let owner = entry(&store, tx_with_header.clone(), Source::Local);
    let backing = resolved(&store, &owner, &config());
    let tx_env = environment(status(&snapshot, &owner.proposal()), &snapshot);

    // Run canonical VM verification (cache miss) and cache-hit reuse to get genuine proofs.
    let cache = RwLock::new(init_cache());
    let verified_miss = run_verify(&store, &owner, Arc::clone(&backing), &config(), &cache)
        .await
        .expect("canonical VM verification succeeds");
    let verified_hit = run_verify(&store, &owner, Arc::clone(&backing), &config(), &cache)
        .await
        .expect("cached proof reuse succeeds");
    let proof = verified_miss.scripts().proof().expect("VM proof present");
    assert_eq!(
        Some(proof),
        verified_hit.scripts().proof(),
        "cache hit and VM execution must preserve identical proof identity"
    );

    // Positive control: matching (resolved, consensus, tx_env) seals Verified.
    let (ctx_ok, _) = VerificationContext::bind(
        Arc::clone(&backing),
        snapshot.cloned_consensus(),
        snapshot.as_data_loader(),
        Arc::new(tx_env.clone()),
    );
    assert!(ctx_ok.seal(proof, 0, Duration::ZERO).is_ok());

    // Negative 1: same witness hash, different ScriptVerificationRules (e.g. post-fork V2 vs V0).
    let future_header = HeaderBuilder::default()
        .number(1_000_000u64)
        .epoch(EpochNumberWithFraction::new(100_000, 0, 1))
        .build();
    let tx_env_future = TxVerifyEnv::new_submit(&future_header);
    assert_ne!(
        ScriptVerificationRules::from_env(snapshot.consensus(), &tx_env_future),
        proof.key().script_rules(),
        "test fixture must exercise distinct script rules"
    );
    let (ctx_future, _) = VerificationContext::bind(
        Arc::clone(&backing),
        snapshot.cloned_consensus(),
        snapshot.as_data_loader(),
        Arc::new(tx_env_future),
    );
    assert!(matches!(
        ctx_future.seal(proof, 0, Duration::ZERO),
        Err(Error::Fault("verified proof identity mismatch"))
    ));

    // Negative 2: same witness hash and same script rules, different visible cell_origins.
    let mut alt_rtx: ResolvedTransaction = backing.transaction.as_ref().clone();
    assert!(
        alt_rtx.resolved_inputs[0]
            .transaction_info
            .as_ref()
            .is_some_and(|info| info.block_hash == genesis_hash),
        "original resolved input must carry the visible genesis block origin"
    );
    alt_rtx.resolved_inputs[0].transaction_info = Some(TransactionInfo {
        block_number: 1,
        block_epoch: EpochNumberWithFraction::new(0, 1, 1000),
        block_hash: ckb_types::packed::Byte32::new([0x5a; 32]),
        index: 0,
    });
    let alt_resolved = Resolved::try_new(
        Arc::new(alt_rtx),
        backing.fee,
        backing.view,
        backing.premises.clone(),
        backing.pool_cells.clone(),
        None,
    )
    .unwrap();
    assert_eq!(
        alt_resolved.transaction.transaction.witness_hash(),
        backing.transaction.transaction.witness_hash(),
        "witness hash must be identical"
    );
    assert_ne!(
        TxVerificationCacheKey::from_resolved(
            &alt_resolved.transaction,
            proof.key().script_rules()
        ),
        proof.key(),
        "visible cell origin change must alter TxVerificationCacheKey"
    );
    let (ctx_alt, _) = VerificationContext::bind(
        alt_resolved,
        snapshot.cloned_consensus(),
        snapshot.as_data_loader(),
        Arc::new(tx_env),
    );
    assert!(matches!(
        ctx_alt.seal(proof, 0, Duration::ZERO),
        Err(Error::Fault("verified proof identity mismatch"))
    ));
}
