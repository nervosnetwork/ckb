use crate::{
    component::sort_key::{AncestorsScoreSortKey, TransactionPriority},
    core::{entry::Status, ranks::RankedPriorities},
    tests::common::{
        store::{insert_accepted_leaf, store},
        txs::{config, output_tx, tx},
    },
};
use ckb_types::{
    core::{Capacity, tx_pool::get_transaction_weight},
    packed::Byte32,
};

#[test]
fn chunked_ranks_match_sorted_reference_across_splits_and_removals() {
    let store = store();
    let mut ranks = RankedPriorities::default();
    let mut reference = Vec::new();
    let mut owners = Vec::new();
    for i in 0..1_000u32 {
        let fee = u64::from((i * 37) % 113);
        let mut hash = [0u8; 32];
        hash[..4].copy_from_slice(&i.to_be_bytes());
        let id = insert_accepted_leaf(
            &store,
            tx(i).fake_hash(Byte32::new(hash)),
            fee,
            1,
            Status::Pending,
        );
        let owner = store.must_owner(&id);
        let value = owner.accepted().unwrap();
        let weight = get_transaction_weight(value.size, 1);
        let score = AncestorsScoreSortKey {
            fee: Capacity::shannons(fee),
            weight,
            ancestors_fee: Capacity::shannons(fee),
            ancestors_weight: weight,
        };
        assert!(ranks.update(None, Some((&owner, Status::Pending)), None));
        reference.push(TransactionPriority {
            hash,
            arrival: owner.arrival,
            score,
        });
        owners.push(owner);
    }
    reference.sort();
    for (idx, p) in reference.iter().enumerate() {
        assert_eq!(
            ranks.rank(p.hash, p.arrival, &p.score),
            reference.len() - idx
        );
    }
    for owner in owners.iter().step_by(2) {
        assert!(ranks.remove(owner));
        assert!(ranks.ancestors(1, &owner.hash_bytes()).is_none());
        reference.retain(|p| p.hash != owner.hash_bytes());
    }
    assert!(ranks.covers(usize::MAX));
    for (idx, p) in reference.iter().enumerate() {
        assert_eq!(
            ranks.rank(p.hash, p.arrival, &p.score),
            reference.len() - idx
        );
    }
}

#[test]
fn invalidation_retires_ranks_off_lock_and_rejects_stale_install() {
    use crate::core::entry::hash_key;
    use std::sync::Arc;

    let store = store();
    let limit = config().max_ancestors_count;
    let a = insert_accepted_leaf(&store, output_tx(8_100), 1_000, 10, Status::Pending);
    let b = insert_accepted_leaf(&store, output_tx(8_101), 2_000, 10, Status::Pending);

    // Populate unproposed ranks directly on Store.
    let (v0, r0, owners0, snap0) = {
        let state = store.state_read();
        (
            state.view,
            state.accepted_revision,
            state.collect_owners(true),
            Arc::clone(&state.snapshot),
        )
    };
    let (initial_ranks, _) =
        RankedPriorities::rebuild(&owners0, &snap0, limit, owners0.len(), &hash_key(&a)).unwrap();
    store.install_unproposed_ranks(v0, r0, initial_ranks);

    // Direct invalidation transfers the populated index into `retired` without
    // clobbering it on subsequent empty invalidations.
    let (view, accepted_revision, owners, snapshot) = {
        let mut state = store.state_write();
        assert!(state.unproposed_ranks(limit).is_some());
        let mut retired = None;
        state.invalidate_ranks(&mut retired);
        assert!(retired.is_some());
        assert!(state.unproposed_ranks(limit).is_none());
        state.invalidate_ranks(&mut retired);
        assert!(
            retired.is_some(),
            "re-invalidating an already-empty index must not clobber the retired slot"
        );
        (
            state.view,
            state.accepted_revision,
            state.collect_owners(true),
            Arc::clone(&state.snapshot),
        )
    };

    let (stale_ranks, _) =
        RankedPriorities::rebuild(&owners, &snapshot, limit, owners.len(), &hash_key(&a)).unwrap();
    // Mutating the pool advances `accepted_revision`.
    let _ = insert_accepted_leaf(&store, output_tx(8_102), 3_000, 10, Status::Pending);
    // Installing the stale revision must drop it off-lock without reviving it.
    store.install_unproposed_ranks(view, accepted_revision, stale_ranks);
    assert!(store.state_read().unproposed_ranks(limit).is_none());

    // Rebuilding at the current revision installs cleanly and ranks all 3 pending leaves.
    let (v1, r1, owners1, snap1) = {
        let state = store.state_read();
        (
            state.view,
            state.accepted_revision,
            state.collect_owners(true),
            Arc::clone(&state.snapshot),
        )
    };
    let (fresh_ranks, _) =
        RankedPriorities::rebuild(&owners1, &snap1, limit, owners1.len(), &hash_key(&b)).unwrap();
    store.install_unproposed_ranks(v1, r1, fresh_ranks);
    let state = store.state_read();
    let ranks = state
        .unproposed_ranks(limit)
        .expect("fresh ranks installed");
    let b_owner = state.owner(&hash_key(&b)).unwrap();
    let b_val = b_owner.accepted().unwrap();
    let weight = get_transaction_weight(b_val.size, b_val.scripts.cycles());
    let score = AncestorsScoreSortKey {
        fee: b_val.fee,
        weight,
        ancestors_fee: b_val.fee,
        ancestors_weight: weight,
    };
    assert_eq!(ranks.tracked_len_for_test(), 3);
    assert_eq!(ranks.rank(hash_key(&b), b_owner.arrival, &score), 2);
}
