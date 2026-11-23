use super::PendingCompactBlock;
use ckb_types::{packed, prelude::*};
use std::sync::Arc;

#[test]
fn compact_layout_budget_is_shared_and_returned_on_drop() {
    let compact = packed::CompactBlock::new_builder()
        .short_ids(vec![packed::ProposalShortId::default()])
        .build();
    let bytes = compact.as_slice().len() + size_of::<PendingCompactBlock>() + size_of::<u32>();
    let budget = Arc::new(tokio::sync::Semaphore::new(bytes));
    let reserve = || PendingCompactBlock::try_new(&budget, compact.clone(), vec![1], vec![]);
    let first = Arc::new(reserve().unwrap());
    let reconstructing = Arc::clone(&first);
    assert_eq!(budget.available_permits(), 0);
    assert!(reserve().is_none());
    drop(first);
    assert!(reserve().is_none());
    drop(reconstructing);
    assert!(reserve().is_some());
}
