use super::*;
use crate::authority::chain::ClearScope;
use crate::authority::{
    chain, jobs, membership,
    model::{FullReason, Phase, Resolved, Source, Status},
    service::ComputePermit,
    tests::common::*,
};
use ckb_chain_spec::consensus::ConsensusBuilder;
use ckb_snapshot::Snapshot;
use ckb_types::packed::OutPoint;
use ckb_verification::cache::init_cache;
use std::{sync::Arc, time::Duration};

fn template_snapshot() -> Arc<Snapshot> {
    template_snapshot_with_child(None)
}

fn fixture() -> Arc<Driver> {
    fixture_with_miner(template_config(60_000))
}

fn fixture_with_miner(miner: ckb_app_config::BlockAssemblerConfig) -> Arc<Driver> {
    let snapshot = template_snapshot();
    let store = Store::new(Arc::clone(&snapshot), &config()).unwrap();
    let assembler = BlockAssembler::new(miner, snapshot).unwrap();
    Driver::new(
        store,
        assembler,
        Arc::new(RwLock::new(ckb_verification::cache::init_cache())),
        config().max_ancestors_count,
    )
}

#[tokio::test]
async fn only_configured_miner_notifications_start_a_delivery_task() {
    for (http, script, interval) in [
        (false, false, 60_000),
        (true, false, 60_000),
        (false, true, 60_000),
        (true, true, 60_000),
        (true, true, 0),
    ] {
        let mut miner = template_config(interval);
        if http {
            miner.notify.push("http://127.0.0.1/".parse().unwrap());
        }
        if script {
            miner.notify_scripts.push("example-notifier".to_owned());
        }
        let driver = fixture_with_miner(miner);
        let mut tasks = JoinSet::new();
        driver.start(&mut tasks);
        assert_eq!(
            tasks.len(),
            if interval != 0 && (http || script) {
                2
            } else {
                1
            }
        );
        // This current-thread runtime has not polled the tasks yet.
        driver.store.stop();
        while let Some(result) = tasks.join_next().await {
            result.unwrap().unwrap();
        }
    }
}

async fn within<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .expect("template event completes")
}

fn deadline() -> tokio::time::Instant {
    tokio::time::Instant::now() + crate::constants::BLOCK_TEMPLATE_TIMEOUT
}

fn selected(driver: &Driver) -> Arc<CurrentTemplate> {
    driver
        .assembler
        .current
        .read()
        .clone()
        .expect("a template has been published")
}

async fn accept_canonical_child(
    driver: &Driver,
    nonce: u32,
) -> (Arc<Resolved>, ScriptVerificationProof) {
    let parent = funded_parent(nonce, 20_000_000_000);
    accept(&driver.store, parent.clone(), 1, 1, Status::Proposed);
    let candidate = entry(
        &driver.store,
        funded_tx(OutPoint::new(parent.hash(), 0), 19_999_999_000),
        Source::Local,
    );
    let jobs::Resolution::Ready(resolved) =
        jobs::resolve(&driver.store, &candidate, &config()).unwrap()
    else {
        panic!("canonical child resolves its pool input and genesis script");
    };
    let (_commands, mut commands) = tokio::sync::watch::channel(ckb_script::ChunkCommand::Resume);
    let verified = jobs::verify(
        &driver.store,
        &candidate,
        Arc::clone(&resolved),
        &config(),
        &driver.cache,
        &mut commands,
        &ComputePermit::for_test(),
    )
    .await
    .unwrap();
    let (_, rejection) = membership::commit_admission(
        &driver.store,
        &candidate,
        None,
        &verified,
        &config(),
        membership::Admission::Commit,
    )
    .unwrap();
    assert!(rejection.is_none());
    let owner = driver.store.point(&candidate.hash()).1.unwrap();
    let mut accepted = owner.accepted().unwrap().clone();
    let proof = accepted.scripts.proof().unwrap();
    assert_eq!(proof, verified.scripts().proof().unwrap());
    accepted.forced_status = Some(Status::Proposed);
    // Replace the fixture's proposal phase without changing its verified body.
    replace(&driver.store, owner, Phase::Accepted(accepted));
    (resolved, proof)
}

fn canonical_fixture() -> Arc<Driver> {
    let snapshot = chain_snapshot();
    Driver::new(
        Store::new(Arc::clone(&snapshot), &config()).unwrap(),
        BlockAssembler::new(template_config(60_000), snapshot).unwrap(),
        Arc::new(RwLock::new(init_cache())),
        config().max_ancestors_count,
    )
}

#[tokio::test]
async fn selected_proof_survives_cache_loss_and_contention_without_bypassing_identity() {
    let driver = canonical_fixture();
    let (resolved, proof) = accept_canonical_child(&driver, 7190).await;
    assert!(proof.cycles() > 0);
    *driver.cache.write().await = init_cache();
    assert!(driver.cache.read().await.lookup(&proof.key()).is_none());
    let mut packing = Cache::default();
    driver.rebuild(&mut packing).unwrap();
    assert!(
        selected(&driver)
            .json
            .transactions
            .iter()
            .any(|transaction| transaction.hash == resolved.transaction.transaction.hash().into())
    );
    assert_eq!(driver.cache.read().await.lookup(&proof.key()), Some(proof));

    let previous_work: u64 = selected(&driver).json.work_id.into();
    let mut guard = driver.cache.write().await;
    *guard = init_cache();
    // A held writer is an observable contention condition on a one-worker
    // runtime. Publishing another template must not wait for that writer.
    driver.rebuild(&mut packing).unwrap();
    assert!(u64::from(selected(&driver).json.work_id) > previous_work);
    assert!(guard.lookup(&proof.key()).is_none());
    drop(guard);
    driver.rebuild(&mut packing).unwrap();
    assert_eq!(driver.cache.read().await.lookup(&proof.key()), Some(proof));
}

#[tokio::test]
async fn template_refreshes_only_final_transaction_proofs() {
    let driver = canonical_fixture();
    let (kept, proof) = accept_canonical_child(&driver, 7191).await;
    let (proposal, _) = accept_canonical_child(&driver, 7192).await;
    let (filtered, _) = accept_canonical_child(&driver, 7193).await;
    let captured = driver.store.capture_accepted();
    let max_ancestors = config().max_ancestors_count;
    let mut cache = Cache::default();
    let selection = cache.selection_captured(&captured, max_ancestors).unwrap();
    let (selected, _, packed_owners) = cache
        .pack_transactions(
            &selection,
            &captured,
            max_ancestors,
            TemplatePackingLimits::new(usize::MAX, u64::MAX),
        )
        .unwrap();
    let kept_pos = selected
        .iter()
        .position(|entry| entry.transaction().hash() == kept.transaction.transaction.hash())
        .unwrap();
    let (_, proofs) = TemplateSource::from_selected(
        captured.view,
        driver.store.state_read().accepted_detach_revision,
        std::iter::once(
            selection
                .candidates()
                .iter()
                .find(|c| c.hash() == &proposal.transaction.transaction.hash())
                .unwrap()
                .owner(),
        ),
        selected,
        &packed_owners,
        &CheckedPositions::Filtered(vec![kept_pos]),
    )
    .unwrap();
    assert_eq!(proofs, [proof]);
    assert_ne!(
        kept.transaction.transaction.hash(),
        filtered.transaction.transaction.hash()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn initial_reader_waits_for_the_first_publication() {
    let driver = fixture();
    let transaction = tx(7184);
    accept(&driver.store, transaction.clone(), 1, 1, Status::Pending);
    assert!(driver.assembler.get_current().is_none());
    let mut reader = Box::pin(driver.read(deadline()));
    assert!(futures_util::poll!(reader.as_mut()).is_pending());
    let task = tokio::spawn(Arc::clone(&driver).run());
    let output = within(reader).await.unwrap();
    assert_eq!(
        output.proposals,
        vec![transaction.proposal_short_id().into()]
    );
    driver.store.stop();
    within(task).await.unwrap().unwrap();
}

#[test]
fn published_template_retains_miner_content_without_resolved_metadata() {
    let driver = fixture();
    let transaction = tx(7183);
    let hash = accept(&driver.store, transaction.clone(), 1, 37, Status::Proposed);
    let owner = driver.store.point(&hash).1.unwrap();
    let resolved = Arc::downgrade(&owner.accepted().unwrap().resolution);
    driver.rebuild(&mut Cache::default()).unwrap();
    let current = selected(&driver);
    let expected = current.json.clone();
    assert_eq!(expected.transactions.len(), 1);
    assert_eq!(expected.transactions[0].data, transaction.data().into());
    assert_eq!(expected.transactions[0].cycles, Some(37.into()));

    delete(&driver.store, owner).unwrap();
    assert!(resolved.upgrade().is_none());
    let source = &current.source;
    assert!(matches!(
        driver.store.read_template(source, || ()),
        Err(Error::Stale)
    ));
    assert_eq!(current.json, expected);
}

#[test]
fn template_sources_follow_final_contents_and_overlapping_proposals() {
    let driver = fixture();
    let kept = tx(7180);
    let proposal = tx(7181);
    let filtered = tx(7182);
    for transaction in [&kept, &proposal, &filtered] {
        accept(&driver.store, transaction.clone(), 1, 1, Status::Proposed);
    }
    let captured = driver.store.capture_accepted();
    let mut cache = Cache::default();
    let selection = cache
        .selection_captured(&captured, driver.max_ancestors)
        .unwrap();
    let (selected, _, packed_owners) = cache
        .pack_transactions(
            &selection,
            &captured,
            driver.max_ancestors,
            TemplatePackingLimits::new(usize::MAX, u64::MAX),
        )
        .unwrap();
    let kept_pos = selected
        .iter()
        .position(|entry| entry.transaction().hash() == kept.hash())
        .unwrap();
    let proposal_owner = selection
        .candidates()
        .iter()
        .find(|c| c.hash() == &proposal.hash())
        .unwrap()
        .owner();
    let (source, proofs) = TemplateSource::from_selected(
        captured.view,
        captured.accepted_detach_revision,
        std::iter::once(proposal_owner),
        selected,
        &packed_owners,
        &CheckedPositions::Filtered(vec![kept_pos]),
    )
    .unwrap();
    assert!(
        proofs.is_empty(),
        "trusted fixtures cannot seed canonical proof"
    );

    // A DAO-filtered owner is irrelevant unless its proposal was selected.
    delete(
        &driver.store,
        driver.store.point(&filtered.hash()).1.unwrap(),
    )
    .unwrap();
    driver.store.read_template(&source, || ()).unwrap();
    delete(
        &driver.store,
        driver.store.point(&proposal.hash()).1.unwrap(),
    )
    .unwrap();
    assert!(matches!(
        driver.store.read_template(&source, || ()),
        Err(Error::Stale)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_parent_in_a_coherent_capture_faults_and_releases_template_readers() {
    let driver = fixture();
    let child = tx(7199);
    accept(&driver.store, child.clone(), 1, 1, Status::Proposed);
    let owner = driver.store.point(&child.hash()).1.unwrap();
    let mut accepted = owner.accepted().unwrap().clone();
    accepted.parents.insert(hash_key(&tx(7198).hash()));
    replace(&driver.store, owner, Phase::Accepted(accepted));
    let mut reader = Box::pin(driver.read(deadline()));
    assert!(futures_util::poll!(reader.as_mut()).is_pending());
    assert!(matches!(
        within(Arc::clone(&driver).run()).await,
        Err(Error::Fault(_))
    ));
    assert!(driver.store.is_faulted());
    assert!(matches!(within(reader).await, Err(Error::Fault(_))));
    assert!(driver.assembler.get_current().is_none());
}

#[test]
fn selected_transaction_outside_its_captured_owner_faults_template_source() {
    let driver = fixture();
    let hash = accept(&driver.store, tx(7196), 1, 1, Status::Proposed);
    let owner = driver.store.point(&hash).1.unwrap();
    let outsider = TxEntry::dummy_resolve(tx(7197), 1, ckb_types::core::Capacity::shannons(1), 100);
    let result = TemplateSource::from_selected(
        0,
        0,
        std::iter::empty(),
        &[outsider],
        &PackedOwners::Upgraded(vec![owner]),
        &CheckedPositions::All(1),
    );
    assert!(matches!(
        result,
        Err(Error::Fault(
            "selected transaction outside template candidates"
        ))
    ));
}

#[test]
fn uncle_arriving_after_preparation_retries_without_publishing_or_faulting() {
    use ckb_types::core::{BlockBuilder, EpochNumberWithFraction};

    let driver = fixture();
    accept(&driver.store, tx(7198), 1, 1, Status::Pending);
    let mut cache = Cache::default();
    driver.rebuild(&mut cache).unwrap();
    let previous = selected(&driver);
    let prepared = driver.prepare(&mut cache).unwrap();
    let uncle = BlockBuilder::default()
        .number(1)
        .epoch(EpochNumberWithFraction::new(0, 1, 10))
        .build()
        .as_uncle();
    driver
        .uncle(crate::block_assembler::BoundedCandidateUncle::try_new(uncle, usize::MAX).unwrap());
    let source = &prepared.current.source;
    driver
        .store
        .read_template(source, || ())
        .expect("uncle delivery does not change the captured chain or owners");

    assert!(matches!(driver.publish(prepared), Err(Error::Stale)));
    assert!(Arc::ptr_eq(&selected(&driver), &previous));
    assert_eq!(driver.assembler.candidate_uncles.lock().len(), 1);
    assert!(!driver.store.is_faulted());
    driver.rebuild(&mut cache).unwrap();
    assert!(!Arc::ptr_eq(&selected(&driver), &previous));
    assert!(!driver.store.is_faulted());
}

fn template_bytes(current: &CurrentTemplate) -> usize {
    // Exercise the public miner conversion, including all selected contents.
    let block: ckb_types::packed::Block = current.json.clone().into();
    block.serialized_size_without_uncle_proposals()
}

#[test]
fn mandatory_template_accepts_exact_byte_limit_and_rejects_one_byte_less() {
    let initial = fixture();
    initial.rebuild(&mut Cache::default()).unwrap();
    let required = template_bytes(&selected(&initial));
    assert!(required > 0);
    let snapshot = |limit| {
        template_snapshot_with_consensus(
            None,
            Arc::new(ConsensusBuilder::default().max_block_bytes(limit).build()),
        )
    };
    let exact_snapshot = snapshot(required as u64);
    let assembler =
        BlockAssembler::new(template_config(60_000), Arc::clone(&exact_snapshot)).unwrap();
    let exact = Driver::new(
        Store::new(exact_snapshot, &config()).unwrap(),
        assembler,
        Arc::new(RwLock::new(ckb_verification::cache::init_cache())),
        config().max_ancestors_count,
    );
    exact.rebuild(&mut Cache::default()).unwrap();
    let current = selected(&exact);
    // Construction consumes work ID zero while checking the empty template.
    assert_eq!(u64::from(current.json.work_id), 1);
    assert_eq!(template_bytes(&current), required);
    assert_eq!(u64::from(current.json.bytes_limit), required as u64);
    assert!(current.json.transactions.is_empty());
    assert!(current.json.proposals.is_empty());
    assert!(current.json.uncles.is_empty());
    let error = BlockAssembler::new(template_config(60_000), snapshot((required - 1) as u64))
        .err()
        .expect("mandatory content cannot exceed the consensus byte limit");
    assert!(matches!(
        error.downcast_ref::<BlockAssemblerError>(),
        Some(BlockAssemblerError::Overflow)
    ));
}

#[test]
fn template_build_reproposes_a_recovered_gap_then_packs_it_after_proposal() {
    let driver = fixture();
    let mut cache = Cache::default();
    let pending = tx(7100);
    let gap = tx(7101);
    accept(&driver.store, pending.clone(), 1, 1, Status::Pending);
    accept(&driver.store, gap.clone(), 1, 1, Status::Gap);
    driver.rebuild(&mut cache).unwrap();
    let output = selected(&driver);
    assert_eq!(
        output.json.parent_hash,
        driver.store.snapshot().1.tip_hash().into()
    );
    assert_eq!(
        output.json.proposals,
        vec![pending.proposal_short_id().into()]
    );
    let source = &output.source;
    driver.store.read_template(source, || ()).unwrap();
    let owner = driver.store.point(&gap.hash()).1.unwrap();
    let mut value = owner.accepted().unwrap().clone();
    value.forced_status = Some(Status::Pending);
    let pending_owner = replace(&driver.store, owner, Phase::Accepted(value));
    driver.rebuild(&mut cache).unwrap();
    assert_eq!(selected(&driver).json.proposals.len(), 2);
    let mut value = pending_owner.accepted().unwrap().clone();
    value.forced_status = Some(Status::Proposed);
    replace(&driver.store, pending_owner, Phase::Accepted(value));
    driver.rebuild(&mut cache).unwrap();
    let output = selected(&driver);
    assert_eq!(
        output.json.proposals,
        vec![pending.proposal_short_id().into()]
    );
    assert_eq!(output.json.transactions.len(), 1);
    assert_eq!(output.json.transactions[0].hash, gap.hash().into());
    assert!(template_bytes(&output) as u64 <= u64::from(output.json.bytes_limit));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unrelated_acceptance_does_not_invalidate_current_selected_output() {
    let driver = fixture();
    accept(&driver.store, tx(7102), 1, 1, Status::Pending);
    driver.rebuild(&mut Cache::default()).unwrap();
    let original = within(driver.read(deadline())).await.unwrap();
    accept(&driver.store, tx(7103), 1, 1, Status::Pending);
    let unchanged = within(driver.read(deadline())).await.unwrap();
    assert_eq!(unchanged.work_id, original.work_id);
    assert_eq!(unchanged.proposals, original.proposals);
    driver.rebuild(&mut Cache::default()).unwrap();
    assert_eq!(
        within(driver.read(deadline()))
            .await
            .unwrap()
            .proposals
            .len(),
        2
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_a_selected_proposal_requires_a_fresh_publication_before_read() {
    let driver = fixture();
    let hash = accept(&driver.store, tx(7104), 1, 1, Status::Pending);
    driver.rebuild(&mut Cache::default()).unwrap();
    let old = selected(&driver);
    let entry = driver.store.point(&hash).1.unwrap();
    membership::commit_removal(&driver.store, &entry, &config(), None).unwrap();
    let source = &old.source;
    assert!(matches!(
        driver.store.read_template(source, || ()),
        Err(Error::Stale)
    ));
    let task = tokio::spawn(Arc::clone(&driver).run());
    let output = within(driver.read(deadline())).await.unwrap();
    assert!(output.proposals.is_empty());
    driver.store.stop();
    within(task).await.unwrap().unwrap();
}

#[test]
fn prepared_template_cannot_rebind_a_reentered_selected_owner() {
    let driver = fixture();
    let mut cache = Cache::default();
    let transaction = tx(7105);
    let hash = accept(&driver.store, transaction.clone(), 1, 1, Status::Pending);
    let prepared = driver.prepare(&mut cache).unwrap().current;
    let old = driver.store.point(&hash).1.unwrap();
    membership::commit_removal(&driver.store, &old, &config(), None).unwrap();
    accept(&driver.store, transaction, 1, 1, Status::Pending);
    let source = &prepared.source;
    assert!(matches!(
        driver.store.read_template(source, || ()),
        Err(Error::Stale)
    ));
    let replacement = driver.prepare(&mut cache).unwrap().current;
    let source = &replacement.source;
    driver.store.read_template(source, || ()).unwrap();
    assert_eq!(replacement.json.proposals, prepared.json.proposals);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn identical_tip_clear_still_requires_a_new_template_source_and_joins() {
    let driver = fixture();
    accept(&driver.store, tx(7106), 1, 1, Status::Pending);
    driver.rebuild(&mut Cache::default()).unwrap();
    let old = selected(&driver);
    chain::commit_clear(&driver.store, ClearScope::All).unwrap();
    let source = &old.source;
    assert!(matches!(
        driver.store.read_template(source, || ()),
        Err(Error::Stale)
    ));
    let task = tokio::spawn(Arc::clone(&driver).run());
    let notify = tokio::spawn(Arc::clone(&driver).notify());
    assert!(
        within(driver.read(deadline()))
            .await
            .unwrap()
            .proposals
            .is_empty()
    );
    driver.store.stop();
    within(task).await.unwrap().unwrap();
    within(notify).await.unwrap().unwrap();
    assert!(matches!(driver.read(deadline()).await, Err(Error::Closed)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_new_source_build_does_not_return_the_previous_tip_template() {
    let driver = fixture();
    driver.rebuild(&mut Cache::default()).unwrap();
    let old = selected(&driver);
    let unavailable = crate::test_support::genesis_snapshot();
    chain::commit_clear(&driver.store, ClearScope::ResetTo(unavailable)).unwrap();
    let task = tokio::spawn(Arc::clone(&driver).run());
    assert!(matches!(
        within(driver.read(deadline())).await,
        Err(Error::Full(FullReason::Other("template build")))
    ));
    assert!(Arc::ptr_eq(&selected(&driver), &old));
    assert!(!driver.store.is_faulted());
    driver.store.stop();
    within(task).await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn coalescing_keeps_one_deadline_across_membership_and_state_wakes() {
    let driver = fixture();
    let run = Arc::clone(&driver).run();
    tokio::pin!(run);
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    let original = selected(&driver);

    accept(&driver.store, tx(7192), 1, 1, Status::Pending);
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    assert!(Arc::ptr_eq(&selected(&driver), &original));
    tokio::time::advance(Duration::from_millis(40)).await;
    accept(&driver.store, tx(7193), 1, 1, Status::Pending);
    // An unrelated template notification must neither build nor renew the deadline.
    driver.store.template_changed.notify_waiters();
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    assert!(Arc::ptr_eq(&selected(&driver), &original));
    tokio::time::advance(Duration::from_millis(59)).await;
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    assert!(Arc::ptr_eq(&selected(&driver), &original));
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    let current = selected(&driver);
    assert_eq!(
        u64::from(current.json.work_id),
        u64::from(original.json.work_id) + 1
    );
    assert_eq!(current.json.proposals.len(), 2);

    // Notifications already represented by the new capture are consumed.
    tokio::time::advance(Duration::from_millis(100)).await;
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    assert!(Arc::ptr_eq(&selected(&driver), &current));
    driver.store.stop();
    assert!(matches!(
        futures_util::poll!(run.as_mut()),
        std::task::Poll::Ready(Ok(()))
    ));
}

#[tokio::test(start_paused = true)]
async fn lifecycle_change_interrupts_coalescing_without_a_reader_request() {
    let driver = fixture();
    let run = Arc::clone(&driver).run();
    tokio::pin!(run);
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    let original = selected(&driver);
    accept(&driver.store, tx(7194), 1, 1, Status::Pending);
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    assert!(Arc::ptr_eq(&selected(&driver), &original));
    tokio::time::advance(Duration::from_millis(40)).await;
    chain::commit_clear(&driver.store, ClearScope::All).unwrap();
    let view = driver.store.snapshot().0;
    assert_ne!(view, original.source.view);
    // No driver.read or requested notification occurs in this test. One poll
    // must observe the lifecycle change without advancing the paused clock.
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    let current = selected(&driver);
    assert_eq!(current.source.view, view);
    assert_eq!(
        u64::from(current.json.work_id),
        u64::from(original.json.work_id) + 1
    );
    assert!(current.json.proposals.is_empty());
    tokio::time::advance(Duration::from_millis(100)).await;
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    assert!(Arc::ptr_eq(&selected(&driver), &current));
    driver.store.stop();
    assert!(matches!(
        futures_util::poll!(run.as_mut()),
        std::task::Poll::Ready(Ok(()))
    ));
}

#[tokio::test(start_paused = true)]
async fn terminal_state_during_coalescing_does_not_start_another_build() {
    for fault in [false, true] {
        let driver = fixture();
        let run = Arc::clone(&driver).run();
        tokio::pin!(run);
        assert!(futures_util::poll!(run.as_mut()).is_pending());
        let original = selected(&driver);
        accept(&driver.store, tx(7195), 1, 1, Status::Pending);
        assert!(futures_util::poll!(run.as_mut()).is_pending());
        assert!(Arc::ptr_eq(&selected(&driver), &original));
        if fault {
            driver.store.fault();
            assert!(matches!(
                futures_util::poll!(run.as_mut()),
                std::task::Poll::Ready(Err(Error::Fault("template generation")))
            ));
        } else {
            driver.store.stop();
            assert!(matches!(
                futures_util::poll!(run.as_mut()),
                std::task::Poll::Ready(Ok(()))
            ));
        }
        assert!(Arc::ptr_eq(&selected(&driver), &original));
        assert_eq!(
            driver.assembler.work_id.load(Ordering::SeqCst),
            u64::from(original.json.work_id) + 1
        );
    }
}

#[tokio::test(start_paused = true)]
async fn explicit_request_while_idle_starts_one_build_without_coalescing() {
    let driver = fixture();
    let run = Arc::clone(&driver).run();
    tokio::pin!(run);
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    let original = selected(&driver);
    let now = tokio::time::Instant::now();
    driver.requested.notify_one();
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    let current = selected(&driver);
    assert_eq!(tokio::time::Instant::now(), now);
    assert_eq!(
        u64::from(current.json.work_id),
        u64::from(original.json.work_id) + 1
    );
    tokio::time::advance(Duration::from_millis(100)).await;
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    assert!(Arc::ptr_eq(&selected(&driver), &current));
    driver.store.stop();
    assert!(matches!(
        futures_util::poll!(run.as_mut()),
        std::task::Poll::Ready(Ok(()))
    ));
}

#[tokio::test(start_paused = true)]
async fn same_view_selected_owner_reader_request_bypasses_coalescing() {
    let driver = fixture();
    let hash = accept(&driver.store, tx(7197), 1, 1, Status::Pending);
    let run = Arc::clone(&driver).run();
    tokio::pin!(run);
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    let original = selected(&driver);
    let entry = driver.store.point(&hash).1.unwrap();
    membership::commit_removal(&driver.store, &entry, &config(), None).unwrap();
    assert_eq!(driver.store.snapshot().0, original.source.view);
    assert!(driver.current(deadline()).unwrap().is_none());
    let now = tokio::time::Instant::now();
    let reader = driver.read(deadline());
    tokio::pin!(reader);
    // Both membership and the stale reader now request work. The reader's
    // explicit request must win without depending on select's random order.
    assert!(futures_util::poll!(reader.as_mut()).is_pending());
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    let current = selected(&driver);
    assert_eq!(current.source.view, original.source.view);
    assert_eq!(
        u64::from(current.json.work_id),
        u64::from(original.json.work_id) + 1
    );
    assert!(current.json.proposals.is_empty());
    assert!(matches!(
        futures_util::poll!(reader.as_mut()),
        std::task::Poll::Ready(Ok(output)) if output.proposals.is_empty()
    ));
    assert_eq!(tokio::time::Instant::now(), now);
    tokio::time::advance(Duration::from_millis(100)).await;
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    assert!(Arc::ptr_eq(&selected(&driver), &current));
    driver.store.stop();
    assert!(matches!(
        futures_util::poll!(run.as_mut()),
        std::task::Poll::Ready(Ok(()))
    ));
}

#[tokio::test(start_paused = true)]
async fn request_pending_before_startup_is_covered_by_the_first_capture() {
    let driver = fixture();
    driver.requested.notify_one();
    let next_work = driver.assembler.work_id.load(Ordering::SeqCst);
    let run = Arc::clone(&driver).run();
    tokio::pin!(run);
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    let current = selected(&driver);
    assert_eq!(u64::from(current.json.work_id), next_work);
    tokio::time::advance(Duration::from_millis(100)).await;
    assert!(futures_util::poll!(run.as_mut()).is_pending());
    assert!(Arc::ptr_eq(&selected(&driver), &current));
    driver.store.stop();
    assert!(matches!(
        futures_util::poll!(run.as_mut()),
        std::task::Poll::Ready(Ok(()))
    ));
}

#[tokio::test(start_paused = true)]
async fn changes_during_publication_remain_visible_to_the_running_driver() {
    use std::{
        future::Future,
        sync::Weak,
        task::{Context, Wake, Waker},
    };

    struct PublicationChange {
        driver: Weak<Driver>,
        membership: bool,
        fired: AtomicBool,
    }

    impl Wake for PublicationChange {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            if !self.fired.swap(true, Ordering::SeqCst) {
                let driver = self.driver.upgrade().unwrap();
                if self.membership {
                    accept(&driver.store, tx(7198), 1, 1, Status::Pending);
                } else {
                    driver.requested.notify_one();
                }
            }
        }
    }

    for membership in [false, true] {
        let mut miner = template_config(60_000);
        miner.notify.push("http://127.0.0.1/".parse().unwrap());
        let driver = fixture_with_miner(miner);
        let change = Arc::new(PublicationChange {
            driver: Arc::downgrade(&driver),
            membership,
            fired: AtomicBool::new(false),
        });
        let waker = Waker::from(Arc::clone(&change));
        let notification = driver.notification.notified();
        tokio::pin!(notification);
        assert!(
            notification
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        let next_work = driver.assembler.work_id.load(Ordering::SeqCst);
        let run = Arc::clone(&driver).run();
        tokio::pin!(run);
        // Publication wakes this observer after the first content was captured,
        // while rebuild is still on the stack and before run waits for changes.
        assert!(futures_util::poll!(run.as_mut()).is_pending());
        assert!(change.fired.load(Ordering::SeqCst));
        if membership {
            assert_eq!(u64::from(selected(&driver).json.work_id), next_work);
            assert!(selected(&driver).json.proposals.is_empty());
            tokio::time::advance(Duration::from_millis(100)).await;
            assert!(futures_util::poll!(run.as_mut()).is_pending());
        }
        let current = selected(&driver);
        assert_eq!(u64::from(current.json.work_id), next_work + 1);
        assert_eq!(current.json.proposals.len(), usize::from(membership));
        tokio::time::advance(Duration::from_millis(100)).await;
        assert!(futures_util::poll!(run.as_mut()).is_pending());
        assert!(Arc::ptr_eq(&selected(&driver), &current));
        driver.store.stop();
        assert!(matches!(
            futures_util::poll!(run.as_mut()),
            std::task::Poll::Ready(Ok(()))
        ));
    }
}

#[tokio::test(start_paused = true)]
async fn time_spent_in_the_dispatch_queue_is_not_renewed_by_the_driver() {
    let driver = fixture();
    let deadline = deadline();
    tokio::time::advance(crate::constants::BLOCK_TEMPLATE_TIMEOUT).await;
    assert!(matches!(
        driver.read(deadline).await,
        Err(Error::Full(FullReason::Other("template refresh timeout")))
    ));
    let requested = driver.requested.notified();
    tokio::pin!(requested);
    assert!(futures_util::poll!(requested).is_pending());
}

#[tokio::test(start_paused = true)]
async fn template_refresh_wait_has_one_deadline_and_keeps_valid_cache_available() {
    let driver = fixture();
    driver.rebuild(&mut Cache::default()).unwrap();
    let old = selected(&driver);
    chain::commit_clear(&driver.store, ClearScope::All).unwrap();
    let retained = Arc::strong_count(&old);
    let read = driver.read(deadline());
    tokio::pin!(read);
    assert!(futures_util::poll!(&mut read).is_pending());
    assert_eq!(Arc::strong_count(&old), retained);
    tokio::time::advance(crate::constants::BLOCK_TEMPLATE_TIMEOUT / 2).await;
    // A completed but stale shared build may wake readers. That wake must not
    // renew a request's original deadline under repeated source changes.
    driver.store.template_updated.notify_waiters();
    assert!(futures_util::poll!(&mut read).is_pending());
    tokio::time::advance(crate::constants::BLOCK_TEMPLATE_TIMEOUT / 2).await;
    driver.store.template_updated.notify_waiters();
    assert!(matches!(
        read.await,
        Err(Error::Full(FullReason::Other("template refresh timeout")))
    ));
    assert!(Arc::ptr_eq(&selected(&driver), &old));
    assert!(!driver.store.is_faulted());
    driver.rebuild(&mut Cache::default()).unwrap();
    assert!(driver.read(deadline()).await.unwrap().proposals.is_empty());
    driver.store.stop();
    assert!(matches!(driver.read(deadline()).await, Err(Error::Closed)));
}

#[test]
fn same_view_reuses_only_mandatory_payloads_and_consumes_a_fresh_work_id() {
    use ckb_types::prelude::Entity;
    let driver = fixture();
    driver.rebuild(&mut Cache::default()).unwrap();
    let old = selected(&driver);
    let previous_references = Arc::strong_count(&old);
    let point = old.cellbase.data().as_slice().as_ptr();
    accept(&driver.store, tx(7190), 1, 1, Status::Pending);
    let prepared = driver.prepare(&mut Cache::default()).unwrap().current;
    assert_eq!(prepared.source.view, old.source.view);
    assert_eq!(prepared.cellbase.data().as_slice().as_ptr(), point);
    assert_eq!(prepared.extension, old.extension);
    assert_eq!(
        u64::from(prepared.json.work_id),
        u64::from(old.json.work_id) + 1
    );
    assert!(old.json.proposals.is_empty());
    assert_eq!(prepared.json.proposals.len(), 1);
    assert_eq!(Arc::strong_count(&old), previous_references);
    driver.assembler.work_id.store(u64::MAX, Ordering::SeqCst);
    let error = driver
        .prepare(&mut Cache::default())
        .err()
        .expect("a reused basis must still check work-ID exhaustion");
    assert!(matches!(
        error,
        BuildError::Assembly(error)
            if matches!(error.downcast_ref::<BlockAssemblerError>(),
                Some(BlockAssemblerError::CounterExhausted("work id")))
    ));
}

#[test]
fn identical_tip_new_view_rebuilds_mandatory_parts_and_enforces_its_byte_limit() {
    use ckb_types::prelude::Entity;
    let driver = fixture();
    driver.rebuild(&mut Cache::default()).unwrap();
    let old = selected(&driver);
    let point = old.cellbase.data().as_slice().as_ptr();
    chain::commit_clear(&driver.store, ClearScope::All).unwrap();
    let prepared = driver.prepare(&mut Cache::default()).unwrap().current;
    assert_ne!(prepared.source.view, old.source.view);
    assert_eq!(prepared.json.parent_hash, old.json.parent_hash);
    assert_ne!(prepared.cellbase.data().as_slice().as_ptr(), point);
    assert_eq!(prepared.cellbase, old.cellbase);
    let too_small = template_snapshot_with_consensus(
        None,
        Arc::new(
            ConsensusBuilder::default()
                .max_block_bytes((template_bytes(&old) - 1) as u64)
                .build(),
        ),
    );
    chain::commit_clear(&driver.store, ClearScope::ResetTo(too_small)).unwrap();
    let error = driver
        .prepare(&mut Cache::default())
        .err()
        .expect("the new view cannot reuse the old byte limit");
    assert!(matches!(
        error,
        BuildError::Assembly(error)
            if matches!(error.downcast_ref::<BlockAssemblerError>(), Some(BlockAssemblerError::Overflow))
    ));
}

#[tokio::test(start_paused = true)]
async fn template_waiters_observe_stop_and_fault_without_a_running_driver() {
    for fault in [false, true] {
        let driver = fixture();
        let request = driver.read(deadline());
        tokio::pin!(request);
        assert!(futures_util::poll!(request.as_mut()).is_pending());
        if fault {
            driver.store.fault();
            assert!(matches!(
                futures_util::poll!(request.as_mut()),
                std::task::Poll::Ready(Err(Error::Fault("template generation")))
            ));
        } else {
            driver.store.stop();
            assert!(matches!(
                futures_util::poll!(request.as_mut()),
                std::task::Poll::Ready(Err(Error::Closed))
            ));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn background_batching_survives_disabled_delivery_and_honors_short_intervals() {
    for (configured, delay) in [(0, 100), (25, 25), (800, 100)] {
        let driver = fixture_with_miner(template_config(configured));
        let run = Arc::clone(&driver).run();
        tokio::pin!(run);
        assert!(futures_util::poll!(run.as_mut()).is_pending());
        let initial: u64 = selected(&driver).json.work_id.into();
        for nonce in 7200..7216 {
            accept(&driver.store, tx(nonce), 1, 1, Status::Pending);
            assert!(futures_util::poll!(run.as_mut()).is_pending());
        }
        tokio::time::advance(Duration::from_millis(delay - 1)).await;
        assert!(futures_util::poll!(run.as_mut()).is_pending());
        assert_eq!(u64::from(selected(&driver).json.work_id), initial);
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(futures_util::poll!(run.as_mut()).is_pending());
        let batch = selected(&driver);
        assert_eq!(u64::from(batch.json.work_id), initial + 1);
        assert_eq!(batch.json.proposals.len(), 16);

        accept(&driver.store, tx(7216), 1, 1, Status::Pending);
        assert!(futures_util::poll!(run.as_mut()).is_pending());
        assert!(Arc::ptr_eq(&selected(&driver), &batch));
        tokio::time::advance(Duration::from_millis(delay / 2)).await;
        driver.requested.notify_one();
        assert!(futures_util::poll!(run.as_mut()).is_pending());
        let interrupted = selected(&driver);
        assert_eq!(u64::from(interrupted.json.work_id), initial + 2);
        assert_eq!(interrupted.json.proposals.len(), 17);
        tokio::time::advance(Duration::from_millis(delay)).await;
        assert!(futures_util::poll!(run.as_mut()).is_pending());
        assert!(Arc::ptr_eq(&selected(&driver), &interrupted));
        driver.store.stop();
        assert!(matches!(run.await, Ok(())));
    }
}

#[tokio::test(start_paused = true)]
async fn miner_delivery_respects_the_full_interval_without_delaying_shutdown() {
    let driver = fixture_with_miner(template_config(800));
    // No current template or external endpoint is needed to observe delivery
    // slots. A second publication stays pending across unrelated state wakes.
    let delivery = Arc::clone(&driver).notify();
    tokio::pin!(delivery);
    driver.notification.notify_one();
    assert!(futures_util::poll!(delivery.as_mut()).is_pending());
    driver.notification.notify_one();
    driver.store.changed.notify_waiters();
    tokio::time::advance(Duration::from_millis(799)).await;
    assert!(futures_util::poll!(delivery.as_mut()).is_pending());
    assert!(futures_util::poll!(std::pin::pin!(driver.notification.notified())).is_ready());
    driver.notification.notify_one();
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(futures_util::poll!(delivery.as_mut()).is_pending());
    assert!(futures_util::poll!(std::pin::pin!(driver.notification.notified())).is_pending());
    driver.store.stop();
    assert!(matches!(
        futures_util::poll!(delivery.as_mut()),
        std::task::Poll::Ready(Ok(()))
    ));
}

#[tokio::test]
async fn template_source_from_selected_subsequence_merge_and_boundaries() {
    use ckb_types::core::Capacity;

    let driver = canonical_fixture();
    let prop_hash = accept(&driver.store, output_tx(7_500), 1_000, 10, Status::Pending);
    let prop_owner = driver.store.point(&prop_hash).1.unwrap();

    // Create 5 canonical VM-verified owners with real ScriptVerificationProofs so we verify
    // only final retained transactions contribute proofs and validity constraints.
    let mut owners = Vec::new();
    let mut entries = Vec::new();
    let mut expected_proofs = Vec::new();
    for i in 0..5u32 {
        let (resolved, proof) = accept_canonical_child(&driver, 7_510 + i).await;
        let hash = resolved.transaction.transaction.hash();
        let owner = driver.store.point(&hash).1.unwrap();
        let acc = owner.accepted().unwrap();
        entries.push(TxEntry::new(
            Arc::clone(&resolved.transaction),
            acc.scripts.cycles(),
            acc.fee,
            acc.size,
        ));
        owners.push(owner);
        expected_proofs.push(proof);
    }

    let (view, removal_rev) = {
        let state = driver.store.state_read();
        (state.view, state.accepted_detach_revision)
    };

    let packed_owners = PackedOwners::Upgraded(owners.clone());
    // Empty, all kept (both All & Filtered), first/middle/consecutive/tail/all filtered, and proposal prefix cases.
    let (all_source, all_proofs) = TemplateSource::from_selected(
        view,
        removal_rev,
        [&prop_owner],
        &entries,
        &packed_owners,
        &CheckedPositions::All(entries.len()),
    )
    .unwrap();
    assert_eq!(all_proofs.len(), entries.len());
    assert_eq!(all_source.selected_owners.len(), 1 + entries.len());

    let cases: &[(&[usize], &[usize])] = &[
        (&[], &[]),
        (&[0], &[0, 1, 2, 3, 4]),
        (&[0], &[1, 2, 3, 4]), // first filtered
        (&[0], &[0, 1, 3, 4]), // middle filtered
        (&[0], &[0, 4]),       // consecutive middle filtered
        (&[0], &[0, 1, 2, 3]), // tail filtered
        (&[0], &[]),           // all txs filtered, proposal kept
    ];
    for &(prop_sel, kept) in cases {
        let props: Vec<&Arc<Entry>> = prop_sel.iter().map(|_| &prop_owner).collect();
        let (source, proofs) = TemplateSource::from_selected(
            view,
            removal_rev,
            props.iter().copied(),
            &entries,
            &packed_owners,
            &CheckedPositions::Filtered(kept.to_vec()),
        )
        .unwrap();
        assert_eq!(proofs.len(), kept.len());
        assert_eq!(source.selected_owners.len(), prop_sel.len() + kept.len());
        for (proof, &idx) in proofs.iter().zip(kept.iter()) {
            assert_eq!(proof.key(), expected_proofs[idx].key());
            assert_eq!(proof.cycles(), expected_proofs[idx].cycles());
        }
        assert!(driver.store.read_template(&source, || ()).is_ok());
    }

    // External (mismatched identity), out-of-order, duplicate, and out-of-bounds positions must fault.
    let external_tx = TxEntry::new(
        Arc::new(ckb_types::core::cell::ResolvedTransaction::dummy_resolve(
            output_tx(7_599),
        )),
        10,
        Capacity::shannons(10),
        100,
    );
    assert!(matches!(
        TemplateSource::from_selected(
            view,
            removal_rev,
            [],
            &[external_tx],
            &packed_owners,
            &CheckedPositions::All(1),
        ),
        Err(Error::Fault(_))
    ));
    for bad in [
        CheckedPositions::Filtered(vec![2, 1]),
        CheckedPositions::Filtered(vec![1, 1]),
        CheckedPositions::Filtered(vec![entries.len()]),
        CheckedPositions::All(entries.len() + 1),
    ] {
        assert!(matches!(
            TemplateSource::from_selected(view, removal_rev, [], &entries, &packed_owners, &bad,),
            Err(Error::Fault(_))
        ));
    }

    // Removing a DAO-filtered owner keeps TemplateSource valid; removing a kept owner invalidates it.
    let (filtered_source, _) = TemplateSource::from_selected(
        view,
        removal_rev,
        [&prop_owner],
        &entries,
        &packed_owners,
        &CheckedPositions::Filtered(vec![0, 4]),
    )
    .unwrap();
    delete(&driver.store, Arc::clone(&owners[2])).unwrap();
    assert!(
        driver.store.read_template(&filtered_source, || ()).is_ok(),
        "removing a DAO-filtered owner must not invalidate the template source"
    );
    delete(&driver.store, Arc::clone(&owners[4])).unwrap();
    assert!(
        matches!(
            driver.store.read_template(&filtered_source, || ()),
            Err(Error::Stale)
        ),
        "removing a retained block owner must invalidate the template source"
    );
}

#[tokio::test]
async fn template_reuses_validated_dao_across_pending_churn_and_recomputes_on_proposed_change() {
    use ckb_types::{packed::ProposalShortId, prelude::Unpack};

    let driver = canonical_fixture();
    let mut cache = Cache::default();

    let (resolved, _) = accept_canonical_child(&driver, 7_600).await;
    let proposed_hash = resolved.transaction.transaction.hash();

    // First build validates DAO via calc_dao and records ValidatedDao in `cache`.
    // `accept_canonical_child` admits both parent and child as Proposed.
    let first = driver.prepare(&mut cache).unwrap().current;
    assert_eq!(first.json.transactions.len(), 2);
    assert_eq!(first.json.transactions[1].hash, proposed_hash.unpack());

    // Pure Pending churn hits CachedPacked + ValidatedDao and matches a fresh cold build.
    let pending_hash = accept(&driver.store, output_tx(7_601), 1_000, 10, Status::Pending);
    let warm = driver.prepare(&mut cache).unwrap().current;
    let cold = driver.prepare(&mut Cache::default()).unwrap().current;
    assert_eq!(warm.json.dao, first.json.dao);
    assert_eq!(warm.json.dao, cold.json.dao);
    assert_eq!(warm.json.transactions.len(), cold.json.transactions.len());
    assert_eq!(warm.json.proposals, cold.json.proposals);
    assert!(
        warm.json
            .proposals
            .contains(&ProposalShortId::from_tx_hash(&pending_hash).into())
    );
    assert!(u64::from(warm.json.work_id) > u64::from(first.json.work_id));

    // Removing the Proposed child invalidates ValidatedDao and matches a fresh cold build.
    delete(&driver.store, driver.store.point(&proposed_hash).1.unwrap()).unwrap();
    let after_remove = driver.prepare(&mut cache).unwrap().current;
    let fresh_after_remove = driver.prepare(&mut Cache::default()).unwrap().current;
    assert_eq!(after_remove.json.transactions.len(), 1);
    assert_eq!(after_remove.json.dao, fresh_after_remove.json.dao);
}
