use std::collections::HashSet;

use ckb_network::{CKBProtocolHandler, PeerIndex, SupportProtocols};
use ckb_types::{
    core::{BlockNumber, Capacity, TransactionView},
    h256, packed,
    prelude::*,
};

use crate::tests::{
    prelude::*,
    utils::{MockChain, MockNetworkContext},
};

#[tokio::test(flavor = "multi_thread")]
async fn get_transactions_proof_with_missing_txs() {
    let faketime = ckb_systemtime::faketime();
    faketime.set_faketime(1_700_000_000_000);
    let chain = MockChain::new();
    let nc = MockNetworkContext::new(SupportProtocols::LightClient);

    chain.mine_to(20);

    let shared = chain.shared();

    let tx1 = chain.get_cellbase_as_input(12);
    let block_contains_tx1 = {
        chain.mine_block(|block| {
            let ids = vec![tx1.proposal_short_id()];
            block.as_advanced_builder().proposals(ids).build()
        });
        chain.mine_blocks(1);
        let num =
            chain.mine_block(|block| block.as_advanced_builder().transaction(tx1.clone()).build());
        chain.mine_blocks(1);
        shared.snapshot().get_block_by_number(num).unwrap()
    };

    let base_header = shared.snapshot().tip_header().to_owned();
    let end_block_number = 40;

    let tx2 = chain.get_cellbase_as_input(13);

    // Spend tx2
    chain.mine_block(|block| {
        let ids = vec![tx2.proposal_short_id()];
        block.as_advanced_builder().proposals(ids).build()
    });
    chain.mine_blocks(1);
    chain.mine_block(|block| block.as_advanced_builder().transaction(tx2.clone()).build());
    chain.mine_to(end_block_number);

    // Rollback
    let mut detached_proposal_ids = HashSet::default();
    detached_proposal_ids.insert(tx2.proposal_short_id());
    chain.rollback_to(base_header.number(), detached_proposal_ids);

    let block_start_number = chain.mine_block(|block| {
        let cellbase = block.transactions().get(0).unwrap();
        block
            .as_advanced_builder()
            // Start a distinct fork even when the detached block has the same timestamp.
            .nonce(1)
            .set_transactions(vec![cellbase.into_view()])
            .build()
    });
    assert_eq!(block_start_number, base_header.number() + 1);
    for _ in (base_header.number() + 2)..=end_block_number {
        let _ = chain.mine_block(|block| {
            let cellbase = block.transactions().get(0).unwrap();
            block
                .as_advanced_builder()
                .set_transactions(vec![cellbase.into_view()])
                .build()
        });
    }
    chain.mine_to(end_block_number);

    let tx3_hash = h256!("0x1");

    let expected_missing_tx_hashes = vec![tx2.hash(), (&tx3_hash).into()];

    let snapshot = chain.shared().snapshot();

    for num in (base_header.number() + 1)..=end_block_number {
        let new_block = snapshot.get_block_by_number(num).unwrap();
        assert_eq!(new_block.transactions().len(), 1);
    }

    let mut protocol = chain.create_light_client_protocol();

    let data = {
        let content = packed::GetTransactionsProof::new_builder()
            .last_hash(snapshot.tip_header().hash())
            .tx_hashes(vec![tx1.hash(), tx2.hash(), tx3_hash.into()])
            .build();
        packed::LightClientMessage::new_builder()
            .set(content)
            .build()
    }
    .as_bytes();

    assert!(nc.sent_messages().borrow().is_empty());

    let peer_index = PeerIndex::new(1);
    protocol.received(nc.context(), peer_index, data).await;

    assert!(nc.not_banned(peer_index));

    assert_eq!(nc.sent_messages().borrow().len(), 1);

    let data = &nc.sent_messages().borrow()[0].2;
    let message = packed::LightClientMessageReader::new_unchecked(data);
    let content = if let packed::LightClientMessageUnionReader::SendTransactionsProof(content) =
        message.to_enum()
    {
        content
    } else {
        panic!("unexpected message");
    }
    .to_entity();
    assert_eq!(content.filtered_blocks().len(), 1);
    assert_eq!(content.missing_tx_hashes().len(), 2);
    assert_eq!(
        content
            .filtered_blocks()
            .get(0)
            .unwrap()
            .header()
            .calc_header_hash(),
        block_contains_tx1.hash()
    );
    let missing_tx_hashes = content
        .missing_tx_hashes()
        .into_iter()
        .collect::<HashSet<_>>();
    for hash in &expected_missing_tx_hashes {
        assert!(missing_tx_hashes.contains(hash));
    }
}

// Regression test for the distinct-hash response amplification: a request made
// of distinct, valid tx hashes (so the duplicate-hash check does not apply)
// whose combined proof would exceed `GET_TRANSACTIONS_PROOF_TXS_SIZE_LIMIT`
// must be rejected before the response is materialized, rather than built in
// full (hundreds of MiB in the worst case) and only then dropped by the
// network frame limit.
#[tokio::test(flavor = "multi_thread")]
async fn get_transactions_proof_rejects_oversized_response() {
    // A few large transactions, each in its own block, are enough to cross the
    // 1 MiB transaction-size budget.
    const N_TXS: u64 = 3;
    const WITNESS_BYTES: usize = 480 * 1024;

    let faketime = ckb_systemtime::faketime();
    faketime.set_faketime(1_700_000_000_000);
    let chain = MockChain::new();
    let nc = MockNetworkContext::new(SupportProtocols::LightClient);

    let first_cellbase: BlockNumber = 12;
    chain.mine_to(first_cellbase + N_TXS + 2);

    let mut tx_hashes = Vec::with_capacity(N_TXS as usize);
    for i in 0..N_TXS {
        let tx = big_tx(&chain, first_cellbase + i, WITNESS_BYTES);
        chain.mine_block(|block| {
            let ids = vec![tx.proposal_short_id()];
            block.as_advanced_builder().proposals(ids).build()
        });
        chain.mine_blocks(1);
        chain.mine_block(|block| block.as_advanced_builder().transaction(tx.clone()).build());
        tx_hashes.push(tx.hash());
    }
    // Mine one more block so `last_hash` is strictly above every requested tx,
    // i.e. the request would otherwise reach the successful proof path.
    chain.mine_blocks(1);

    let snapshot = chain.shared().snapshot();

    // All requested hashes are distinct, so the duplicate-hash guard is not
    // what rejects this request.
    assert_eq!(
        tx_hashes.iter().collect::<HashSet<_>>().len(),
        N_TXS as usize,
    );

    let data = {
        let content = packed::GetTransactionsProof::new_builder()
            .last_hash(snapshot.tip_header().hash())
            .tx_hashes(tx_hashes.pack())
            .build();
        packed::LightClientMessage::new_builder()
            .set(content)
            .build()
    }
    .as_bytes();

    let peer_index = PeerIndex::new(1);
    let mut protocol = chain.create_light_client_protocol();
    protocol.received(nc.context(), peer_index, data).await;

    // No proof response was materialized or sent (a non-oversized request would
    // have replied with a `SendTransactionsProof`), and the peer was NOT
    // banned: an honest client just needs to split the request into smaller
    // batches.
    assert!(
        nc.sent_messages().borrow().is_empty(),
        "no response should be built for an oversized request",
    );
    assert!(
        nc.not_banned(peer_index),
        "an oversized request must not ban the peer",
    );
}

// A valid tx that spends a cellbase and carries a large witness to inflate its
// serialized size (kept under MAX_BLOCK_BYTES so it still fits in one block).
fn big_tx(chain: &MockChain, cellbase_block: BlockNumber, witness_bytes: usize) -> TransactionView {
    let snapshot = chain.shared().snapshot();
    let block = snapshot.get_block_by_number(cellbase_block).unwrap();
    let cellbase = block.transaction(0).unwrap();
    let input = packed::CellInput::new(packed::OutPoint::new(cellbase.hash(), 0), 0);
    let input_capacity: Capacity = cellbase.output(0).unwrap().capacity().into();
    let output_capacity = input_capacity.safe_sub(1000u32).unwrap();
    let (_, _, always_success_script) = ckb_test_chain_utils::always_success_cell();
    let output = packed::CellOutput::new_builder()
        .capacity(output_capacity)
        .lock(always_success_script.to_owned())
        .build();
    let witness: packed::Bytes = vec![0u8; witness_bytes].pack();
    TransactionView::new_advanced_builder()
        .cell_dep(chain.always_success_cell_dep())
        .header_dep(block.hash())
        .input(input)
        .output(output)
        .output_data(packed::Bytes::default())
        .witness(witness)
        .build()
}
