//! Two real protocol stacks, including reconnection and persisted-node restart.

use super::super::helper;
use super::*;

fn trace_message_kind(id: ProtocolId, bytes: &[u8]) -> String {
    if id == SupportProtocols::Sync.protocol_id() {
        packed::SyncMessageReader::from_compatible_slice(bytes)
            .map(|message| message.to_enum().item_name().to_owned())
            .unwrap_or_else(|_| "invalid".into())
    } else if id == SupportProtocols::RelayV3.protocol_id() {
        packed::RelayMessageReader::from_compatible_slice(bytes)
            .map(|message| {
                let message = message.to_enum();
                match message {
                    packed::RelayMessageUnionReader::RelayTransactionHashes(reader) => {
                        format!("{} count={}", message.item_name(), reader.tx_hashes().len())
                    }
                    packed::RelayMessageUnionReader::GetRelayTransactions(reader) => {
                        format!("{} count={}", message.item_name(), reader.tx_hashes().len())
                    }
                    packed::RelayMessageUnionReader::RelayTransactions(reader) => format!(
                        "{} count={}",
                        message.item_name(),
                        reader.transactions().len()
                    ),
                    _ => message.item_name().to_owned(),
                }
            })
            .unwrap_or_else(|_| "invalid".into())
    } else {
        "unknown".into()
    }
}

struct FramedConnection {
    writer: tokio::io::WriteHalf<TcpStream>,
    incoming: tokio::sync::mpsc::Receiver<std::io::Result<(ProtocolId, Vec<u8>)>>,
    reader: tokio::task::JoinHandle<()>,
}

impl FramedConnection {
    fn new(socket: TcpStream) -> Self {
        let (mut reader, writer) = tokio::io::split(socket);
        let (inbound, incoming) = tokio::sync::mpsc::channel(64);
        let reader = tokio::spawn(async move {
            loop {
                let frame = read_frame(&mut reader).await;
                let failed = frame.is_err();
                if inbound.send(frame).await.is_err() || failed {
                    break;
                }
            }
        });
        Self {
            writer,
            incoming,
            reader,
        }
    }

    async fn close(self) {
        self.reader.abort();
        let _ = self.reader.await;
    }
}

enum SimulatedReconnect {
    Listen(TcpListener),
    Dial,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SimulatedSessionEvent {
    Idle,
    Disconnect,
    Reconnect,
}

struct SyncNodeConfig {
    consensus: ckb_chain_spec::consensus::Consensus,
    network: ckb_network::NetworkController,
    blocks: Vec<ckb_types::core::BlockView>,
    expected_tip: packed::Byte32,
    observe_tip: bool,
    relay_at_parent: Option<packed::Byte32>,
    finished: tokio::sync::watch::Sender<bool>,
    stopped: tokio::sync::watch::Receiver<bool>,
    scope: Arc<Mutex<Option<ckb_chain::ChainServiceScope>>>,
    drop_block: bool,
    dropped: Arc<AtomicBool>,
    dropped_hash: Arc<Mutex<Option<packed::Byte32>>>,
    block_requests: Arc<AtomicUsize>,
    relay_messages: Arc<AtomicUsize>,
    transaction: Option<ckb_types::core::TransactionView>,
    extra_transaction: Option<ckb_types::core::TransactionView>,
    chain_ready: tokio::sync::watch::Sender<bool>,
    chain_notification: tokio::sync::watch::Receiver<bool>,
    disconnected: Arc<AtomicBool>,
    database_dir: Option<std::path::PathBuf>,
    initial_tip: Option<packed::Byte32>,
    trace: Option<Arc<Mutex<Vec<String>>>>,
    start_barrier: Option<Arc<tokio::sync::Barrier>>,
    hold_completion: bool,
    drop_relay_request: bool,
    session_events: Option<(
        tokio::sync::watch::Receiver<SimulatedSessionEvent>,
        tokio::sync::mpsc::UnboundedSender<()>,
    )>,
    reconnect_transport: Option<SimulatedReconnect>,
    reannounce_after_reconnect: bool,
    controlled_blocks: bool,
    controlled_tx_pool: bool,
}

// A blocking task inhibits Tokio's paused clock auto-advance while the host
// keeps servicing the pool. Bound the actual receive, not just the join handle.
async fn await_verification(
    timeout: Duration,
    submit: impl FnOnce(ckb_chain::VerifyCallback) + Send + 'static,
) -> std::io::Result<ckb_chain::VerifyResult> {
    tokio::task::spawn_blocking(move || {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        submit(Box::new(move |result| {
            // A late callback can outlive the test's real-time deadline.
            let _ = tx.send(result);
        }));
        rx.recv_timeout(timeout).map_err(|err| {
            use std::sync::mpsc::RecvTimeoutError;
            let kind = match err {
                RecvTimeoutError::Timeout => std::io::ErrorKind::TimedOut,
                RecvTimeoutError::Disconnected => std::io::ErrorKind::BrokenPipe,
            };
            std::io::Error::new(kind, format!("controlled block verification: {err}"))
        })
    })
    .await
    .map_err(std::io::Error::other)?
}

#[test]
fn controlled_verification_services_the_host_without_advancing_time() {
    let mut sim = turmoil::Builder::new().rng_seed(7).build();
    sim.client("host", async {
        let start = tokio::time::Instant::now();
        let (send, receive) = tokio::sync::oneshot::channel::<ckb_chain::VerifyCallback>();
        tokio::spawn(async move {
            let callback = receive.await.unwrap();
            callback(Ok(true));
        });
        let result = await_verification(Duration::from_secs(5), move |callback| {
            assert!(send.send(callback).is_ok());
        })
        .await?;
        assert!(result.unwrap());
        assert_eq!(start, tokio::time::Instant::now());
        Ok(())
    });
    sim.run().unwrap();
}

#[tokio::test]
async fn controlled_verification_distinguishes_late_and_dropped_callbacks() {
    let (send, receive) = tokio::sync::oneshot::channel();
    let late = await_verification(Duration::ZERO, move |callback| {
        assert!(send.send(callback).is_ok());
    })
    .await
    .unwrap_err();
    assert_eq!(late.kind(), std::io::ErrorKind::TimedOut);
    let callback = receive.await.unwrap();
    callback(Ok(false));

    let dropped = await_verification(Duration::from_secs(5), drop)
        .await
        .unwrap_err();
    assert_eq!(dropped.kind(), std::io::ErrorKind::BrokenPipe);
}

async fn drive_real_sync_node(socket: TcpStream, config: SyncNodeConfig) -> std::io::Result<()> {
    let SyncNodeConfig {
        consensus,
        network,
        blocks,
        expected_tip,
        observe_tip,
        relay_at_parent,
        finished,
        mut stopped,
        scope,
        drop_block,
        dropped,
        dropped_hash,
        block_requests,
        relay_messages,
        transaction,
        extra_transaction,
        chain_ready,
        mut chain_notification,
        disconnected,
        database_dir,
        initial_tip,
        trace,
        start_barrier,
        hold_completion,
        drop_relay_request,
        mut session_events,
        mut reconnect_transport,
        reannounce_after_reconnect,
        controlled_blocks,
        controlled_tx_pool,
    } = config;
    let node = if observe_tip { "follower" } else { "leader" };
    let record = |event: &dyn Fn() -> String| {
        if let Some(trace) = &trace {
            let line = format!("{} {node} {}", replay_now_ns(), event());
            progress(|| line.clone());
            trace.lock().unwrap().push(line);
        }
    };
    let handle = ckb_async_runtime::Handle::new(tokio::runtime::Handle::current(), None);
    let builder = if let Some(path) = &database_dir {
        let db = ckb_app_config::DBConfig {
            path: path.clone(),
            ..Default::default()
        };
        ckb_shared::SharedBuilder::new("ckb", path, &db, None, handle, consensus).unwrap()
    } else {
        ckb_shared::SharedBuilder::with_temp_db_and_handle(handle).consensus(consensus)
    };
    let (shared, mut pack) = builder.build().unwrap();
    if let Some(expected) = initial_tip {
        assert_eq!(shared.snapshot().tip_header().hash(), expected);
    }
    let chain = ckb_chain::ChainServiceScope::new(pack.take_chain_services_builder());
    let controller = chain.chain_controller().clone();
    *scope.lock().unwrap() = Some(chain);
    if !controlled_blocks || controlled_tx_pool {
        pack.take_tx_pool_builder().start(network);
    } else {
        assert!(
            transaction.is_none() && extra_transaction.is_none(),
            "controlled chain fixture does not run a transaction pool"
        );
    }
    for block in blocks {
        let controller = controller.clone();
        tokio::task::spawn_blocking(move || {
            controller.blocking_process_block_with_switch(
                Arc::new(block),
                ckb_verification_traits::Switch::DISABLE_ALL,
            )
        })
        .await
        .unwrap()
        .unwrap();
    }
    if let Some(barrier) = start_barrier {
        barrier.wait().await;
    }
    let shared = Arc::new(crate::SyncShared::new(
        shared,
        Default::default(),
        pack.take_relay_tx_receiver(),
    ));
    shared.state().use_simulation_clock();
    if controlled_blocks {
        shared.use_controlled_block_processing();
    }
    shared
        .state()
        .write_inflight_blocks()
        .use_simulation_time(1_000);
    let mut sync = crate::synchronizer::Synchronizer::new(controller.clone(), Arc::clone(&shared));
    sync.inline_blocking_for_simulation();
    let mut relay = crate::Relayer::new(controller.clone(), Arc::clone(&shared));
    let (outbound, mut outgoing) = tokio::sync::mpsc::channel(64);
    let sync_context = Arc::new(MockProtocolContext::with_outbound(
        SupportProtocols::Sync,
        outbound.clone(),
    ));
    let relay_context = Arc::new(MockProtocolContext::with_outbound(
        SupportProtocols::RelayV3,
        outbound,
    ));
    let sync_protocol: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&sync_context) as _;
    let relay_protocol: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&relay_context) as _;
    let mut peer = PeerIndex::from(0);
    let mut session_connected = true;
    register_session(&sync_context, &relay_context, peer, "3");
    sync.init(Arc::clone(&sync_protocol)).await;
    if !controlled_blocks || controlled_tx_pool {
        relay.init(Arc::clone(&relay_protocol)).await;
    }
    record(&|| "connected".into());
    sync.connected(Arc::clone(&sync_protocol), peer, "3").await;
    relay
        .connected(Arc::clone(&relay_protocol), peer, "3")
        .await;
    let mut timers = SimulationTimers::default();
    timers.update(&sync_context);
    timers.update(&relay_context);
    let mut connection = Some(FramedConnection::new(socket));
    let mut transaction_sent = false;
    let mut transaction_observed = false;
    let mut transaction_retained = false;
    let expected_hashes: std::collections::HashSet<_> = transaction
        .iter()
        .chain(&extra_transaction)
        .map(|tx| tx.hash())
        .collect();
    let mut dropped_at = None;
    let mut chain_synchronized = false;
    let mut held_tip = None;
    let mut announced_during_download = false;
    let mut rejects = shared
        .shared()
        .notify_controller()
        .subscribe_reject_transaction("dst-test")
        .await;
    let result = async {
    loop {
        tokio::select! {
            biased;
            _ = stopped.changed() => break,
            event = async {
                match &mut session_events {
                    Some((receiver, _)) => receiver.changed().await.ok().map(|_| *receiver.borrow()),
                    None => std::future::pending().await,
                }
            } => {
                match event {
                    Some(SimulatedSessionEvent::Disconnect) if session_connected => {
                        connection.take().expect("connected stream").close().await;
                        record(&|| "transport-disconnected".into());
                        record(&|| format!("session-disconnected peer={}", peer.value()));
                        relay.disconnected(Arc::clone(&relay_protocol), peer).await;
                        sync.disconnected(Arc::clone(&sync_protocol), peer).await;
                        unregister_session(&sync_context, &relay_context, peer);
                        session_connected = false;
                    }
                    Some(SimulatedSessionEvent::Reconnect) if !session_connected => {
                        let socket = match reconnect_transport.as_mut().expect("reconnect transport") {
                            SimulatedReconnect::Listen(listener) => listener.accept().await?.0,
                            SimulatedReconnect::Dial => TcpStream::connect(("leader", 2345)).await?,
                        };
                        connection = Some(FramedConnection::new(socket));
                        record(&|| "transport-reconnected".into());
                        peer = PeerIndex::from(1);
                        register_session(&sync_context, &relay_context, peer, "3");
                        record(&|| format!("session-reconnected peer={}", peer.value()));
                        sync.connected(Arc::clone(&sync_protocol), peer, "3").await;
                        relay.connected(Arc::clone(&relay_protocol), peer, "3").await;
                        session_connected = true;
                        if reannounce_after_reconnect {
                            let hash = transaction.as_ref().expect("transaction to reannounce").hash();
                            let mut hashes = vec![hash];
                            if let Some(extra) = &extra_transaction {
                                hashes.push(extra.hash());
                            }
                            let announcement = packed::RelayMessage::new_builder()
                                .set(packed::RelayTransactionHashes::new_builder().tx_hashes(hashes).build())
                                .build();
                            record(&|| "fault reannounce-transaction".into());
                            relay_context.send_message_to(peer, announcement.as_bytes()).unwrap();
                        }
                    }
                    None => { session_events = None; continue; }
                    _ => return Err(std::io::Error::other("invalid simulated session event")),
                }
                session_events.as_ref().unwrap().1.send(()).unwrap();
            }
            Some((_, reason)) = rejects.recv() => { panic!("transaction rejected: {reason:?}"); },
            _ = chain_notification.changed(), if !observe_tip && transaction.is_some() && !transaction_sent => {
                let pool = shared.shared().tx_pool_controller();
                let first = transaction.clone().unwrap();
                if let Some(second) = extra_transaction.clone() {
                    // Concurrent verification can reverse the announcement order.
                    // Finish both local submissions in order before the Relay tick.
                    let pool = pool.clone();
                    tokio::task::spawn_blocking(move || {
                        for tx in [first, second] {
                            pool.submit_local_tx(tx).unwrap().unwrap();
                        }
                    }).await?;
                } else {
                    pool.notify_local_txs(vec![first]).unwrap();
                }
                transaction_sent = true;
            }
            frame = async {
                match &mut connection {
                    Some(connection) => connection.incoming.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                let (id, bytes) = frame.expect("reader stopped")?;
                if !session_connected { return Err(std::io::Error::other("frame arrived while disconnected")); }
                record(&|| format!("incoming protocol={} kind={} len={} hash={:?}", id.value(), trace_message_kind(id, &bytes), bytes.len(), ckb_hash::blake2b_256(&bytes)));
                if id == SupportProtocols::Sync.protocol_id() {
                    // Delay only the final Sync response. Relay and timers stay live.
                    if relay_at_parent.is_some()
                        && let packed::SyncMessageUnionReader::SendBlock(block) = packed::SyncMessageReader::from_compatible_slice(&bytes).unwrap().to_enum()
                        && block.block().calc_header_hash() == expected_tip {
                        assert!(held_tip.replace(bytes).is_none(), "duplicate tip response");
                        record(&|| "hold final block".into());
                    } else {
                        sync.received(Arc::clone(&sync_protocol), peer, bytes.into()).await;
                    }
                    if controlled_blocks {
                        while let Some(remote) = shared.take_ready_controlled_block() {
                            let started = tokio::time::Instant::now();
                            let block = Arc::clone(&remote.block);
                            let chain = controller.clone();
                            let result = await_verification(Duration::from_secs(10), move |verify_callback| {
                                chain.asynchronous_process_remote_block(ckb_chain::RemoteBlock { block, verify_callback });
                            }).await?;
                            if tokio::time::Instant::now() != started {
                                return Err(std::io::Error::other("virtual time advanced during controlled chain processing"));
                            }
                            record(&|| format!("chain-processed number={} hash={} result={result:?}", remote.block.number(), remote.block.hash()));
                            (remote.verify_callback)(result);
                        }
                        if shared.controlled_block_count() > 0 {
                            record(&|| format!("chain-pending count={}", shared.controlled_block_count()));
                        }
                    }
                    let bans = sync_context.take_bans();
                    assert!(bans.is_empty(), "sync rejected message: {bans:?}");
                } else if id == SupportProtocols::RelayV3.protocol_id() {
                    relay.received(Arc::clone(&relay_protocol), peer, bytes.into()).await;
                    let bans = relay_context.take_bans();
                    assert!(bans.is_empty(), "relay rejected message: {bans:?}");
                } else {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "unknown protocol"));
                }
            }
            _ = tokio::time::sleep_until(timers.next_deadline().expect("node timers")) => {
                let (id, token) = timers.pop_due().expect("due timer");
                record(&|| format!("timer protocol={} token={token}", id.value()));
                if id == SupportProtocols::Sync.protocol_id() {
                    sync.notify(Arc::clone(&sync_protocol), token).await;
                    timers.schedule((id, token));
                    timers.update(&sync_context);
                } else {
                    relay.notify(Arc::clone(&relay_protocol), token).await;
                    timers.schedule((id, token));
                    timers.update(&relay_context);
                }
            }
            message = outgoing.recv() => {
                let (id, target, bytes) = message.expect("node outbound closed");
                if !session_connected { return Err(std::io::Error::other("output while disconnected")); }
                record(&|| format!("outgoing protocol={} kind={} len={} hash={:?}", id.value(), trace_message_kind(id, &bytes), bytes.len(), ckb_hash::blake2b_256(&bytes)));
                assert_eq!(target, peer);
                if id == SupportProtocols::Sync.protocol_id() {
                    sync_context.take_sent_messages();
                    let message = packed::SyncMessageReader::from_compatible_slice(&bytes).unwrap();
                    match message.to_enum() {
                        packed::SyncMessageUnionReader::GetBlocks(request) => {
                            if let Some(hash) = dropped_hash.lock().unwrap().as_ref()
                                && request.block_hashes().iter().any(|item| item.to_entity() == *hash) {
                                block_requests.fetch_add(1, Ordering::AcqRel);
                            }
                        }
                        packed::SyncMessageUnionReader::SendBlock(block) if drop_block && !dropped.swap(true, Ordering::AcqRel) => {
                            *dropped_hash.lock().unwrap() = Some(block.block().calc_header_hash());
                            record(&|| format!("fault drop-block hash={}", block.block().calc_header_hash()));
                            continue;
                        }
                        _ => {}
                    }
                } else if id == SupportProtocols::RelayV3.protocol_id() {
                    relay_context.take_sent_messages();
                    let message = packed::RelayMessageReader::from_compatible_slice(&bytes).unwrap();
                    let bit = match message.to_enum() {
                        packed::RelayMessageUnionReader::RelayTransactionHashes(_) => 1,
                        packed::RelayMessageUnionReader::GetRelayTransactions(request) => {
                            if drop_relay_request {
                                let hashes: std::collections::HashSet<_> =
                                    request.tx_hashes().iter().map(|h| h.to_entity()).collect();
                                assert_eq!(request.tx_hashes().len(), expected_hashes.len());
                                assert_eq!(hashes, expected_hashes);
                                let pending = shared.state().unknown_tx_hashes();
                                for hash in &hashes {
                                    let owner = pending.get_priority(hash).and_then(|p| p.requesting_peer());
                                    assert_eq!(owner, Some(peer), "wrong request owner for {hash}");
                                }
                            }
                            2
                        },
                        packed::RelayMessageUnionReader::RelayTransactions(_) => 4,
                        _ => 0,
                    };
                    relay_messages.fetch_or(bit, Ordering::AcqRel);
                    if drop_relay_request && bit == 2 && !dropped.swap(true, Ordering::AcqRel) {
                        if reconnect_transport.is_none() {
                            dropped_at = Some(turmoil::elapsed());
                        }
                        record(&|| "fault drop-get-relay-transactions".into());
                        continue;
                    }
                }
                write_frame(&mut connection.as_mut().expect("connected stream").writer, id, &bytes).await?;
            }
        }
        if let Some(start) = dropped_at {
            let remaining = {
                let pending = shared.state().unknown_tx_hashes();
                expected_hashes.iter().filter(|hash| pending.get_priority(*hash).is_some()).count()
            };
            if turmoil::elapsed() - start <= ckb_constant::sync::RETRY_ASK_TX_TIMEOUT_INCREASE {
                assert_eq!(remaining, expected_hashes.len(), "request expired early");
            } else if remaining == 0 {
                record(&|| "transaction-request-expired".into());
                dropped_at = None;
            }
        }
        if let Some(parent) = &relay_at_parent
            && held_tip.is_some() && &shared.active_chain().tip_header().hash() == parent {
            let key = (shared.active_chain().tip_header().number() + 1, expected_tip.clone()).into();
            assert_eq!(shared.state().read_inflight_blocks().inflight_state_by_block(&key).unwrap().peer, peer);
            if !announced_during_download {
                chain_ready.send(true).unwrap();
                announced_during_download = true;
            }
            let fetched = shared.shared().tx_pool_controller().fetch_txs_with_cycles(expected_hashes.clone()).await.unwrap();
            if !fetched.is_empty() {
                assert_eq!(fetched.len(), 1);
                assert!(expected_hashes.contains(&fetched[0].0.hash()));
                assert_eq!(&shared.active_chain().tip_header().hash(), parent);
                record(&|| "transaction verified with tip in flight".into());
                sync.received(Arc::clone(&sync_protocol), peer, held_tip.take().unwrap().into()).await;
            }
        }
        if observe_tip && shared.active_chain().tip_header().hash() == expected_tip {
            if !chain_synchronized {
                record(&|| format!("tip {}", expected_tip));
                if relay_at_parent.is_some() {
                    assert!(announced_during_download && held_tip.is_none());
                    assert_eq!(shared.state().read_inflight_blocks().total_inflight_count(), 0);
                } else {
                    chain_ready.send(true).unwrap();
                }
                chain_synchronized = true;
            }
            let transaction_received = if transaction.is_some() {
                shared.shared().tx_pool_controller().fetch_txs_with_cycles(expected_hashes.clone())
                    .await.unwrap().len() == expected_hashes.len()
            } else {
                true
            };
            if transaction_received && transaction.is_some() && !transaction_observed {
                record(&|| "transaction-verified".into());
                transaction_observed = true;
            }
            if transaction_received && transaction.is_some() && peer == PeerIndex::from(1) && !transaction_retained {
                record(&|| "transaction-retained-after-reconnect".into());
                transaction_retained = true;
            }
            if transaction_received && !hold_completion {
                let bans = sync_context.take_bans();
                assert!(bans.is_empty(), "sync unexpectedly banned peer: {bans:?}");
                finished.send(true).unwrap();
                break;
            }
        }
    }
    Ok::<(), std::io::Error>(())
    }.await;
    if result.is_ok() && drop_relay_request {
        let recovered = reconnect_transport.is_some();
        let fetched = shared
            .shared()
            .tx_pool_controller()
            .fetch_txs_with_cycles(expected_hashes.clone())
            .await
            .expect("query follower transaction pool");
        for hash in &expected_hashes {
            assert_eq!(
                fetched.iter().any(|(tx, _)| &tx.hash() == hash),
                recovered,
                "pool state for {hash}"
            );
            assert_eq!(
                shared.state().already_known_tx(hash),
                recovered,
                "known state for {hash}"
            );
            assert!(
                shared
                    .state()
                    .unknown_tx_hashes()
                    .get_priority(hash)
                    .is_none(),
                "still queued: {hash}"
            );
        }
    }
    if let Some(connection) = connection.take() {
        connection.close().await;
    }
    if session_connected {
        record(&|| "disconnected".into());
        relay.disconnected(relay_protocol, peer).await;
        sync.disconnected(sync_protocol, peer).await;
        unregister_session(&sync_context, &relay_context, peer);
    }
    assert!(sync_context.connected_peers().is_empty());
    assert!(relay_context.connected_peers().is_empty());
    assert!(!shared.state().peers().state.contains_key(&peer));
    if controlled_blocks && result.is_ok() && observe_tip {
        assert_eq!(
            shared.controlled_block_count(),
            0,
            "unprocessed controlled blocks"
        );
    }
    disconnected.store(true, Ordering::Release);
    result
}

pub(super) fn check_invalid_protocol_cleanup() {
    let (_runtime, _fixture_chain, fixture_relayer, _) =
        build_fixture_chain(ckb_systemtime::unix_time_as_millis());
    let consensus = fixture_relayer.shared().consensus().clone();
    let network = helper::dummy_network(fixture_relayer.shared().shared());
    let scope = Arc::new(Mutex::new(None));
    let node_scope = Arc::clone(&scope);
    let disconnected = Arc::new(AtomicBool::new(false));
    let node_disconnected = Arc::clone(&disconnected);
    let (finished, stopped) = tokio::sync::watch::channel(false);
    let (chain_ready, chain_notification) = tokio::sync::watch::channel(false);
    let mut sim = turmoil::Builder::new().rng_seed(7).build();
    sim.client("node", async move {
        let listener = TcpListener::bind("0.0.0.0:2345").await?;
        let (socket, _) = listener.accept().await?;
        let result = drive_real_sync_node(
            socket,
            SyncNodeConfig {
                relay_at_parent: None,
                consensus,
                network,
                blocks: Vec::new(),
                expected_tip: packed::Byte32::zero(),
                observe_tip: false,
                finished,
                stopped,
                scope: node_scope,
                drop_block: false,
                dropped: Arc::new(AtomicBool::new(false)),
                dropped_hash: Arc::new(Mutex::new(None)),
                block_requests: Arc::new(AtomicUsize::new(0)),
                relay_messages: Arc::new(AtomicUsize::new(0)),
                transaction: None,
                extra_transaction: None,
                chain_ready,
                chain_notification,
                disconnected: node_disconnected,
                database_dir: None,
                initial_tip: None,
                trace: None,
                start_barrier: None,
                hold_completion: false,
                drop_relay_request: false,
                session_events: None,
                reconnect_transport: None,
                reannounce_after_reconnect: false,
                controlled_blocks: false,
                controlled_tx_pool: false,
            },
        )
        .await;
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::InvalidData);
        Ok(())
    });
    sim.client("peer", async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let mut socket = TcpStream::connect(("node", 2345)).await?;
        write_frame(&mut socket, ProtocolId::new(u32::MAX as usize), &[1]).await?;
        Ok(())
    });
    let result = ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run());
    drop(sim);
    drop(scope.lock().unwrap().take());
    result.unwrap();
    assert!(disconnected.load(Ordering::Acquire));
}

// Both nodes begin with the same immutable chain fixture. The startup barrier
// keeps real database initialization outside the timed protocol exchange.
pub(super) fn run_seeded_two_nodes(
    seed: u64,
    relay_tx: bool,
    hold_link: bool,
    drop_request: bool,
    batch: bool,
    reconnect: bool,
) -> Vec<String> {
    use ckb_store::ChainStore;
    progress(|| {
        format!(
            "seed={seed} relay={relay_tx} hold={hold_link} drop={drop_request} batch={batch} reconnect={reconnect}"
        )
    });
    let (_runtime, fixture_chain, fixture_relayer, always_success) =
        build_fixture_chain(REPLAY_EPOCH_MS);
    let height = if relay_tx {
        fixture_relayer
            .shared()
            .consensus()
            .finalization_delay_length()
            + if batch { 2 } else { 1 }
    } else {
        3
    };
    crate::tests::util::generate_blocks(
        fixture_relayer.shared().shared(),
        fixture_chain.chain_controller(),
        height,
    );
    let transaction =
        relay_tx.then(|| helper::new_transaction(&fixture_relayer, 0, &always_success));
    let extra_transaction = if batch {
        let store = fixture_relayer.shared().store();
        let previous = store
            .get_block(&store.get_block_hash(height - 1).unwrap())
            .unwrap();
        let input = ckb_types::packed::CellInput::new(
            previous.transactions()[0].output_pts()[0].clone(),
            0,
        );
        Some(
            transaction
                .as_ref()
                .unwrap()
                .as_advanced_builder()
                .set_inputs(vec![input])
                .build(),
        )
    } else {
        None
    };
    let blocks: Vec<_> = (1..=height)
        .map(|number| {
            let store = fixture_relayer.shared().store();
            store
                .get_block(&store.get_block_hash(number).unwrap())
                .unwrap()
        })
        .collect();
    let tip = blocks.last().unwrap().hash();
    let consensus = fixture_relayer.shared().consensus().clone();
    let network = helper::dummy_network(fixture_relayer.shared().shared());
    let leader_scope = Arc::new(Mutex::new(None));
    let follower_scope = Arc::new(Mutex::new(None));
    let trace = Arc::new(Mutex::new(Vec::new()));
    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let (chain_ready, chain_notification) = tokio::sync::watch::channel(false);
    let dropped = Arc::new(AtomicBool::new(false));
    let dropped_hash = Arc::new(Mutex::new(None));
    let block_requests = Arc::new(AtomicUsize::new(0));
    let relay_messages = Arc::new(AtomicUsize::new(0));
    let leader_disconnected = Arc::new(AtomicBool::new(false));
    let follower_disconnected = Arc::new(AtomicBool::new(false));
    let config = |observe_tip, scope, disconnected| SyncNodeConfig {
        relay_at_parent: None,
        consensus: consensus.clone(),
        network: network.clone(),
        blocks: blocks.clone(),
        expected_tip: tip.clone(),
        observe_tip,
        finished: stop.clone(),
        stopped: stopped.clone(),
        scope,
        drop_block: false,
        dropped: Arc::clone(&dropped),
        dropped_hash: Arc::clone(&dropped_hash),
        block_requests: Arc::clone(&block_requests),
        relay_messages: Arc::clone(&relay_messages),
        transaction: transaction.clone(),
        extra_transaction: extra_transaction.clone(),
        chain_ready: chain_ready.clone(),
        chain_notification: chain_notification.clone(),
        disconnected,
        database_dir: None,
        initial_tip: None,
        trace: Some(Arc::clone(&trace)),
        start_barrier: Some(Arc::clone(&barrier)),
        hold_completion: true,
        drop_relay_request: drop_request && observe_tip,
        session_events: None,
        reconnect_transport: None,
        reannounce_after_reconnect: drop_request && reconnect && !observe_tip,
        controlled_blocks: false,
        controlled_tx_pool: false,
    };
    let mut leader = config(
        false,
        Arc::clone(&leader_scope),
        Arc::clone(&leader_disconnected),
    );
    let mut follower = config(
        true,
        Arc::clone(&follower_scope),
        Arc::clone(&follower_disconnected),
    );
    let (session_sender, session_receiver) =
        tokio::sync::watch::channel(SimulatedSessionEvent::Idle);
    let (ack_sender, mut acknowledgements) = tokio::sync::mpsc::unbounded_channel();
    if reconnect {
        leader.session_events = Some((session_receiver.clone(), ack_sender.clone()));
        follower.session_events = Some((session_receiver, ack_sender));
    }
    let control_barrier = Arc::clone(&barrier);
    let control_trace = Arc::clone(&trace);
    let mut sim = turmoil::Builder::new()
        .rng_seed(seed)
        .epoch(std::time::UNIX_EPOCH + Duration::from_millis(REPLAY_EPOCH_MS))
        .simulation_duration(Duration::from_secs(if drop_request { 45 } else { 10 }))
        .build();
    sim.client("leader", async move {
        let listener = TcpListener::bind("0.0.0.0:2345").await?;
        let (socket, _) = listener.accept().await?;
        if reconnect {
            leader.reconnect_transport = Some(SimulatedReconnect::Listen(listener));
        }
        drive_real_sync_node(socket, leader).await?;
        Ok(())
    });
    sim.client("follower", async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let socket = TcpStream::connect(("leader", 2345)).await?;
        if reconnect {
            follower.reconnect_transport = Some(SimulatedReconnect::Dial);
        }
        drive_real_sync_node(socket, follower).await?;
        Ok(())
    });
    sim.client("control", async move {
        control_barrier.wait().await;
        if hold_link {
            turmoil::hold("leader", "follower");
            control_trace
                .lock()
                .unwrap()
                .push(format!("{} fault hold", replay_now_ns()));
            tokio::time::sleep(Duration::from_secs(2)).await;
            control_trace
                .lock()
                .unwrap()
                .push(format!("{} fault release", replay_now_ns()));
            turmoil::release("leader", "follower");
        }
        if reconnect {
            tokio::time::sleep(Duration::from_secs(3)).await;
            session_sender
                .send(SimulatedSessionEvent::Disconnect)
                .unwrap();
            acknowledgements.recv().await.unwrap();
            acknowledgements.recv().await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
            session_sender
                .send(SimulatedSessionEvent::Reconnect)
                .unwrap();
            acknowledgements.recv().await.unwrap();
            acknowledgements.recv().await.unwrap();
        }
        tokio::time::sleep(Duration::from_secs(if drop_request { 34 } else { 4 })).await;
        progress(|| format!("{} stopping both nodes", replay_now_ns()));
        stop.send(true).unwrap();
        Ok(())
    });
    let result = ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run());
    progress(|| "shutting down simulated hosts".into());
    drop(sim);
    drop(leader_scope.lock().unwrap().take());
    drop(follower_scope.lock().unwrap().take());
    result.unwrap();
    assert!(leader_disconnected.load(Ordering::Acquire));
    assert!(follower_disconnected.load(Ordering::Acquire));
    if relay_tx && !drop_request {
        assert_eq!(
            relay_messages.load(Ordering::Acquire) & 7,
            7,
            "missing Relay transaction exchange"
        );
    }
    if drop_request {
        assert!(
            dropped.load(Ordering::Acquire),
            "transaction request was not dropped"
        );
    }
    trace.lock().unwrap().clone()
}

pub(super) enum RelayTiming {
    Disabled,
    DuringDownload,
    AfterTip,
}

pub(super) fn run_two_nodes(
    drop_block: bool,
    timing: RelayTiming,
    hold_link: bool,
    persist: bool,
    seed: u64,
) {
    use ckb_store::ChainStore;
    let relay_tx = !matches!(timing, RelayTiming::Disabled);
    progress(|| {
        format!("seed={seed} relay={relay_tx} hold={hold_link} drop={drop_block} persist={persist}")
    });
    let trace_path = std::env::var_os("CKB_DST_TWO_NODE_TRACE");
    let controlled_blocks = std::env::var("CKB_DST_CONTROLLED_BLOCKS").as_deref() == Ok("1");
    let controlled_tx_pool = std::env::var("CKB_DST_CONTROLLED_TX_POOL").as_deref() == Ok("1");
    assert!(
        !controlled_blocks || trace_path.is_some(),
        "controlled block fixture needs fixed epoch"
    );
    assert!(
        !controlled_tx_pool || controlled_blocks,
        "controlled pool requires controlled blocks"
    );
    assert!(
        !controlled_blocks || controlled_tx_pool || !relay_tx,
        "controlled block fixture needs a transaction pool for relay"
    );
    let trace = trace_path
        .as_ref()
        .map(|_| Arc::new(Mutex::new(Vec::new())));
    let leader_trace = trace.clone();
    let follower_trace = trace.clone();
    let (_runtime, fixture_chain, fixture_relayer, always_success) =
        build_fixture_chain(if trace.is_some() {
            REPLAY_EPOCH_MS
        } else {
            ckb_systemtime::unix_time_as_millis()
        });
    let height = if relay_tx {
        fixture_relayer
            .shared()
            .consensus()
            .finalization_delay_length()
            + 1
    } else {
        3
    };
    crate::tests::util::generate_blocks(
        fixture_relayer.shared().shared(),
        fixture_chain.chain_controller(),
        height,
    );
    let transaction =
        relay_tx.then(|| helper::new_transaction(&fixture_relayer, 0, &always_success));
    let relay_at_parent = if matches!(timing, RelayTiming::DuringDownload) {
        assert!(!controlled_blocks);
        let parent = fixture_relayer.shared().active_chain().tip_header().hash();
        crate::tests::util::generate_blocks(
            fixture_relayer.shared().shared(),
            fixture_chain.chain_controller(),
            height + 1,
        );
        Some(parent)
    } else {
        None
    };
    let height = height + u64::from(relay_at_parent.is_some());
    let consensus = fixture_relayer.shared().consensus().clone();
    let verify_consensus = consensus.clone();
    let blocks: Vec<_> = (1..=height)
        .map(|number| {
            let hash = fixture_relayer
                .shared()
                .store()
                .get_block_hash(number)
                .unwrap();
            fixture_relayer.shared().store().get_block(&hash).unwrap()
        })
        .collect();
    let expected_tip = blocks.last().unwrap().hash();
    let verify_tip = expected_tip.clone();
    let leader_transaction = transaction.clone();
    let leader_network = helper::dummy_network(fixture_relayer.shared().shared());
    let restart_network = leader_network.clone();
    let follower_network = leader_network.clone();
    let database_dir = persist.then(|| tempfile::tempdir().unwrap());
    let follower_database = database_dir.as_ref().map(|dir| dir.path().join("db"));
    let leader_consensus = consensus.clone();
    let leader_tip = expected_tip.clone();
    let leader_scope = Arc::new(Mutex::new(None));
    let follower_scope = Arc::new(Mutex::new(None));
    let leader_slot = Arc::clone(&leader_scope);
    let follower_slot = Arc::clone(&follower_scope);
    let (finished, stopped) = tokio::sync::watch::channel(false);
    let (chain_ready, chain_notification) = tokio::sync::watch::channel(false);
    let leader_chain_ready = chain_ready.clone();
    let leader_chain_notification = chain_notification.clone();
    let observer = stopped.clone();
    let fault_observer = stopped.clone();
    let leader_finished = finished.clone();
    let leader_stopped = stopped.clone();
    let dropped = Arc::new(AtomicBool::new(false));
    let dropped_hash = Arc::new(Mutex::new(None));
    let block_requests = Arc::new(AtomicUsize::new(0));
    let relay_messages = Arc::new(AtomicUsize::new(0));
    let leader_disconnected = Arc::new(AtomicBool::new(false));
    let follower_disconnected = Arc::new(AtomicBool::new(false));
    let leader_disconnected_flag = Arc::clone(&leader_disconnected);
    let follower_disconnected_flag = Arc::clone(&follower_disconnected);
    let leader_dropped = Arc::clone(&dropped);
    let follower_dropped = Arc::clone(&dropped);
    let leader_dropped_hash = Arc::clone(&dropped_hash);
    let follower_dropped_hash = Arc::clone(&dropped_hash);
    let leader_requests = Arc::clone(&block_requests);
    let follower_requests = Arc::clone(&block_requests);
    let leader_relay_messages = Arc::clone(&relay_messages);
    let follower_relay_messages = Arc::clone(&relay_messages);
    let mut builder = turmoil::Builder::new();
    builder
        .rng_seed(seed)
        .simulation_duration(Duration::from_secs(80));
    if trace.is_some() {
        builder.epoch(std::time::UNIX_EPOCH + Duration::from_millis(REPLAY_EPOCH_MS));
    }
    let mut sim = builder.build();
    if hold_link {
        sim.client("fault", async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            turmoil::hold("leader", "follower");
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert!(
                !*fault_observer.borrow(),
                "sync completed while its link was held"
            );
            turmoil::release("leader", "follower");
            Ok(())
        });
    }
    sim.client("leader", async move {
        let listener = TcpListener::bind("0.0.0.0:2345").await?;
        let (socket, _) = listener.accept().await?;
        drive_real_sync_node(
            socket,
            SyncNodeConfig {
                relay_at_parent: None,
                consensus: leader_consensus,
                network: leader_network,
                blocks,
                expected_tip: leader_tip,
                observe_tip: false,
                finished: leader_finished,
                stopped: leader_stopped,
                scope: leader_slot,
                drop_block,
                dropped: leader_dropped,
                dropped_hash: leader_dropped_hash,
                block_requests: leader_requests,
                relay_messages: leader_relay_messages,
                transaction: leader_transaction,
                extra_transaction: None,
                chain_ready: leader_chain_ready,
                chain_notification: leader_chain_notification,
                disconnected: leader_disconnected_flag,
                database_dir: None,
                initial_tip: None,
                trace: leader_trace,
                start_barrier: None,
                hold_completion: false,
                drop_relay_request: false,
                session_events: None,
                reconnect_transport: None,
                reannounce_after_reconnect: false,
                controlled_blocks,
                controlled_tx_pool,
            },
        )
        .await?;
        Ok(())
    });
    sim.client("follower", async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let socket = TcpStream::connect(("leader", 2345)).await?;
        drive_real_sync_node(
            socket,
            SyncNodeConfig {
                relay_at_parent,
                consensus,
                network: follower_network,
                blocks: Vec::new(),
                expected_tip,
                observe_tip: true,
                finished,
                stopped,
                scope: follower_slot,
                drop_block: false,
                dropped: follower_dropped,
                dropped_hash: follower_dropped_hash,
                block_requests: follower_requests,
                relay_messages: follower_relay_messages,
                transaction,
                extra_transaction: None,
                chain_ready,
                chain_notification,
                disconnected: follower_disconnected_flag,
                database_dir: follower_database,
                initial_tip: None,
                trace: follower_trace,
                start_barrier: None,
                hold_completion: false,
                drop_relay_request: false,
                session_events: None,
                reconnect_transport: None,
                reannounce_after_reconnect: false,
                controlled_blocks,
                controlled_tx_pool,
            },
        )
        .await?;
        Ok(())
    });
    let result = ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run());
    drop(sim);
    drop(leader_scope.lock().unwrap().take());
    drop(follower_scope.lock().unwrap().take());
    if let (Some(path), Some(trace)) = (trace_path, trace) {
        std::fs::write(path, trace.lock().unwrap().join("\n")).unwrap();
    }
    result.unwrap();
    assert!(
        *observer.borrow(),
        "follower did not verify the advertised blocks"
    );
    assert!(leader_disconnected.load(Ordering::Acquire));
    assert!(follower_disconnected.load(Ordering::Acquire));
    if drop_block {
        assert!(dropped.load(Ordering::Acquire));
        assert!(
            block_requests.load(Ordering::Acquire) >= 1,
            "missing block was not requested again"
        );
    }
    if relay_tx {
        assert_eq!(
            relay_messages.load(Ordering::Acquire) & 7,
            7,
            "missing Relay transaction exchange"
        );
    }
    if let Some(dir) = database_dir {
        let db_path = dir.path().join("db");
        let db = ckb_app_config::DBConfig {
            path: db_path.clone(),
            ..Default::default()
        };
        let (shared, _pack) = ckb_shared::SharedBuilder::new(
            "ckb",
            &db_path,
            &db,
            None,
            fixture_relayer.shared().shared().async_handle().clone(),
            verify_consensus.clone(),
        )
        .unwrap()
        .build()
        .unwrap();
        assert_eq!(shared.snapshot().tip_header().hash(), verify_tip);
        assert!(shared.store().get_block(&verify_tip).is_some());
        drop(_pack);
        drop(shared);
        crate::tests::util::generate_blocks(
            fixture_relayer.shared().shared(),
            fixture_chain.chain_controller(),
            height + 1,
        );
        let blocks = (1..=height + 1)
            .map(|number| {
                let hash = fixture_relayer
                    .shared()
                    .store()
                    .get_block_hash(number)
                    .unwrap();
                fixture_relayer.shared().store().get_block(&hash).unwrap()
            })
            .collect::<Vec<_>>();
        let next_tip = blocks.last().unwrap().hash();
        resume_persisted_node(
            verify_consensus,
            restart_network,
            blocks,
            verify_tip,
            next_tip,
            db_path,
        );
    }
}

fn resume_persisted_node(
    consensus: ckb_chain_spec::consensus::Consensus,
    network: ckb_network::NetworkController,
    blocks: Vec<ckb_types::core::BlockView>,
    initial_tip: packed::Byte32,
    expected_tip: packed::Byte32,
    database_dir: std::path::PathBuf,
) {
    let leader_scope = Arc::new(Mutex::new(None));
    let follower_scope = Arc::new(Mutex::new(None));
    let (finished, stopped) = tokio::sync::watch::channel(false);
    let observer = stopped.clone();
    let (ready, notification) = tokio::sync::watch::channel(false);
    let dropped = Arc::new(AtomicBool::new(false));
    let dropped_hash = Arc::new(Mutex::new(None));
    let requests = Arc::new(AtomicUsize::new(0));
    let relay_messages = Arc::new(AtomicUsize::new(0));
    let leader = SyncNodeConfig {
        relay_at_parent: None,
        consensus: consensus.clone(),
        network: network.clone(),
        blocks,
        expected_tip: expected_tip.clone(),
        observe_tip: false,
        finished: finished.clone(),
        stopped: stopped.clone(),
        scope: Arc::clone(&leader_scope),
        drop_block: false,
        dropped: Arc::clone(&dropped),
        dropped_hash: Arc::clone(&dropped_hash),
        block_requests: Arc::clone(&requests),
        relay_messages: Arc::clone(&relay_messages),
        transaction: None,
        extra_transaction: None,
        chain_ready: ready.clone(),
        chain_notification: notification.clone(),
        disconnected: Arc::new(AtomicBool::new(false)),
        database_dir: None,
        initial_tip: None,
        trace: None,
        start_barrier: None,
        hold_completion: false,
        drop_relay_request: false,
        session_events: None,
        reconnect_transport: None,
        reannounce_after_reconnect: false,
        controlled_blocks: false,
        controlled_tx_pool: false,
    };
    let follower = SyncNodeConfig {
        relay_at_parent: None,
        consensus,
        network,
        blocks: Vec::new(),
        expected_tip,
        observe_tip: true,
        finished,
        stopped,
        scope: Arc::clone(&follower_scope),
        drop_block: false,
        dropped,
        dropped_hash,
        block_requests: requests,
        relay_messages,
        transaction: None,
        extra_transaction: None,
        chain_ready: ready,
        chain_notification: notification,
        disconnected: Arc::new(AtomicBool::new(false)),
        database_dir: Some(database_dir),
        initial_tip: Some(initial_tip),
        trace: None,
        start_barrier: None,
        hold_completion: false,
        drop_relay_request: false,
        session_events: None,
        reconnect_transport: None,
        reannounce_after_reconnect: false,
        controlled_blocks: false,
        controlled_tx_pool: false,
    };
    let mut sim = turmoil::Builder::new()
        .rng_seed(19)
        .simulation_duration(Duration::from_secs(80))
        .build();
    sim.client("leader", async move {
        let listener = TcpListener::bind("0.0.0.0:2345").await?;
        let (socket, _) = listener.accept().await?;
        drive_real_sync_node(socket, leader).await?;
        Ok(())
    });
    sim.client("follower", async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let socket = TcpStream::connect(("leader", 2345)).await?;
        drive_real_sync_node(socket, follower).await?;
        Ok(())
    });
    let result = ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run());
    drop(sim);
    drop(leader_scope.lock().unwrap().take());
    drop(follower_scope.lock().unwrap().take());
    result.unwrap();
    assert!(
        *observer.borrow(),
        "restarted node did not sync the next block"
    );
}
