use std::collections::HashSet;

use crate::{
    core::{BlockView, HeaderBuilder, TransactionBuilder, TransactionView, UncleBlockVecView},
    h256, packed,
    prelude::*,
};

#[test]
fn empty_extra_hash() {
    let block = packed::Block::new_builder().build();
    let expect = h256!("0x0");
    assert_eq!(block.calc_extra_hash().extra_hash(), expect.into());
}

fn make_tx_with_hash(input_index: u32, is_cellbase: bool, hash_bytes: [u8; 32]) -> TransactionView {
    let mut builder = TransactionBuilder::default();
    if is_cellbase {
        builder = builder
            .input(packed::CellInput::new_cellbase_input(0))
            .witness(packed::Bytes::default());
    } else {
        builder = builder.input(
            packed::CellInput::new_builder()
                .previous_output(packed::OutPoint::new(packed::Byte32::zero(), input_index))
                .build(),
        );
    }
    let data = builder.build().data();
    let hash = packed::Byte32::from_slice(&hash_bytes).unwrap();
    TransactionView {
        data,
        hash: hash.clone(),
        witness_hash: hash,
    }
}

#[test]
fn compact_block_build_from_block_prefills_colliding_non_cellbase_short_ids() {
    let mut cellbase_hash = [0xaau8; 32];
    cellbase_hash[31] = 0x00;
    let mut cellbase_collide_hash = [0xaau8; 32];
    cellbase_collide_hash[31] = 0x01;

    let mut colliding_hash_1 = [0x11u8; 32];
    colliding_hash_1[31] = 0x01;
    let mut colliding_hash_2 = [0x11u8; 32];
    colliding_hash_2[31] = 0x02;

    let unique_hash = [0x22u8; 32];

    let cellbase = make_tx_with_hash(0, true, cellbase_hash);
    let tx_cellbase_collide = make_tx_with_hash(1, false, cellbase_collide_hash);
    let tx_collide_1 = make_tx_with_hash(2, false, colliding_hash_1);
    let tx_unique = make_tx_with_hash(3, false, unique_hash);
    let tx_collide_2 = make_tx_with_hash(4, false, colliding_hash_2);

    assert_ne!(tx_collide_1.hash(), tx_collide_2.hash());
    assert_eq!(
        tx_collide_1.proposal_short_id(),
        tx_collide_2.proposal_short_id()
    );
    assert_eq!(
        cellbase.proposal_short_id(),
        tx_cellbase_collide.proposal_short_id()
    );

    let txs = vec![
        cellbase,
        tx_cellbase_collide.clone(),
        tx_collide_1,
        tx_unique.clone(),
        tx_collide_2,
    ];
    let empty_uncles = UncleBlockVecView {
        data: packed::UncleBlockVec::default(),
        hashes: packed::Byte32Vec::default(),
    };
    let block_v0 = BlockView::new_unchecked(
        HeaderBuilder::default().build(),
        empty_uncles.clone(),
        txs.clone(),
        packed::ProposalShortIdVec::default(),
    );
    let block_v1 = BlockView::new_unchecked_with_extension(
        HeaderBuilder::default().build(),
        empty_uncles,
        txs,
        packed::ProposalShortIdVec::default(),
        packed::Bytes::default(),
    );

    for block in [&block_v0, &block_v1] {
        // Default broadcast path: empty prefilled_transactions_indexes.
        // Cellbase (0) and both colliding non-cellbase txs (2, 4) are prefilled;
        // the tx colliding only with cellbase (1) and the unique tx (3) stay in short_ids.
        let cb = packed::CompactBlock::build_from_block(block, &HashSet::new());
        let prefilled_indexes: Vec<usize> = cb
            .prefilled_transactions()
            .into_iter()
            .map(|pt| pt.index().into())
            .collect();
        assert_eq!(prefilled_indexes, vec![0, 2, 4]);
        let short_ids: Vec<_> = cb.short_ids().into_iter().collect();
        assert_eq!(
            short_ids,
            vec![
                tx_cellbase_collide.proposal_short_id(),
                tx_unique.proposal_short_id(),
            ]
        );

        // Explicitly prefilling only one of the colliding txs (index 2) must still
        // promote the sibling (index 4) so short_ids never intersects non-cellbase prefilled.
        let cb_partial = packed::CompactBlock::build_from_block(block, &HashSet::from([2]));
        let partial_indexes: Vec<usize> = cb_partial
            .prefilled_transactions()
            .into_iter()
            .map(|pt| pt.index().into())
            .collect();
        assert_eq!(partial_indexes, vec![0, 2, 4]);
        let partial_short_ids: Vec<_> = cb_partial.short_ids().into_iter().collect();
        assert_eq!(
            partial_short_ids,
            vec![
                tx_cellbase_collide.proposal_short_id(),
                tx_unique.proposal_short_id(),
            ]
        );

        // Explicitly prefilling an unrelated unique tx (index 3) preserves ascending index order.
        let cb_extra = packed::CompactBlock::build_from_block(block, &HashSet::from([3]));
        let extra_indexes: Vec<usize> = cb_extra
            .prefilled_transactions()
            .into_iter()
            .map(|pt| pt.index().into())
            .collect();
        assert_eq!(extra_indexes, vec![0, 2, 3, 4]);
        let extra_short_ids: Vec<_> = cb_extra.short_ids().into_iter().collect();
        assert_eq!(
            extra_short_ids,
            vec![tx_cellbase_collide.proposal_short_id()]
        );
    }
}
