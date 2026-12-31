#![allow(unused_imports)]
#![allow(dead_code)]

use crate::relayer::CompactBlockProcess;
use crate::relayer::tests::helper::MockProtocolContext;
use crate::synchronizer::HeadersProcess;
use crate::tests::util::{build_chain, inherit_block};
use crate::{Relayer, Status, SyncShared, Synchronizer};
use ckb_chain::{ChainServiceScope, RemoteBlock, VerifyResult};
use ckb_channel::unbounded;
use ckb_logger::info;
use ckb_network::PeerIndex;
use ckb_shared::block_status::BlockStatus;
use ckb_shared::{Shared, SharedBuilder};
use ckb_store::{self, ChainStore};
use ckb_test_chain_utils::always_success_cellbase;
use ckb_tx_pool::service::TxVerificationResult;
use ckb_types::core::{BlockBuilder, BlockView, Capacity};
use ckb_types::packed::Byte32;
use ckb_types::prelude::*;
use ckb_types::{packed, prelude::*};
use std::fmt::format;
use std::sync::Arc;

fn wait_for_expected_block_status(
    shared: &SyncShared,
    hash: &Byte32,
    expect_status: BlockStatus,
) -> bool {
    let now = std::time::Instant::now();
    while now.elapsed().as_secs() < 2 {
        let current_status = shared.shared().get_block_status(hash);
        if current_status == expect_status {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_micros(100));
    }
    false
}

#[test]
fn trim_relay_tx_verify_results_drops_oldest() {
    let (shared, _pack) = SharedBuilder::with_temp_db().build().unwrap();
    let (sender, receiver) = unbounded();
    let sync_shared = SyncShared::new(shared, Default::default(), receiver);

    for value in 0..5 {
        sender
            .send(TxVerificationResult::Ok {
                original_peer: None,
                tx_hash: Byte32::from_slice(&[value; 32]).unwrap(),
            })
            .unwrap();
    }

    assert_eq!(sync_shared.state().trim_relay_tx_verify_results(2), 3);

    let remaining = sync_shared.state().take_relay_tx_verify_results(10);
    let remaining_hashes = remaining
        .into_iter()
        .map(|result| match result {
            TxVerificationResult::Ok { tx_hash, .. } => tx_hash,
            _ => unreachable!(),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        remaining_hashes,
        vec![
            Byte32::from_slice(&[3; 32]).unwrap(),
            Byte32::from_slice(&[4; 32]).unwrap(),
        ]
    );
}

// Trimming drops announcements only: the state changes of the trimmed results are still applied,
// otherwise the hash of a discarded body stays known and its other announcers are not asked.
#[test]
fn trim_relay_tx_verify_results_applies_state_changes() {
    let (shared, _pack) = SharedBuilder::with_temp_db().build().unwrap();
    let (sender, receiver) = unbounded();
    let sync_shared = SyncShared::new(shared, Default::default(), receiver);
    let state = sync_shared.state();
    let hash = |value: u8| Byte32::from_slice(&[value; 32]).unwrap();
    let (refetched, variant, rejected, verified, parent) =
        (hash(1), hash(2), hash(3), hash(4), hash(5));
    let witness_hash = hash(6);
    let (responder, announcer) = (PeerIndex::new(1), PeerIndex::new(2));

    // The bodies sent by `responder` are under verification, `announcer` announced the txs too
    for tx_hash in [&refetched, &variant, &rejected, &verified] {
        state.mark_as_known_txs(std::iter::once(tx_hash.clone()));
        state.add_tx_fallback_peers(tx_hash.clone(), vec![announcer]);
    }

    for result in [
        TxVerificationResult::Refetch {
            tx_hash: refetched.clone(),
        },
        TxVerificationResult::RejectVariant {
            tx_hash: variant.clone(),
            witness_hash: witness_hash.clone(),
            peer: responder,
        },
        TxVerificationResult::Reject {
            tx_hash: rejected.clone(),
        },
        TxVerificationResult::UnknownParents {
            peer: responder,
            parents: std::iter::once(parent.clone()).collect(),
        },
        TxVerificationResult::Ok {
            original_peer: Some(responder),
            tx_hash: verified.clone(),
        },
    ] {
        sender.send(result).unwrap();
    }

    // Everything is trimmed, only the announcement of `verified` is lost
    assert_eq!(state.trim_relay_tx_verify_results(0), 1);
    assert!(state.take_relay_tx_verify_results(10).is_empty());

    assert!(!state.already_known_tx(&refetched));
    assert!(!state.already_known_tx(&variant));
    assert!(!state.already_known_tx(&rejected));
    assert!(state.already_known_tx(&verified));
    assert!(state.has_sent_rejected_tx_variant(&variant, responder));
    assert!(state.is_rejected_tx_variant(&variant, &witness_hash));

    std::thread::sleep(std::time::Duration::from_millis(1));
    let asked = state.pop_ask_for_txs();
    let mut asked_announcer = asked.get(&announcer).cloned().unwrap_or_default();
    asked_announcer.sort_by(|a, b| a.as_slice().cmp(b.as_slice()));
    assert_eq!(asked_announcer, vec![refetched, variant]);
    assert_eq!(asked.get(&responder), Some(&vec![parent]));

    // A verified tx is not tracked any more: forgetting it asks nobody
    state.refetch_tx(&verified);
    assert!(state.pop_ask_for_txs().is_empty());
}

#[test]
fn refetch_tx_asks_fallback_peers() {
    let (shared, _pack) = SharedBuilder::with_temp_db().build().unwrap();
    let (_sender, receiver) = unbounded();
    let sync_shared = SyncShared::new(shared, Default::default(), receiver);
    let state = sync_shared.state();
    let tx_hash = Byte32::from_slice(&[1; 32]).unwrap();
    let (responder, announcer) = (PeerIndex::new(1), PeerIndex::new(2));

    let _ = state.add_ask_for_txs(responder, vec![tx_hash.clone()]);
    let _ = state.add_ask_for_txs(announcer, vec![tx_hash.clone()]);
    std::thread::sleep(std::time::Duration::from_millis(1));
    assert_eq!(
        state.pop_ask_for_txs().get(&responder),
        Some(&vec![tx_hash.clone()])
    );

    // the responder's body is received, as in `TransactionsProcess`
    let fallback_peers = state
        .unknown_tx_hashes()
        .get_priority(&tx_hash)
        .unwrap()
        .fallback_peers();
    assert_eq!(fallback_peers, vec![announcer]);
    state.mark_as_known_txs(std::iter::once(tx_hash.clone()));
    state.add_tx_fallback_peers(tx_hash.clone(), fallback_peers);
    assert!(state.already_known_tx(&tx_hash));

    // the body is discarded as malformed
    state.refetch_tx(&tx_hash);
    assert!(!state.already_known_tx(&tx_hash));
    std::thread::sleep(std::time::Duration::from_millis(1));
    assert_eq!(
        state.pop_ask_for_txs().get(&announcer),
        Some(&vec![tx_hash])
    );
}

#[test]
fn reject_tx_variant_gives_up_after_too_many_rejected_peers() {
    let (shared, _pack) = SharedBuilder::with_temp_db().build().unwrap();
    let (_sender, receiver) = unbounded();
    let sync_shared = SyncShared::new(shared, Default::default(), receiver);
    let state = sync_shared.state();
    let tx_hash = Byte32::from_slice(&[1; 32]).unwrap();
    let witness_hash = Byte32::from_slice(&[2; 32]).unwrap();

    // Every peer which answers sends the same rejected variant
    for i in 0..7 {
        let peer = PeerIndex::new(i);
        state.mark_as_known_txs(std::iter::once(tx_hash.clone()));
        state.reject_tx_variant(tx_hash.clone(), witness_hash.clone(), peer);
        assert!(!state.already_known_tx(&tx_hash), "refetch after peer {i}");
    }
    // From then on the tx stays known, as other rejected txs
    state.mark_as_known_txs(std::iter::once(tx_hash.clone()));
    state.reject_tx_variant(tx_hash.clone(), witness_hash, PeerIndex::new(7));
    assert!(state.already_known_tx(&tx_hash));
}

#[test]
fn test_insert_new_block() {
    let (shared, chain) = build_chain(2);
    let new_block = {
        let tip_hash = shared.active_chain().tip_header().hash();
        let next_block = inherit_block(shared.shared(), &tip_hash).build();
        Arc::new(next_block)
    };

    assert!(
        shared
            .blocking_insert_new_block(chain.chain_controller(), Arc::clone(&new_block))
            .expect("insert valid block")
    );
    assert!(
        !shared
            .blocking_insert_new_block(chain.chain_controller(), Arc::clone(&new_block))
            .expect("insert duplicated valid block"),
    );
}

#[test]
fn test_insert_invalid_block() {
    let (shared, chain) = build_chain(2);
    let invalid_block = {
        let active_chain = shared.active_chain();
        let tip_number = active_chain.tip_number();
        let tip_hash = active_chain.tip_hash();
        let invalid_cellbase =
            always_success_cellbase(tip_number, Capacity::zero(), shared.consensus());
        let next_block = inherit_block(shared.shared(), &tip_hash)
            .transaction(invalid_cellbase)
            .build();
        Arc::new(next_block)
    };

    assert!(
        shared
            .blocking_insert_new_block(chain.chain_controller(), Arc::clone(&invalid_block))
            .is_err(),
    );
}

#[test]
fn test_insert_parent_unknown_block() {
    let (shared1, _) = build_chain(2);
    let (shared, chain) = {
        let (shared, mut pack) = SharedBuilder::with_temp_db()
            .consensus(shared1.consensus().clone())
            .build()
            .unwrap();
        (
            SyncShared::new(shared, Default::default(), pack.take_relay_tx_receiver()),
            ChainServiceScope::new(pack.take_chain_services_builder()),
        )
    };

    let block = shared1
        .store()
        .get_block(&shared1.active_chain().tip_header().hash())
        .unwrap();
    let parent = {
        let parent = shared1
            .store()
            .get_block(&block.header().parent_hash())
            .unwrap();
        Arc::new(parent)
    };
    let invalid_orphan = {
        let invalid_orphan = block
            .as_advanced_builder()
            .header(block.header())
            .number(1000)
            .build();

        Arc::new(invalid_orphan)
    };
    let valid_orphan = Arc::new(block);
    let valid_hash = valid_orphan.header().hash();
    let invalid_hash = invalid_orphan.header().hash();
    let parent_hash = parent.header().hash();
    shared.accept_remote_block(
        chain.chain_controller(),
        RemoteBlock {
            block: Arc::clone(&valid_orphan),

            verify_callback: Box::new(|_: VerifyResult| {}),
        },
    );
    shared.accept_remote_block(
        chain.chain_controller(),
        RemoteBlock {
            block: Arc::clone(&invalid_orphan),
            verify_callback: Box::new(|_: VerifyResult| {}),
        },
    );

    let wait_for_block_status_match = |hash: &Byte32, expect_status: BlockStatus| -> bool {
        let mut status_match = false;
        let now = std::time::Instant::now();
        while now.elapsed().as_secs() < 2 {
            if shared.active_chain().get_block_status(hash) == expect_status {
                status_match = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_micros(100));
        }
        status_match
    };

    assert_eq!(
        shared.active_chain().get_block_status(&valid_hash),
        BlockStatus::BLOCK_RECEIVED
    );

    if shared.active_chain().get_block_status(&invalid_hash) == BlockStatus::BLOCK_RECEIVED {
        wait_for_block_status_match(&invalid_hash, BlockStatus::BLOCK_INVALID);
    }

    // This block won't pass non_contextual_check, and will be BLOCK_INVALID immediately
    assert_eq!(
        shared.active_chain().get_block_status(&invalid_hash),
        BlockStatus::BLOCK_INVALID
    );

    // After inserting parent of an orphan block

    assert!(
        shared
            .blocking_insert_new_block(chain.chain_controller(), Arc::clone(&parent))
            .expect("insert parent of orphan block")
    );

    assert!(wait_for_block_status_match(
        &valid_hash,
        BlockStatus::BLOCK_VALID
    ));
    assert!(wait_for_block_status_match(
        &invalid_hash,
        BlockStatus::BLOCK_INVALID
    ));
    assert!(wait_for_block_status_match(
        &parent_hash,
        BlockStatus::BLOCK_VALID
    ));
}

#[test]
fn test_insert_child_block_with_stored_but_unverified_parent() {
    let (shared1, _) = build_chain(2);

    let block = shared1
        .store()
        .get_block(&shared1.active_chain().tip_header().hash())
        .unwrap();
    let parent = {
        let parent = shared1
            .store()
            .get_block(&block.header().parent_hash())
            .unwrap();
        Arc::new(parent)
    };

    let _logger = ckb_logger_service::init_for_test("info,ckb-chain=debug").expect("init log");

    let parent_hash = parent.header().hash();
    let child = Arc::new(block);
    let child_hash = child.header().hash();

    let (shared, chain) = {
        let (shared, mut pack) = SharedBuilder::with_temp_db()
            .consensus(shared1.consensus().clone())
            .build()
            .unwrap();

        let db_txn = shared.store().begin_transaction();
        info!("inserting parent: {}-{}", parent.number(), parent.hash());
        db_txn.insert_block(&parent).expect("insert parent");
        db_txn.commit().expect("commit parent");

        assert!(
            shared.store().get_block(&parent_hash).is_some(),
            "parent block should be stored"
        );

        let chain = ChainServiceScope::new(pack.take_chain_services_builder());

        while chain
            .chain_controller()
            .is_verifying_unverified_blocks_on_startup()
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        (
            SyncShared::new(shared, Default::default(), pack.take_relay_tx_receiver()),
            chain,
        )
    };

    assert!(
        shared
            .blocking_insert_new_block(chain.chain_controller(), Arc::clone(&child))
            .expect("insert child block")
    );

    assert!(wait_for_expected_block_status(
        &shared,
        &child_hash,
        BlockStatus::BLOCK_VALID
    ));
    assert!(wait_for_expected_block_status(
        &shared,
        &parent_hash,
        BlockStatus::BLOCK_VALID
    ));
}

#[test]
fn test_switch_valid_fork() {
    let (shared, chain) = build_chain(5);
    // Insert the valid fork. The fork blocks would not been verified until the fork switches as
    // the main chain. And `block_status_map` would mark the fork blocks as `BLOCK_STORED`
    let fork_tip = 2;
    let (fork_shared, fork_chain) = build_chain(fork_tip);
    let fork_tip_hash = fork_shared.store().get_block_hash(fork_tip).unwrap();
    let mut valid_fork = Vec::new();
    let mut parent_header = fork_shared
        .store()
        .get_block_header(&fork_tip_hash)
        .unwrap();
    for _ in 3..shared.active_chain().tip_number() {
        let block = inherit_block(fork_shared.shared(), &parent_header.hash())
            .timestamp(parent_header.timestamp() + 3)
            .build();
        let arc_block = Arc::new(block.clone());
        assert!(
            fork_shared
                .blocking_insert_new_block(fork_chain.chain_controller(), Arc::clone(&arc_block))
                .expect("insert fork"),
        );
        assert!(
            shared
                .blocking_insert_new_block(chain.chain_controller(), arc_block)
                .expect("insert fork"),
        );
        parent_header = block.header().clone();
        valid_fork.push(block);
    }
    for block in valid_fork.iter() {
        assert_eq!(
            shared
                .active_chain()
                .get_block_status(&block.header().hash()),
            BlockStatus::BLOCK_STORED,
        );
    }

    let tip_number = shared.active_chain().tip_number();
    // Make the fork switch as the main chain.
    for _ in tip_number..tip_number + 2 {
        let block = inherit_block(fork_shared.shared(), &parent_header.hash())
            .timestamp(parent_header.timestamp() + 3)
            .build();
        let arc_block = Arc::new(block.clone());
        assert!(
            fork_shared
                .blocking_insert_new_block(fork_chain.chain_controller(), Arc::clone(&arc_block))
                .expect("insert fork"),
        );
        assert!(
            shared
                .blocking_insert_new_block(chain.chain_controller(), arc_block)
                .expect("insert fork"),
        );
        parent_header = block.header().clone();
        valid_fork.push(block);
    }
    for block in valid_fork.iter() {
        assert_eq!(
            shared
                .active_chain()
                .get_block_status(&block.header().hash()),
            BlockStatus::BLOCK_VALID,
        );
    }
}

#[track_caller]
fn wait_for_valid_tip(shared: &SyncShared, block: &BlockView) {
    let start = std::time::Instant::now();
    let hash = block.hash();
    loop {
        let chain = shared.active_chain();
        let tip = chain.tip_header();
        // The verifier publishes the tip before clearing the temporary block status.
        let status = chain.get_block_status(&hash);
        if tip.hash() == hash && status == BlockStatus::BLOCK_VALID {
            return;
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "expected valid tip {hash} at {} (status {status:?}), got tip {} at {}",
            block.number(),
            tip.hash(),
            tip.number()
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[track_caller]
fn assert_sync_relay_completed(
    shared: &SyncShared,
    expected: &BlockView,
    sync: &MockProtocolContext,
    relay: &MockProtocolContext,
) {
    let chain = shared.active_chain();
    assert_eq!(chain.tip_header().hash(), expected.hash());
    assert_eq!(
        chain.get_block_status(&expected.hash()),
        BlockStatus::BLOCK_VALID
    );
    assert_eq!(
        shared.state().read_inflight_blocks().total_inflight_count(),
        0
    );
    for (name, context) in [("Sync", sync), ("Relay", relay)] {
        assert_eq!(context.sent_messages_len(), 0, "unexpected {name} messages");
    }
}

#[test]
fn full_block_sync_releases_pending_relay_layouts() {
    let (shared, chain) = build_chain(2);
    let shared = Arc::new(shared);
    let sync = Synchronizer::new(chain.chain_controller().clone(), Arc::clone(&shared));
    let block = inherit_block(shared.shared(), &shared.active_chain().tip_hash()).build();
    let hash = block.hash();
    let peer = 1.into();
    shared.insert_valid_header(peer, &block.header()).unwrap();
    shared
        .state()
        .write_inflight_blocks()
        .insert(peer, (&block.header()).into());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let compact = packed::CompactBlock::build_from_block(&block, &Default::default());
        shared
            .track_pending_compact_block(&hash, peer, compact, vec![], vec![])
            .await
            .unwrap();
        let msg = packed::SendBlock::new_builder().block(block.data()).build();
        let nc = Arc::new(MockProtocolContext::new(
            ckb_network::SupportProtocols::Sync,
        ));
        crate::synchronizer::BlockProcess::new(msg.as_reader(), &sync, peer, nc)
            .execute()
            .await;
        assert!(
            !shared
                .state()
                .pending_compact_blocks()
                .await
                .contains_key(&hash)
        );
    });
    assert!(wait_for_expected_block_status(
        &shared,
        &hash,
        BlockStatus::BLOCK_VALID
    ));
}

#[test]
fn pending_compact_block_budget_is_capped_per_peer() {
    let (shared, _pack) = SharedBuilder::with_temp_db().build().unwrap();
    let (_sender, receiver) = unbounded();
    let sync_shared = SyncShared::new(shared, Default::default(), receiver);
    let peer_a = PeerIndex::new(1);
    let peer_b = PeerIndex::new(2);
    let large_tx = packed::Transaction::new_builder()
        .witnesses(vec![vec![0u8; 2 * 1024 * 1024].pack()])
        .build();
    let compact = packed::CompactBlock::new_builder()
        .prefilled_transactions(vec![
            packed::IndexTransaction::new_builder()
                .index(0u32)
                .transaction(large_tx)
                .build(),
        ])
        .build();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut accepted = 0;
        for i in 0u8..8 {
            let hash = Byte32::from_slice(&[i + 1; 32]).unwrap();
            if sync_shared
                .track_pending_compact_block(&hash, peer_a, compact.clone(), vec![1], vec![])
                .await
                .is_some()
            {
                accepted += 1;
            } else {
                break;
            }
        }
        assert!(
            (1..=4).contains(&accepted),
            "peer_a accepted {accepted} layouts"
        );

        let other_hash = Byte32::from_slice(&[99u8; 32]).unwrap();
        assert!(
            sync_shared
                .track_pending_compact_block(&other_hash, peer_b, compact, vec![1], vec![])
                .await
                .is_some(),
            "peer_b must keep its share of the global compact budget"
        );
    });
}

#[test]
fn test_sync_relay_collaboration() {
    let (shared, chain) = build_chain(2);
    let sync_shared = Arc::new(shared);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    {
        let sync = Synchronizer::new(chain.chain_controller().clone(), Arc::clone(&sync_shared));
        let relay = Relayer::new(chain.chain_controller().clone(), Arc::clone(&sync_shared));

        let mock_relay_protocol_context =
            MockProtocolContext::new(ckb_network::SupportProtocols::RelayV3);
        let mock_sync_protocol_context =
            MockProtocolContext::new(ckb_network::SupportProtocols::Sync);

        let relay_nc = Arc::new(mock_relay_protocol_context);
        let sync_nc = Arc::new(mock_sync_protocol_context);

        let new_block = {
            let tip_hash = sync_shared.active_chain().tip_header().hash();
            let next_block = inherit_block(sync_shared.shared(), &tip_hash).build();
            Arc::new(next_block)
        };

        let compact_block_content =
            packed::CompactBlock::build_from_block(&new_block, &std::collections::HashSet::new());

        let headers_content = packed::SendHeaders::new_builder()
            .headers(
                [new_block.header()]
                    .iter()
                    .map(|x| x.data())
                    .collect::<Vec<_>>(),
            )
            .build();

        let nc = Arc::clone(&sync_nc) as Arc<dyn ckb_network::CKBProtocolContext + Sync>;
        // keep header process snapshot on old state, this is the bug reason
        let header_process = HeadersProcess::new(headers_content.as_reader(), &sync, 1.into(), &nc);

        let compact_block_process = CompactBlockProcess::new(
            compact_block_content.as_reader(),
            &relay,
            Arc::clone(&relay_nc) as _,
            1.into(),
        );

        let status = rt.block_on(compact_block_process.execute());

        assert!(status.is_ok());

        wait_for_valid_tip(&sync_shared, &new_block);

        let status = header_process.execute();
        assert!(status.is_ok());

        assert_sync_relay_completed(&sync_shared, &new_block, &sync_nc, &relay_nc);
    }
}

#[test]
fn test_sync_relay_collaboration2() {
    let (shared, chain) = build_chain(2);
    let sync_shared = Arc::new(shared);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    {
        let sync = Synchronizer::new(chain.chain_controller().clone(), Arc::clone(&sync_shared));
        let relay = Relayer::new(chain.chain_controller().clone(), Arc::clone(&sync_shared));

        let mock_relay_protocol_context =
            MockProtocolContext::new(ckb_network::SupportProtocols::RelayV3);
        let mock_sync_protocol_context =
            MockProtocolContext::new(ckb_network::SupportProtocols::Sync);

        let relay_nc = Arc::new(mock_relay_protocol_context);
        let sync_nc = Arc::new(mock_sync_protocol_context);

        let new_block = {
            let tip_hash = sync_shared.active_chain().tip_header().hash();
            let next_block = inherit_block(sync_shared.shared(), &tip_hash).build();
            Arc::new(next_block)
        };

        let sibling = new_block
            .as_advanced_builder()
            .timestamp(new_block.timestamp() + 2)
            .build();

        let compact_block_content =
            packed::CompactBlock::build_from_block(&new_block, &std::collections::HashSet::new());

        let sibling_content =
            packed::CompactBlock::build_from_block(&sibling, &std::collections::HashSet::new());

        let headers_content = packed::SendHeaders::new_builder()
            .headers(
                [new_block.header()]
                    .iter()
                    .map(|x| x.data())
                    .collect::<Vec<_>>(),
            )
            .build();

        let nc = Arc::clone(&sync_nc) as Arc<dyn ckb_network::CKBProtocolContext + Sync>;
        // keep header process snapshot on old state, this is the bug reason
        let header_process = HeadersProcess::new(headers_content.as_reader(), &sync, 1.into(), &nc);

        let compact_block_process = CompactBlockProcess::new(
            compact_block_content.as_reader(),
            &relay,
            Arc::clone(&relay_nc) as _,
            1.into(),
        );

        let status = rt.block_on(compact_block_process.execute());

        assert!(status.is_ok());

        wait_for_valid_tip(&sync_shared, &new_block);

        let compact_block_process = CompactBlockProcess::new(
            sibling_content.as_reader(),
            &relay,
            Arc::clone(&relay_nc) as _,
            1.into(),
        );

        let status = rt.block_on(compact_block_process.execute());

        assert_eq!(status, Status::ok());

        // Both blocks have the same height. Wait for the sibling itself.
        assert_ne!(new_block.hash(), sibling.hash());
        assert!(
            wait_for_expected_block_status(
                &sync_shared,
                &sibling.hash(),
                BlockStatus::BLOCK_STORED
            ),
            "sibling {} was not stored, status: {:?}",
            sibling.hash(),
            sync_shared.shared().get_block_status(&sibling.hash())
        );

        let status = header_process.execute();
        assert!(status.is_ok());

        assert_sync_relay_completed(&sync_shared, &new_block, &sync_nc, &relay_nc);
    }
}

#[test]
fn filter_progress_tracks_commits_on_the_snapshot_chain() {
    let (shared, chain) = build_chain(1);
    let active = shared.active_chain();
    assert_eq!(active.get_latest_built_filter_block_number(), 0);

    crate::tests::util::generate_blocks(shared.shared(), chain.chain_controller(), 2);
    let latest = shared.active_chain();
    let insert_filter = |hash: &Byte32, parent: &Byte32| {
        let tx = shared.store().begin_transaction();
        tx.insert_block_filter(hash, &packed::Bytes::default(), parent)
            .unwrap();
        tx.commit().unwrap();
        shared.store().get_block_filter_hash(hash).unwrap()
    };
    let genesis_filter = insert_filter(&active.get_block_hash(0).unwrap(), &Byte32::zero());
    let first_filter = insert_filter(&active.tip_hash(), &genesis_filter);

    // The filter commits did not publish a new chain snapshot.
    assert!(active.get_block_filter(&active.tip_hash()).is_some());
    assert_eq!(active.get_latest_built_filter_block_number(), 1);
    assert_eq!(latest.get_latest_built_filter_block_number(), 1);

    // Simulate a filter commit on a competing child of block 1.
    let fork_hash = Byte32::from([42; 32]);
    insert_filter(&fork_hash, &first_filter);
    assert_eq!(latest.get_latest_built_filter_block_number(), 1);

    // A newer filter outside the pinned chain must not invalidate known progress.
    insert_filter(&latest.tip_hash(), &first_filter);
    assert_eq!(active.get_latest_built_filter_block_number(), 1);
    assert_eq!(latest.get_latest_built_filter_block_number(), 2);
}
