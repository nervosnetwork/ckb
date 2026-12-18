//! Scripted Sync peer with configurable header and block delivery faults.

use super::*;

pub(super) fn run_sync_schedule(seed: u64, faults: SyncFaults) {
    let hold_headers = faults.header_delay_ms > 0;
    let drop_block = faults.lost_block.is_some();
    progress(|| format!("seed={seed} {faults:?}"));
    use crate::synchronizer::Synchronizer;
    use ckb_chain::ChainServiceScope;
    use ckb_shared::SharedBuilder;
    use ckb_store::ChainStore;
    use ckb_verification_traits::Switch;

    const BLOCKS: u64 = SYNC_BLOCKS;
    let (source_chain, relayer, _) = if faults.lose_first_headers {
        build_chain_at(0, REPLAY_EPOCH_MS)
    } else {
        build_chain(0)
    };
    crate::tests::util::generate_blocks(
        relayer.shared().shared(),
        source_chain.chain_controller(),
        BLOCKS,
    );
    let consensus = relayer.shared().consensus().clone();
    let follower_consensus = consensus.clone();
    let tip = relayer.shared().active_chain().tip_header();
    let expected_tip_hash = tip.hash();
    let blocks: Vec<_> = (1..=BLOCKS)
        .map(|number| {
            let hash = relayer.shared().store().get_block_hash(number).unwrap();
            relayer.shared().store().get_block(&hash).unwrap()
        })
        .collect();
    let hashes: Vec<_> = blocks.iter().map(|block| block.hash()).collect();
    let follower_hashes = hashes.clone();
    let peer = PeerIndex::from(0);
    let genesis = consensus.genesis_hash();
    let request = packed::SyncMessage::new_builder()
        .set(
            packed::GetHeaders::new_builder()
                .block_locator_hashes(vec![genesis])
                .build(),
        )
        .build()
        .as_bytes();
    let expected = packed::SyncMessage::new_builder()
        .set(
            packed::SendHeaders::new_builder()
                .headers(
                    blocks
                        .iter()
                        .map(|block| block.header().data())
                        .collect::<Vec<_>>(),
                )
                .build(),
        )
        .build()
        .as_bytes();
    let block_request = packed::SyncMessage::new_builder()
        .set(
            packed::GetBlocks::new_builder()
                .block_hashes(hashes)
                .build(),
        )
        .build()
        .as_bytes();
    let expected_blocks: std::collections::HashSet<_> = blocks
        .iter()
        .map(|block| {
            packed::SyncMessage::new_builder()
                .set(packed::SendBlock::new_builder().block(block.data()).build())
                .build()
                .as_bytes()
        })
        .collect();
    let transaction = ckb_types::core::TransactionBuilder::default().build();
    let transaction_hash = transaction.hash();
    let leader_transaction_hash = transaction_hash.clone();
    let announcement = packed::RelayMessage::new_builder()
        .set(
            packed::RelayTransactionHashes::new_builder()
                .tx_hashes(vec![transaction_hash.clone()])
                .build(),
        )
        .build()
        .as_bytes();
    let relay_request = packed::RelayMessage::new_builder()
        .set(
            packed::GetRelayTransactions::new_builder()
                .tx_hashes(vec![transaction_hash])
                .build(),
        )
        .build()
        .as_bytes();
    let transaction_reply = packed::RelayMessage::new_builder()
        .set(
            packed::RelayTransactions::new_builder()
                .transactions(vec![
                    packed::RelayTransaction::new_builder()
                        .transaction(transaction.data())
                        .cycles(0u64)
                        .build(),
                ])
                .build(),
        )
        .build()
        .as_bytes();
    let mut builder = turmoil::Builder::new();
    builder
        .rng_seed(seed)
        .simulation_duration(Duration::from_secs(65));
    if faults.lose_first_headers {
        builder
            .epoch(std::time::UNIX_EPOCH + Duration::from_millis(REPLAY_EPOCH_MS))
            .tick_duration(Duration::from_millis(10))
            .simulation_duration(Duration::from_secs(34 * 60));
    }
    let mut sim = builder.build();
    let trace = Arc::new(Mutex::new(Vec::new()));
    let leader_trace = Arc::clone(&trace);
    let follower_trace = Arc::clone(&trace);
    sim.client("sync", async move {
        let handle = ckb_async_runtime::Handle::new(tokio::runtime::Handle::current(), None);
        let (shared, mut pack) = SharedBuilder::with_temp_db()
            .consensus(consensus)
            .async_handle(handle)
            .build()
            .unwrap();
        let chain = ChainServiceScope::new(pack.take_chain_services_builder());
        for block in blocks {
            chain
                .chain_controller()
                .blocking_process_block_with_switch(Arc::new(block), Switch::DISABLE_ALL)
                .unwrap();
        }
        let shared = Arc::new(crate::SyncShared::new(
            shared,
            Default::default(),
            pack.take_relay_tx_receiver(),
        ));
        let mut sync = Synchronizer::new(chain.chain_controller().clone(), shared);
        sync.inline_blocking_for_simulation();
        sync.shared().state().use_simulation_clock();
        sync.shared()
            .state()
            .write_inflight_blocks()
            .use_simulation_time(1_000);
        let (outbound, mut outgoing) = tokio::sync::mpsc::channel(16);
        let mut relayer =
            crate::Relayer::new(chain.chain_controller().clone(), Arc::clone(sync.shared()));
        let relay_context = Arc::new(MockProtocolContext::with_outbound(
            SupportProtocols::RelayV3,
            outbound.clone(),
        ));
        let relay_protocol: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&relay_context) as _;
        relayer.init(Arc::clone(&relay_protocol)).await;
        let relay_interval = relay_context
            .take_notifications()
            .into_iter()
            .find_map(|(interval, token)| (token == ASK_FOR_TXS_TOKEN).then_some(interval))
            .unwrap();
        assert!(!sync.shared().active_chain().is_initial_block_download());
        let context = Arc::new(MockProtocolContext::with_outbound(
            SupportProtocols::Sync,
            outbound,
        ));
        register_session(&context, &relay_context, peer, "3");
        let protocol: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&context) as _;
        sync.connected(Arc::clone(&protocol), peer, "3").await;
        relayer
            .connected(Arc::clone(&relay_protocol), peer, "3")
            .await;
        let listener = TcpListener::bind("0.0.0.0:2345").await?;
        let (socket, _) = listener.accept().await?;
        let (mut reader, mut writer) = tokio::io::split(socket);
        let writer_trace = Arc::clone(&leader_trace);
        let writer_task = tokio::spawn(async move {
            let mut dropped = false;
            let mut block_index = 0;
            for index in
                0..(BLOCKS + 2 + u64::from(drop_block) + u64::from(faults.lose_first_headers))
            {
                let (protocol_id, destination, bytes) =
                    outgoing.recv().await.expect("outbound message");
                assert_eq!(destination, peer);
                if index == 0 && hold_headers {
                    turmoil::hold("sync", "peer");
                }
                if protocol_id == SupportProtocols::Sync.protocol_id() {
                    let message = packed::SyncMessageReader::from_compatible_slice(&bytes).unwrap();
                    if matches!(
                        message.to_enum(),
                        packed::SyncMessageUnionReader::SendBlock(_)
                    ) {
                        block_index += 1;
                        if faults.block_delay_ms > 0 {
                            tokio::time::sleep(Duration::from_millis(faults.block_delay_ms)).await;
                        }
                    }
                    if !dropped && faults.lost_block == Some(block_index) {
                        dropped = true;
                        progress(|| format!("{} block dropped", replay_now_ns()));
                        writer_trace
                            .lock()
                            .unwrap()
                            .push((turmoil::elapsed(), "block dropped"));
                        continue;
                    }
                }
                write_frame(&mut writer, protocol_id, &bytes).await?;
                if index == 0 && hold_headers {
                    tokio::time::sleep(Duration::from_millis(faults.header_delay_ms)).await;
                    turmoil::release("sync", "peer");
                }
            }
            Ok::<_, std::io::Error>(writer)
        });
        for _ in 0..=usize::from(faults.lose_first_headers) {
            let (incoming_protocol, incoming) = read_frame(&mut reader).await?;
            assert_eq!(incoming_protocol, SupportProtocols::Sync.protocol_id());
            progress(|| format!("{} getheaders received", replay_now_ns()));
            leader_trace
                .lock()
                .unwrap()
                .push((turmoil::elapsed(), "getheaders received"));
            sync.received(Arc::clone(&protocol), peer, incoming.into())
                .await;
            for _ in 0..1000 {
                if context.sent_messages_len() > 0 {
                    break;
                }
                tokio::task::yield_now().await;
            }
            let sent = context.take_sent_messages();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].1, peer);
            progress(|| format!("{} headers sent", replay_now_ns()));
            leader_trace
                .lock()
                .unwrap()
                .push((turmoil::elapsed(), "headers sent"));
        }
        let (incoming_protocol, get_blocks) = read_frame(&mut reader).await?;
        assert_eq!(incoming_protocol, SupportProtocols::Sync.protocol_id());
        sync.received(Arc::clone(&protocol), peer, get_blocks.into())
            .await;
        for _ in 0..1000 {
            if context.sent_messages_len() >= BLOCKS as usize {
                break;
            }
            tokio::task::yield_now().await;
        }
        let blocks = context.take_sent_messages();
        assert_eq!(blocks.len(), BLOCKS as usize);
        progress(|| format!("{} block sent", replay_now_ns()));
        leader_trace
            .lock()
            .unwrap()
            .push((turmoil::elapsed(), "block sent"));
        for (_, destination, _) in blocks {
            assert_eq!(destination, peer);
        }
        if drop_block {
            let (incoming_protocol, retry) = read_frame(&mut reader).await?;
            assert_eq!(incoming_protocol, SupportProtocols::Sync.protocol_id());
            sync.received(Arc::clone(&protocol), peer, retry.into())
                .await;
            for _ in 0..1000 {
                if context.sent_messages_len() > 0 {
                    break;
                }
                tokio::task::yield_now().await;
            }
            let retry_blocks = context.take_sent_messages();
            assert_eq!(retry_blocks.len(), 1);
            assert_eq!(retry_blocks[0].1, peer);
        }
        let (incoming_protocol, announced) = read_frame(&mut reader).await?;
        assert_eq!(incoming_protocol, SupportProtocols::RelayV3.protocol_id());
        relayer
            .received(Arc::clone(&relay_protocol), peer, announced.into())
            .await;
        assert!(
            relayer
                .shared()
                .state()
                .unknown_tx_hashes()
                .get_priority(&leader_transaction_hash)
                .is_some()
        );
        tokio::time::sleep(relay_interval).await;
        relayer
            .notify(Arc::clone(&relay_protocol), ASK_FOR_TXS_TOKEN)
            .await;
        let relay_sent = relay_context.take_sent_messages();
        assert_eq!(relay_sent.len(), 1);
        assert_eq!(relay_sent[0].1, peer);
        let (incoming_protocol, reply) = read_frame(&mut reader).await?;
        assert_eq!(incoming_protocol, SupportProtocols::RelayV3.protocol_id());
        relayer.received(relay_protocol, peer, reply.into()).await;
        assert!(
            relayer
                .shared()
                .state()
                .already_known_tx(&leader_transaction_hash)
        );
        assert!(
            relayer
                .shared()
                .state()
                .unknown_tx_hashes()
                .get_priority(&leader_transaction_hash)
                .is_none()
        );
        progress(|| format!("{} relay marked transaction known", replay_now_ns()));
        leader_trace
            .lock()
            .unwrap()
            .push((turmoil::elapsed(), "relay marked transaction known"));
        let mut writer = writer_task.await.unwrap()?;
        writer.write_all(b"ok").await?;
        Ok(())
    });
    sim.client("peer", async move {
        let handle = ckb_async_runtime::Handle::new(tokio::runtime::Handle::current(), None);
        let (shared, mut pack) = SharedBuilder::with_temp_db()
            .consensus(follower_consensus)
            .async_handle(handle)
            .build()
            .unwrap();
        let chain = ChainServiceScope::new(pack.take_chain_services_builder());
        let shared = Arc::new(crate::SyncShared::new(
            shared,
            Default::default(),
            pack.take_relay_tx_receiver(),
        ));
        let mut follower = Synchronizer::new(chain.chain_controller().clone(), shared);
        follower.inline_blocking_for_simulation();
        follower.shared().state().use_simulation_clock();
        follower
            .shared()
            .state()
            .write_inflight_blocks()
            .use_simulation_time(1_000);
        let (outbound, mut outgoing) = tokio::sync::mpsc::channel(16);
        let context = Arc::new(MockProtocolContext::with_outbound(
            SupportProtocols::Sync,
            outbound,
        ));
        let protocol: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&context) as _;
        follower.init(Arc::clone(&protocol)).await;
        let notifications = context.take_notifications();
        let sync_interval = notifications
            .iter()
            .copied()
            .find_map(|(interval, token)| {
                (token == crate::synchronizer::SEND_GET_HEADERS_TOKEN).then_some(interval)
            })
            .expect("header sync timer registered");
        assert!(
            notifications.contains(&(sync_interval, crate::synchronizer::TIMEOUT_EVICTION_TOKEN))
        );
        // Outside IBD, all newly eligible sessions can request headers on
        // the same tick. Keep one longer-chain peer online through churn.
        assert!(!follower.shared().active_chain().is_initial_block_download());
        let peer = PeerIndex::from(faults.lost_header_requests);
        let add = |id| {
            let mut info = simulated_peer(id);
            info.protocols.insert(context.protocol_id(), "3".into());
            context.add_peer(info);
        };
        add(peer);
        follower.connected(Arc::clone(&protocol), peer, "3").await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        let mut socket = TcpStream::connect(("sync", 2345)).await?;
        let mut healthy_request = None;
        for id in 0..faults.lost_header_requests.max(1) {
            let stale = (id < faults.lost_header_requests).then(|| PeerIndex::from(id));
            if let Some(stale) = stale {
                add(stale);
                follower.connected(Arc::clone(&protocol), stale, "3").await;
            }
            tokio::time::sleep(sync_interval).await;
            follower
                .notify(
                    Arc::clone(&protocol),
                    crate::synchronizer::SEND_GET_HEADERS_TOKEN,
                )
                .await;
            let mut expected_peers = std::collections::BTreeSet::from_iter(stale);
            if id == 0 {
                expected_peers.insert(peer);
            }
            let count = expected_peers.len();
            while !expected_peers.is_empty() {
                let (_, destination, bytes) = tokio::time::timeout(sync_interval, outgoing.recv())
                    .await
                    .unwrap_or_else(|_| {
                        panic!("seed={seed} missing GetHeaders for {expected_peers:?}")
                    })
                    .expect("GetHeaders channel");
                assert!(
                    expected_peers.remove(&destination),
                    "unexpected GetHeaders for {destination:?}"
                );
                assert_eq!(bytes, request);
                if destination == peer {
                    healthy_request = Some(bytes);
                }
            }
            assert_eq!(context.take_sent_messages().len(), count);
            if let Some(stale) = stale {
                follower.disconnected(Arc::clone(&protocol), stale).await;
                context.remove_peer(stale);
                follower_trace
                    .lock()
                    .unwrap()
                    .push((turmoil::elapsed(), "GetHeaders lost before disconnect"));
            }
            let state = follower.shared().state();
            assert_eq!(state.peers().state.len(), 1);
            assert!(state.peers().state.get(&peer).unwrap().sync_started());
            assert_eq!(state.n_sync_started().load(Ordering::Acquire), 1);
        }
        // Release the queued healthy request after the last fault. Include
        // one download timeout and slack for compact-block protection and TCP.
        let mut recovered_at = tokio::time::Instant::now();
        let budget = Duration::from_millis(ckb_constant::sync::BLOCK_DOWNLOAD_TIMEOUT)
            + Duration::from_secs(6);
        let outgoing_request = healthy_request.expect("healthy peer must receive GetHeaders");
        write_frame(
            &mut socket,
            SupportProtocols::Sync.protocol_id(),
            &outgoing_request,
        )
        .await?;
        let (response_protocol, mut response) = {
            let read = read_frame(&mut socket);
            tokio::pin!(read);
            if hold_headers {
                assert!(
                    tokio::time::timeout(Duration::from_millis(100), &mut read)
                        .await
                        .is_err()
                );
                progress(|| format!("{} headers delayed", replay_now_ns()));
                follower_trace
                    .lock()
                    .unwrap()
                    .push((turmoil::elapsed(), "headers delayed"));
            }
            read.await?
        };
        assert_eq!(response_protocol, SupportProtocols::Sync.protocol_id());
        assert_eq!(response.as_slice(), expected.as_ref());
        if faults.lose_first_headers {
            // Discard the first valid application message. Keep the session
            // and both handlers alive, with no unsolicited tip announcements.
            let first = response;
            let started = tokio::time::Instant::now();
            loop {
                tokio::time::sleep(sync_interval).await;
                for token in [
                    crate::synchronizer::SEND_GET_HEADERS_TOKEN,
                    crate::synchronizer::TIMEOUT_EVICTION_TOKEN,
                ] {
                    follower.notify(Arc::clone(&protocol), token).await;
                }
                tokio::task::yield_now().await;
                if let Ok((id, to, bytes)) = outgoing.try_recv() {
                    assert_eq!((id, to), (context.protocol_id(), peer));
                    assert_eq!(bytes, request);
                    assert_eq!(context.take_sent_messages().len(), 1);
                    let waited = started.elapsed();
                    eprintln!(
                        "seed={seed} GetHeaders retried after {waited:?} on session {peer:?}"
                    );
                    assert!(recovered_at.elapsed() >= Duration::from_secs(15));
                    recovered_at = tokio::time::Instant::now();
                    write_frame(&mut socket, id, &bytes).await?;
                    let (reply_id, retry_response) = read_frame(&mut socket).await?;
                    assert_eq!(reply_id, id);
                    assert_eq!(retry_response, first);
                    response = retry_response;
                    break;
                }
                assert!(
                    started.elapsed() < Duration::from_secs(33 * 60),
                    "no header retry within 33 virtual minutes"
                );
            }
        }
        progress(|| format!("{} headers received", replay_now_ns()));
        follower_trace
            .lock()
            .unwrap()
            .push((turmoil::elapsed(), "headers received"));
        follower
            .received(Arc::clone(&protocol), peer, response.into())
            .await;
        assert_eq!(
            follower.shared().state().shared_best_header().hash(),
            expected_tip_hash
        );
        progress(|| format!("{} best header advanced", replay_now_ns()));
        follower_trace
            .lock()
            .unwrap()
            .push((turmoil::elapsed(), "best header advanced"));
        {
            let mut pending = follower.shared().state().pending_compact_blocks().await;
            for hash in &follower_hashes {
                pending.insert(
                    hash.clone(),
                    (
                        packed::CompactBlock::new_builder().build(),
                        Default::default(),
                        ckb_systemtime::unix_time_as_millis(),
                    ),
                );
            }
        }
        follower
            .notify(
                Arc::clone(&protocol),
                crate::synchronizer::NOT_IBD_BLOCK_FETCH_TOKEN,
            )
            .await;
        assert!(
            context.take_sent_messages().is_empty(),
            "pending compact block should suppress download"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
        follower
            .notify(
                Arc::clone(&protocol),
                crate::synchronizer::NOT_IBD_BLOCK_FETCH_TOKEN,
            )
            .await;
        assert!(
            context.take_sent_messages().is_empty(),
            "pending compact block remains protected at the boundary"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
        let fetch_started = tokio::time::Instant::now();
        follower
            .notify(
                Arc::clone(&protocol),
                crate::synchronizer::NOT_IBD_BLOCK_FETCH_TOKEN,
            )
            .await;
        for _ in 0..1000 {
            if context.sent_messages_len() > 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        let requests = context.take_sent_messages();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].1, peer);
        assert_eq!(requests[0].2, block_request);
        let (_, destination, outgoing_request) = outgoing.recv().await.expect("GetBlocks send");
        assert_eq!(destination, peer);
        assert_eq!(outgoing_request, requests[0].2);
        write_frame(
            &mut socket,
            SupportProtocols::Sync.protocol_id(),
            &outgoing_request,
        )
        .await?;
        let mut expected_blocks = expected_blocks;
        for _ in 0..(BLOCKS - u64::from(drop_block)) {
            let (response_protocol, block_bytes) = read_frame(&mut socket).await?;
            assert_eq!(response_protocol, SupportProtocols::Sync.protocol_id());
            assert!(expected_blocks.remove(block_bytes.as_slice()));
            follower
                .received(Arc::clone(&protocol), peer, block_bytes.into())
                .await;
        }
        if drop_block {
            assert_eq!(expected_blocks.len(), 1);
            let missing = expected_blocks.iter().next().unwrap();
            let message = packed::SyncMessageReader::from_compatible_slice(missing).unwrap();
            let packed::SyncMessageUnionReader::SendBlock(block) = message.to_enum() else {
                panic!("expected block")
            };
            let missing_hash = block.block().calc_header_hash();
            let missing_number: u64 = block.block().header().raw().number().unpack();
            let missing_key = (missing_number, missing_hash.clone()).into();
            let original_timestamp = follower
                .shared()
                .state()
                .read_inflight_blocks()
                .inflight_state_by_block(&missing_key)
                .unwrap()
                .timestamp;
            progress(|| {
                format!(
                    "{} waiting for block {missing_number} retry deadline",
                    replay_now_ns()
                )
            });
            tokio::time::sleep_until(
                fetch_started + Duration::from_millis(ckb_constant::sync::BLOCK_DOWNLOAD_TIMEOUT),
            )
            .await;
            follower
                .notify(
                    Arc::clone(&protocol),
                    crate::synchronizer::NOT_IBD_BLOCK_FETCH_TOKEN,
                )
                .await;
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            assert!(
                context.take_sent_messages().is_empty(),
                "block request retried at the exact timeout"
            );
            assert!(outgoing.try_recv().is_err());
            assert_eq!(
                follower
                    .shared()
                    .state()
                    .read_inflight_blocks()
                    .inflight_state_by_block(&missing_key)
                    .unwrap()
                    .timestamp,
                original_timestamp
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
            follower
                .notify(
                    Arc::clone(&protocol),
                    crate::synchronizer::NOT_IBD_BLOCK_FETCH_TOKEN,
                )
                .await;
            for _ in 0..1000 {
                if context.sent_messages_len() > 0 {
                    break;
                }
                tokio::task::yield_now().await;
            }
            progress(|| {
                format!(
                    "{} checking retry for block {missing_number}",
                    replay_now_ns()
                )
            });
            let retries = context.take_sent_messages();
            assert_eq!(retries.len(), 1);
            assert!(
                follower
                    .shared()
                    .state()
                    .read_inflight_blocks()
                    .inflight_state_by_block(&missing_key)
                    .unwrap()
                    .timestamp
                    > original_timestamp
            );
            let expected_retry = packed::SyncMessage::new_builder()
                .set(
                    packed::GetBlocks::new_builder()
                        .block_hashes(vec![missing_hash])
                        .build(),
                )
                .build()
                .as_bytes();
            assert_eq!(retries[0].1, peer);
            assert_eq!(retries[0].2, expected_retry);
            let (_, destination, outgoing_request) =
                outgoing.recv().await.expect("GetBlocks retry send");
            assert_eq!(destination, peer);
            assert_eq!(outgoing_request, retries[0].2);
            write_frame(
                &mut socket,
                SupportProtocols::Sync.protocol_id(),
                &outgoing_request,
            )
            .await?;
            let (response_protocol, bytes) = read_frame(&mut socket).await?;
            assert_eq!(response_protocol, SupportProtocols::Sync.protocol_id());
            assert!(expected_blocks.remove(bytes.as_slice()));
            follower
                .received(Arc::clone(&protocol), peer, bytes.into())
                .await;
            progress(|| format!("{} lost block retried", replay_now_ns()));
            follower_trace
                .lock()
                .unwrap()
                .push((turmoil::elapsed(), "lost block retried"));
        }
        assert!(expected_blocks.is_empty());
        progress(|| format!("{} waiting for chain tip", replay_now_ns()));
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while follower.shared().active_chain().tip_header().hash() != expected_tip_hash {
            let bans = context.take_bans();
            assert!(bans.is_empty(), "block rejected: {bans:?}");
            assert!(
                std::time::Instant::now() < deadline,
                "block validation did not complete"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            context.take_bans().is_empty(),
            "peer was unexpectedly banned"
        );
        assert!(
            recovered_at.elapsed() <= budget,
            "seed={seed} slow Sync recovery: {:?}, {faults:?}",
            recovered_at.elapsed()
        );
        assert_eq!(
            follower
                .shared()
                .state()
                .read_inflight_blocks()
                .total_inflight_count(),
            0,
            "inflight blocks after catch-up"
        );
        assert_eq!(context.connected_peers(), vec![peer]);
        progress(|| format!("{} block verified", replay_now_ns()));
        follower_trace
            .lock()
            .unwrap()
            .push((turmoil::elapsed(), "block verified"));
        write_frame(
            &mut socket,
            SupportProtocols::RelayV3.protocol_id(),
            &announcement,
        )
        .await?;
        let (response_protocol, actual_request) = read_frame(&mut socket).await?;
        assert_eq!(response_protocol, SupportProtocols::RelayV3.protocol_id());
        assert_eq!(actual_request.as_slice(), relay_request.as_ref());
        write_frame(
            &mut socket,
            SupportProtocols::RelayV3.protocol_id(),
            &transaction_reply,
        )
        .await?;
        let mut ack = [0; 2];
        socket.read_exact(&mut ack).await?;
        assert_eq!(&ack, b"ok");
        Ok(())
    });
    ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run()).unwrap();
    if std::env::var_os("CKB_TURMOIL_SYNC_REPLAY").is_some() {
        eprintln!("SYNC_TRACE={:?}", trace.lock().unwrap());
    }
}
