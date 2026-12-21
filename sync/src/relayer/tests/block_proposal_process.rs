use crate::Status;
use crate::StatusCode;
use crate::relayer::MAX_RELAY_TXS_BYTES_PER_BATCH;
use crate::relayer::block_proposal_process::BlockProposalProcess;
use crate::relayer::tests::helper::{MockProtocolContext, build_chain, new_transaction};
use crate::relayer::transaction_hashes_process::TransactionHashesProcess;
use ckb_network::{CKBProtocolContext, PeerIndex, SupportProtocols};
use ckb_types::bytes::Bytes;
use ckb_types::packed::{self, ProposalShortId};
use ckb_types::prelude::*;
use std::sync::Arc;
use std::time::Duration;

#[test]
fn test_no_unknown() {
    let (_chain, relayer, always_success_out_point) = build_chain(5);
    let transaction = new_transaction(&relayer, 1, &always_success_out_point);

    let transactions = vec![transaction.clone()];

    // known tx
    {
        relayer.shared.state().mark_as_known_tx(transaction.hash());
    }
    let content = packed::BlockProposal::new_builder()
        .transactions(
            transactions
                .into_iter()
                .map(|tx| tx.data())
                .collect::<Vec<_>>(),
        )
        .build();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let process = BlockProposalProcess::new(content.as_reader(), &relayer, 7.into());
    assert_eq!(rt.block_on(process.execute()), Status::ignored());
}

#[test]
fn test_no_asked() {
    let (_chain, relayer, always_success_out_point) = build_chain(5);
    let transaction = new_transaction(&relayer, 1, &always_success_out_point);

    let transactions = vec![transaction.clone()];

    let content = packed::BlockProposal::new_builder()
        .transactions(
            transactions
                .into_iter()
                .map(|tx| tx.data())
                .collect::<Vec<_>>(),
        )
        .build();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let process = BlockProposalProcess::new(content.as_reader(), &relayer, 7.into());
    assert_eq!(rt.block_on(process.execute()), Status::ignored());

    let known = relayer.shared.state().already_known_tx(&transaction.hash());
    assert!(!known);
}

#[test]
fn accepted_proposal_consumes_inflight_and_marks_known() {
    let (_chain, relayer, always_success_out_point) = build_chain(5);
    let transaction = new_transaction(&relayer, 1, &always_success_out_point);
    let transactions = vec![transaction.clone()];
    let proposals: Vec<ProposalShortId> = transactions
        .iter()
        .map(|tx| tx.proposal_short_id())
        .collect();
    let proposal = proposals[0].clone();

    // Before asked proposals
    {
        relayer
            .shared
            .state()
            .request_proposals(proposals, 1, Some(7.into()));
    }

    let content = packed::BlockProposal::new_builder()
        .transactions(
            transactions
                .into_iter()
                .map(|tx| tx.data())
                .collect::<Vec<_>>(),
        )
        .build();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let other = BlockProposalProcess::new(content.as_reader(), &relayer, 8.into());
    assert_eq!(rt.block_on(other.execute()), Status::ignored());
    assert!(relayer.shared.state().contains_inflight_proposal(&proposal));
    assert!(!relayer.shared.state().already_known_tx(&transaction.hash()));
    let process = BlockProposalProcess::new(content.as_reader(), &relayer, 7.into());
    assert_eq!(rt.block_on(process.execute()), Status::ok());
    assert!(
        !relayer.shared.state().contains_inflight_proposal(&proposal),
        "the received response consumes its network request immediately"
    );
    assert!(
        !relayer.shared.state().already_known_tx(&transaction.hash()),
        "authority acceptance is the only producer of the known projection"
    );

    // Accepted is a committed authority effect. Drive the real effect
    // consumer instead of relying on the old pre-authority known mark.
    let mock: Arc<dyn CKBProtocolContext + Sync> =
        Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !relayer.shared.state().already_known_tx(&transaction.hash())
                || relayer.shared.state().contains_inflight_proposal(&proposal)
            {
                relayer.send_bulk_of_tx_hashes(&mock).await;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the committed Accepted effect reaches the relay projection");
    });
    assert!(relayer.shared.state().already_known_tx(&transaction.hash()));
    assert!(
        !relayer.shared.state().contains_inflight_proposal(&proposal),
        "the committed Accepted effect consumes the retained proposal handoff"
    );
}

#[test]
fn test_oversized_batch_is_rejected_before_relay_state_changes() {
    let (_chain, relayer, always_success_out_point) = build_chain(5);
    let transaction = new_transaction(&relayer, 1, &always_success_out_point)
        .as_advanced_builder()
        .set_outputs_data(vec![
            Bytes::from(vec![0; MAX_RELAY_TXS_BYTES_PER_BATCH]).pack(),
        ])
        .build();
    let proposal = transaction.proposal_short_id();
    relayer
        .shared
        .state()
        .insert_inflight_proposals(vec![proposal.clone()], 1);

    let content = packed::BlockProposal::new_builder()
        .transactions(vec![transaction.data()])
        .build();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let process = BlockProposalProcess::new(content.as_reader(), &relayer, 7.into());

    assert_eq!(
        rt.block_on(process.execute()),
        StatusCode::ProtocolMessageIsMalformed.into(),
    );
    assert!(relayer.shared.state().contains_inflight_proposal(&proposal));
    assert!(!relayer.shared.state().already_known_tx(&transaction.hash()));
}

#[test]
fn test_clear_expired_inflight_proposals() {
    // mark the inflight proposals as block number 2, the default farthest proposal window is 10, it will be expired and ignored
    let (_chain, relayer, always_success_out_point) = build_chain(13);
    let transaction = new_transaction(&relayer, 1, &always_success_out_point);
    let transactions = vec![transaction];
    let proposals: Vec<ProposalShortId> = transactions
        .iter()
        .map(|tx| tx.proposal_short_id())
        .collect();

    {
        relayer
            .shared
            .state()
            .insert_inflight_proposals(proposals, 2);
    }

    let content = packed::BlockProposal::new_builder()
        .transactions(
            transactions
                .into_iter()
                .map(|tx| tx.data())
                .collect::<Vec<_>>(),
        )
        .build();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let process = BlockProposalProcess::new(content.as_reader(), &relayer, 7.into());
    assert_eq!(rt.block_on(process.execute()), Status::ignored());
}

#[test]
fn proposal_closed_controller_consumes_request_without_pinning_known() {
    let (mut chain, relayer, always_success_out_point) = build_chain(1);
    let transaction = new_transaction(&relayer, 702, &always_success_out_point);
    let hash = transaction.hash();
    let proposal = transaction.proposal_short_id();
    let state = relayer.shared.state();
    state.insert_inflight_proposals(vec![proposal.clone()], 1);

    chain.stop_tx_pool();
    let controller = relayer.shared.shared().tx_pool_controller();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the proposal boundary runtime builds");
    assert!(
        rt.block_on(controller.notify_txs_async(vec![transaction.clone()]))
            .expect_err("the stopped controller has no notification owner")
            .to_string()
            .contains("channel closed")
    );

    let content = packed::BlockProposal::new_builder()
        .transactions(vec![transaction.data()])
        .build();
    let process = BlockProposalProcess::new(content.as_reader(), &relayer, 7.into());
    assert_eq!(rt.block_on(process.execute()), Status::ok());
    assert!(
        !state.contains_inflight_proposal(&proposal),
        "the received response consumes its request even when its later controller handoff fails"
    );
    assert!(!state.already_known_tx(&hash));
    let replay = BlockProposalProcess::new(content.as_reader(), &relayer, 7.into());
    assert_eq!(
        rt.block_on(replay.execute()),
        Status::ignored(),
        "the same Proposal response cannot replay validation after consuming its request"
    );

    let replacement_peer = PeerIndex::from(8usize);
    let announcement = packed::RelayTransactionHashes::new_builder()
        .tx_hashes(vec![hash])
        .build();
    let _ = TransactionHashesProcess::new(announcement.as_reader(), &relayer, replacement_peer)
        .execute();
    assert!(
        state.pop_ask_for_txs().contains_key(&replacement_peer),
        "a failed Proposal handoff leaves the same raw transaction refetchable"
    );
}

#[test]
fn later_request_survives_stale_send_failure_and_wrong_peer_response() {
    let (_chain, relayer, _) = build_chain(1);
    let state = relayer.shared.state();
    let id = ProposalShortId::default();
    for height in 1..=2 {
        assert_eq!(
            state.request_proposals(vec![id.clone()], height, Some(7.into())),
            vec![true]
        );
    }
    state.cancel_proposal_request(std::slice::from_ref(&id), 1, 7.into());
    assert!(!state.take_proposal_response(&id, 8.into()));
    assert!(state.take_proposal_response(&id, 7.into()));
    assert!(!state.take_proposal_response(&id, 7.into()));
}

#[test]
fn delayed_proposals_bound_peer_and_global_slots_and_reuse_them_after_drain() {
    use ckb_constant::sync::{
        MAX_UNKNOWN_TX_HASHES_SIZE as TOTAL, MAX_UNKNOWN_TX_HASHES_SIZE_PER_PEER as PEER,
    };
    let (_chain, relayer, _) = build_chain(1);
    let state = relayer.shared.state();
    let id = |n: usize| {
        let mut short = [0; 10];
        short[..8].copy_from_slice(&(n as u64).to_le_bytes());
        ProposalShortId::new(short)
    };
    state.insert_get_block_proposals(1.into(), vec![id(0); 3]);
    state.insert_get_block_proposals(1.into(), (0..=PEER).map(id).collect());
    state.insert_get_block_proposals(2.into(), (PEER..=TOTAL).map(id).collect());
    let batch = state.drain_get_block_proposals();
    assert_eq!(batch.len(), TOTAL);
    assert_eq!(
        *batch.get(&id(PEER)).unwrap(),
        [2.into()].into_iter().collect()
    );
    assert!(!batch.contains_key(&id(TOTAL)));
    state.insert_get_block_proposals(1.into(), vec![id(TOTAL)]);
    state.insert_get_block_proposals(2.into(), vec![id(TOTAL)]);
    let next = state.drain_get_block_proposals();
    assert_eq!(next.len(), 1);
    assert_eq!(next.get(&id(TOTAL)).unwrap().len(), 2);
}

#[test]
fn oversized_proposal_does_not_poison_valid_sibling_proposal() {
    use ckb_types::core::tx_pool::TRANSACTION_SIZE_LIMIT;

    let (_chain, relayer, always_success_out_point) = build_chain(5);
    let valid = new_transaction(&relayer, 1, &always_success_out_point);
    let oversized = new_transaction(&relayer, 2, &always_success_out_point)
        .as_advanced_builder()
        .set_outputs_data(vec![
            Bytes::from(vec![0u8; TRANSACTION_SIZE_LIMIT as usize + 64]).pack(),
        ])
        .build();
    assert!(
        oversized.data().serialized_size_in_block() as u64 > TRANSACTION_SIZE_LIMIT
            && oversized.data().total_size() + valid.data().total_size()
                <= MAX_RELAY_TXS_BYTES_PER_BATCH
    );

    let proposals = vec![oversized.proposal_short_id(), valid.proposal_short_id()];
    relayer
        .shared
        .state()
        .request_proposals(proposals, 1, Some(7.into()));

    let content = packed::BlockProposal::new_builder()
        .transactions(vec![oversized.data(), valid.data()])
        .build();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let process = BlockProposalProcess::new(content.as_reader(), &relayer, 7.into());
    assert_eq!(rt.block_on(process.execute()), Status::ok());

    let mock: Arc<dyn CKBProtocolContext + Sync> =
        Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !relayer.shared.state().already_known_tx(&valid.hash()) {
                relayer.send_bulk_of_tx_hashes(&mock).await;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("valid sibling proposal must reach tx-pool and become known");
    });
    assert!(!relayer.shared.state().already_known_tx(&oversized.hash()));
}
