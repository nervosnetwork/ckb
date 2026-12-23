use crate::StatusCode;
use crate::relayer::get_block_proposal_process::GetBlockProposalProcess;
use crate::relayer::tests::helper::{MockProtocolContext, build_chain, new_transaction};
use ckb_network::{PeerIndex, SupportProtocols};
use ckb_types::packed;
use ckb_types::prelude::*;
use std::sync::Arc;

#[test]
fn test_duplicate() {
    let (_chain, relayer, always_success_out_point) = build_chain(5);

    let tx = new_transaction(&relayer, 1, &always_success_out_point);
    let id = tx.proposal_short_id();
    let snapshot = relayer.shared.shared().snapshot();
    let hash = snapshot.tip_header().hash();

    let content = packed::GetBlockProposal::new_builder()
        .block_hash(hash)
        .proposals(vec![id.clone(), id])
        .build();
    let mock_protocol_context = MockProtocolContext::new(SupportProtocols::RelayV3);
    let nc = Arc::new(mock_protocol_context);
    let peer_index: PeerIndex = 1.into();
    let process = GetBlockProposalProcess::new(content.as_reader(), &relayer, nc, peer_index);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    assert_eq!(
        rt.block_on(process.execute()),
        StatusCode::RequestDuplicate.with_context("Request duplicate proposal")
    );
}

#[tokio::test]
async fn proposal_replies_respect_both_message_limits_without_empty_batches() {
    use crate::relayer::{MAX_RELAY_TXS_BYTES_PER_BATCH, Relayer};
    use ckb_network::CKBProtocolContext;
    use ckb_types::{bytes::Bytes, core::TransactionBuilder};

    let tx = |n| {
        TransactionBuilder::default()
            .witness(Bytes::from(vec![0; n]).pack())
            .build()
    };
    let large = tx(MAX_RELAY_TXS_BYTES_PER_BATCH / 2);
    let small = tx(1);
    let peer = 9.into();
    let mock = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    let nc: Arc<dyn CKBProtocolContext + Sync> = Arc::<MockProtocolContext>::clone(&mock);
    let txs = [
        tx(MAX_RELAY_TXS_BYTES_PER_BATCH),
        large.clone(),
        large.clone(),
        small.clone(),
        small.clone(),
    ];
    assert!(Relayer::send_proposals(&nc, peer, txs, 2).await.is_ok());
    assert_eq!(mock.sent_messages_len(), 3);
    for batch in [
        vec![large.data()],
        vec![large.data(), small.data()],
        vec![small.data()],
    ] {
        let content = packed::BlockProposal::new_builder()
            .transactions(batch)
            .build();
        let message = packed::RelayMessage::new_builder().set(content).build();
        assert!(mock.has_sent(
            SupportProtocols::RelayV3.protocol_id(),
            peer,
            message.as_bytes()
        ));
    }
}
