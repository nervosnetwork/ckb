use crate::relayer::block_proposal_process::BlockProposalProcess;
use crate::relayer::tests::helper::{
    build_chain, build_chain_with_held_pool, build_chain_with_pool, dummy_network, new_transaction,
};
use crate::{Status, StatusCode};
use ckb_types::packed::{self, ProposalShortId};
use ckb_types::prelude::*;

#[test]
fn proposal_remains_unknown_when_pool_queue_is_closed() {
    check_proposal_when_pool_unavailable(false);
}

#[test]
fn proposal_remains_unknown_when_pool_queue_is_full() {
    check_proposal_when_pool_unavailable(true);
}

#[test]
fn full_pool_preserves_unrequested_proposals_in_mixed_batch() {
    let (_chain, relayer, _held_pool) = build_chain_with_held_pool();
    let controller = relayer.shared.shared().tx_pool_controller();
    let mut count = 0;
    while controller.notify_local_txs(Vec::new()).is_ok() {
        count += 1;
        assert!(count < 10_000, "queue did not fill");
    }
    assert!(count > 0, "queue closed before it filled");

    let requested = ckb_types::core::TransactionBuilder::default().build();
    let unrequested = ckb_types::core::TransactionBuilder::default()
        .version(1u32)
        .build();
    let requested_id = requested.proposal_short_id();
    let unrequested_id = unrequested.proposal_short_id();
    assert_ne!(requested_id, unrequested_id);
    relayer
        .shared
        .state()
        .insert_inflight_proposals(vec![requested_id.clone()], 0);
    let message = packed::BlockProposal::new_builder()
        .transactions(vec![requested.data(), unrequested.data()])
        .build();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let error = controller
            .notify_remote_txs_async(Vec::new(), 1.into())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("no available capacity"),
            "unexpected queue error: {error}"
        );
        assert_eq!(
            BlockProposalProcess::new(message.as_reader(), &relayer, 1.into())
                .execute()
                .await,
            Status::ok()
        );
    });

    assert!(!relayer.shared.state().already_known_tx(&requested.hash()));
    assert!(!relayer.shared.state().already_known_tx(&unrequested.hash()));
    assert!(
        !relayer
            .shared
            .state()
            .contains_inflight_proposal(&requested_id)
    );
    assert!(
        !relayer
            .shared
            .state()
            .contains_inflight_proposal(&unrequested_id)
    );
}

fn check_proposal_when_pool_unavailable(full: bool) {
    let (_chain, relayer, held_pool) = if full {
        let (chain, relayer, pool) = build_chain_with_held_pool();
        (chain, relayer, Some(pool))
    } else {
        let (chain, relayer, _) =
            build_chain_with_pool(0, ckb_systemtime::unix_time_as_millis(), false);
        (chain, relayer, None)
    };
    if full {
        let pool = relayer.shared.shared().tx_pool_controller();
        let mut count = 0;
        while pool.notify_local_txs(Vec::new()).is_ok() {
            count += 1;
            assert!(count < 10_000, "queue did not fill");
        }
        assert!(count > 0, "queue closed before it filled");
    }
    let tx = ckb_types::core::TransactionBuilder::default().build();
    let hash = tx.hash();
    let proposal_id = tx.proposal_short_id();
    relayer
        .shared
        .state()
        .insert_inflight_proposals(vec![proposal_id.clone()], 0);
    let message = packed::BlockProposal::new_builder()
        .transactions(vec![tx.data()])
        .build();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let pool = relayer.shared.shared().tx_pool_controller();
        let error = pool
            .notify_remote_txs_async(vec![tx], 1.into())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(if full {
                "no available capacity"
            } else {
                "closed"
            }),
            "unexpected queue error: {error}"
        );
        assert_eq!(
            BlockProposalProcess::new(message.as_reader(), &relayer, 1.into())
                .execute()
                .await,
            Status::ok()
        );
        assert!(!relayer.shared.state().already_known_tx(&hash));
        assert!(
            !relayer
                .shared
                .state()
                .contains_inflight_proposal(&proposal_id)
        );
        assert_eq!(
            BlockProposalProcess::new(message.as_reader(), &relayer, 1.into())
                .execute()
                .await,
            Status::ignored()
        );
    });

    if let Some(builder) = held_pool {
        // Resume the actual consumer, and wait until the controller accepts work again.
        builder.start(dummy_network(relayer.shared.shared()));
        let controller = relayer.shared.shared().tx_pool_controller();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while controller.notify_local_txs(Vec::new()).is_err() {
            assert!(std::time::Instant::now() < deadline, "pool did not drain");
            std::thread::yield_now();
        }
        assert_eq!(
            rt.block_on(
                BlockProposalProcess::new(message.as_reader(), &relayer, 1.into()).execute()
            ),
            Status::ignored(),
            "proposal stays ignored after capacity returns"
        );
        relayer
            .shared
            .state()
            .insert_inflight_proposals(vec![proposal_id], 0);
        assert_eq!(
            rt.block_on(
                BlockProposalProcess::new(message.as_reader(), &relayer, 1.into()).execute()
            ),
            Status::ok(),
            "restored inflight proposal can be submitted"
        );
    }
}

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
