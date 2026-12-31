//! Scripted Sync peer with configurable header and block delivery faults.

use super::*;

// Include a notification tick of slack and allow faster recovery.
const OUTBOUND_RETRY_LIMIT: Duration = Duration::from_secs(723);

#[test]
fn lost_headers_retry_by_session_direction() {
    use ckb_network::SessionType::{Inbound, Outbound};

    let compare = |direction: ckb_network::SessionType, limit| {
        let run = |churn_during_retry| {
            run_sync_schedule(
                7,
                SyncFaults {
                    outbound: direction.is_outbound(),
                    lose_first_headers: true,
                    churn_during_retry,
                    ..Default::default()
                },
            )
            .expect("missing GetHeaders retry")
        };
        let quiet = run(false);
        let churn = run(true);
        // Permit faster recovery. One notification tick of jitter is harmless.
        assert!(
            quiet <= limit && churn <= limit,
            "{direction:?}: {quiet:?}, {churn:?}"
        );
        assert!(quiet.abs_diff(churn) <= Duration::from_secs(1));
        quiet
    };
    let inbound = compare(Inbound, Duration::from_secs(1920));
    let outbound = compare(Outbound, OUTBOUND_RETRY_LIMIT);
    assert!(outbound <= inbound + Duration::from_secs(1));
}

pub(super) fn run_sync_schedule(seed: u64, faults: SyncFaults) -> Option<Duration> {
    let direction = if faults.outbound {
        ckb_network::SessionType::Outbound
    } else {
        ckb_network::SessionType::Inbound
    };
    let hold_headers = faults.header_delay_ms > 0;
    let drop_block = faults.lost_block.is_some();
    progress(|| format!("seed={seed} {faults:?}"));
    use crate::synchronizer::Synchronizer;
    use ckb_chain::ChainServiceScope;
    use ckb_shared::SharedBuilder;
    use ckb_store::ChainStore;
    use ckb_verification_traits::Switch;

    const BLOCKS: u64 = SYNC_BLOCKS;
    let (_runtime, source_chain, relayer, _) = build_fixture_chain(if faults.lose_first_headers {
        REPLAY_EPOCH_MS
    } else {
        ckb_systemtime::unix_time_as_millis()
    });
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
    let retry_delay = Arc::new(std::sync::OnceLock::new());
    let follower_retry_delay = Arc::clone(&retry_delay);
    let trace = Arc::new(Mutex::new(Vec::new()));
    let leader_trace = Arc::clone(&trace);
    let follower_trace = Arc::clone(&trace);
    sim.client("sync", async move {
        let handle = ckb_async_runtime::Handle::new(tokio::runtime::Handle::current(), None);
        let (shared, mut pack) = SharedBuilder::with_temp_db_and_handle(handle)
            .consensus(consensus)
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
            context.wait_for_sent_messages(1).await;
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
        context.wait_for_sent_messages(BLOCKS as usize).await;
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
            context.wait_for_sent_messages(1).await;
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
        let (shared, mut pack) = SharedBuilder::with_temp_db_and_handle(handle).consensus(follower_consensus)
            .build()
            .unwrap();
        let chain = ChainServiceScope::new(pack.take_chain_services_builder());
        let shared = Arc::new(crate::SyncShared::new(
            shared,
            Default::default(),
            pack.take_relay_tx_receiver(),
        ));
        let mut follower = Synchronizer::new(chain.chain_controller().clone(), Arc::clone(&shared));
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
            if id == peer {
                info.session_type = direction;
            }
            info.protocols.insert(context.protocol_id(), "3".into());
            context.add_peer(info);
        };
        let check_stable_session = || {
            let state = shared.state();
            assert_eq!(state.peers().state.len(), 1);
            assert!(state.peers().state.get(&peer).unwrap().sync_started());
            assert_eq!(state.n_sync_started().load(Ordering::Acquire), 1);
        };
        add(peer);
        follower.connected(Arc::clone(&protocol), peer, "3").await;
        assert_eq!(shared.state().peers().state.get(&peer).unwrap().peer_flags.is_outbound, direction.is_outbound());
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
            check_stable_session();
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
        let mut churned = 0;
        if faults.lose_first_headers {
            // Discard the first valid application message. Keep the session
            // and both handlers alive, with no unsolicited tip announcements.
            let first = response;
            let started = tokio::time::Instant::now();
            const CHURN_MINUTES: u64 = 10;
            let mut ticks = 0;
            let (id, to, bytes) = loop {
                // Wait for a spawned send or the next notification, whichever comes first.
                if let Ok(message) = tokio::time::timeout(sync_interval, outgoing.recv()).await {
                    break message.expect("GetHeaders retry channel closed");
                }
                // Only the stable session has a longer chain. A fresh session
                // at the local tip may complete its own sync but not the stable one.
                ticks += 1;
                let transient = (faults.sustained_churn || (faults.churn_during_retry
                    && churned < CHURN_MINUTES
                    && started.elapsed() >= Duration::from_secs(60 * (churned + 1))))
                    .then(|| PeerIndex::from(peer.value() + 1 + churned as usize));
                if let Some(id) = transient {
                    add(id);
                    follower.connected(Arc::clone(&protocol), id, "3").await;
                }
                follower
                    .notify(Arc::clone(&protocol), crate::synchronizer::SEND_GET_HEADERS_TOKEN)
                    .await;
                if let Some(id) = transient {
                    let (protocol_id, to, bytes) = tokio::time::timeout(sync_interval, outgoing.recv())
                        .await
                        .expect("missing transient GetHeaders")
                        .expect("GetHeaders channel closed");
                    assert_eq!((protocol_id, to), (context.protocol_id(), id));
                    assert_eq!(bytes, request);
                    assert_eq!(context.take_sent_messages().len(), 1);
                    let state = shared.state();
                    assert_eq!(state.n_sync_started().load(Ordering::Acquire), 2);
                    // Exercise both cleanup paths: disconnect while Started,
                    // or finish the short session before disconnecting it.
                    let event = if faults.sustained_churn && churned % 2 == 1 {
                        assert!(state.peers().state.get(&id).unwrap().sync_started());
                        "disconnect before headers"
                    } else {
                        let empty = packed::SyncMessage::new_builder()
                            .set(packed::SendHeaders::default())
                            .build();
                        follower.received(Arc::clone(&protocol), id, empty.as_bytes()).await;
                        assert!(!state.peers().state.get(&id).unwrap().sync_started());
                        assert_eq!(state.n_sync_started().load(Ordering::Acquire), 1);
                        "empty headers then disconnect"
                    };
                    follower.disconnected(Arc::clone(&protocol), id).await;
                    context.remove_peer(id);
                    check_stable_session();
                    assert_eq!(state.shared_best_header().number(), 0);
                    assert_eq!(shared.active_chain().tip_header().number(), 0);
                    churned += 1;
                    if !faults.sustained_churn || churned.is_multiple_of(60) {
                        progress(|| format!("{} {event} {id:?}", replay_now_ns()));
                    }
                    follower_trace.lock().unwrap()
                        .push((turmoil::elapsed(), event));
                }
                follower
                    .notify(Arc::clone(&protocol), crate::synchronizer::TIMEOUT_EVICTION_TOKEN)
                    .await;
                assert!(
                    started.elapsed() < Duration::from_secs(33 * 60),
                    "seed={seed}: no header retry within 33 virtual minutes on {peer:?} after {churned} disconnects"
                );
            };
            assert_eq!((id, to), (context.protocol_id(), peer));
            assert_eq!(bytes, request);
            assert_eq!(context.take_sent_messages().len(), 1);
            let waited = started.elapsed();
            if faults.outbound {
                assert!(waited <= OUTBOUND_RETRY_LIMIT, "seed={seed}: outbound GetHeaders retry took {waited:?}");
            }
            follower_retry_delay.set(waited).unwrap();
            if faults.sustained_churn {
                assert!(churned > 0);
                assert_eq!(churned, ticks);
                check_stable_session();
            } else if faults.churn_during_retry && waited >= Duration::from_secs(60 * CHURN_MINUTES) {
                assert_eq!(churned, CHURN_MINUTES);
            }
            eprintln!("seed={seed} GetHeaders retried after {waited:?} ({direction:?}) on session {peer:?}, churned={churned}");
            assert!(recovered_at.elapsed() >= Duration::from_secs(15));
            recovered_at = tokio::time::Instant::now();
            write_frame(&mut socket, id, &bytes).await?;
            let (reply_id, retry_response) = read_frame(&mut socket).await?;
            assert_eq!(reply_id, id);
            assert_eq!(retry_response, first);
            response = retry_response;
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
                    (Default::default(), ckb_systemtime::unix_time_as_millis()),
                );
            }
        }
        // Check the whole protected interval, including the notification at
        // exactly two seconds. Sends run in separate tasks after notify returns.
        for delay in [Duration::from_secs(2), Duration::from_millis(1)] {
            follower
                .notify(
                    Arc::clone(&protocol),
                    crate::synchronizer::NOT_IBD_BLOCK_FETCH_TOKEN,
                )
                .await;
            assert!(
                tokio::time::timeout(delay, outgoing.recv()).await.is_err(),
                "pending compact block should suppress download"
            );
            assert!(context.take_sent_messages().is_empty());
        }
        // Subscribe before any response can update the follower's snapshot.
        let mut updates = follower
            .shared()
            .shared()
            .notify_controller()
            .watch_new_block("dst-sync-tip")
            .await;
        let fetch_started = tokio::time::Instant::now();
        follower
            .notify(
                Arc::clone(&protocol),
                crate::synchronizer::NOT_IBD_BLOCK_FETCH_TOKEN,
            )
            .await;
        let (id, destination, outgoing_request) =
            tokio::time::timeout(sync_interval, outgoing.recv())
                .await
                .expect("GetBlocks send timed out")
                .expect("GetBlocks channel closed");
        assert_eq!(id, context.protocol_id());
        let requests = context.take_sent_messages();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].1, peer);
        assert_eq!(requests[0].2, block_request);
        assert_eq!(destination, peer);
        assert_eq!(outgoing_request, requests[0].2);
        write_frame(
            &mut socket,
            SupportProtocols::Sync.protocol_id(),
            &outgoing_request,
        )
        .await?;
        let mut expected_blocks = expected_blocks;
        // Reorder complete application messages, never the TCP byte stream.
        // Keep the original streaming path for ordinary schedules.
        let mut held = Vec::new();
        for _ in 0..(BLOCKS - u64::from(drop_block)) {
            let (response_protocol, block_bytes) = read_frame(&mut socket).await?;
            assert_eq!(response_protocol, SupportProtocols::Sync.protocol_id());
            assert!(expected_blocks.remove(block_bytes.as_slice()));
            if faults.reverse_blocks {
                held.push(block_bytes);
                continue;
            }
            follower
                .received(Arc::clone(&protocol), peer, block_bytes.into())
                .await;
        }
        while let Some(block_bytes) = held.pop() {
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
            // The verifier clears the received status before removing the
            // header view. A fetch tick in that gap can re-request a delivered
            // ancestor. Let the contiguous prefix settle at this virtual tick.
            if missing_number > 1 {
                let chain = Arc::clone(&shared);
                let parent = block.block().header().raw().parent_hash().to_entity();
                failover::wait_for_chain_worker("verified prefix cleanup", move || {
                    chain.shared().get_block_status(&parent)
                        .contains(ckb_shared::block_status::BlockStatus::BLOCK_VALID)
                }).await;
            }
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
            let deadline = fetch_started + Duration::from_millis(ckb_constant::sync::BLOCK_DOWNLOAD_TIMEOUT);
            if faults.sustained_churn {
                // Keep the original block deadline while other sessions come
                // and go. No transient has advertised the missing block.
                let mut next = tokio::time::Instant::now() + sync_interval;
                let mut block_churn = 0;
                while next < deadline {
                    tokio::time::sleep_until(next).await;
                    next += sync_interval;
                    churned += 1;
                    let id = PeerIndex::from(peer.value() + churned as usize);
                    add(id);
                    follower.connected(Arc::clone(&protocol), id, "3").await;
                    follower.notify(Arc::clone(&protocol), crate::synchronizer::NOT_IBD_BLOCK_FETCH_TOKEN).await;
                    follower.disconnected(Arc::clone(&protocol), id).await;
                    context.remove_peer(id);
                    let state = shared.state();
                    assert_eq!(state.peers().state.len(), 1);
                    assert_eq!(state.n_sync_started().load(Ordering::Acquire), 0);
                    assert_eq!(state.peers().get_best_known_header(peer).unwrap().hash(), expected_tip_hash);
                    let inflight = state.read_inflight_blocks();
                    let pending = inflight.inflight_state_by_block(&missing_key).expect("missing block lost during churn");
                    assert_eq!((pending.peer, pending.timestamp), (peer, original_timestamp));
                    assert_eq!(
                        inflight.total_inflight_count(), 1,
                        "seed={seed} expected only block {missing_number} after disconnect {churned}, peer requests: {:?}",
                        inflight.inflight_block_by_peer(peer)
                    );
                    block_churn += 1;
                }
                assert!(block_churn > 0);
                eprintln!("seed={seed} block {missing_number} pending through {block_churn} disconnects");
            }
            tokio::time::sleep_until(deadline).await;
            follower
                .notify(
                    Arc::clone(&protocol),
                    crate::synchronizer::NOT_IBD_BLOCK_FETCH_TOKEN,
                )
                .await;
            // Observe the entire interval before the next fetch notification.
            assert!(
                tokio::time::timeout(Duration::from_millis(1), outgoing.recv())
                    .await
                    .is_err(),
                "block request retried at the exact timeout"
            );
            assert!(context.take_sent_messages().is_empty());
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
            follower
                .notify(
                    Arc::clone(&protocol),
                    crate::synchronizer::NOT_IBD_BLOCK_FETCH_TOKEN,
                )
                .await;
            progress(|| {
                format!(
                    "{} checking retry for block {missing_number}",
                    replay_now_ns()
                )
            });
            let (id, destination, outgoing_request) =
                tokio::time::timeout(sync_interval, outgoing.recv())
                    .await
                    .expect("GetBlocks retry timed out")
                    .expect("GetBlocks retry channel closed");
            assert_eq!(id, context.protocol_id());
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
        // Notifications may coalesce. Check the actual snapshot on every wakeup.
        wait_for_tip(
            &context,
            &mut updates,
            || follower.shared().active_chain().tip_header().hash() == expected_tip_hash,
            Duration::from_secs(10),
        )
        .await?;
        let bans = context.take_bans();
        assert!(bans.is_empty(), "block rejected: {bans:?}");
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
    retry_delay.get().copied()
}
