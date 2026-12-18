//! Scripted Relay peer with optional Sync traffic and session recording.

use super::super::helper;
use super::*;

pub(super) fn run_relay_with_recording(
    seed: u64,
    hold_network: bool,
    drive_sync: bool,
    disconnect_first: bool,
    fail_first_send: bool,
    script: Option<Arc<Mutex<Vec<ReplayAction>>>>,
) -> Vec<(Duration, String)> {
    progress(|| {
        format!(
            "seed={seed} hold={hold_network} sync={drive_sync} disconnect={disconnect_first} fail={fail_first_send}"
        )
    });
    assert!(!disconnect_first || !drive_sync);
    assert!(!fail_first_send || (!drive_sync && !disconnect_first));
    let (_fixture_chain, fixture_relayer, _) = build_chain_at(0, REPLAY_EPOCH_MS);
    let consensus = fixture_relayer.shared().consensus().clone();
    let network = helper::dummy_network(fixture_relayer.shared().shared());
    let (outbound, mut outgoing) = tokio::sync::mpsc::channel(16);
    let sync_context = Arc::new(MockProtocolContext::with_outbound(
        SupportProtocols::Sync,
        outbound.clone(),
    ));
    let context = Arc::new(MockProtocolContext::with_outbound(
        SupportProtocols::RelayV3,
        outbound,
    ));
    let protocol: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&context) as _;
    let tx = ckb_types::core::TransactionBuilder::default().build();
    let hash = tx.hash();
    let expected_hash = hash.clone();
    let transaction_reply = packed::RelayMessage::new_builder()
        .set(
            packed::RelayTransactions::new_builder()
                .transactions(vec![
                    packed::RelayTransaction::new_builder()
                        .transaction(tx.data())
                        .cycles(0u64)
                        .build(),
                ])
                .build(),
        )
        .build()
        .as_bytes();
    let message = packed::RelayMessage::new_builder()
        .set(
            packed::RelayTransactionHashes::new_builder()
                .tx_hashes(vec![hash])
                .build(),
        )
        .build();
    let bytes = message.as_bytes();
    let expected_request = packed::RelayMessage::new_builder()
        .set(
            packed::GetRelayTransactions::new_builder()
                .tx_hashes(vec![expected_hash.clone()])
                .build(),
        )
        .build()
        .as_bytes();
    // ChainServiceScope joins OS threads in Drop. Move it out of the simulated
    // runtime so shutdown does not block tasks that still hold its controller.
    let chain_scope = Arc::new(Mutex::new(None));
    let receiver_chain_scope = Arc::clone(&chain_scope);
    let mut sim = turmoil::Builder::new()
        .rng_seed(seed)
        .epoch(std::time::UNIX_EPOCH + Duration::from_millis(REPLAY_EPOCH_MS))
        .simulation_duration(Duration::from_secs(45))
        .build();
    let trace = Arc::new(Mutex::new(Vec::new()));
    let receiver_trace = Arc::clone(&trace);
    let sender_trace = Arc::clone(&trace);
    let receiver_script = script;

    sim.client("receiver", async move {
        let handle = ckb_async_runtime::Handle::new(tokio::runtime::Handle::current(), None);
        let (shared, mut pack) = ckb_shared::SharedBuilder::with_temp_db()
            .consensus(consensus)
            .async_handle(handle)
            .build()
            .unwrap();
        pack.take_tx_pool_builder().start(network);
        let chain = ckb_chain::ChainServiceScope::new(pack.take_chain_services_builder());
        let chain_controller = chain.chain_controller().clone();
        *receiver_chain_scope.lock().unwrap() = Some(chain);
        let shared = Arc::new(crate::SyncShared::new(
            shared,
            Default::default(),
            pack.take_relay_tx_receiver(),
        ));
        let mut relayer = crate::Relayer::new(chain_controller.clone(), Arc::clone(&shared));
        let mut sync = crate::synchronizer::Synchronizer::new(chain_controller, shared);
        sync.inline_blocking_for_simulation();
        relayer.shared().state().use_simulation_clock();
        relayer.init(Arc::clone(&protocol)).await;
        let interval = context
            .take_notifications()
            .into_iter()
            .find_map(|(interval, token)| (token == ASK_FOR_TXS_TOKEN).then_some(interval))
            .expect("transaction request timer registered");
        assert_eq!(interval, Duration::from_millis(100));
        let mut timers = SimulationTimers::default();
        timers.update(&context);
        if drive_sync {
            sync.init(Arc::clone(&sync_context) as _).await;
            timers.update(&sync_context);
        }
        let listener = TcpListener::bind("0.0.0.0:1234").await?;
        let (socket, _) = listener.accept().await?;
        let (mut reader, mut writer) = tokio::io::split(socket);
        let (inbound, mut incoming) = tokio::sync::mpsc::channel(16);
        // A dedicated reader retains partial frames across timer events.
        let reader_task = tokio::spawn(async move {
            loop {
                let frame = read_frame(&mut reader).await;
                let failed = frame.is_err();
                if inbound.send(frame).await.is_err() || failed {
                    break;
                }
            }
        });
        let mut peer = PeerIndex::from(0);
        assert!(!relayer.shared().active_chain().is_initial_block_download());
        register_session(&sync_context, &context, peer, "3");
        record_replay_action(&receiver_script, || ReplayAction::Connected { at_ns: replay_now_ns(), peer: peer.value(), version: "3".into() });
        sync.connected(Arc::clone(&sync_context) as _, peer, "3").await;
        relayer.connected(Arc::clone(&protocol), peer, "3").await;
        if disconnect_first {
            let second = PeerIndex::from(1);
            register_session(&sync_context, &context, second, "3");
            record_replay_action(&receiver_script, || ReplayAction::Connected { at_ns: replay_now_ns(), peer: second.value(), version: "3".into() });
            sync.connected(Arc::clone(&sync_context) as _, second, "3").await;
            relayer.connected(Arc::clone(&protocol), second, "3").await;
            record_replay_action(&receiver_script, || ReplayAction::Disconnected { at_ns: replay_now_ns(), peer: peer.value() });
            relayer.disconnected(Arc::clone(&protocol), peer).await;
            sync.disconnected(Arc::clone(&sync_context) as _, peer).await;
            unregister_session(&sync_context, &context, peer);
            peer = second;
        }
        if fail_first_send {
            let second = PeerIndex::from(1);
            register_session(&sync_context, &context, second, "3");
            record_replay_action(&receiver_script, || ReplayAction::Connected { at_ns: replay_now_ns(), peer: second.value(), version: "3".into() });
            sync.connected(Arc::clone(&sync_context) as _, second, "3").await;
            relayer.connected(Arc::clone(&protocol), second, "3").await;
        }
        let mut announced = false;
        let mut ticks_before_announcement = 0;
        loop {
            record_replay_action(&receiver_script, || ReplayAction::LoopReady {
                at_ns: replay_now_ns(),
                state: Some(SessionState::capture(relayer.shared(), &context, &expected_hash)),
            });
            tokio::select! {
                biased;
                frame = incoming.recv() => {
                    let (id, bytes) = frame.expect("reader stopped")?;
                    record_replay_action(&receiver_script, || ReplayAction::Incoming { at_ns: replay_now_ns(), protocol: id.value(), peer: peer.value(), bytes: bytes.to_vec() });
                    receiver_trace.lock().unwrap().push((turmoil::elapsed(), format!("incoming protocol={id:?} len={} hash={:?}", bytes.len(), ckb_hash::blake2b_256(&bytes))));
                    if id == SupportProtocols::Sync.protocol_id() {
                        sync.received(Arc::clone(&sync_context) as _, peer, bytes.into()).await;
                        receiver_trace.lock().unwrap().push((turmoil::elapsed(), "sync response received".into()));
                        continue;
                    }
                    assert_eq!(id, SupportProtocols::RelayV3.protocol_id());
                    if !announced {
                        if hold_network {
                            assert!(ticks_before_announcement > 0);
                            receiver_trace.lock().unwrap().push((turmoil::elapsed(), "announcement delayed".into()));
                        }
                        receiver_trace.lock().unwrap().push((turmoil::elapsed(), "announcement received".into()));
                        announced = true;
                    }
                    if fail_first_send && !relayer.shared().state().already_known_tx(&expected_hash)
                        && relayer.shared().state().unknown_tx_hashes().get_priority(&expected_hash).is_none() {
                        relayer.received(Arc::clone(&protocol), peer, bytes.clone().into()).await;
                        let second = PeerIndex::from(1);
                        record_replay_action(&receiver_script, || ReplayAction::NestedIncoming { at_ns: replay_now_ns(), protocol: id.value(), peer: second.value(), bytes: bytes.to_vec() });
                        relayer.received(Arc::clone(&protocol), second, bytes.into()).await;
                        record_replay_action(&receiver_script, || ReplayAction::FailNextSend { at_ns: replay_now_ns() });
                        context.fail_next_send();
                        continue;
                    }
                    relayer.received(Arc::clone(&protocol), peer, bytes.into()).await;
                    if relayer.shared().state().already_known_tx(&expected_hash) {
                        assert!(relayer.shared().state().unknown_tx_hashes().get_priority(&expected_hash).is_none());
                        record_replay_action(&receiver_script, || ReplayAction::RelayMarkedKnown { at_ns: replay_now_ns(), tx_hash: expected_hash.as_slice().to_vec() });
                        break;
                    }
                    assert!(relayer.shared().state().unknown_tx_hashes().get_priority(&expected_hash).is_some());
                }
                _ = tokio::time::sleep_until(timers.next_deadline().expect("Relay timers")) => {
                    let (id, token) = timers.pop_due().expect("due Relay timer");
                    record_replay_action(&receiver_script, || ReplayAction::Timer { at_ns: replay_now_ns(), protocol: id.value(), token });
                    receiver_trace.lock().unwrap().push((turmoil::elapsed(), format!("timer protocol={id:?} token={token}")));
                    if id == SupportProtocols::Sync.protocol_id() {
                        sync.notify(Arc::clone(&sync_context) as _, token).await;
                        timers.schedule((id, token));
                        timers.update(&sync_context);
                    } else {
                        assert_eq!(id, SupportProtocols::RelayV3.protocol_id());
                        relayer.notify(Arc::clone(&protocol), token).await;
                        for (id, destination, bytes) in context.take_failed_sends() {
                            record_replay_action(&receiver_script, || ReplayAction::FailedSend { at_ns: replay_now_ns(), protocol: id.value(), peer: destination.value(), bytes: bytes.to_vec() });
                        }
                        timers.schedule((id, token));
                        timers.update(&context);
                        if !announced && token == ASK_FOR_TXS_TOKEN {
                            ticks_before_announcement += 1;
                            assert!(context.take_sent_messages().is_empty());
                        }
                    }
                }
                message = outgoing.recv() => {
                    let (id, destination, bytes) = message.expect("outbound closed");
                    if fail_first_send {
                        assert_eq!(destination, PeerIndex::from(1));
                        peer = destination;
                    } else {
                        assert_eq!(destination, peer);
                    }
                    record_replay_action(&receiver_script, || ReplayAction::Outgoing { at_ns: replay_now_ns(), protocol: id.value(), peer: destination.value(), bytes: bytes.to_vec() });
                    receiver_trace.lock().unwrap().push((turmoil::elapsed(), format!("outgoing protocol={id:?} peer={destination:?} len={} hash={:?}", bytes.len(), ckb_hash::blake2b_256(&bytes))));
                    if id == SupportProtocols::Sync.protocol_id() {
                        sync_context.take_sent_messages();
                        receiver_trace.lock().unwrap().push((turmoil::elapsed(), "sync request sent".into()));
                    } else {
                        assert_eq!(id, SupportProtocols::RelayV3.protocol_id());
                        let sent = context.take_sent_messages();
                        assert_eq!(sent.len(), 1);
                        receiver_trace.lock().unwrap().push((turmoil::elapsed(), "request sent".into()));
                    }
                    write_frame(&mut writer, id, &bytes).await?;
                }
            }
        }
        reader_task.abort();
        let _ = reader_task.await;
        record_replay_action(&receiver_script, || ReplayAction::Disconnected { at_ns: replay_now_ns(), peer: peer.value() });
        relayer.disconnected(Arc::clone(&protocol), peer).await;
        sync.disconnected(Arc::clone(&sync_context) as _, peer).await;
        unregister_session(&sync_context, &context, peer);
        if fail_first_send {
            let first = PeerIndex::from(0);
            record_replay_action(&receiver_script, || ReplayAction::Disconnected { at_ns: replay_now_ns(), peer: first.value() });
            relayer.disconnected(Arc::clone(&protocol), first).await;
            sync.disconnected(Arc::clone(&sync_context) as _, first).await;
            unregister_session(&sync_context, &context, first);
        }
        receiver_trace
            .lock()
            .unwrap()
            .push((turmoil::elapsed(), "relay marked transaction known".into()));
        Ok(())
    });
    sim.client("sender", async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let mut socket = TcpStream::connect(("receiver", 1234)).await?;
        if hold_network {
            turmoil::hold("sender", "receiver");
        }
        if drive_sync {
            tokio::time::sleep(Duration::from_millis(1_200)).await;
        }
        write_frame(&mut socket, SupportProtocols::RelayV3.protocol_id(), &bytes).await?;
        if hold_network {
            tokio::time::sleep(Duration::from_millis(250)).await;
            turmoil::release("sender", "receiver");
        }
        let response = loop {
            let (id, response) = read_frame(&mut socket).await?;
            if id == SupportProtocols::Sync.protocol_id() {
                let message = packed::SyncMessageReader::from_slice(&response).unwrap();
                assert!(matches!(
                    message.to_enum(),
                    packed::SyncMessageUnionReader::GetHeaders(_)
                ));
                let headers = packed::SyncMessage::new_builder()
                    .set(packed::SendHeaders::new_builder().build())
                    .build()
                    .as_bytes();
                write_frame(&mut socket, id, &headers).await?;
            } else {
                assert_eq!(id, SupportProtocols::RelayV3.protocol_id());
                break response;
            }
        };
        assert_eq!(response.as_slice(), expected_request.as_ref());
        sender_trace
            .lock()
            .unwrap()
            .push((turmoil::elapsed(), "request received".into()));
        write_frame(
            &mut socket,
            SupportProtocols::RelayV3.protocol_id(),
            &transaction_reply,
        )
        .await?;
        Ok(())
    });
    let result = ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run());
    drop(sim);
    drop(chain_scope.lock().unwrap().take());
    result.unwrap();
    Arc::try_unwrap(trace).unwrap().into_inner().unwrap()
}
