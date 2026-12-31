use crate::relayer::block_proposal_process::BlockProposalProcess;
use crate::relayer::tests::helper::{build_chain, new_transaction};
use crate::{Status, StatusCode};
use ckb_types::packed::{self, ProposalShortId};
use ckb_types::prelude::*;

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
    let process = BlockProposalProcess::new(content.as_reader(), &relayer, 1.into());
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
    let process = BlockProposalProcess::new(content.as_reader(), &relayer, 1.into());
    assert_eq!(rt.block_on(process.execute()), Status::ignored());

    let known = relayer.shared.state().already_known_tx(&transaction.hash());
    assert!(!known);
}

#[test]
fn test_ok() {
    let (_chain, relayer, always_success_out_point) = build_chain(5);
    let transaction = new_transaction(&relayer, 1, &always_success_out_point);
    let transactions = vec![transaction.clone()];
    let proposals: Vec<ProposalShortId> = transactions
        .iter()
        .map(|tx| tx.proposal_short_id())
        .collect();

    let state = relayer.shared.state();
    let peer = ckb_network::PeerIndex::from(1);
    state.peers().relay_connected(peer);
    assert!(
        state
            .add_ask_for_txs(peer, vec![transaction.hash()])
            .is_ok()
    );

    // Before asked proposals
    {
        relayer
            .shared
            .state()
            .insert_inflight_proposals(proposals, 1);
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
    let process = BlockProposalProcess::new(content.as_reader(), &relayer, 1.into());
    assert_eq!(rt.block_on(process.execute()), Status::ok());

    let known = relayer.shared.state().already_known_tx(&transaction.hash());
    assert!(known);
    assert!(
        state
            .unknown_tx_hashes()
            .get_priority(&transaction.hash())
            .is_none()
    );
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
    let process = BlockProposalProcess::new(content.as_reader(), &relayer, 1.into());
    assert_eq!(rt.block_on(process.execute()), Status::ignored());
}

#[test]
fn failed_proposal_admission_allows_another_request() {
    use std::sync::Arc;
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let (shared, mut pack) = ckb_shared::SharedBuilder::with_temp_db().build().unwrap();
    let builder = pack.take_tx_pool_builder();
    let shared = Arc::new(crate::SyncShared::new(
        shared,
        Default::default(),
        pack.take_relay_tx_receiver(),
    ));
    let relayer = crate::Relayer::new(ckb_chain::ChainController::faux(), Arc::clone(&shared));
    let state = shared.state();
    let tx = ckb_types::core::TransactionBuilder::default().build();
    let peer = ckb_network::PeerIndex::from(1);
    state.peers().relay_connected(peer);
    assert!(state.add_ask_for_txs(peer, vec![tx.hash()]).is_ok());
    let id = tx.proposal_short_id();
    let content = packed::BlockProposal::new_builder()
        .transactions(vec![tx.data()])
        .build();

    // Keep the receiver alive without starting the consumer, then close it for the second check.
    let pool = shared.shared().tx_pool_controller();
    assert!((0..10_000).any(|_| pool.try_notify_remote_txs(Vec::new(), peer).is_err()));
    assert_eq!(
        state.insert_inflight_proposals(vec![id.clone()], 1),
        vec![true]
    );
    let check_rejection = || {
        let process = BlockProposalProcess::new(content.as_reader(), &relayer, peer);
        assert_eq!(rt.block_on(process.execute()), Status::ok());
        assert!(!state.already_known_tx(&tx.hash()));
        assert!(state.unknown_tx_hashes().get_priority(&tx.hash()).is_some());
        assert!(!state.contains_inflight_proposal(&id));
        assert_eq!(
            state.insert_inflight_proposals(vec![id.clone()], 1),
            vec![true]
        );
    };
    check_rejection();
    drop(builder);
    check_rejection();
}

#[test]
fn rejected_proposal_variant_keeps_other_announcers() {
    let (_chain, relayer, out_point) = build_chain(5);
    let tx = new_transaction(&relayer, 1, &out_point);
    let state = relayer.shared.state();
    let sender = ckb_network::PeerIndex::from(2);
    let fallback = ckb_network::PeerIndex::from(3);
    state.reject_tx_variant(tx.hash(), tx.witness_hash(), 1.into());
    for peer in [sender, fallback] {
        state.peers().relay_connected(peer);
        assert!(state.add_ask_for_txs(peer, vec![tx.hash()]).is_ok());
    }
    state.insert_inflight_proposals(vec![tx.proposal_short_id()], 1);
    let content = packed::BlockProposal::new_builder()
        .transactions(vec![tx.data()])
        .build();
    let process = BlockProposalProcess::new(content.as_reader(), &relayer, sender);
    let status = relayer
        .shared
        .shared()
        .async_handle()
        .block_on(process.execute());
    assert_eq!(status, Status::ignored());
    assert!(state.has_sent_rejected_tx_variant(&tx.hash(), sender));
    assert!(!state.already_known_tx(&tx.hash()));
    assert!(!state.contains_inflight_proposal(&tx.proposal_short_id()));
    let requests = state.pop_ask_for_txs_at(
        || std::time::Instant::now() + std::time::Duration::from_secs(1),
        || None,
    );
    assert_eq!(requests.len(), 1);
    assert_eq!(requests.get(&fallback), Some(&vec![tx.hash()]));
}

#[test]
fn test_block_proposal_check_data_rejects_invalid_dep_type() {
    let (_chain, relayer, _always_success_out_point) = build_chain(5);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let invalid_tx = ckb_types::core::TransactionBuilder::default()
        .cell_dep(packed::CellDep::new_builder().dep_type(2).build())
        .build();
    let proposal = packed::BlockProposal::new_builder()
        .transactions(vec![invalid_tx.data()])
        .build();
    assert!(!proposal.as_reader().check_data());

    let status =
        rt.block_on(BlockProposalProcess::new(proposal.as_reader(), &relayer, 1.into()).execute());
    assert_eq!(
        status.to_string(),
        StatusCode::ProtocolMessageIsMalformed
            .with_context("BlockProposal is invalid")
            .to_string()
    );

    // Oversized proposals must return early on the count check before running `check_data()`.
    let consensus = relayer.shared.consensus();
    let max_block_proposals_limit = consensus.max_block_proposals_limit();
    let max_uncles_num = consensus.max_uncles_num() as u64;
    let limit = (max_block_proposals_limit * max_uncles_num) as usize;
    let oversized = packed::BlockProposal::new_builder()
        .transactions(vec![invalid_tx.data(); limit + 1])
        .build();
    let oversized_status =
        rt.block_on(BlockProposalProcess::new(oversized.as_reader(), &relayer, 1.into()).execute());
    assert_eq!(
        oversized_status.to_string(),
        StatusCode::ProtocolMessageIsMalformed
            .with_context(format!(
                "Transactions count({}) > consensus max_block_proposals_limit({}) * max_uncles_num({})",
                limit + 1,
                max_block_proposals_limit,
                max_uncles_num,
            ))
            .to_string()
    );
}
