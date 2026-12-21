use super::*;
use crate::authority::tests::common::{accept, store, tx};
use ckb_types::packed::Byte32;

#[test]
fn chunked_ranks_match_sorted_reference_across_splits_and_removals() {
    let store = store();
    let mut ranks = RankedPriorities::empty(0);
    let mut reference = Vec::new();
    let mut owners = Vec::new();
    for i in 0..1_000u32 {
        let fee = u64::from((i * 37) % 113);
        let mut hash = [0u8; 32];
        hash[..4].copy_from_slice(&i.to_be_bytes());
        let id = accept(
            &store,
            tx(i).fake_hash(Byte32::new(hash)),
            fee,
            1,
            Status::Pending,
        );
        let owner = store.point(&id).1.unwrap();
        let value = owner.accepted().unwrap();
        let weight = get_transaction_weight(value.size, 1);
        let score = AncestorsScoreSortKey {
            fee: Capacity::shannons(fee),
            weight,
            ancestors_fee: Capacity::shannons(fee),
            ancestors_weight: weight,
        };
        let mut retired = None;
        ranks.update(0, None, Some((&owner, Status::Pending)), None, &mut retired);
        assert!(retired.is_none());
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
        let mut retired = None;
        assert!(ranks.remove(owner, &mut retired));
        assert!(retired.is_none());
        assert!(ranks.ancestors(0, 1, &owner.hash_bytes()).is_none());
        reference.retain(|p| p.hash != owner.hash_bytes());
    }
    assert!(ranks.is_current(0, usize::MAX));
    for (idx, p) in reference.iter().enumerate() {
        assert_eq!(
            ranks.rank(p.hash, p.arrival, &p.score),
            reference.len() - idx
        );
    }
}

#[test]
fn invalidation_retires_ranks_off_lock_and_rejects_stale_install() {
    use crate::authority::model::hash_key;
    use crate::authority::tests::common::{config, output_tx};
    use std::sync::Arc;

    let store = store();
    let limit = config().max_ancestors_count;
    let a = accept(&store, output_tx(8_100), 1_000, 10, Status::Pending);
    let b = accept(&store, output_tx(8_101), 2_000, 10, Status::Pending);
    let _ = store.ranked_detail(&a, limit).unwrap();

    // Direct invalidation transfers the populated index into `retired` without
    // clobbering it on subsequent empty invalidations.
    let (view, accepted_revision, stale_gen, owners, snapshot) = {
        let mut state = store.state_write();
        assert!(
            state
                .unproposed_ranks
                .is_current(state.rank_generation, limit)
        );
        let mut retired = None;
        state.unproposed_ranks.invalidate_into(&mut retired);
        assert!(retired.is_some());
        assert!(
            !state
                .unproposed_ranks
                .is_current(state.rank_generation, limit)
        );
        state.unproposed_ranks.invalidate_into(&mut retired);
        assert!(
            retired.is_some(),
            "re-invalidating an already-empty index must not clobber the retired slot"
        );
        (
            state.view,
            state.accepted_revision,
            state.rank_generation,
            state.collect_owners(true),
            Arc::clone(&state.snapshot),
        )
    };

    let (stale_ranks, _) = RankedPriorities::rebuild(
        &owners,
        &snapshot,
        stale_gen,
        limit,
        owners.len(),
        &hash_key(&a),
    )
    .unwrap();
    // Mutating the pool advances `accepted_revision` / `rank_generation`.
    let _ = accept(&store, output_tx(8_102), 3_000, 10, Status::Pending);
    // Installing the stale generation must drop it off-lock without reviving it.
    store.install_unproposed_ranks(view, accepted_revision, stale_gen, stale_ranks);
    let state = store.state_read();
    assert!(
        !state
            .unproposed_ranks
            .is_current(state.rank_generation, limit)
    );
    drop(state);

    let fresh = store.ranked_detail(&b, limit).unwrap();
    assert_eq!(fresh.pending_count, 3);
    assert_eq!(fresh.rank_in_pending, 2);
}
