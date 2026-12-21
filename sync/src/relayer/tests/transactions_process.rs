//! Negative production refinement witnesses for the pre-authority Remote handoff.

use crate::relayer::tests::helper::{MockProtocolContext, build_chain, new_transaction};
use crate::relayer::{
    MAX_RELAY_PEERS, MAX_RELAY_TXS_BYTES_PER_BATCH, MAX_RELAY_TXS_NUM_PER_BATCH, Relayer,
    transaction_hashes_process::TransactionHashesProcess,
    transactions_process::TransactionsProcess,
};
use crate::types::KnownRemoteBatch;
use crate::{Status, StatusCode};
use ckb_network::{CKBProtocolContext, PeerIndex, SupportProtocols};
use ckb_tx_pool::service::TxVerificationResult;
use ckb_types::{bytes::Bytes, core::tx_pool::TRANSACTION_SIZE_LIMIT, packed, prelude::*};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[test]
fn requested_bodies_require_the_current_source_and_an_unknown_hash() {
    let (_chain, relayer, always_success) = build_chain(1);
    let state = relayer.shared.state();
    let peer = PeerIndex::from(1);
    let other = PeerIndex::from(2);
    let transactions: Vec<_> = (0..3)
        .map(|nonce| new_transaction(&relayer, 800 + nonce, &always_success))
        .collect();
    state.add_ask_for_txs(peer, vec![transactions[0].hash()]);
    state.add_ask_for_txs(other, vec![transactions[1].hash()]);
    state.pop_ask_for_txs();
    let bodies = || {
        transactions
            .iter()
            .cloned()
            .map(|transaction| (transaction, 1))
    };
    assert_eq!(
        state.requested_transactions(peer, bodies()),
        vec![(transactions[0].clone(), 1)]
    );
    state.mark_as_known_tx(transactions[0].hash());
    assert!(state.requested_transactions(peer, bodies()).is_empty());
}

#[test]
fn duplicate_requested_bodies_never_reach_tx_pool() {
    let (_chain, mut relayer, always_success) = build_chain(1);
    let shared = Arc::clone(&relayer.shared);
    let state = shared.state();
    let peer = PeerIndex::from(21);
    let other_peer = PeerIndex::from(22);
    let parent = new_transaction(&relayer, 801, &always_success);
    let parent = parent
        .as_advanced_builder()
        .set_outputs(vec![
            parent
                .outputs()
                .get(0)
                .unwrap()
                .as_builder()
                .lock(ckb_test_chain_utils::always_success_cell().2.clone())
                .build(),
        ])
        .build();
    let child = new_transaction(&relayer, 800, &always_success)
        .as_advanced_builder()
        .set_inputs(vec![packed::CellInput::new(
            parent.output_pts()[0].clone(),
            0,
        )])
        .build();
    for transaction in [&parent, &child] {
        shared
            .shared()
            .tx_pool_controller()
            .submit_local_tx(transaction.clone())
            .expect("local submission completes")
            .expect("the parent and child are accepted");
    }
    // Accepted owners publish exactly one acknowledgement per remote ingress,
    // without asynchronous verification adding results to this observation.
    state.take_relay_tx_verify_results(MAX_RELAY_TXS_NUM_PER_BATCH);

    let announcement = packed::RelayTransactionHashes::new_builder()
        .tx_hashes(vec![parent.hash(), child.hash()])
        .build();
    assert!(
        TransactionHashesProcess::new(announcement.as_reader(), &relayer, peer)
            .execute()
            .is_ok()
    );
    let requested = state.pop_ask_for_txs();
    assert_eq!(requested[&peer].len(), 2);
    assert!(requested[&peer].contains(&parent.hash()));
    assert!(requested[&peer].contains(&child.hash()));

    let body = |transaction: &ckb_types::core::TransactionView, cycles: u64| {
        packed::RelayTransaction::new_builder()
            .transaction(transaction.data())
            .cycles(cycles)
            .build()
    };
    let first = body(&parent, 1);
    let second = body(&child, 1);
    let alternate_witness = parent
        .as_advanced_builder()
        .witness(Bytes::from_static(b"another witness"))
        .build();
    assert_eq!(parent.hash(), alternate_witness.hash());
    assert_ne!(parent.witness_hash(), alternate_witness.witness_hash());
    let oversized_witness = parent
        .as_advanced_builder()
        .witness(Bytes::from(vec![0; TRANSACTION_SIZE_LIMIT as usize + 1]))
        .build();
    let oversized_batch = MAX_RELAY_TXS_BYTES_PER_BATCH / parent.data().total_size() + 1;

    let (status, outcomes) =
        receive_response(&mut relayer, other_peer, vec![first.clone(), first.clone()]);
    assert!(status.is_ok(), "another peer cannot answer this request");
    assert!(outcomes.is_empty());

    for (case, bodies) in [
        ("repeated body", vec![first.clone(); 64]),
        (
            "non-adjacent duplicate",
            vec![first.clone(), second.clone(), first.clone()],
        ),
        (
            "same raw hash with another witness",
            vec![first.clone(), body(&alternate_witness, 1)],
        ),
        (
            "same raw hash with another cycle declaration",
            vec![first.clone(), body(&parent, 2)],
        ),
        (
            "oversized duplicate witness",
            vec![first.clone(), body(&oversized_witness, 1)],
        ),
        (
            "oversized duplicate batch",
            vec![first.clone(); oversized_batch],
        ),
    ] {
        let (status, outcomes) = receive_response(&mut relayer, peer, bodies);
        assert_eq!(
            outcomes.len(),
            0,
            "{case}: duplicate bodies reached ingress"
        );
        assert_eq!(status.code(), StatusCode::Ignored, "{case}");
        assert!(status.should_ban().is_none(), "{case}");
        for hash in [parent.hash(), child.hash()] {
            assert!(!state.already_known_tx(&hash), "{case}");
            assert_eq!(
                state
                    .unknown_tx_hashes()
                    .get_priority(&hash)
                    .unwrap()
                    .requesting_peer(),
                Some(peer),
                "{case}: an ignored batch must leave the request available"
            );
        }
    }

    // Unrequested duplicates remain irrelevant, including their declarations.
    let unrequested = new_transaction(&relayer, 802, &always_success);
    let irrelevant = body(&unrequested, shared.consensus().max_block_cycles() + 1);
    let (status, outcomes) = receive_response(
        &mut relayer,
        peer,
        vec![second, irrelevant.clone(), first.clone(), irrelevant],
    );
    assert!(status.is_ok());
    let received: Vec<_> = outcomes
        .into_iter()
        .map(|outcome| match outcome {
            TxVerificationResult::Ok {
                original_peer,
                tx_hash,
            } => {
                assert_eq!(original_peer, Some(peer));
                tx_hash
            }
            other => panic!("unexpected relay outcome: {other:?}"),
        })
        .collect();
    assert_eq!(received, vec![child.hash(), parent.hash()]);
    for hash in [parent.hash(), child.hash()] {
        assert!(
            state.unknown_tx_hashes().get_priority(&hash).is_none(),
            "a completed remote batch releases its request"
        );
    }

    let (status, outcomes) = receive_response(&mut relayer, peer, vec![first.clone(), first]);
    assert!(status.is_ok(), "already-known duplicates remain ignored");
    assert!(outcomes.is_empty());
}

fn receive_response(
    relayer: &mut Relayer,
    peer: PeerIndex,
    bodies: Vec<packed::RelayTransaction>,
) -> (Status, Vec<TxVerificationResult>) {
    let message = packed::RelayMessage::new_builder()
        .set(
            packed::RelayTransactions::new_builder()
                .transactions(bodies)
                .build(),
        )
        .build();
    assert!(message.as_slice().len() < SupportProtocols::RelayV3.max_frame_length());
    let context = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let status = relayer
            .try_process(context, peer, message.as_reader().to_enum())
            .await;
        // The handler acquires its permit synchronously. Reacquiring every
        // permit observes completion and publication of any admitted batch.
        let _settled = tokio::time::timeout(
            Duration::from_secs(5),
            relayer
                .remote_batch_admission
                .acquire_many(MAX_RELAY_PEERS as u32),
        )
        .await
        .expect("the remote batch settles")
        .expect("the admission semaphore stays open");
        (
            status,
            relayer
                .shared
                .state()
                .take_relay_tx_verify_results(MAX_RELAY_TXS_NUM_PER_BATCH),
        )
    })
}

#[test]
fn relay_rejects_a_cycle_declaration_above_consensus_before_tx_pool_handoff() {
    let (_chain, relayer, always_success_out_point) = build_chain(1);
    let transaction = new_transaction(&relayer, 700, &always_success_out_point);
    let hash = transaction.hash();
    let source_peer = PeerIndex::from(6usize);
    let state = relayer.shared.state();
    state.add_ask_for_txs(source_peer, vec![hash.clone()]);
    assert_eq!(
        state.pop_ask_for_txs().get(&source_peer),
        Some(&vec![hash.clone()])
    );

    let declared_cycles = relayer
        .shared
        .consensus()
        .max_block_cycles()
        .checked_add(1)
        .expect("the consensus maximum leaves one hostile declaration");
    for declarations in [
        vec![declared_cycles],
        vec![0, declared_cycles],
        vec![declared_cycles, 0],
    ] {
        let bodies: Vec<_> = declarations
            .into_iter()
            .map(|cycles| {
                packed::RelayTransaction::new_builder()
                    .cycles(cycles)
                    .transaction(transaction.data())
                    .build()
            })
            .collect();
        let content = packed::RelayTransactions::new_builder()
            .transactions(bodies)
            .build();
        let context = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
        let context_handle = Arc::clone(&context);
        let protocol_context: Arc<dyn CKBProtocolContext + Sync> = context_handle;
        TransactionsProcess::new(content.as_reader(), &relayer, protocol_context, source_peer)
            .execute();

        assert_eq!(
            context.banned_peer_reasons(),
            vec![(
                source_peer,
                String::from("relay declared cycles greater than max_block_cycles"),
            )]
        );
        assert!(
            !state.already_known_tx(&hash),
            "the precheck returns before the relay publishes a known mark or tx-pool handoff"
        );
    }
}

#[test]
fn remote_closed_controller_releases_known_projection() {
    let (mut chain, relayer, always_success_out_point) = build_chain(1);
    let transaction = new_transaction(&relayer, 701, &always_success_out_point);
    let hash = transaction.hash();
    let source_peer = PeerIndex::from(7usize);
    let replacement_peer = PeerIndex::from(8usize);
    let state = relayer.shared.state();
    state.add_ask_for_txs(source_peer, vec![hash.clone()]);
    assert_eq!(
        state.pop_ask_for_txs().get(&source_peer),
        Some(&vec![hash.clone()])
    );

    chain.stop_tx_pool();
    let controller = relayer.shared.shared().tx_pool_controller().clone();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the boundary probe runtime builds");
    let probe = runtime.block_on(controller.submit_remote_tx(transaction.clone(), 0, source_peer));
    assert!(
        probe
            .expect_err("the stopped controller has no payload owner")
            .to_string()
            .contains("channel closed")
    );

    let relay_transaction = packed::RelayTransaction::new_builder()
        .cycles(0u64)
        .transaction(transaction.data())
        .build();
    let content = packed::RelayTransactions::new_builder()
        .transactions(
            packed::RelayTransactionVec::new_builder()
                .set(vec![relay_transaction])
                .build(),
        )
        .build();
    let context: Arc<dyn CKBProtocolContext + Sync> =
        Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    TransactionsProcess::new(content.as_reader(), &relayer, context, source_peer).execute();

    let release_deadline = Instant::now() + Duration::from_secs(5);
    while state.already_known_tx(&hash) && Instant::now() < release_deadline {
        std::thread::yield_now();
    }
    assert!(
        !state.already_known_tx(&hash),
        "a failed Remote handoff releases its exact known-filter mark"
    );
    let mut retry = state
        .unknown_tx_hashes()
        .get_priority(&hash)
        .cloned()
        .expect("the failed handoff retains its request");
    assert_eq!(retry.next_request_peer(), Some(source_peer));
    let announcement = packed::RelayTransactionHashes::new_builder()
        .tx_hashes(vec![hash])
        .build();
    let _ = TransactionHashesProcess::new(announcement.as_reader(), &relayer, replacement_peer)
        .execute();
    assert!(
        state.pop_ask_for_txs().contains_key(&replacement_peer),
        "another peer can reannounce a transaction whose handoff failed"
    );
}

#[test]
fn remote_batch_admission_exhaustion_releases_known_without_spawning() {
    let (_chain, relayer, always_success_out_point) = build_chain(1);
    let transaction = new_transaction(&relayer, 705, &always_success_out_point);
    let hash = transaction.hash();
    let source_peer = PeerIndex::from(10usize);
    let state = relayer.shared.state();
    state.add_ask_for_txs(source_peer, vec![hash.clone()]);
    assert_eq!(
        state.pop_ask_for_txs().get(&source_peer),
        Some(&vec![hash.clone()])
    );

    let permits: Vec<_> = (0..MAX_RELAY_PEERS)
        .map(|_| {
            Arc::clone(&relayer.remote_batch_admission)
                .try_acquire_owned()
                .expect("the test owns every remote batch admission")
        })
        .collect();
    let relay_transaction = packed::RelayTransaction::new_builder()
        .cycles(0u64)
        .transaction(transaction.data())
        .build();
    let content = packed::RelayTransactions::new_builder()
        .transactions(
            packed::RelayTransactionVec::new_builder()
                .set(vec![relay_transaction])
                .build(),
        )
        .build();
    let context: Arc<dyn CKBProtocolContext + Sync> =
        Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    TransactionsProcess::new(content.as_reader(), &relayer, context, source_peer).execute();

    assert!(
        !state.already_known_tx(&hash),
        "a batch rejected before spawn releases every tentative known mark synchronously"
    );
    drop(permits);
    let mut retry = state
        .unknown_tx_hashes()
        .get_priority(&hash)
        .cloned()
        .expect("the rejected batch retains its request");
    assert_eq!(
        retry.next_request_peer(),
        Some(source_peer),
        "the only source must be retryable after local batch admission fails"
    );
}

#[test]
fn remote_request_flight_keeps_other_requests_live_and_prunes_departed_source() {
    let (_chain, relayer, always_success) = build_chain(1);
    let first = new_transaction(&relayer, 722, &always_success).hash();
    let other = new_transaction(&relayer, 723, &always_success).hash();
    let source = PeerIndex::from(24usize);
    let backup = PeerIndex::from(25usize);
    let other_peer = PeerIndex::from(26usize);
    let state = relayer.shared.state();
    state.add_ask_for_txs(source, vec![first.clone()]);
    assert_eq!(
        state.pop_ask_for_txs().get(&source),
        Some(&vec![first.clone()])
    );
    let known = KnownRemoteBatch::mark(Arc::clone(&relayer.shared), vec![first.clone()]);

    state.add_ask_for_txs(other_peer, vec![other.clone()]);
    assert_eq!(state.pop_ask_for_txs().get(&other_peer), Some(&vec![other]));
    state.add_ask_for_txs(backup, vec![first.clone()]);
    state.remove_peer_tx_requests(source);
    drop(known);
    assert_eq!(state.pop_ask_for_txs().get(&backup), Some(&vec![first]));
}

#[test]
fn overlapping_remote_request_claims_retry_only_after_the_last_drop() {
    let (_chain, relayer, always_success) = build_chain(1);
    let hash = new_transaction(&relayer, 724, &always_success).hash();
    let source = PeerIndex::from(27usize);
    let state = relayer.shared.state();
    state.add_ask_for_txs(source, vec![hash.clone()]);
    assert_eq!(
        state.pop_ask_for_txs().get(&source),
        Some(&vec![hash.clone()])
    );
    let first = KnownRemoteBatch::mark(Arc::clone(&relayer.shared), vec![hash.clone()]);
    let second = KnownRemoteBatch::mark(Arc::clone(&relayer.shared), vec![hash.clone()]);
    drop(first);
    assert!(state.pop_ask_for_txs().is_empty());
    {
        let requests = state.unknown_tx_hashes();
        let pending = requests.get_priority(&hash).unwrap();
        assert!(
            !pending.should_request(pending.next_request_at() + Duration::from_secs(1)),
            "a live batch suppresses retries even after the request timeout"
        );
    }
    drop(second);
    let mut retry = state
        .unknown_tx_hashes()
        .get_priority(&hash)
        .cloned()
        .expect("the last cancelled batch retains the request");
    assert!(!retry.should_request(Instant::now()));
    assert!(retry.should_request(retry.next_request_at() + Duration::from_secs(1)));
    assert_eq!(retry.next_request_peer(), Some(source));
}

#[test]
fn old_batch_cannot_change_a_new_request_for_the_same_hash() {
    let (_chain, relayer, always_success) = build_chain(1);
    let hash = new_transaction(&relayer, 725, &always_success).hash();
    let old_peer = PeerIndex::from(28usize);
    let new_peer = PeerIndex::from(29usize);
    let state = relayer.shared.state();
    for complete in [false, true] {
        state.reject_pending_relay_tx(&hash);
        state.add_ask_for_txs(old_peer, vec![hash.clone()]);
        assert_eq!(
            state.pop_ask_for_txs().get(&old_peer),
            Some(&vec![hash.clone()])
        );
        let mut old = KnownRemoteBatch::mark(Arc::clone(&relayer.shared), vec![hash.clone()]);
        state.reject_pending_relay_tx(&hash);
        state.add_ask_for_txs(new_peer, vec![hash.clone()]);
        assert_eq!(
            state.pop_ask_for_txs().get(&new_peer),
            Some(&vec![hash.clone()])
        );
        let new = KnownRemoteBatch::mark(Arc::clone(&relayer.shared), vec![hash.clone()]);
        if complete {
            old.complete_prefix(1);
        }
        drop(old);
        assert!(state.already_known_tx(&hash));
        assert!(state.unknown_tx_hashes().get_priority(&hash).is_some());
        drop(new);
        let mut retry = state
            .unknown_tx_hashes()
            .get_priority(&hash)
            .cloned()
            .expect("the new request survives the old completion or cancellation");
        assert!(retry.should_request(retry.next_request_at() + Duration::from_secs(1)));
        assert_eq!(retry.next_request_peer(), Some(new_peer));
    }
}

#[test]
fn remote_known_batch_drop_releases_only_the_uncommitted_suffix() {
    let (_chain, relayer, always_success_out_point) = build_chain(1);
    let first = new_transaction(&relayer, 703, &always_success_out_point).hash();
    let second = new_transaction(&relayer, 704, &always_success_out_point).hash();
    let state = relayer.shared.state();

    drop(KnownRemoteBatch::mark(
        Arc::clone(&relayer.shared),
        vec![first.clone(), second.clone()],
    ));
    assert!(!state.already_known_tx(&first));
    assert!(!state.already_known_tx(&second));

    let mut known = KnownRemoteBatch::mark(
        Arc::clone(&relayer.shared),
        vec![first.clone(), second.clone()],
    );
    assert!(state.already_known_tx(&first));
    assert!(state.already_known_tx(&second));
    known.complete_prefix(1);
    drop(known);
    assert!(
        state.already_known_tx(&first),
        "the committed canonical prefix remains known"
    );
    assert!(
        !state.already_known_tx(&second),
        "the uncommitted suffix is released on drop"
    );
    state.remove_from_known_txs(&first);
}

#[test]
fn duplicate_known_claim_in_a_completed_prefix_survives_suffix_cancellation() {
    let (_chain, relayer, always_success) = build_chain(1);
    let transaction = new_transaction(&relayer, 710, &always_success);
    let hash = transaction.hash();
    let state = relayer.shared.state();
    let peer = PeerIndex::from(30usize);
    state.add_ask_for_txs(peer, vec![hash.clone()]);
    state.pop_ask_for_txs();
    let mut batch = KnownRemoteBatch::mark(
        Arc::clone(&relayer.shared),
        vec![hash.clone(), hash.clone()],
    );
    batch.complete_prefix(1);
    drop(batch);
    assert!(state.already_known_tx(&hash));
    assert!(state.unknown_tx_hashes().get_priority(&hash).is_none());

    state.remove_from_known_txs(&hash);
    state.add_ask_for_txs(peer, vec![hash.clone()]);
    state.pop_ask_for_txs();
    drop(KnownRemoteBatch::mark(
        Arc::clone(&relayer.shared),
        vec![hash.clone(), hash.clone()],
    ));
    assert!(!state.already_known_tx(&hash));
    let mut retry = state
        .unknown_tx_hashes()
        .get_priority(&hash)
        .cloned()
        .expect("cancelling both occurrences retains their shared request");
    assert!(retry.should_request(retry.next_request_at() + Duration::from_secs(1)));
    assert_eq!(retry.next_request_peer(), Some(peer));
}

#[test]
fn overlapping_remote_batches_keep_known_until_all_cancel_or_any_completes() {
    let (_chain, relayer, always_success) = build_chain(1);
    let hash = new_transaction(&relayer, 711, &always_success).hash();
    let state = relayer.shared.state();
    let peer = PeerIndex::from(31usize);
    for completed in [[false, false], [true, false], [false, true], [true, true]] {
        for order in [[0, 1], [1, 0]] {
            state.reject_pending_relay_tx(&hash);
            state.add_ask_for_txs(peer, vec![hash.clone()]);
            state.pop_ask_for_txs();
            let mut batches = [0, 1].map(|_| {
                Some(KnownRemoteBatch::mark(
                    Arc::clone(&relayer.shared),
                    vec![hash.clone()],
                ))
            });
            let mut any_completed = false;
            for (step, index) in order.into_iter().enumerate() {
                let mut batch = batches[index].take().unwrap();
                if completed[index] {
                    batch.complete_prefix(1);
                    any_completed = true;
                }
                drop(batch);
                assert_eq!(
                    state.already_known_tx(&hash),
                    step == 0 || completed.into_iter().any(|done| done),
                    "completion={completed:?}, order={order:?}, step={step}"
                );
                let requests = state.unknown_tx_hashes();
                let request = requests.get_priority(&hash);
                assert_eq!(request.is_none(), any_completed);
                if let Some(request) = request {
                    assert_eq!(
                        request.should_request(request.next_request_at() + Duration::from_secs(1)),
                        step == 1,
                        "only the last cancellation rearms the request"
                    );
                }
            }
        }
    }
}

#[test]
fn a_batch_reinserting_its_own_evicted_hash_cannot_settle_or_release_the_old_identity() {
    use crate::types::TtlFilter;

    let (_chain, relayer, always_success) = build_chain(1);
    let first = new_transaction(&relayer, 719, &always_success).hash();
    let second = new_transaction(&relayer, 720, &always_success).hash();
    let third = new_transaction(&relayer, 721, &always_success).hash();
    let state = relayer.shared.state();
    for prefix in [0, 1, 4] {
        for other_completes in [false, true] {
            for order in [[0, 1], [1, 0]] {
                *state.tx_filter() = TtlFilter::new(2, crate::types::FILTER_TTL);
                let mut batches = [
                    Some(KnownRemoteBatch::mark(
                        Arc::clone(&relayer.shared),
                        vec![first.clone(), second.clone(), third.clone(), first.clone()],
                    )),
                    Some(KnownRemoteBatch::mark(
                        Arc::clone(&relayer.shared),
                        vec![first.clone()],
                    )),
                ];
                for (step, index) in order.into_iter().enumerate() {
                    let mut batch = batches[index].take().unwrap();
                    batch.complete_prefix(if index == 0 {
                        prefix
                    } else {
                        usize::from(other_completes)
                    });
                    drop(batch);
                    assert_eq!(
                        state.already_known_tx(&first),
                        step == 0 || prefix == 4 || other_completes,
                        "evicted first occurrence is not the replacement: prefix={prefix}, other={other_completes}, order={order:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn accepted_known_marks_survive_older_and_later_batch_cleanup() {
    let (_chain, relayer, always_success) = build_chain(1);
    let hash = new_transaction(&relayer, 712, &always_success).hash();
    let state = relayer.shared.state();
    for complete in [false, true] {
        state.reset_tx_pool_relay_projection();
        let mut older = KnownRemoteBatch::mark(Arc::clone(&relayer.shared), vec![hash.clone()]);
        state.record_accepted_tx(hash.clone(), Some(12.into()));
        let later = KnownRemoteBatch::mark(Arc::clone(&relayer.shared), vec![hash.clone()]);
        if complete {
            older.complete_prefix(1);
        }
        drop(older);
        drop(later);
        assert!(state.already_known_tx(&hash));
        assert_eq!(
            state.take_pending_relay_txs(1),
            vec![(hash.clone(), Some(12.into()))]
        );
    }
}

#[test]
fn reset_and_rejection_prevent_late_completion_or_cleanup_from_changing_a_new_claim() {
    let (_chain, relayer, always_success) = build_chain(1);
    let hash = new_transaction(&relayer, 713, &always_success).hash();
    let state = relayer.shared.state();
    for reset in [false, true] {
        for replace in [false, true] {
            for complete in [false, true] {
                let mut older =
                    KnownRemoteBatch::mark(Arc::clone(&relayer.shared), vec![hash.clone()]);
                if reset {
                    state.reset_tx_pool_relay_projection();
                } else {
                    state.reject_pending_relay_tx(&hash);
                }
                assert!(!state.already_known_tx(&hash));
                let later = replace.then(|| {
                    KnownRemoteBatch::mark(Arc::clone(&relayer.shared), vec![hash.clone()])
                });
                if complete {
                    older.complete_prefix(1);
                }
                drop(older);
                assert_eq!(state.already_known_tx(&hash), replace);
                drop(later);
                assert!(
                    !state.already_known_tx(&hash),
                    "old completion cannot settle a successor: reset={reset}, complete={complete}"
                );
            }
        }
    }
}

#[test]
fn remote_claim_settlement_and_cancellation_preserve_ttl_without_reviving_expired_marks() {
    use crate::types::TtlFilter;

    let (_chain, relayer, always_success) = build_chain(1);
    let first = new_transaction(&relayer, 714, &always_success).hash();
    let second = new_transaction(&relayer, 715, &always_success).hash();
    let state = relayer.shared.state();
    *state.tx_filter() = TtlFilter::new(4, 3);
    let start = ckb_systemtime::unix_time().as_secs() * 1000;
    let clock = ckb_systemtime::faketime();
    clock.set_faketime(start);
    let mut older = KnownRemoteBatch::mark(
        Arc::clone(&relayer.shared),
        vec![first.clone(), second.clone()],
    );
    clock.set_faketime(start + 3_000);
    state.tx_filter().remove_expired();
    assert!(state.already_known_tx(&first));
    assert!(state.already_known_tx(&second));
    older.complete_prefix(1);
    clock.set_faketime(start + 4_000);
    state.tx_filter().remove_expired();
    assert!(
        !state.already_known_tx(&first),
        "completion cannot extend TTL"
    );
    assert!(!state.already_known_tx(&second));
    let later = KnownRemoteBatch::mark(Arc::clone(&relayer.shared), vec![second.clone()]);
    older.complete_prefix(2);
    drop(older);
    assert!(state.already_known_tx(&second));
    drop(later);
    assert!(
        !state.already_known_tx(&second),
        "expired identity cannot settle a successor"
    );
    assert!(!state.already_known_tx(&first));

    // Cancellation of one overlapping claimant must not renew the survivor.
    let cancelled = KnownRemoteBatch::mark(Arc::clone(&relayer.shared), vec![first.clone()]);
    let mut survivor = KnownRemoteBatch::mark(Arc::clone(&relayer.shared), vec![first.clone()]);
    clock.set_faketime(start + 7_000);
    drop(cancelled);
    clock.set_faketime(start + 8_000);
    state.tx_filter().remove_expired();
    assert!(
        !state.already_known_tx(&first),
        "cancellation cannot extend TTL"
    );
    survivor.complete_prefix(1);
    drop(survivor);
    assert!(
        !state.already_known_tx(&first),
        "late completion cannot recreate an expired mark"
    );
}

#[test]
fn remote_claim_settlement_and_cancellation_do_not_refresh_lru_or_revive_evicted_marks() {
    use crate::types::TtlFilter;

    let (_chain, relayer, always_success) = build_chain(1);
    let first = new_transaction(&relayer, 716, &always_success).hash();
    let second = new_transaction(&relayer, 717, &always_success).hash();
    let newest = new_transaction(&relayer, 718, &always_success).hash();
    let state = relayer.shared.state();
    for complete in [false, true] {
        *state.tx_filter() = TtlFilter::new(2, crate::types::FILTER_TTL);
        let mut earlier = KnownRemoteBatch::mark(Arc::clone(&relayer.shared), vec![first.clone()]);
        let mut overlapping =
            KnownRemoteBatch::mark(Arc::clone(&relayer.shared), vec![first.clone()]);
        let other = KnownRemoteBatch::mark(Arc::clone(&relayer.shared), vec![second.clone()]);
        if complete {
            earlier.complete_prefix(1);
        }
        drop(earlier);
        state.mark_as_known_tx(newest.clone());
        assert!(
            !state.already_known_tx(&first),
            "settling/releasing must preserve LRU order"
        );
        assert!(state.already_known_tx(&second));
        assert!(state.already_known_tx(&newest));
        overlapping.complete_prefix(1);
        drop(overlapping);
        assert!(
            !state.already_known_tx(&first),
            "late completion cannot recreate an evicted mark"
        );
        drop(other);
    }
}

#[test]
fn remote_batch_task_cancellation_returns_admission_and_releases_known() {
    let (_chain, relayer, always_success_out_point) = build_chain(1);
    let hash = new_transaction(&relayer, 706, &always_success_out_point).hash();
    let state = relayer.shared.state();
    let source_peer = PeerIndex::from(23usize);
    state.add_ask_for_txs(source_peer, vec![hash.clone()]);
    assert_eq!(
        state.pop_ask_for_txs().get(&source_peer),
        Some(&vec![hash.clone()])
    );
    let admission = Arc::clone(&relayer.remote_batch_admission)
        .try_acquire_owned()
        .expect("one remote batch admission remains available");
    let known = KnownRemoteBatch::mark(Arc::clone(&relayer.shared), vec![hash.clone()]);
    let task = relayer.shared.shared().async_handle().spawn(async move {
        let _admission = admission;
        let _known = known;
        std::future::pending::<()>().await;
    });
    assert_eq!(
        relayer.remote_batch_admission.available_permits(),
        MAX_RELAY_PEERS - 1
    );
    task.abort();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !task.is_finished() && Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert!(task.is_finished(), "the cancelled task is dropped");
    assert_eq!(
        relayer.remote_batch_admission.available_permits(),
        MAX_RELAY_PEERS,
        "task cancellation returns the linear admission"
    );
    assert!(
        !state.already_known_tx(&hash),
        "task cancellation drops the guard and releases every uncommitted known mark"
    );
    let mut retry = state
        .unknown_tx_hashes()
        .get_priority(&hash)
        .cloned()
        .expect("cancelled batch retains its request");
    assert_eq!(retry.next_request_peer(), Some(source_peer));
}

#[test]
fn duplicate_unknown_hash_from_one_peer_has_one_request_source() {
    let (_chain, relayer, always_success_out_point) = build_chain(1);
    let hash = new_transaction(&relayer, 702, &always_success_out_point).hash();
    let peer = PeerIndex::from(9usize);
    let state = relayer.shared.state();

    state.add_ask_for_txs(peer, vec![hash.clone(), hash]);
    let mut priority = state
        .unknown_tx_hashes()
        .peek()
        .map(|(_, priority)| priority.clone())
        .expect("one unique hash remains queued");

    assert_eq!(priority.next_request_peer(), Some(peer));
    assert_eq!(
        priority.next_request_peer(),
        None,
        "one peer cannot amplify one unknown hash into repeated request slots"
    );
}

#[test]
fn oversized_relay_tx_isolates_valid_sibling_and_settles_oversized_raw() {
    let (_chain, mut relayer, always_success) = build_chain(1);
    let shared = Arc::clone(&relayer.shared);
    let state = shared.state();
    let peer = PeerIndex::from(41);

    let valid = new_transaction(&relayer, 900, &always_success);
    let oversized_raw = new_transaction(&relayer, 901, &always_success)
        .as_advanced_builder()
        .set_outputs_data(vec![
            Bytes::from(vec![0u8; TRANSACTION_SIZE_LIMIT as usize + 64]).pack(),
        ])
        .build();
    let oversized_witness = new_transaction(&relayer, 902, &always_success)
        .as_advanced_builder()
        .witness(Bytes::from(vec![0u8; TRANSACTION_SIZE_LIMIT as usize + 64]).pack())
        .build();
    assert!(oversized_raw.data().raw().total_size() as u64 > TRANSACTION_SIZE_LIMIT);
    assert!(oversized_witness.data().raw().total_size() as u64 <= TRANSACTION_SIZE_LIMIT);
    assert!(oversized_witness.data().serialized_size_in_block() as u64 > TRANSACTION_SIZE_LIMIT);

    // 1. Oversized raw tx + valid sibling in one RelayTransactions batch:
    //    valid sibling is submitted; oversized raw tx is marked known and removed from requests.
    state.add_ask_for_txs(peer, vec![oversized_raw.hash(), valid.hash()]);
    state.pop_ask_for_txs();
    let body = |tx: &ckb_types::core::TransactionView| {
        packed::RelayTransaction::new_builder()
            .transaction(tx.data())
            .cycles(1u64)
            .build()
    };
    let (status, _) =
        receive_response(&mut relayer, peer, vec![body(&oversized_raw), body(&valid)]);
    assert!(status.is_ok());
    assert!(
        state.already_known_tx(&valid.hash()),
        "valid sibling must not be poisoned by an oversized tx in the same batch"
    );
    assert!(
        state.already_known_tx(&oversized_raw.hash()),
        "permanently oversized raw tx must be marked known so it is never re-requested"
    );
    assert!(
        state
            .unknown_tx_hashes()
            .get_priority(&oversized_raw.hash())
            .is_none()
    );

    // 2. Witness-only oversized tx + valid sibling: valid sibling succeeds and
    //    the witness-bloated hash is NOT marked permanently known.
    let valid2 = new_transaction(&relayer, 903, &always_success);
    state.add_ask_for_txs(peer, vec![oversized_witness.hash(), valid2.hash()]);
    state.pop_ask_for_txs();
    let (status, _) = receive_response(
        &mut relayer,
        peer,
        vec![body(&oversized_witness), body(&valid2)],
    );
    assert!(status.is_ok());
    assert!(state.already_known_tx(&valid2.hash()));
    assert!(
        !state.already_known_tx(&oversized_witness.hash()),
        "witness-only bloat must not poison the hash in tx_filter"
    );
}
