use ckb_chain_spec::consensus::ConsensusBuilder;
use ckb_db::{RocksDB, Schema};
use ckb_db_schema::{
    COLUMN_BLOCK_EPOCH, COLUMN_BLOCK_EXT, COLUMN_BLOCK_FILTER, COLUMN_BLOCK_FILTER_HASH,
    COLUMN_HASH_INDEX, block_key,
};
use ckb_freezer::Freezer;
use ckb_types::{core::BlockExt, packed, prelude::*};
use tempfile::TempDir;

use crate::{db::ChainDB, store::ChainStore};

#[test]
fn save_and_get_block() {
    let tmp_dir = TempDir::new().unwrap();
    let db = RocksDB::open_in(&tmp_dir, Schema::V1);
    let store = ChainDB::new(db, Default::default());
    let consensus = ConsensusBuilder::default().build();
    let block = consensus.genesis_block();

    let hash = block.hash();
    let txn = store.begin_transaction();
    txn.insert_block(block).unwrap();
    txn.commit().unwrap();
    assert_eq!(block, &store.get_block(&hash).unwrap());
}

#[test]
fn save_and_get_block_with_transactions() {
    let tmp_dir = TempDir::new().unwrap();
    let db = RocksDB::open_in(&tmp_dir, Schema::V1);
    let store = ChainDB::new(db, Default::default());
    let block = packed::Block::new_builder()
        .transactions(
            (0..3)
                .map(|_| packed::Transaction::new_builder().build())
                .collect::<Vec<_>>(),
        )
        .build()
        .into_view();

    let hash = block.hash();
    let txn = store.begin_transaction();
    txn.insert_block(&block).unwrap();
    txn.commit().unwrap();
    assert_eq!(block, store.get_block(&hash).unwrap());
}

#[test]
fn save_and_get_block_ext() {
    let tmp_dir = TempDir::new().unwrap();
    let db = RocksDB::open_in(&tmp_dir, Schema::V1);
    let store = ChainDB::new(db, Default::default());
    let consensus = ConsensusBuilder::default().build();
    let block = consensus.genesis_block();

    let ext = BlockExt {
        received_at: block.timestamp(),
        total_difficulty: block.difficulty(),
        total_uncles_count: block.data().uncles().len() as u64,
        verified: Some(true),
        txs_fees: vec![],
        cycles: None,
        txs_sizes: None,
    };

    let hash = block.hash();
    let txn = store.begin_transaction();
    txn.insert_block(block).unwrap();
    txn.insert_block_ext(block.number(), &hash, &ext).unwrap();
    txn.commit().unwrap();
    assert_eq!(ext, store.get_block_ext(&hash).unwrap());
}

#[test]
fn index_store() {
    let tmp_dir = TempDir::new().unwrap();
    let db = RocksDB::open_in(&tmp_dir, Schema::V1);
    let store = ChainDB::new(db, Default::default());
    let consensus = ConsensusBuilder::default().build();
    let block = consensus.genesis_block();
    let hash = block.hash();
    store.init(&consensus).unwrap();
    assert_eq!(hash, store.get_block_hash(0).unwrap());

    assert_eq!(
        block.difficulty(),
        store.get_block_ext(&hash).unwrap().total_difficulty
    );

    assert_eq!(block.number(), store.get_block_number(&hash).unwrap());

    assert_eq!(block.header(), store.get_tip_header().unwrap());
}

#[test]
fn get_block_number_returns_only_main_chain_blocks() {
    let tmp_dir = TempDir::new().unwrap();
    let db = RocksDB::open_in(&tmp_dir, Schema::V1);
    let store = ChainDB::new(db, Default::default());
    let consensus = ConsensusBuilder::default().build();
    let genesis_hash = consensus.genesis_block().hash();

    store.init(&consensus).unwrap();

    let raw = packed::RawHeader::new_builder()
        .parent_hash(genesis_hash.clone())
        .number(1u64)
        .build();
    let fork = packed::Block::new_builder()
        .header(packed::Header::new_builder().raw(raw).build())
        .transactions(vec![packed::Transaction::new_builder().build()])
        .build()
        .into_view();
    let fork_hash = fork.hash();

    let txn = store.begin_transaction();
    txn.insert_block(&fork).unwrap();
    txn.commit().unwrap();

    assert_eq!(store.get_block_number(&genesis_hash), Some(0));
    assert_eq!(store.get_block_number(&fork_hash), None);
    assert_eq!(store.get_block_header(&fork_hash), Some(fork.header()));
    assert_eq!(
        store.get_cellbase(&fork_hash),
        Some(fork.transactions()[0].clone())
    );
    assert!(store.block_exists(&fork_hash));
}

#[test]
fn get_ancestor_follows_the_stored_branch_across_cache_and_deletion() {
    use ckb_types::core::{BlockBuilder, EpochNumberWithFraction};

    let dir = TempDir::new().unwrap();
    let store = ChainDB::new(RocksDB::open_in(&dir, Schema::V1), Default::default());
    let consensus = ConsensusBuilder::default().build();
    store.init(&consensus).unwrap();
    let genesis = consensus.genesis_block();
    let child = |parent_hash, number, nonce: u128| {
        BlockBuilder::default()
            .parent_hash(parent_hash)
            .number(number)
            .epoch(EpochNumberWithFraction::new(0, number, 10))
            .nonce(nonce)
            .build()
    };
    let main = child(genesis.hash(), 1, 0);
    let fork = child(genesis.hash(), 1, 1);
    let tip = child(fork.hash(), 2, 0);
    let txn = store.begin_transaction();
    for block in [&main, &fork, &tip] {
        txn.insert_block(block).unwrap();
    }
    txn.attach_block(&main).unwrap();
    txn.commit().unwrap();

    for _ in 0..2 {
        assert_eq!(store.get_ancestor(&main.hash(), 0), Some(genesis.header()));
        assert_eq!(store.get_ancestor(&tip.hash(), 1), Some(fork.header()));
    }
    let snapshot = store.get_snapshot();
    let txn = store.begin_transaction();
    txn.delete_block(&fork).unwrap();
    txn.commit().unwrap();
    assert_eq!(snapshot.get_ancestor(&tip.hash(), 1), Some(fork.header()));
    assert_eq!(store.get_ancestor(&tip.hash(), 1), None);
    assert_eq!(store.get_ancestor(&main.hash(), 0), Some(genesis.header()));
}

#[test]
fn stored_block_number_preserves_snapshot_and_rollback_isolation() {
    let tmp_dir = TempDir::new().unwrap();
    let db = RocksDB::open_in(&tmp_dir, Schema::V1);
    let store = ChainDB::new(db, Default::default());
    let consensus = ConsensusBuilder::default().build();
    let genesis_hash = consensus.genesis_block().hash();

    store.init(&consensus).unwrap();

    let raw = packed::RawHeader::new_builder()
        .parent_hash(genesis_hash)
        .number(1u64)
        .build();
    let fork = packed::Block::new_builder()
        .header(packed::Header::new_builder().raw(raw).build())
        .transactions(vec![packed::Transaction::new_builder().build()])
        .build()
        .into_view();
    let fork_hash = fork.hash();

    let before_snapshot = store.get_snapshot();

    // Uncommitted insert must not leak to existing snapshots or survive rollback.
    let txn = store.begin_transaction();
    txn.insert_block(&fork).unwrap();
    assert_eq!(txn.get_stored_block_number(&fork_hash), Some(1));
    assert_eq!(before_snapshot.get_stored_block_number(&fork_hash), None);
    assert_eq!(store.get_stored_block_number(&fork_hash), None);
    drop(txn);

    assert_eq!(store.get_stored_block_number(&fork_hash), None);
    assert!(!store.block_exists(&fork_hash));

    // Committed insert must still be invisible to earlier snapshots, but visible to new ones.
    let txn = store.begin_transaction();
    txn.insert_block(&fork).unwrap();
    txn.commit().unwrap();

    assert_eq!(before_snapshot.get_stored_block_number(&fork_hash), None);
    let after_snapshot = store.get_snapshot();
    assert_eq!(after_snapshot.get_stored_block_number(&fork_hash), Some(1));
    assert_eq!(
        after_snapshot.get_block_header(&fork_hash),
        Some(fork.header())
    );
}

#[test]
fn delete_block_invalidates_cache_after_commit_against_concurrent_repopulation() {
    let tmp_dir = TempDir::new().unwrap();
    let db = RocksDB::open_in(&tmp_dir, Schema::V1);
    let store = ChainDB::new(db, Default::default());
    let consensus = ConsensusBuilder::default().build();
    let genesis_hash = consensus.genesis_block().hash();

    store.init(&consensus).unwrap();

    let raw = packed::RawHeader::new_builder()
        .parent_hash(genesis_hash)
        .number(1u64)
        .build();
    let block = packed::Block::new_builder()
        .header(packed::Header::new_builder().raw(raw).build())
        .build()
        .into_view();
    let block_hash = block.hash();

    let txn = store.begin_transaction();
    txn.insert_block(&block).unwrap();
    txn.commit().unwrap();

    // Warm the shared header cache.
    assert_eq!(store.get_block_header(&block_hash), Some(block.header()));

    // Start a delete transaction, then simulate a concurrent reader repopulating the shared cache
    // before the transaction commits.
    let delete_txn = store.begin_transaction();
    delete_txn.delete_block(&block).unwrap();
    assert_eq!(store.get_block_header(&block_hash), Some(block.header()));

    // Once commit succeeds, the post-commit invalidation must clear the repopulated cache entry.
    delete_txn.commit().unwrap();
    assert!(!store.block_exists(&block_hash));
    assert_eq!(store.get_block_header(&block_hash), None);
}

#[test]
fn delete_block_prevents_surviving_snapshot_from_repopulating_live_cache() {
    let tmp_dir = TempDir::new().unwrap();
    let db = RocksDB::open_in(&tmp_dir, Schema::V1);
    let store = ChainDB::new(db, Default::default());
    let consensus = ConsensusBuilder::default().build();
    let genesis_hash = consensus.genesis_block().hash();

    store.init(&consensus).unwrap();

    let pre_insert_snapshot = store.get_snapshot();

    let raw = packed::RawHeader::new_builder()
        .parent_hash(genesis_hash)
        .number(1u64)
        .build();
    let tx = packed::Transaction::default();
    let proposal = packed::ProposalShortId::new([7u8; 10]);
    let extension = packed::Bytes::from(vec![1u8, 2, 3, 4]);
    let block = packed::BlockV1::new_builder()
        .header(packed::Header::new_builder().raw(raw).build())
        .transactions(packed::TransactionVec::new_builder().push(tx).build())
        .proposals(
            packed::ProposalShortIdVec::new_builder()
                .push(proposal)
                .build(),
        )
        .extension(extension.clone())
        .build()
        .as_v0()
        .into_view();
    let block_hash = block.hash();

    let txn = store.begin_transaction();
    txn.insert_block(&block).unwrap();
    txn.commit().unwrap();

    // Warm the shared caches via the live store; an earlier snapshot must still not see the block.
    assert_eq!(store.get_block_header(&block_hash), Some(block.header()));
    assert!(!pre_insert_snapshot.block_exists(&block_hash));
    assert_eq!(pre_insert_snapshot.get_block_header(&block_hash), None);

    // A dropped delete is visible only within its own transaction.
    let surviving_snapshot = store.get_snapshot();
    let rolled_back = store.begin_transaction();
    rolled_back.delete_block(&block).unwrap();
    assert!(rolled_back.get_packed_block(&block_hash).is_none());
    drop(rolled_back);
    assert_eq!(store.get_packed_block(&block_hash), Some(block.data()));
    assert_eq!(
        surviving_snapshot.get_packed_block(&block_hash),
        Some(block.data())
    );

    let delete_txn = store.begin_transaction();
    delete_txn.delete_block(&block).unwrap();
    delete_txn.commit().unwrap();

    // The surviving snapshot legitimately reads the deleted block and repopulates the shared cache.
    assert!(surviving_snapshot.block_exists(&block_hash));
    assert_eq!(
        surviving_snapshot.get_packed_block(&block_hash),
        Some(block.data())
    );
    assert_eq!(
        surviving_snapshot.get_block_header(&block_hash),
        Some(block.header())
    );
    assert_eq!(
        surviving_snapshot
            .get_block_uncles(&block_hash)
            .map(|u| u.data().as_slice().to_vec()),
        Some(block.uncles().data().as_slice().to_vec())
    );
    assert_eq!(
        surviving_snapshot
            .get_block_proposal_txs_ids(&block_hash)
            .map(|p| p.as_slice().to_vec()),
        Some(block.data().proposals().as_slice().to_vec())
    );
    assert_eq!(
        surviving_snapshot
            .get_block_extension(&block_hash)
            .map(|e| e.as_slice().to_vec()),
        Some(extension.as_slice().to_vec())
    );
    assert_eq!(
        surviving_snapshot.get_block_txs_hashes(&block_hash),
        block.tx_hashes().to_vec()
    );

    // Live store views must still report the deleted block as absent despite the repopulated cache.
    assert!(!store.block_exists(&block_hash));
    assert_eq!(store.get_block_header(&block_hash), None);
    assert!(store.get_block_uncles(&block_hash).is_none());
    assert!(store.get_block_proposal_txs_ids(&block_hash).is_none());
    assert!(store.get_block_extension(&block_hash).is_none());
    assert!(store.get_block_txs_hashes(&block_hash).is_empty());
    assert_eq!(store.get_block(&block_hash), None);
    assert!(store.get_packed_block(&block_hash).is_none());
}

#[test]
fn delete_block_removes_hash_index_and_block_keyed_metadata() {
    let tmp_dir = TempDir::new().unwrap();
    let db = RocksDB::open_in(&tmp_dir, Schema::V1);
    let store = ChainDB::new(db, Default::default());
    let consensus = ConsensusBuilder::default().build();
    let genesis_hash = consensus.genesis_block().hash();

    store.init(&consensus).unwrap();

    let raw = packed::RawHeader::new_builder()
        .parent_hash(genesis_hash)
        .number(1u64)
        .build();
    let block = packed::Block::new_builder()
        .header(packed::Header::new_builder().raw(raw).build())
        .build()
        .into_view();
    let block_hash = block.hash();
    let block_key = block_key(block.number(), &block_hash);
    let ext = BlockExt {
        received_at: block.timestamp(),
        total_difficulty: block.difficulty(),
        total_uncles_count: block.data().uncles().len() as u64,
        verified: Some(false),
        txs_fees: vec![],
        cycles: None,
        txs_sizes: None,
    };

    let txn = store.begin_transaction();
    txn.insert_block(&block).unwrap();
    txn.attach_block(&block).unwrap();
    txn.insert_block_ext(block.number(), &block_hash, &ext)
        .unwrap();
    txn.insert_raw(COLUMN_BLOCK_EPOCH, &block_key, b"epoch")
        .unwrap();
    txn.insert_raw(COLUMN_BLOCK_FILTER, &block_key, b"filter")
        .unwrap();
    txn.insert_raw(COLUMN_BLOCK_FILTER_HASH, &block_key, b"filter_hash")
        .unwrap();
    txn.commit().unwrap();

    assert!(store.block_exists(&block_hash));
    assert_eq!(store.get_block_number(&block_hash), Some(block.number()));
    assert_eq!(
        store.get_block_hash(block.number()),
        Some(block_hash.clone())
    );
    assert_eq!(store.get_block_ext(&block_hash), Some(ext));

    let txn = store.begin_transaction();
    txn.delete_block(&block).unwrap();
    txn.commit().unwrap();

    assert!(!store.block_exists(&block_hash));
    assert_eq!(store.get_block(&block_hash), None);
    assert_eq!(store.get_block_number(&block_hash), None);
    assert_eq!(store.get_block_hash(block.number()), None);
    assert_eq!(store.get_block_ext(&block_hash), None);
    assert!(
        store
            .get(COLUMN_HASH_INDEX, block_hash.as_slice())
            .is_none()
    );
    assert!(store.get(COLUMN_BLOCK_EXT, &block_key).is_none());
    assert!(store.get(COLUMN_BLOCK_EPOCH, &block_key).is_none());
    assert!(store.get(COLUMN_BLOCK_FILTER, &block_key).is_none());
    assert!(store.get(COLUMN_BLOCK_FILTER_HASH, &block_key).is_none());
}

#[test]
fn get_transaction_from_initialized_store() {
    let tmp_dir = TempDir::new().unwrap();
    let db = RocksDB::open_in(&tmp_dir, Schema::V1);
    let store = ChainDB::new(db, Default::default());
    let consensus = ConsensusBuilder::default().build();
    let block = consensus.genesis_block();
    let block_hash = block.hash();
    let tx = block.transactions()[0].clone();
    let tx_hash = tx.hash();

    store.init(&consensus).unwrap();

    let (found_tx, found_block_hash) = store.get_transaction(&tx_hash).unwrap();
    assert_eq!(found_block_hash, block_hash);
    assert_eq!(found_tx, tx);
}

#[test]
fn freeze_blockv0() {
    let tmp_dir = TempDir::new().unwrap();
    let db = RocksDB::open_in(&tmp_dir, Schema::V1);
    let tmp_dir2 = TempDir::new().unwrap();
    let freezer = Freezer::open_in(&tmp_dir2).expect("tmp freezer");
    let store = ChainDB::new_with_freezer(db, freezer.clone(), Default::default());

    let raw = packed::RawHeader::new_builder().number(1u64).build();
    let block = packed::Block::new_builder()
        .header(packed::Header::new_builder().raw(raw).build())
        .build()
        .into_view();

    let block_hash = block.hash();

    let txn = store.begin_transaction();
    txn.insert_block(&block).expect("insert block");
    txn.commit().expect("commit");

    freezer
        .freeze(2, |_number| Some(block.clone()))
        .expect("freeze");

    assert_eq!(store.get_block(&block_hash), Some(block));
}

#[test]
fn freeze_blockv1_with_extension() {
    let tmp_dir = TempDir::new().unwrap();
    let db = RocksDB::open_in(&tmp_dir, Schema::V1);
    let tmp_dir2 = TempDir::new().unwrap();
    let freezer = Freezer::open_in(&tmp_dir2).expect("tmp freezer");
    let store = ChainDB::new_with_freezer(db, freezer.clone(), Default::default());

    let extension: packed::Bytes = [1u8; 96].into();
    let raw = packed::RawHeader::new_builder().number(1u64).build();
    let block = packed::BlockV1::new_builder()
        .header(packed::Header::new_builder().raw(raw).build())
        .extension(extension)
        .build()
        .as_v0()
        .into_view();

    let block_hash = block.hash();

    let txn = store.begin_transaction();
    txn.insert_block(&block).expect("insert block");
    txn.commit().expect("commit");

    freezer
        .freeze(2, |_number| Some(block.clone()))
        .expect("freeze");

    let block = store.get_block(&block_hash).expect("get_block");
    assert_eq!(store.get_block(&block_hash), Some(block));
}

#[test]
fn freezer_get_block_keeps_hash_lookup_contract_for_same_height_side_block() {
    let tmp_dir = TempDir::new().unwrap();
    let db = RocksDB::open_in(&tmp_dir, Schema::V1);
    let tmp_dir2 = TempDir::new().unwrap();
    let freezer = Freezer::open_in(&tmp_dir2).expect("tmp freezer");
    let store = ChainDB::new_with_freezer(db, freezer.clone(), Default::default());

    let frozen_block = packed::Block::new_builder()
        .header(
            packed::Header::new_builder()
                .raw(packed::RawHeader::new_builder().number(1u64).build())
                .nonce(1u128)
                .build(),
        )
        .build()
        .into_view();
    let side_block = packed::Block::new_builder()
        .header(
            packed::Header::new_builder()
                .raw(packed::RawHeader::new_builder().number(1u64).build())
                .nonce(2u128)
                .build(),
        )
        .build()
        .into_view();
    let side_hash = side_block.hash();
    assert_ne!(frozen_block.hash(), side_hash);

    let txn = store.begin_transaction();
    txn.insert_block(&frozen_block).unwrap();
    txn.insert_block(&side_block).unwrap();
    txn.commit().unwrap();

    freezer
        .freeze(2, |_number| Some(frozen_block.clone()))
        .expect("freeze");

    assert_eq!(store.get_block(&side_hash), Some(side_block));
}

#[test]
fn freezer_get_transaction_keeps_hash_lookup_contract_for_same_height_side_tx() {
    let tmp_dir = TempDir::new().unwrap();
    let db = RocksDB::open_in(&tmp_dir, Schema::V1);
    let tmp_dir2 = TempDir::new().unwrap();
    let freezer = Freezer::open_in(&tmp_dir2).expect("tmp freezer");
    let store = ChainDB::new_with_freezer(db, freezer.clone(), Default::default());

    let frozen_tx = packed::Transaction::new_builder()
        .raw(packed::RawTransaction::new_builder().version(1u32).build())
        .build()
        .into_view();
    let side_tx = packed::Transaction::new_builder()
        .raw(packed::RawTransaction::new_builder().version(2u32).build())
        .build()
        .into_view();
    let side_tx_hash = side_tx.hash();
    assert_ne!(frozen_tx.hash(), side_tx_hash);

    let frozen_block = packed::Block::new_builder()
        .header(
            packed::Header::new_builder()
                .raw(packed::RawHeader::new_builder().number(1u64).build())
                .nonce(1u128)
                .build(),
        )
        .transactions(vec![frozen_tx.data()])
        .build();
    let frozen_block = frozen_block.into_view();
    let side_block = packed::Block::new_builder()
        .header(
            packed::Header::new_builder()
                .raw(packed::RawHeader::new_builder().number(1u64).build())
                .nonce(2u128)
                .build(),
        )
        .transactions(vec![side_tx.data()])
        .build();
    let side_block = side_block.into_view();
    let side_block_hash = side_block.hash();
    assert_ne!(frozen_block.hash(), side_block_hash);

    let txn = store.begin_transaction();
    txn.insert_block(&frozen_block).unwrap();
    txn.insert_block(&side_block).unwrap();
    txn.attach_block(&side_block).unwrap();
    txn.commit().unwrap();

    freezer
        .freeze(2, |_number| Some(frozen_block.clone()))
        .expect("freeze");

    let (tx, tx_info) = store
        .get_transaction_with_info(&side_tx_hash)
        .expect("get side transaction");
    assert_eq!(tx, side_tx);
    assert_eq!(tx_info.block_hash, side_block_hash);
}
