//! A persisted orphan should connect on parent delivery across a process restart.
use ckb_chain::{ChainServiceScope, LonelyBlock};
use ckb_shared::{Shared, SharedBuilder, SharedPackage};
use ckb_store::ChainStore;
use ckb_test_chain_utils::{
    MockStore, always_success_cellbase, always_success_consensus, dao_data,
};
use ckb_types::{
    core::{BlockBuilder, BlockView, Capacity},
    prelude::*,
};
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

fn wait_until(ready: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

fn start(shared: &Shared, mut pack: SharedPackage) -> ChainServiceScope {
    let scope = ChainServiceScope::new(pack.take_chain_services_builder());
    let ctl = scope.chain_controller();
    assert!(wait_until(
        || !ctl.is_verifying_unverified_blocks_on_startup()
    ));
    // A synchronous genesis request drains earlier startup messages from the input queue.
    ctl.blocking_process_block(Arc::new(shared.consensus().genesis_block().clone()))
        .unwrap();
    scope
}

fn open(source: &Shared, path: &Path) -> (Shared, ChainServiceScope) {
    let config = ckb_app_config::DBConfig {
        path: path.to_owned(),
        ..Default::default()
    };
    let (shared, pack) = SharedBuilder::new(
        "ckb",
        path,
        &config,
        None,
        source.async_handle().clone(),
        source.consensus().clone(),
    )
    .unwrap()
    .build()
    .unwrap();
    let chain = start(&shared, pack);
    (shared, chain)
}

// Generate blocks on a separate chain and require full verification in parent-first order.
fn next(source: &Shared, scope: &ChainServiceScope) -> Arc<BlockView> {
    let snapshot = source.snapshot();
    let parent = snapshot.tip_header();
    let number = parent.number() + 1;
    let consensus = source.consensus();
    let store = MockStore::new(parent, source.store());
    let tx = always_success_cellbase(number, Capacity::zero(), consensus);
    let dao = dao_data(consensus, parent, std::slice::from_ref(&tx), &store, false);
    let epoch = consensus
        .next_epoch_ext(parent, &snapshot.borrow_as_data_loader())
        .unwrap()
        .epoch();
    let root = snapshot.chain_root_mmr(parent.number()).get_root().unwrap();
    let block = Arc::new(
        BlockBuilder::default()
            .parent_hash(parent.hash())
            .number(number)
            .timestamp(parent.timestamp() + 1)
            .compact_target(epoch.compact_target())
            .epoch(epoch.number_with_fraction(number))
            .transaction(tx)
            .dao(dao)
            .extension(Some(root.calc_mmr_hash().as_bytes().into()))
            .build(),
    );
    assert!(
        scope
            .chain_controller()
            .blocking_process_block(Arc::clone(&block))
            .unwrap()
    );
    block
}

fn receive(shared: &Shared, scope: &ChainServiceScope, child: &Arc<BlockView>) {
    let ctl = scope.chain_controller();
    ctl.asynchronous_process_lonely_block(LonelyBlock {
        block: Arc::clone(child),
        switch: None,
        verify_callback: None,
    });
    assert!(wait_until(|| ctl.orphan_blocks_len() == 1));
    assert!(shared.store().get_block(&child.hash()).is_some());
    assert!(shared.store().get_block_ext(&child.hash()).is_none());
    assert_eq!(shared.snapshot().tip_number(), 0);
}

#[test]
fn persisted_orphan_connects_after_restart() {
    const WORKER: &str = "CKB_TEST_ORPHAN_CHILD_DB";
    let (source, pack) = SharedBuilder::with_temp_db()
        .consensus(always_success_consensus())
        .build()
        .unwrap();
    let scope = start(&source, pack);
    let parent = next(&source, &scope);
    let child = next(&source, &scope);
    assert_eq!(source.snapshot().tip_hash(), child.hash());
    if let Some(path) = std::env::var_os(WORKER) {
        let (shared, chain) = open(&source, Path::new(&path));
        receive(&shared, &chain, &child);
        // Exit after receipt committed, without running shutdown destructors.
        std::process::exit(42);
    }
    let root = tempfile::tempdir().unwrap();
    for restart in [false, true] {
        let path = root.path().join(if restart { "reopen" } else { "control" });
        if restart {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "persisted_orphan_connects_after_restart"])
                .env(WORKER, &path)
                .env("TMPDIR", root.path())
                .env("TMP", root.path())
                .env("TEMP", root.path())
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(42));
        }
        let (shared, chain) = open(&source, &path);
        let ctl = chain.chain_controller();
        if !restart {
            receive(&shared, &chain, &child);
        }
        assert!(shared.store().get_block(&child.hash()).is_some());
        assert!(shared.store().get_block_ext(&child.hash()).is_none());
        let restored = ctl.orphan_blocks_len();
        assert!(ctl.blocking_process_block(Arc::clone(&parent)).unwrap());
        assert!(
            wait_until(|| shared.snapshot().tip_hash() == child.hash()),
            "child did not connect after parent delivery, restart={restart}, orphans before parent={restored}"
        );
        assert_eq!(
            shared
                .store()
                .get_block_ext(&child.hash())
                .unwrap()
                .verified,
            Some(true)
        );
        assert_eq!(restored, 1);
        assert_eq!(ctl.orphan_blocks_len(), 0);
    }
}
