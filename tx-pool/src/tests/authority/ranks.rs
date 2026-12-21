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
        ranks.update(0, None, Some((&owner, Status::Pending)), None);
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
