use super::*;
use crate::authority::tests::common::*;
use ckb_types::{
    bytes::Bytes,
    core::{Capacity, TransactionBuilder},
    packed::{CellInput, CellOutput, OutPoint},
    prelude::*,
};

fn valid_tx(seed: u8) -> Arc<TransactionView> {
    let output = CellOutput::new_builder()
        .capacity(Capacity::bytes(100).unwrap())
        .build();
    Arc::new(
        TransactionBuilder::default()
            .input(CellInput::new(OutPoint::new(Byte32::new([seed; 32]), 0), 0))
            .output(output)
            .output_data(Bytes::new().pack())
            .build(),
    )
}

#[test]
fn chunk_ingress_commits_fresh_prefix_and_prescreens_duplicates_and_bans() {
    let store = store();
    let peer: PeerIndex = 9.into();
    let source = remote_source(peer, 1_000).unwrap();
    let tx1 = valid_tx(11);
    let tx2 = valid_tx(12);
    let tx3 = valid_tx(13);

    // Fresh prefix stops before an in-chunk duplicate without skipping order.
    let batch = vec![
        (Arc::clone(&tx1), source),
        (Arc::clone(&tx2), source),
        (Arc::clone(&tx1), source),
        (Arc::clone(&tx3), source),
    ];
    assert_eq!(commit_ingress_chunk(&store, &batch).unwrap(), 2);
    assert!(store.point(&tx1.hash()).1.is_some());
    assert!(store.point(&tx2.hash()).1.is_some());
    assert!(store.point(&tx3.hash()).1.is_none());

    // Already-owned leading item is filtered under the read lock without
    // burning arrival IDs or preparing the trailing items.
    let before_arrival = store.next_arrival().unwrap();
    assert_eq!(
        commit_ingress_chunk(
            &store,
            &[(Arc::clone(&tx1), source), (Arc::clone(&tx3), source)]
        )
        .unwrap(),
        0
    );
    assert_eq!(store.next_arrival().unwrap(), before_arrival + 1);

    // Banned peer leading item is also pre-screened before off-lock work.
    let deadline = Instant::now() + Duration::from_secs(60);
    store
        .commit_with(|tx| {
            tx.apply_ban(peer, deadline);
            Ok(())
        })
        .unwrap();
    let before_ban_arrival = store.next_arrival().unwrap();
    assert_eq!(
        commit_ingress_chunk(&store, &[(Arc::clone(&tx3), source)]).unwrap(),
        0
    );
    assert_eq!(store.next_arrival().unwrap(), before_ban_arrival + 1);
}

#[test]
fn budget_cooldown_sheds_remote_replay_only_and_clears_on_reorg() {
    let store = store();
    let peer: PeerIndex = 12.into();
    let source = remote_source(peer, 1_000).unwrap();
    let tx_a = valid_tx(21);
    let tx_a_modified_witness = Arc::new(
        tx_a.as_ref()
            .clone()
            .as_advanced_builder()
            .witness(Bytes::from_static(b"re-signed").pack())
            .build(),
    );
    assert_eq!(tx_a.hash(), tx_a_modified_witness.hash());
    assert_ne!(tx_a.witness_hash(), tx_a_modified_witness.witness_hash());

    store.record_budget_cooldown(hash_key(tx_a.hash_ref()), hash_key(&tx_a.witness_hash()));

    // Chunk and single remote ingress both shed exact (tx_hash, witness_hash) replay.
    assert_eq!(
        commit_ingress_chunk(&store, &[(Arc::clone(&tx_a), source)]).unwrap(),
        0
    );
    let batch = commit_ingress(&store, Arc::clone(&tx_a), source)
        .unwrap()
        .expect("cooldown refusal emits relay reject batch");
    assert!(store.point(tx_a.hash_ref()).1.is_none());
    drop(batch);

    // Changed witness is not blocked by the old witness's cooldown.
    assert_eq!(
        commit_ingress_chunk(&store, &[(Arc::clone(&tx_a_modified_witness), source)]).unwrap(),
        1
    );
    assert!(store.point(tx_a.hash_ref()).1.is_some());

    // Proposal ingress bypasses remote cooldown even for the original witness.
    let tx_b = valid_tx(22);
    store.record_budget_cooldown(hash_key(tx_b.hash_ref()), hash_key(&tx_b.witness_hash()));
    assert_eq!(
        commit_ingress_chunk(
            &store,
            &[(Arc::clone(&tx_b), Source::Proposal { remote: None })]
        )
        .unwrap(),
        1
    );
    assert!(store.point(tx_b.hash_ref()).1.is_some());

    // Chain reorg clears the in-memory cooldown so a later remote submission enters normally.
    let tx_c = valid_tx(23);
    store.record_budget_cooldown(hash_key(tx_c.hash_ref()), hash_key(&tx_c.witness_hash()));
    assert_eq!(
        commit_ingress_chunk(&store, &[(Arc::clone(&tx_c), source)]).unwrap(),
        0
    );
    store.commit_reorg(|_| Ok(())).unwrap();
    assert_eq!(
        commit_ingress_chunk(&store, &[(Arc::clone(&tx_c), source)]).unwrap(),
        1
    );
    assert!(store.point(tx_c.hash_ref()).1.is_some());
}

#[test]
fn malformed_peer_ban_with_over_100_preaccepted_members_resets_without_faulting() {
    use crate::{
        authority::notice::Effect, constants::MAX_POOL_MUTATION_CANDIDATES,
        service::TxVerificationResult,
    };

    for trigger_on_owned in [false, true] {
        let store = store();
        let peer: PeerIndex = if trigger_on_owned { 42 } else { 41 }.into();
        let source = remote_source(peer, 1_000).unwrap();
        let count = MAX_POOL_MUTATION_CANDIDATES + 5;
        let mut owned = Vec::with_capacity(count);
        for i in 0..count {
            let tx = Arc::new(
                TransactionBuilder::default()
                    .input(CellInput::new(
                        OutPoint::new(Byte32::new([1u8; 32]), i as u32),
                        0,
                    ))
                    .output(
                        CellOutput::new_builder()
                            .capacity(Capacity::bytes(100).unwrap())
                            .build(),
                    )
                    .output_data(Bytes::new().pack())
                    .build(),
            );
            assert!(
                commit_ingress(&store, Arc::clone(&tx), source)
                    .unwrap()
                    .is_none()
            );
            owned.push(tx);
        }
        let view = store.snapshot().0;
        let reject = Reject::Malformed("bad".to_owned(), "peer test".to_owned());
        let batch = if trigger_on_owned {
            let target = store.point(owned[0].hash_ref()).1.unwrap();
            commit_rejection(
                &store,
                view,
                &Premises::default(),
                Some(target),
                owned[0].hash_ref(),
                source,
                reject,
            )
            .expect("verify-stage ban with >100 peer members must not overflow remote_batch")
            .expect("ban emits bounded notice batch")
        } else {
            let unowned = valid_tx(99);
            commit_rejection(
                &store,
                view,
                &Premises::default(),
                None,
                unowned.hash_ref(),
                source,
                reject,
            )
            .expect("ingress-stage ban with >100 peer members must not overflow remote_batch")
            .expect("ban emits bounded notice batch")
        };

        assert!(!store.is_faulted());
        assert_eq!(batch.effects().len(), 2);
        assert!(matches!(batch.effects()[0], Effect::PeerBanned(_)));
        assert!(matches!(
            batch.effects()[1],
            Effect::Relay(TxVerificationResult::GenerationReset)
        ));
        let state = store.state_read();
        assert!(state.is_peer_banned(peer, Instant::now()));
        assert!(!state.peer_members.contains_key(&peer));
        for tx in &owned {
            assert!(state.owner(&hash_key(tx.hash_ref())).is_none());
        }
    }
}
