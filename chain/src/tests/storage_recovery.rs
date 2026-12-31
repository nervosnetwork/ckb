//! Crash at committed block boundaries, not during a write or a power loss.
use super::util::test_consensus;
use crate::ChainServiceScope;
use ckb_app_config::DBConfig;
use ckb_shared::{Shared, SharedBuilder};
use ckb_store::ChainStore;
use ckb_test_chain_utils::{MockChain, MockStore, create_multi_outputs_transaction};
use ckb_types::{core::BlockView, prelude::*};
use ckb_verification_traits::Switch;
use std::{
    env, fs,
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

const CHILD_DIR: &str = "CKB_CHAIN_RECOVERY_TEST_DIR";
const CHILD_HEIGHT: &str = "CKB_CHAIN_RECOVERY_TEST_HEIGHT";

// Regenerate the expected chain from genesis, independently of the recovered database.
fn blocks() -> Vec<BlockView> {
    let consensus = test_consensus();
    let store = MockStore::default();
    store.store().init(&consensus).unwrap();
    let genesis = consensus.genesis_block();
    let mut chain = MockChain::new(genesis.header(), &consensus);
    let first = create_multi_outputs_transaction(&genesis.transactions()[1], vec![0], 2, vec![1]);
    let second = create_multi_outputs_transaction(&first, vec![0], 2, vec![2]);
    chain.gen_block_with_proposal_txs(vec![first.clone(), second.clone()], &store);
    chain.gen_empty_block(&store);
    chain.gen_block_with_commit_txs(vec![first], &store, false);
    chain.gen_block_with_commit_txs(vec![second], &store, false);
    chain.gen_empty_block(&store);
    chain.blocks().clone()
}

fn check_prefix(shared: &Shared, blocks: &[BlockView]) -> Result<(), String> {
    let store = shared.store();
    let tip = blocks.last().unwrap().hash();
    assert_eq!(shared.snapshot().tip_hash(), tip);
    assert_eq!(store.get_tip_header().unwrap().hash(), tip);
    for block in blocks {
        let height = block.number();
        let hash = block.hash();
        if store.get_block_hash(height).as_ref() != Some(&hash)
            || store.get_block_number(&hash) != Some(height)
        {
            return Err(format!("canonical index mismatch at height {height}"));
        }
        assert_eq!(
            store.get_block(&hash).unwrap().data().as_slice(),
            block.data().as_slice(),
            "block {height}"
        );
        for (index, tx) in block.transactions().iter().enumerate() {
            let (stored, info) = store
                .get_transaction_with_info(&tx.hash())
                .ok_or_else(|| format!("missing transaction at {height}:{index}"))?;
            assert_eq!(info.block_hash, hash);
            assert_eq!(info.block_number, height);
            assert_eq!(info.block_epoch, block.epoch());
            assert_eq!(info.index, index);
            assert_eq!(
                stored.data().as_slice(),
                tx.data().as_slice(),
                "transaction at {height}:{index}"
            );
        }
    }
    Ok(())
}

fn advance(root: &Path, from: usize, to: usize) -> (Shared, ChainServiceScope) {
    let expected = blocks();
    let config = DBConfig {
        path: root.join("db"),
        ..Default::default()
    };
    let (shared, mut pack) = SharedBuilder::new(
        "ckb",
        root,
        &config,
        None,
        ckb_async_runtime::new_background_runtime(),
        test_consensus(),
    )
    .unwrap()
    .header_map_tmp_dir(Some(root.to_path_buf()))
    .build()
    .unwrap();
    // Check before starting services that could rebuild or advance the chain.
    if from > 0 {
        check_prefix(&shared, &expected[..from]).unwrap();
    }
    let scope = ChainServiceScope::new(pack.take_chain_services_builder());
    for block in &expected[from..to] {
        assert!(
            scope
                .chain_controller()
                .blocking_process_block_with_switch(
                    Arc::new(block.clone()),
                    Switch::DISABLE_EXTENSION,
                )
                .unwrap()
        );
    }
    check_prefix(&shared, &expected[..to]).unwrap();
    (shared, scope)
}

#[test]
fn repeated_crashes_preserve_chain_and_transaction_indexes() {
    if let Some(root) = env::var_os(CHILD_DIR) {
        let height: usize = env::var(CHILD_HEIGHT).unwrap().parse().unwrap();
        let root = Path::new(&root);
        let (_shared, _scope) = advance(root, if height == 3 { 0 } else { 3 }, height);
        fs::write(root.join(format!("ready-{height}")), []).unwrap();
        // Hold the DB open until killed. EOF also releases us if the parent exits early.
        std::io::stdin().read_line(&mut String::new()).unwrap();
        return;
    }

    let root = tempfile::tempdir().unwrap();
    for height in [3, 4] {
        let marker = root.path().join(format!("ready-{height}"));
        let mut child = Command::new(env::current_exe().unwrap())
            .stdin(Stdio::piped())
            .args([
                "--exact",
                "tests::storage_recovery::repeated_crashes_preserve_chain_and_transaction_indexes",
                "--nocapture",
            ])
            // A killed child cannot run TempDir destructors.
            .env("TMPDIR", root.path())
            .env("TEMP", root.path())
            .env("TMP", root.path())
            .env(CHILD_DIR, root.path())
            .env(CHILD_HEIGHT, height.to_string())
            .spawn()
            .unwrap();
        let start = Instant::now();
        while !marker.exists() {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("child exited before checkpoint {height}: {status}");
            }
            if start.elapsed() > Duration::from_secs(60) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("timed out waiting for checkpoint {height}");
            }
            thread::sleep(Duration::from_millis(10));
        }
        child.kill().unwrap();
        assert!(!child.wait().unwrap().success());
    }
    let (_shared, _scope) = advance(root.path(), 4, 5);
}

#[test]
fn matching_tip_does_not_hide_a_missing_canonical_index() {
    let root = tempfile::tempdir().unwrap();
    let (shared, _scope) = advance(root.path(), 0, 4);
    let expected = blocks();
    let txn = shared.store().begin_transaction();
    let height: ckb_types::packed::Uint64 = 2u64.into();
    txn.delete(ckb_db_schema::COLUMN_INDEX, height.as_slice())
        .unwrap();
    txn.commit().unwrap();
    assert_eq!(
        check_prefix(&shared, &expected[..4]).unwrap_err(),
        "canonical index mismatch at height 2"
    );
}

#[test]
fn matching_tip_does_not_hide_a_missing_transaction_index() {
    let root = tempfile::tempdir().unwrap();
    let (shared, _scope) = advance(root.path(), 0, 4);
    let expected = blocks();
    let txn = shared.store().begin_transaction();
    let hash = &expected[2].tx_hashes()[1];
    txn.delete(ckb_db_schema::COLUMN_TRANSACTION_INFO, hash.as_slice())
        .unwrap();
    txn.commit().unwrap();
    assert_eq!(
        check_prefix(&shared, &expected[..4]).unwrap_err(),
        "missing transaction at 3:1"
    );
}
