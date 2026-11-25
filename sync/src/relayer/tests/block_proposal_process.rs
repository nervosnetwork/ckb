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
