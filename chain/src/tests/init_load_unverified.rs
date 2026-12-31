use crate::{delete_unverified_block, init_load_unverified::InitLoadUnverified};
use ckb_shared::SharedBuilder;
use ckb_store::ChainStore;
use ckb_types::core::{BlockBuilder, EpochNumberWithFraction};

#[test]
fn startup_skips_deleted_candidate_and_keeps_scanning() {
    let (shared, _) = SharedBuilder::with_temp_db().build().unwrap();
    let store = shared.store();
    let candidate = |height: u64| {
        BlockBuilder::default()
            .number(height)
            .epoch(EpochNumberWithFraction::new(0, height, 10))
            .build()
    };
    let first = candidate(1);
    let removed = candidate(2);
    let orphan = candidate(4);
    let txn = store.begin_transaction();
    for block in [&first, &removed, &orphan] {
        txn.insert_block(block).unwrap();
    }
    txn.commit().unwrap();

    let mut found = Vec::new();
    InitLoadUnverified::scan_unverified_blocks(store, 1..=4, |block| {
        found.push(block.hash());
        if block.hash() == first.hash() {
            // Simulate cleanup while the index iterator still holds the old keys.
            assert!(store.get_block_header(&removed.hash()).is_some());
            delete_unverified_block(
                store,
                removed.hash(),
                removed.number(),
                removed.parent_hash(),
            );
            assert!(store.get_unfrozen_block(&removed.hash()).is_none());
        }
    });
    assert_eq!(found, [first.hash(), orphan.hash()]);
}
