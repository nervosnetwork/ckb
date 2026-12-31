use std::collections::HashSet;

use ckb_network::{CKBProtocolHandler, PeerIndex, SupportProtocols};
use ckb_store::ChainStore;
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

// Regression tests for the distinct-hash response amplification: a request
// made of distinct, valid tx hashes (so the duplicate-hash check does not
// apply) must only be answered when its response can actually be delivered in
// one LightClient frame, and must be refused before being materialized in full
// (hundreds of MiB in the worst case) otherwise. Batches which do fit must
// still be served, since the light client cannot split a batch which is never
// answered.

// Each tx is ~480 KiB, so a few of them are enough to approach the 2 MiB
// LightClient frame limit.
const WITNESS_BYTES: usize = 480 * 1024;

#[tokio::test(flavor = "multi_thread")]
async fn get_transactions_proof_serves_large_response_within_frame() {
    // ~1.4 MiB of incompressible transactions fits in one frame as is.
    let (nc, peer_index, tx_hashes) = request_big_txs(3, incompressible_witness).await;
    assert!(nc.not_banned(peer_index));
    assert_served(&nc, &tx_hashes);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_transactions_proof_serves_large_response_fitting_once_compressed() {
    // ~2.4 MiB of compressible transactions exceeds the frame limit raw, but
    // the codec compresses it to well within one frame.
    let (nc, peer_index, tx_hashes) = request_big_txs(5, |_| vec![0u8; WITNESS_BYTES]).await;
    assert!(nc.not_banned(peer_index));
    assert_served(&nc, &tx_hashes);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_transactions_proof_rejects_response_exceeding_frame() {
    // ~2.4 MiB of incompressible transactions can never fit in one frame.
    let (nc, peer_index, _) = request_big_txs(5, incompressible_witness).await;
    // Nothing was sent (the codec would have dropped it anyway), and the peer
    // was NOT banned: an honest client just needs to request fewer
    // transactions at once.
    assert!(nc.sent_messages().borrow().is_empty());
    assert!(nc.not_banned(peer_index));
}

#[tokio::test(flavor = "multi_thread")]
async fn get_transactions_proof_rejects_response_exceeding_budget() {
    // ~8.4 MiB of transactions exceeds the size a peer can accept even
    // decompressed, so the request is refused while the response is built.
    let (nc, peer_index, _) = request_big_txs(18, |_| vec![0u8; WITNESS_BYTES]).await;
    assert!(nc.sent_messages().borrow().is_empty());
    assert!(nc.not_banned(peer_index));
}

#[tokio::test(flavor = "multi_thread")]
async fn get_transactions_proof_marks_txs_at_or_above_last_header_missing() {
    let chain = MockChain::new();
    let nc = MockNetworkContext::new(SupportProtocols::LightClient);
    chain.mine_to(10);

    let snapshot = chain.shared().snapshot();
    let genesis_hash = snapshot.get_block_hash(0).unwrap();
    let tx_at_5 = snapshot
        .get_block_by_number(5)
        .unwrap()
        .transaction(0)
        .unwrap()
        .hash();

    let mut protocol = chain.create_light_client_protocol();
    let peer_index = PeerIndex::new(1);
    let data = packed::LightClientMessage::new_builder()
        .set(
            packed::GetTransactionsProof::new_builder()
                .last_hash(genesis_hash)
                .tx_hashes(vec![tx_at_5.clone()].pack())
                .build(),
        )
        .build()
        .as_bytes();
    protocol.received(nc.context(), peer_index, data).await;
    assert!(nc.not_banned(peer_index));
    assert_eq!(nc.sent_messages().borrow().len(), 1);
    let sent = nc.sent_messages().borrow();
    let msg = packed::LightClientMessageReader::new_unchecked(&sent[0].2);
    let packed::LightClientMessageUnionReader::SendTransactionsProof(content) = msg.to_enum()
    else {
        panic!("unexpected message");
    };
    assert!(content.filtered_blocks().is_empty());
    assert_eq!(content.missing_tx_hashes().len(), 1);
    assert_eq!(
        content.missing_tx_hashes().get(0).unwrap().to_entity(),
        tx_at_5
    );
}

// Commits `n_txs` large transactions, each in its own block, then requests all
// of them with a `last_hash` strictly above them, so that the request would
// otherwise reach the successful proof path.
async fn request_big_txs(
    n_txs: u64,
    witness: impl Fn(u64) -> Vec<u8>,
) -> (MockNetworkContext, PeerIndex, Vec<packed::Byte32>) {
    let faketime = ckb_systemtime::faketime();
    faketime.set_faketime(1_700_000_000_000);
    let chain = MockChain::new();
    let nc = MockNetworkContext::new(SupportProtocols::LightClient);

    let first_cellbase: BlockNumber = 12;
    chain.mine_to(first_cellbase + n_txs + 2);

    let mut tx_hashes = Vec::with_capacity(n_txs as usize);
    for i in 0..n_txs {
        let tx = big_tx(&chain, first_cellbase + i, witness(i));
        chain.mine_block(|block| {
            let ids = vec![tx.proposal_short_id()];
            block.as_advanced_builder().proposals(ids).build()
        });
        chain.mine_blocks(1);
        chain.mine_block(|block| block.as_advanced_builder().transaction(tx.clone()).build());
        tx_hashes.push(tx.hash());
    }
    chain.mine_blocks(1);

    let snapshot = chain.shared().snapshot();
    for tx_hash in &tx_hashes {
        assert!(snapshot.get_transaction_info(tx_hash).is_some());
    }
    // All requested hashes are distinct, so the duplicate-hash guard is not
    // what decides this request.
    assert_eq!(
        tx_hashes.iter().collect::<HashSet<_>>().len(),
        tx_hashes.len()
    );

    let data = {
        let content = packed::GetTransactionsProof::new_builder()
            .last_hash(snapshot.tip_header().hash())
            .tx_hashes(tx_hashes.clone().pack())
            .build();
        packed::LightClientMessage::new_builder()
            .set(content)
            .build()
    }
    .as_bytes();

    let peer_index = PeerIndex::new(1);
    let mut protocol = chain.create_light_client_protocol();
    protocol.received(nc.context(), peer_index, data).await;

    (nc, peer_index, tx_hashes)
}

fn assert_served(nc: &MockNetworkContext, tx_hashes: &[packed::Byte32]) {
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
    assert!(content.missing_tx_hashes().is_empty());
    let received = content
        .filtered_blocks()
        .into_iter()
        .flat_map(|block| block.transactions().into_iter().map(|tx| tx.calc_tx_hash()))
        .collect::<HashSet<_>>();
    assert_eq!(received, tx_hashes.iter().cloned().collect());
}

// Pseudo-random bytes, which snappy cannot compress.
fn incompressible_witness(seed: u64) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..WITNESS_BYTES)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

// A valid tx that spends a cellbase and carries a large witness to inflate its
// serialized size (kept under MAX_BLOCK_BYTES so it still fits in one block).
fn big_tx(chain: &MockChain, cellbase_block: BlockNumber, witness: Vec<u8>) -> TransactionView {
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
    let witness: packed::Bytes = witness.pack();
    TransactionView::new_advanced_builder()
        .cell_dep(chain.always_success_cell_dep())
        .header_dep(block.hash())
        .input(input)
        .output(output)
        .output_data(packed::Bytes::default())
        .witness(witness)
        .build()
}
