use crate::relayer::tests::helper::{MockProtocolContext, build_chain, new_transaction};
use crate::relayer::transaction_hashes_process::TransactionHashesProcess;
use ckb_network::{CKBProtocolHandler, PeerIndex, SupportProtocols};
use ckb_store::ChainStore;
use ckb_types::{
    bytes::Bytes,
    core::{Capacity, TransactionBuilder},
    packed::{self, Byte32, CellDep, CellInput, CellOutputBuilder, OutPoint},
    prelude::*,
};
use std::sync::Arc;
use std::time::Duration;

/// The tx-pool result receiver owns mandatory local projection updates. A
/// temporary lack of relay peers must not leave the bounded result channel
/// undrained or omit local accepted membership from the known-tx filter.
#[test]
fn committed_tx_result_is_consumed_without_relay_peers() {
    let (_chain, relayer, always_success_out_point) = build_chain(1);
    let tx = new_transaction(&relayer, 1, &always_success_out_point);
    let tx_hash = tx.hash();
    let accepted = relayer
        .shared
        .shared()
        .tx_pool_controller()
        .submit_local_tx(tx)
        .expect("local submission reaches the tx-pool service");
    assert!(accepted.is_ok());

    let mock = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    let mock_handle = Arc::clone(&mock);
    let nc: Arc<dyn ckb_network::CKBProtocolContext + Sync> = mock_handle;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !relayer.shared.state().already_known_tx(&tx_hash) {
                relayer.send_bulk_of_tx_hashes(&nc).await;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("committed result is consumed without a connected peer");

        // The first drain consumed the bounded tx-pool sink, but it must have
        // retained the one-shot broadcast intent. A later peer receives the
        // hash without a second tx-pool event.
        let peer = PeerIndex::from(7);
        mock.set_full_relay_peers(vec![peer]);
        relayer.send_bulk_of_tx_hashes(&nc).await;
        let content = packed::RelayTransactionHashes::new_builder()
            .tx_hashes(vec![tx_hash])
            .build();
        let message = packed::RelayMessage::new_builder().set(content).build();
        assert!(mock.has_sent(
            SupportProtocols::RelayV3.protocol_id(),
            peer,
            message.as_bytes(),
        ));
    });
}

/// A terminal Reject is a release of the local relay projection, not a
/// permanent negative cache entry. Once the old owner is gone, an
/// announcement from another peer must become requestable again.
#[test]
fn rejected_tx_can_be_requested_again_from_another_peer() {
    let (_chain, relayer, always_success_out_point) = build_chain(1);
    let tx_hash = new_transaction(&relayer, 2, &always_success_out_point).hash();
    let state = relayer.shared.state();

    // A message queued before reset can mark its hash known again afterwards.
    // Its terminal rejection must clear that later mark too.
    state.mark_as_known_tx(tx_hash.clone());
    state.reset_tx_pool_relay_projection();
    assert!(!state.already_known_tx(&tx_hash));
    state.mark_as_known_tx(tx_hash.clone());
    state.reject_pending_relay_tx(&tx_hash);
    assert!(!state.already_known_tx(&tx_hash));

    let replacement_peer = PeerIndex::from(8);
    let content = packed::RelayTransactionHashes::new_builder()
        .tx_hashes(vec![tx_hash.clone()])
        .build();
    assert!(
        TransactionHashesProcess::new(content.as_reader(), &relayer, replacement_peer)
            .execute()
            .is_ok()
    );
    assert_eq!(
        state.pop_ask_for_txs().get(&replacement_peer),
        Some(&vec![tx_hash])
    );
}

#[test]
fn reset_keeps_only_pending_announcements_still_accepted_by_the_pool() {
    let (_chain, relayer, always_success) = build_chain(1);
    let pool = relayer.shared.shared().tx_pool_controller();
    let state = relayer.shared.state();
    let accepted = new_transaction(&relayer, 42, &always_success);
    let hash = accepted.hash();
    pool.submit_local_tx(accepted).unwrap().unwrap();
    relayer.drain_tx_verification_results();
    assert!(state.already_known_tx(&hash));

    let stale = Byte32::new([7; 32]);
    state.record_accepted_tx(stale.clone(), None);
    state.reset_tx_pool_relay_projection();
    assert!(!state.already_known_tx(&stale));
    assert!(!state.already_known_tx(&hash));
    assert_eq!(state.take_pending_relay_txs(2), vec![(hash.clone(), None)]);

    let peer = Some(PeerIndex::from(9));
    state.record_accepted_tx(hash.clone(), peer);
    pool.clear_verify_queue().unwrap();
    relayer.drain_tx_verification_results();
    assert_eq!(state.take_pending_relay_txs(1), vec![(hash.clone(), peer)]);

    state.record_accepted_tx(hash, peer);
    pool.clear_current_pool().unwrap();
    relayer.drain_tx_verification_results();
    assert!(state.take_pending_relay_txs(1).is_empty());
}

#[test]
fn committed_reset_wakes_the_existing_relayer_poll_path() {
    let (_chain, mut relayer, always_success_out_point) = build_chain(1);
    let tx_hash = new_transaction(&relayer, 3, &always_success_out_point).hash();
    relayer.shared.state().mark_as_known_tx(tx_hash.clone());
    assert!(relayer.shared.state().already_known_tx(&tx_hash));

    relayer
        .shared
        .shared()
        .tx_pool_controller()
        .clear_pool(relayer.shared.shared().cloned_snapshot())
        .expect("the ordered clear publishes one generation reset");

    let mock = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    let nc: Arc<dyn ckb_network::CKBProtocolContext + Sync> = mock;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), relayer.poll(nc))
            .await
            .expect("the generation reset wakes the existing protocol poll path")
            .expect("the relayer poll stream remains live");
    });
    assert!(!relayer.shared.state().already_known_tx(&tx_hash));
}

/// The protocol driver may cancel `poll` after it returns `Pending`. Once the
/// mailbox wake fires, the poll arm therefore only consumes committed results
/// into local projections. The uncancelled 300ms notify path remains the sole
/// owner of taking and asynchronously broadcasting pending announcements.
#[test]
fn wake_poll_drains_before_the_token_path_broadcasts() {
    let (_chain, mut relayer, always_success_out_point) = build_chain(1);
    let accepted = new_transaction(&relayer, 41, &always_success_out_point);
    let accepted_hash = accepted.hash();
    let accepted_result = relayer
        .shared
        .shared()
        .tx_pool_controller()
        .submit_local_tx(accepted)
        .expect("local submission reaches the tx-pool service");
    assert!(accepted_result.is_ok());

    let peer = PeerIndex::from(7);
    let mock = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    mock.set_full_relay_peers(vec![peer]);
    let nc: Arc<dyn ckb_network::CKBProtocolContext + Sync> =
        Arc::clone(&mock) as Arc<dyn ckb_network::CKBProtocolContext + Sync>;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        // A missing-parent result is an ordering barrier that wakes the poll
        // without clearing the pending accepted-announcement projection.
        let missing = TransactionBuilder::default()
            .input(CellInput::new(OutPoint::new(Byte32::new([0xab; 32]), 0), 0))
            .output(
                CellOutputBuilder::default()
                    .capacity(Capacity::bytes(999).unwrap())
                    .build(),
            )
            .output_data(Bytes::new())
            .cell_dep(
                CellDep::new_builder()
                    .out_point(always_success_out_point)
                    .build(),
            )
            .build();
        relayer
            .shared
            .shared()
            .tx_pool_controller()
            .submit_remote_tx(missing, 1_000, PeerIndex::from(9))
            .await
            .expect("the missing-parent submission commits its ingress prefix");

        tokio::time::timeout(Duration::from_secs(5), relayer.poll(Arc::clone(&nc)))
            .await
            .expect("the result wake drains without awaiting a network send")
            .expect("the relayer poll stream remains live");
        assert!(relayer.shared.state().already_known_tx(&accepted_hash));

        let content = packed::RelayTransactionHashes::new_builder()
            .tx_hashes(vec![accepted_hash])
            .build();
        let message = packed::RelayMessage::new_builder().set(content).build();
        assert!(
            !mock.has_sent(
                SupportProtocols::RelayV3.protocol_id(),
                peer,
                message.as_bytes(),
            ),
            "the cancelable poll arm must not take or broadcast announcements"
        );

        relayer.send_bulk_of_tx_hashes(&nc).await;
        assert!(mock.has_sent(
            SupportProtocols::RelayV3.protocol_id(),
            peer,
            message.as_bytes(),
        ));
    });
}

#[test]
fn banned_remote_duplicate_preserves_accepted_local_pending_announcement() {
    let (_chain, relayer, always_success_out_point) = build_chain(1);
    let local_tx = new_transaction(&relayer, 1, &always_success_out_point);
    let local_hash = local_tx.hash();
    let controller = relayer.shared.shared().tx_pool_controller();
    let accepted = controller
        .submit_local_tx(local_tx.clone())
        .expect("local submission reaches tx-pool");
    assert!(accepted.is_ok());

    let mock = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    let mock_handle = Arc::clone(&mock);
    let nc: Arc<dyn ckb_network::CKBProtocolContext + Sync> = mock_handle;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        // Drain the local acceptance result into pending_relay_txs (with no peers yet).
        tokio::time::timeout(Duration::from_secs(5), async {
            while !relayer.shared.state().already_known_tx(&local_hash) {
                relayer.send_bulk_of_tx_hashes(&nc).await;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("local acceptance enters relay projection");

        // Trigger GenerationReset: known hashes clear while the still-accepted
        // local announcement remains queued in `pending_relay_txs` with origin `None`.
        relayer.shared.state().reset_tx_pool_relay_projection();
        assert!(!relayer.shared.state().already_known_tx(&local_hash));

        // A remote batch from peer 11 triggers a malformed-tx ban (declared cycles > max_block_cycles),
        // immediately followed by a duplicate of `local_tx` from the same now-banned peer.
        let malformed_tx = new_transaction(&relayer, 2, &always_success_out_point);
        let malformed_hash = malformed_tx.hash();
        let peer_bad = PeerIndex::from(11);
        let excessive_cycles = relayer
            .shared
            .shared()
            .consensus()
            .max_block_cycles()
            .saturating_add(1);
        let batch = vec![(malformed_tx, excessive_cycles), (local_tx, 1_000)];
        controller
            .submit_remote_txs(batch, peer_bad)
            .expect("remote batch submission succeeds")
            .await
            .expect("remote batch completes");

        // Wait until the malformed tx's Reject is drained, then verify `local_tx`
        // is still accepted AND still queued in `pending_relay_txs` with origin `None`.
        relayer
            .shared
            .state()
            .mark_as_known_tx(malformed_hash.clone());
        tokio::time::timeout(Duration::from_secs(5), async {
            while relayer.shared.state().already_known_tx(&malformed_hash) {
                relayer.send_bulk_of_tx_hashes(&nc).await;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("malformed rejection drains");

        let status = controller
            .get_transaction_with_status(local_hash.clone())
            .expect("query succeeds")
            .expect("local tx remains accepted");
        assert!(matches!(
            status.tx_status,
            ckb_types::core::tx_pool::TxStatus::Pending
        ));

        let peer_honest = PeerIndex::from(12);
        mock.set_full_relay_peers(vec![peer_honest]);
        relayer.send_bulk_of_tx_hashes(&nc).await;
        let content = packed::RelayTransactionHashes::new_builder()
            .tx_hashes(vec![local_hash])
            .build();
        let message = packed::RelayMessage::new_builder().set(content).build();
        assert!(
            mock.has_sent(
                SupportProtocols::RelayV3.protocol_id(),
                peer_honest,
                message.as_bytes(),
            ),
            "banned duplicate must never revoke accepted local announcement"
        );
    });
}

#[test]
fn manual_remove_local_tx_withdraws_announcement_and_preserves_known_history() {
    // Cover both removal after and before the relayer drains the Accepted event.
    for drain_before_remove in [true, false] {
        let (_chain, relayer, always_success_out_point) = build_chain(1);
        let tx = new_transaction(&relayer, 1, &always_success_out_point);
        let tx_hash = tx.hash();
        let controller = relayer.shared.shared().tx_pool_controller();
        assert!(controller.submit_local_tx(tx).unwrap().is_ok());

        let mock = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
        let mock_handle = Arc::clone(&mock);
        let nc: Arc<dyn ckb_network::CKBProtocolContext + Sync> = mock_handle;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        if drain_before_remove {
            runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !relayer.shared.state().already_known_tx(&tx_hash) {
                        relayer.send_bulk_of_tx_hashes(&nc).await;
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("acceptance enters pending relay announcements");
            });
        }

        assert!(
            controller
                .remove_local_tx(tx_hash.clone())
                .expect("remove_local_tx succeeds")
        );
        let status = controller
            .get_transaction_with_status(tx_hash.clone())
            .expect("query succeeds")
            .expect("status lookup succeeds");
        assert!(
            matches!(
                status.tx_status,
                ckb_types::core::tx_pool::TxStatus::Unknown
            ),
            "removed tx must be Unknown, not Rejected"
        );

        // Drain withdrawal in commit order with no peers, then connect a peer.
        runtime.block_on(async {
            let peer = PeerIndex::from(21);
            tokio::time::timeout(Duration::from_secs(5), async {
                while !relayer.shared.state().already_known_tx(&tx_hash) {
                    relayer.send_bulk_of_tx_hashes(&nc).await;
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                // One extra drain guarantees the subsequent Withdraw is also consumed.
                relayer.send_bulk_of_tx_hashes(&nc).await;
            })
            .await
            .expect("accepted + withdrawn results drained");

            assert!(
                relayer.shared.state().already_known_tx(&tx_hash),
                "manual removal must preserve recent-known tx_filter history"
            );
            mock.set_full_relay_peers(vec![peer]);
            relayer.send_bulk_of_tx_hashes(&nc).await;
            assert_eq!(
                mock.sent_messages_len(),
                0,
                "removed tx must not be broadcast to newly connected peer (drain_before_remove={drain_before_remove})"
            );
        });
    }
}

fn spendable_parent_tx(
    relayer: &crate::Relayer,
    capacity_bytes: usize,
    always_success_out_point: &OutPoint,
) -> ckb_types::core::TransactionView {
    let tip_hash = relayer.shared.active_chain().tip_hash();
    let block = relayer
        .shared
        .shared()
        .store()
        .get_block(&tip_hash)
        .unwrap();
    let cellbase = block.transaction(0).unwrap();
    let always_success_lock = cellbase.output(0).unwrap().lock();
    TransactionBuilder::default()
        .input(CellInput::new(cellbase.output_pts()[0].clone(), 0))
        .output(
            CellOutputBuilder::default()
                .capacity(Capacity::bytes(capacity_bytes).unwrap())
                .lock(always_success_lock)
                .build(),
        )
        .output_data(Bytes::new())
        .cell_dep(
            CellDep::new_builder()
                .out_point(always_success_out_point.clone())
                .build(),
        )
        .build()
}

#[test]
fn manual_remove_parent_withdraws_parent_and_descendant_announcements() {
    let (_chain, relayer, always_success_out_point) = build_chain(1);
    let parent = spendable_parent_tx(&relayer, 500, &always_success_out_point);
    let parent_hash = parent.hash();
    let child = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::new(parent_hash.clone(), 0), 0))
        .output(
            CellOutputBuilder::default()
                .capacity(Capacity::bytes(400).unwrap())
                .build(),
        )
        .output_data(Bytes::new())
        .cell_dep(
            CellDep::new_builder()
                .out_point(always_success_out_point)
                .build(),
        )
        .build();
    let child_hash = child.hash();
    let controller = relayer.shared.shared().tx_pool_controller();
    assert!(controller.submit_local_tx(parent).unwrap().is_ok());
    assert!(controller.submit_local_tx(child).unwrap().is_ok());

    let mock = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    let mock_handle = Arc::clone(&mock);
    let nc: Arc<dyn ckb_network::CKBProtocolContext + Sync> = mock_handle;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !relayer.shared.state().already_known_tx(&parent_hash)
                || !relayer.shared.state().already_known_tx(&child_hash)
            {
                relayer.send_bulk_of_tx_hashes(&nc).await;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("parent and child enter pending relay announcements");
    });

    assert!(controller.remove_local_tx(parent_hash.clone()).unwrap());
    assert!(matches!(
        controller
            .get_transaction_with_status(parent_hash.clone())
            .unwrap()
            .unwrap()
            .tx_status,
        ckb_types::core::tx_pool::TxStatus::Unknown
    ));
    assert!(matches!(
        controller
            .get_transaction_with_status(child_hash.clone())
            .unwrap()
            .unwrap()
            .tx_status,
        ckb_types::core::tx_pool::TxStatus::Unknown
    ));

    runtime.block_on(async {
        relayer.send_bulk_of_tx_hashes(&nc).await;
        assert!(relayer.shared.state().already_known_tx(&parent_hash));
        assert!(relayer.shared.state().already_known_tx(&child_hash));

        let peer = PeerIndex::from(22);
        mock.set_full_relay_peers(vec![peer]);
        relayer.send_bulk_of_tx_hashes(&nc).await;
        assert_eq!(
            mock.sent_messages_len(),
            0,
            "neither parent nor removed descendant may be broadcast"
        );
    });
}

#[test]
fn reaccepted_tx_after_manual_removal_restores_pending_announcement() {
    let (_chain, relayer, always_success_out_point) = build_chain(1);
    let tx = new_transaction(&relayer, 1, &always_success_out_point);
    let tx_hash = tx.hash();
    let controller = relayer.shared.shared().tx_pool_controller();
    assert!(controller.submit_local_tx(tx.clone()).unwrap().is_ok());
    assert!(controller.remove_local_tx(tx_hash.clone()).unwrap());
    assert!(controller.submit_local_tx(tx).unwrap().is_ok());

    let mock = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    let mock_handle = Arc::clone(&mock);
    let nc: Arc<dyn ckb_network::CKBProtocolContext + Sync> = mock_handle;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let peer = PeerIndex::from(23);
        mock.set_full_relay_peers(vec![peer]);
        let content = packed::RelayTransactionHashes::new_builder()
            .tx_hashes(vec![tx_hash.clone()])
            .build();
        let message = packed::RelayMessage::new_builder().set(content).build();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !mock.has_sent(
                SupportProtocols::RelayV3.protocol_id(),
                peer,
                message.as_bytes(),
            ) {
                relayer.send_bulk_of_tx_hashes(&nc).await;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("re-accepted tx after manual removal must broadcast its new announcement");
    });
}

#[test]
fn rbf_replacement_broadcasts_only_replacement_and_drops_victim_family() {
    let (_chain, relayer, always_success_out_point) = build_chain(1);
    let parent = spendable_parent_tx(&relayer, 500, &always_success_out_point);
    let parent_hash = parent.hash();
    let child = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::new(parent_hash.clone(), 0), 0))
        .output(
            CellOutputBuilder::default()
                .capacity(Capacity::bytes(400).unwrap())
                .build(),
        )
        .output_data(Bytes::new())
        .cell_dep(
            CellDep::new_builder()
                .out_point(always_success_out_point.clone())
                .build(),
        )
        .build();
    let child_hash = child.hash();
    // Same input as `parent` with a strictly higher fee (smaller output capacity).
    let replacement = spendable_parent_tx(&relayer, 300, &always_success_out_point);
    let replacement_hash = replacement.hash();

    let controller = relayer.shared.shared().tx_pool_controller();
    assert!(controller.submit_local_tx(parent).unwrap().is_ok());
    assert!(controller.submit_local_tx(child).unwrap().is_ok());

    let mock = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    let mock_handle = Arc::clone(&mock);
    let nc: Arc<dyn ckb_network::CKBProtocolContext + Sync> = mock_handle;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !relayer.shared.state().already_known_tx(&parent_hash)
                || !relayer.shared.state().already_known_tx(&child_hash)
            {
                relayer.send_bulk_of_tx_hashes(&nc).await;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("initial parent and child enter relay projection");
    });

    assert!(controller.submit_local_tx(replacement).unwrap().is_ok());

    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !relayer.shared.state().already_known_tx(&replacement_hash) {
                relayer.send_bulk_of_tx_hashes(&nc).await;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("replacement acceptance enters relay projection");

        let peer = PeerIndex::from(24);
        mock.set_full_relay_peers(vec![peer]);
        relayer.send_bulk_of_tx_hashes(&nc).await;
        let expected = packed::RelayMessage::new_builder()
            .set(
                packed::RelayTransactionHashes::new_builder()
                    .tx_hashes(vec![replacement_hash])
                    .build(),
            )
            .build();
        assert!(
            mock.has_sent(
                SupportProtocols::RelayV3.protocol_id(),
                peer,
                expected.as_bytes(),
            ),
            "RBF replacement must broadcast only the winning replacement"
        );
        assert_eq!(mock.sent_messages_len(), 1);
    });
}

#[test]
fn send_bulk_of_tx_hashes_shares_serialized_payload_and_excludes_origins() {
    let (_chain, relayer, always_success_out_point) = build_chain(3);
    let tx_local = new_transaction(&relayer, 1, &always_success_out_point);
    let tx_from_p1 = new_transaction(&relayer, 2, &always_success_out_point);
    let tx_from_p2 = new_transaction(&relayer, 3, &always_success_out_point);
    let h_local = tx_local.hash();
    let h_p1 = tx_from_p1.hash();
    let h_p2 = tx_from_p2.hash();

    let p1 = PeerIndex::from(31);
    let p2 = PeerIndex::from(32);
    let p3 = PeerIndex::from(33);
    let p4 = PeerIndex::from(34);

    // Queue three accepted announcements directly: one local (`None`), one from `p1`, one from `p2`.
    let state = relayer.shared.state();
    state.record_accepted_tx(h_local.clone(), None);
    state.record_accepted_tx(h_p1.clone(), Some(p1));
    state.record_accepted_tx(h_p2.clone(), Some(p2));

    let mock = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    mock.set_full_relay_peers(vec![p1, p2, p3, p4]);
    let mock_handle = Arc::clone(&mock);
    let nc: Arc<dyn ckb_network::CKBProtocolContext + Sync> = mock_handle;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let encode = |hashes: Vec<Byte32>| {
        packed::RelayMessage::new_builder()
            .set(
                packed::RelayTransactionHashes::new_builder()
                    .tx_hashes(hashes)
                    .build(),
            )
            .build()
            .as_bytes()
    };

    runtime.block_on(async {
        relayer.send_bulk_of_tx_hashes(&nc).await;
        let proto = SupportProtocols::RelayV3.protocol_id();
        let full = encode(vec![h_local.clone(), h_p1.clone(), h_p2.clone()]);
        assert!(mock.has_sent(proto, p3, full.clone()));
        assert!(mock.has_sent(proto, p4, full));
        assert!(mock.has_sent(proto, p1, encode(vec![h_local.clone(), h_p2.clone()])));
        assert!(mock.has_sent(proto, p2, encode(vec![h_local.clone(), h_p1.clone()])));
        assert_eq!(mock.sent_messages_len(), 4);

        // Origin-only batch must send nothing back to the originating peer.
        let tx_only_p1 = Byte32::new([0xee; 32]);
        state.record_accepted_tx(tx_only_p1, Some(p1));
        mock.set_full_relay_peers(vec![p1]);
        relayer.send_bulk_of_tx_hashes(&nc).await;
        assert_eq!(mock.sent_messages_len(), 4);
    });
}
