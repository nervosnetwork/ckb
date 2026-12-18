use super::helper::{
    MockProtocolContext, TimerUpdate, build_chain, build_chain_at, build_chain_with_held_pool,
    build_chain_with_pool,
};
use crate::relayer::ASK_FOR_TXS_TOKEN;
use ckb_network::{
    CKBProtocolContext, CKBProtocolHandler, PeerIndex, ProtocolId, SupportProtocols,
};
use ckb_types::{packed, prelude::*};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use turmoil::net::{TcpListener, TcpStream};

const MAX_FRAME_SIZE: usize = 16 * 1024 * 1024;
const REPLAY_EPOCH_MS: u64 = 1_700_000_000_000;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HeaderPeer {
    peer: usize,
    phase: String,
    until_ms: Option<u64>,
    best_known: Option<u64>,
    chain_timeout_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HeaderSnapshot {
    peers: Vec<HeaderPeer>,
    // Peer, locator hash, remaining suppression time in virtual milliseconds.
    getheaders: Vec<(usize, String, u64)>,
}

impl HeaderSnapshot {
    fn capture(state: &crate::types::SyncState) -> Self {
        let mut peers: Vec<_> = state
            .peers()
            .state
            .iter()
            .map(|entry| {
                let (phase, until_ms) = entry.chain_sync.header_phase();
                HeaderPeer {
                    peer: entry.key().value(),
                    phase: phase.into(),
                    until_ms,
                    best_known: entry.best_known_header.as_ref().map(|h| h.number()),
                    chain_timeout_ms: entry.chain_sync.timeout,
                }
            })
            .collect();
        peers.sort_by_key(|p| p.peer);
        let mut getheaders: Vec<_> = state
            .getheaders_cooldowns()
            .into_iter()
            .map(|(id, hash, remaining)| {
                (
                    id.value(),
                    format!("{hash:#x}"),
                    remaining.as_millis() as u64,
                )
            })
            .collect();
        getheaders.sort_unstable();
        Self { peers, getheaders }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    headers: Option<HeaderSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tx_retry_in_ms: Option<u64>,
    peers: Vec<usize>,
    syncing: usize,
    best_header: u64,
    inflight: usize,
    queued: bool,
    requested_from: Option<usize>,
    fail_next_send: bool,
}

impl SessionState {
    fn capture(
        shared: &crate::SyncShared,
        relay: &MockProtocolContext,
        hash: &packed::Byte32,
    ) -> Self {
        let state = shared.state();
        let (queued, requested_from, tx_retry_in_ms) = {
            let queue = state.unknown_tx_hashes();
            let priority = queue.get_priority(hash);
            (
                priority.is_some(),
                priority
                    .and_then(|p| p.requesting_peer())
                    .map(|peer| peer.value()),
                priority.map(|p| {
                    p.next_request_at()
                        .saturating_duration_since(tokio::time::Instant::now().into_std())
                        .as_millis() as u64
                }),
            )
        };
        Self {
            headers: Some(HeaderSnapshot::capture(state)),
            tx_retry_in_ms,
            peers: relay
                .connected_peers()
                .into_iter()
                .map(|peer| peer.value())
                .collect(),
            syncing: state.n_sync_started().load(Ordering::Acquire),
            best_header: state.shared_best_header().number(),
            inflight: state.read_inflight_blocks().total_inflight_count(),
            queued,
            requested_from,
            fail_next_send: relay.send_failure_pending(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum ReplayAction {
    SyncCheckpoint {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        headers: Option<HeaderSnapshot>,
        at_ns: u64,
        tip: u64,
        best_header: u64,
        // Height, requesting session, virtual request timestamp in milliseconds.
        inflight: Vec<(u64, usize, u64)>,
    },
    LoopReady {
        at_ns: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<SessionState>,
    },
    Connected {
        at_ns: u64,
        peer: usize,
        version: String,
    },
    Incoming {
        at_ns: u64,
        protocol: usize,
        peer: usize,
        bytes: Vec<u8>,
    },
    NestedIncoming {
        at_ns: u64,
        protocol: usize,
        peer: usize,
        bytes: Vec<u8>,
    },
    Timer {
        at_ns: u64,
        protocol: usize,
        token: u64,
    },
    Outgoing {
        at_ns: u64,
        protocol: usize,
        peer: usize,
        bytes: Vec<u8>,
    },
    FailNextSend {
        at_ns: u64,
    },
    FailedSend {
        at_ns: u64,
        protocol: usize,
        peer: usize,
        bytes: Vec<u8>,
    },
    // Versions 1 through 3 use this wire name for Relay bookkeeping only.
    #[serde(rename = "Accepted")]
    RelayMarkedKnown {
        at_ns: u64,
        tx_hash: Vec<u8>,
    },
    Disconnected {
        at_ns: u64,
        peer: usize,
    },
}

impl ReplayAction {
    fn at_ns(&self) -> u64 {
        match self {
            Self::SyncCheckpoint { at_ns, .. }
            | Self::LoopReady { at_ns, .. }
            | Self::Connected { at_ns, .. }
            | Self::Incoming { at_ns, .. }
            | Self::NestedIncoming { at_ns, .. }
            | Self::Timer { at_ns, .. }
            | Self::Outgoing { at_ns, .. }
            | Self::FailNextSend { at_ns, .. }
            | Self::FailedSend { at_ns, .. }
            | Self::RelayMarkedKnown { at_ns, .. }
            | Self::Disconnected { at_ns, .. } => *at_ns,
        }
    }
}

fn replay_now_ns() -> u64 {
    u64::try_from(turmoil::elapsed().as_nanos()).expect("simulation elapsed time fits u64")
}

// Parent owns the file so a killed worker cannot lose its last completed write.
const JOURNAL: &str = "CKB_DST_WORKER_JOURNAL";

pub(super) fn progress(event: impl FnOnce() -> String) {
    use std::io::Write;
    thread_local! {
        static FILE: Option<std::fs::File> = std::env::var_os(JOURNAL).map(|path| {
            std::fs::OpenOptions::new().append(true).open(path).unwrap()
        });
    }
    FILE.with(|file| {
        if let Some(mut file) = file.as_ref() {
            let mut line = event();
            line.push('\n');
            file.write_all(line.as_bytes()).unwrap();
        }
    });
}

fn worker_journal() -> tempfile::NamedTempFile {
    let root = std::env::var_os("CKB_DST_FAILURE_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    std::fs::create_dir_all(&root).unwrap();
    tempfile::Builder::new()
        .prefix("worker-")
        .suffix(".log")
        .tempfile_in(root)
        .unwrap()
}

fn preserve_journal(file: tempfile::NamedTempFile) -> String {
    match file.keep() {
        Ok((_, path)) => format!("DST progress: {}", path.display()),
        Err(error) => format!("could not preserve DST progress: {error}"),
    }
}

fn record_replay_action(
    script: &Option<Arc<Mutex<Vec<ReplayAction>>>>,
    action: impl FnOnce() -> ReplayAction,
) {
    if let Some(script) = script {
        let action = action();
        progress(|| serde_json::to_string(&action).unwrap());
        script.lock().unwrap().push(action);
        replay::failure::probe_after_record();
    }
}

#[path = "explore.rs"]
pub(super) mod explore;

#[path = "replay.rs"]
mod replay;

// Tentacle schedules one delayed event per registration and reschedules after
// each callback. Removing a token does not cancel events already in flight.
#[derive(Default)]
struct SimulationTimers {
    intervals: BTreeMap<(ProtocolId, u64), Duration>,
    pending: BTreeMap<(tokio::time::Instant, u64), (ProtocolId, u64)>,
    sequence: u64,
}

impl SimulationTimers {
    fn schedule(&mut self, key: (ProtocolId, u64)) {
        if let Some(interval) = self.intervals.get(&key) {
            let deadline = tokio::time::Instant::now() + *interval;
            let sequence = self.sequence;
            self.sequence = self
                .sequence
                .checked_add(1)
                .expect("timer sequence overflow");
            self.pending.insert((deadline, sequence), key);
        }
    }

    fn update(&mut self, context: &MockProtocolContext) {
        let protocol = context.protocol_id();
        for update in context.take_timer_updates() {
            match update {
                TimerUpdate::Set(interval, token) => {
                    assert!(!interval.is_zero(), "zero interval is not supported");
                    let key = (protocol, token);
                    self.intervals.entry(key).or_insert(interval);
                    self.schedule(key);
                }
                TimerUpdate::Remove(token) => {
                    self.intervals.remove(&(protocol, token));
                }
            }
        }
    }

    fn next_deadline(&self) -> Option<tokio::time::Instant> {
        self.pending
            .first_key_value()
            .map(|((deadline, _), _)| *deadline)
    }

    fn pop_due(&mut self) -> Option<(ProtocolId, u64)> {
        if self.next_deadline()? > tokio::time::Instant::now() {
            return None;
        }
        self.pending.pop_first().map(|(_, key)| key)
    }
}

#[test]
fn simulation_timers_preserve_pending_events_after_removal() {
    let mut sim = turmoil::Builder::new().rng_seed(7).build();
    sim.client("timers", async {
        let sync = MockProtocolContext::new(SupportProtocols::Sync);
        let relay = MockProtocolContext::new(SupportProtocols::RelayV3);
        let mut timers = SimulationTimers::default();
        sync.set_notify(Duration::from_millis(100), 1)
            .await
            .unwrap();
        relay
            .set_notify(Duration::from_millis(100), 1)
            .await
            .unwrap();
        timers.update(&sync);
        timers.update(&relay);
        sync.remove_notify(1).await.unwrap();
        timers.update(&sync);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let first = timers.pop_due().unwrap();
        let second = timers.pop_due().unwrap();
        assert_eq!(first, (SupportProtocols::Sync.protocol_id(), 1));
        assert_eq!(second, (SupportProtocols::RelayV3.protocol_id(), 1));
        timers.schedule(first);
        timers.schedule(second);
        assert!(timers.pop_due().is_none());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(timers.pop_due(), Some(second));
        assert!(timers.pop_due().is_none());
        // Tentacle retains the first interval for an already registered token.
        relay
            .set_notify(Duration::from_millis(300), 1)
            .await
            .unwrap();
        timers.update(&relay);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(timers.pop_due(), Some(second));
        Ok(())
    });
    sim.run().unwrap();
}

async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    protocol: ProtocolId,
    bytes: &[u8],
) -> std::io::Result<()> {
    if bytes.len() > MAX_FRAME_SIZE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "frame too large",
        ));
    }
    let protocol = u32::try_from(protocol.value()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "protocol id too large")
    })?;
    writer.write_u32(protocol).await?;
    writer.write_u32(bytes.len() as u32).await?;
    writer.write_all(bytes).await
}

async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> std::io::Result<(ProtocolId, Vec<u8>)> {
    let protocol = ProtocolId::new(reader.read_u32().await? as usize);
    let length = reader.read_u32().await? as usize;
    if length > MAX_FRAME_SIZE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).await?;
    Ok((protocol, bytes))
}

#[test]
fn transport_frames_preserve_protocols_and_reject_oversize() {
    let mut sim = turmoil::Builder::new().rng_seed(7).build();
    sim.client("frames", async {
        let (mut writer, mut reader) = tokio::io::duplex(64);
        let send = tokio::spawn(async move {
            let protocol = SupportProtocols::Sync.protocol_id();
            // Split the first header and body across writes, then write a second frame.
            writer
                .write_all(&(protocol.value() as u32).to_be_bytes()[..2])
                .await?;
            tokio::task::yield_now().await;
            writer
                .write_all(&(protocol.value() as u32).to_be_bytes()[2..])
                .await?;
            writer.write_u32(3).await?;
            writer.write_all(&[1]).await?;
            tokio::task::yield_now().await;
            writer.write_all(&[2, 3]).await?;
            write_frame(
                &mut writer,
                SupportProtocols::RelayV3.protocol_id(),
                &[4, 5],
            )
            .await?;
            writer.write_u32(0).await?;
            writer.write_u32((MAX_FRAME_SIZE + 1) as u32).await?;
            Ok::<_, std::io::Error>(())
        });
        assert_eq!(
            read_frame(&mut reader).await?,
            (SupportProtocols::Sync.protocol_id(), vec![1, 2, 3])
        );
        assert_eq!(
            read_frame(&mut reader).await?,
            (SupportProtocols::RelayV3.protocol_id(), vec![4, 5])
        );
        assert_eq!(
            read_frame(&mut reader).await.unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        send.await.unwrap()?;
        Ok(())
    });
    sim.run().unwrap();
}

fn simulated_unix_time() -> Option<u64> {
    turmoil::since_epoch().map(|time| u64::try_from(time.as_millis()).unwrap())
}

#[test]
fn wall_clock_follows_simulation_and_is_restored() {
    let mut sim = turmoil::Builder::new().rng_seed(7).build();
    sim.client("clock", async {
        let start = ckb_systemtime::unix_time_as_millis();
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(ckb_systemtime::unix_time_as_millis(), start + 5_000);
        Ok(())
    });
    ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run()).unwrap();
    // Outside a simulated host the provider falls back to the ordinary clock.
    ckb_systemtime::with_simulation_clock(simulated_unix_time, || {
        assert!(ckb_systemtime::unix_time_as_millis() > 1_000_000);
    });
}

fn simulated_peer(peer: PeerIndex) -> ckb_network::Peer {
    ckb_network::Peer::new(
        peer,
        ckb_network::SessionType::Inbound,
        "/ip4/127.0.0.1/tcp/2345".parse().unwrap(),
        false,
    )
}

fn register_session(
    sync: &MockProtocolContext,
    relay: &MockProtocolContext,
    peer: PeerIndex,
    version: &str,
) {
    let mut info = simulated_peer(peer);
    for protocol in [SupportProtocols::Sync, SupportProtocols::RelayV3] {
        info.protocols
            .insert(protocol.protocol_id(), version.to_owned());
    }
    sync.add_peer(info.clone());
    relay.add_peer(info);
}

fn unregister_session(sync: &MockProtocolContext, relay: &MockProtocolContext, peer: PeerIndex) {
    sync.remove_peer(peer);
    relay.remove_peer(peer);
}

// Only for the single-driver fixtures where every session negotiates both
// protocols. Run after both callbacks, never during a partial transition.
fn check_session_state(
    shared: &crate::SyncShared,
    sync: &MockProtocolContext,
    relay: &MockProtocolContext,
    connected: &std::collections::HashSet<PeerIndex>,
    hash: &packed::Byte32,
) -> Result<(), String> {
    let mut expected: Vec<_> = connected.iter().copied().collect();
    expected.sort();
    for context in [sync, relay] {
        let actual = context.connected_peers();
        if actual != expected {
            return Err(format!(
                "protocol {:?}: expected {expected:?}, observed {actual:?}",
                context.protocol_id()
            ));
        }
        let bans = context.take_bans();
        if !bans.is_empty() {
            return Err(format!("unexpected peer bans: {bans:?}"));
        }
    }
    let state = shared.state();
    let peers = &state.peers().state;
    if peers.len() != expected.len() {
        return Err(format!(
            "expected {expected:?}, shared state has {} peers",
            peers.len()
        ));
    }
    let mut started = 0;
    for peer in expected {
        let entry = peers
            .get(&peer)
            .ok_or_else(|| format!("missing shared peer {peer:?}"))?;
        started += usize::from(entry.sync_started());
    }
    let counted = state.n_sync_started().load(Ordering::Acquire);
    if started != counted {
        return Err(format!(
            "sync started on {started} peers, counter is {counted}"
        ));
    }
    if state.already_known_tx(hash) && state.unknown_tx_hashes().get_priority(hash).is_some() {
        return Err(format!("known transaction {hash:?} remains queued"));
    }
    Ok(())
}

#[test]
fn session_checks_detect_missing_registration_and_unexpected_bans() {
    let (_chain, relayer, _) = build_chain(0);
    let sync = MockProtocolContext::new(SupportProtocols::Sync);
    let relay = MockProtocolContext::new(SupportProtocols::RelayV3);
    let hash = packed::Byte32::zero();
    let peer = PeerIndex::from(1);
    let connected = std::collections::HashSet::from([peer]);
    let check = || check_session_state(relayer.shared(), &sync, &relay, &connected, &hash);
    register_session(&sync, &relay, peer, "3");
    assert!(check().unwrap_err().contains("shared state"));
    relayer.shared().state().peers().relay_connected(peer);
    check().unwrap();
    let state = relayer.shared().state();
    state.n_sync_started().store(1, Ordering::Release);
    assert!(check().unwrap_err().contains("counter"));
    state.n_sync_started().store(0, Ordering::Release);
    state.mark_as_known_txs(std::iter::once(hash.clone()));
    state.unknown_tx_hashes().push(
        hash.clone(),
        crate::types::UnknownTxHashPriority::for_test(peer, std::time::Instant::now(), false),
    );
    assert!(check().unwrap_err().contains("remains queued"));
    state.mark_as_known_txs(std::iter::once(hash.clone()));
    check().unwrap();
    relay.ban_peer(peer, Duration::from_secs(1), "unexpected".into());
    assert!(check().unwrap_err().contains("unexpected peer bans"));
    relay.remove_peer(peer);
    assert!(check().unwrap_err().contains("protocol"));
}

#[test]
fn session_is_visible_to_both_protocols_until_disconnect() {
    let sync = MockProtocolContext::new(SupportProtocols::Sync);
    let relay = MockProtocolContext::new(SupportProtocols::RelayV3);
    let peer = PeerIndex::from(1);
    register_session(&sync, &relay, peer, "3");
    assert_eq!(sync.connected_peers(), vec![peer]);
    assert_eq!(relay.full_relay_connected_peers(), vec![peer]);
    for context in [&sync, &relay] {
        assert_eq!(context.get_peer(peer).unwrap().protocols.len(), 2);
    }
    unregister_session(&sync, &relay, peer);
    assert!(sync.connected_peers().is_empty());
    assert!(relay.full_relay_connected_peers().is_empty());
}

#[test]
fn simulated_context_reports_closed_outbound_queue() {
    let (outbound, receiver) = tokio::sync::mpsc::channel(1);
    drop(receiver);
    let context = MockProtocolContext::with_outbound(SupportProtocols::RelayV3, outbound);
    let result = context.send_message_to(PeerIndex::from(0), vec![1].into());
    assert!(
        matches!(result, Err(ckb_network::Error::Io(error)) if error.kind() == std::io::ErrorKind::BrokenPipe)
    );
    assert_eq!(context.sent_messages_len(), 0);
}

#[test]
fn simulated_context_reports_full_outbound_queue() {
    let (outbound, mut receiver) = tokio::sync::mpsc::channel(1);
    let context = MockProtocolContext::with_outbound(SupportProtocols::RelayV3, outbound);
    let peer = PeerIndex::from(0);
    assert!(context.send_message_to(peer, vec![1].into()).is_ok());
    let result = context.send_message_to(peer, vec![2].into());
    assert!(
        matches!(result, Err(ckb_network::Error::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
    assert_eq!(context.sent_messages_len(), 1);
    assert_eq!(receiver.try_recv().unwrap().2.as_ref(), &[1]);
    assert!(context.send_message_to(peer, vec![2].into()).is_ok());
    assert_eq!(receiver.try_recv().unwrap().2.as_ref(), &[2]);
}

#[test]
fn simulated_broadcast_respects_target_selection() {
    let (outbound, mut receiver) = tokio::sync::mpsc::channel(4);
    let context = MockProtocolContext::with_outbound(SupportProtocols::RelayV3, outbound);
    for index in 0..3 {
        let mut peer = simulated_peer(PeerIndex::from(index));
        if index != 2 {
            peer.protocols
                .insert(SupportProtocols::RelayV3.protocol_id(), "3".to_owned());
        }
        context.add_peer(peer);
    }
    assert_eq!(
        context.connected_peers(),
        vec![PeerIndex::from(0), PeerIndex::from(1)]
    );
    context
        .quick_filter_broadcast(
            ckb_network::TargetSession::Filter(Box::new(|peer| *peer == PeerIndex::from(1))),
            vec![9].into(),
        )
        .unwrap();
    let (_, destination, data) = receiver.try_recv().unwrap();
    assert_eq!(destination, PeerIndex::from(1));
    assert_eq!(data.as_ref(), &[9]);
    assert!(receiver.try_recv().is_err());
}

#[test]
fn relay_retries_failed_send_at_virtual_timeout() {
    let (chain, mut relayer, _) = build_chain(0);
    let mut sync = crate::synchronizer::Synchronizer::new(
        chain.chain_controller().clone(),
        Arc::clone(relayer.shared()),
    );
    let sync_context = Arc::new(MockProtocolContext::new(SupportProtocols::Sync));
    let (outbound, mut receiver) = tokio::sync::mpsc::channel(1);
    let context = Arc::new(MockProtocolContext::with_outbound(
        SupportProtocols::RelayV3,
        outbound,
    ));
    let protocol: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&context) as _;
    let first = PeerIndex::from(0);
    let second = PeerIndex::from(1);
    let third = PeerIndex::from(2);
    let hash = ckb_types::core::TransactionBuilder::default()
        .build()
        .hash();
    let announcement = packed::RelayMessage::new_builder()
        .set(
            packed::RelayTransactionHashes::new_builder()
                .tx_hashes(vec![hash.clone()])
                .build(),
        )
        .build()
        .as_bytes();
    let mut sim = turmoil::Builder::new()
        .rng_seed(7)
        .simulation_duration(Duration::from_secs(65))
        .build();
    sim.client("relay", async move {
        relayer.shared().state().use_simulation_clock();
        assert!(!relayer.shared().active_chain().is_initial_block_download());
        for peer in [first, second, third] {
            register_session(&sync_context, &context, peer, "3");
            sync.connected(Arc::clone(&sync_context) as _, peer, "3")
                .await;
            relayer.connected(Arc::clone(&protocol), peer, "3").await;
            relayer
                .received(Arc::clone(&protocol), peer, announcement.clone())
                .await;
        }
        // Fill the transport so the first request fails synchronously.
        context.send_message_to(first, vec![0].into()).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        relayer
            .notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN)
            .await;
        let start = tokio::time::Instant::now();
        assert_eq!(
            relayer
                .shared()
                .state()
                .unknown_tx_hashes()
                .get_priority(&hash)
                .unwrap()
                .requesting_peer(),
            Some(first)
        );
        assert_eq!(receiver.try_recv().unwrap().2.as_ref(), &[0]);
        assert!(receiver.try_recv().is_err());

        // The transport has capacity again, but the failed request still waits
        // for its retry deadline.
        relayer
            .notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN)
            .await;
        assert!(
            receiver.try_recv().is_err(),
            "request must not retry immediately after the queue is drained"
        );

        tokio::time::sleep_until(start + ckb_constant::sync::RETRY_ASK_TX_TIMEOUT_INCREASE).await;
        relayer
            .notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN)
            .await;
        assert!(
            receiver.try_recv().is_err(),
            "request must not retry at the exact deadline"
        );

        tokio::time::sleep(Duration::from_millis(100)).await;
        relayer
            .notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN)
            .await;
        let (_, destination, bytes) = receiver.try_recv().expect("retry request");
        assert_eq!(destination, third);
        let message = packed::RelayMessageReader::from_slice(&bytes).unwrap();
        let packed::RelayMessageUnionReader::GetRelayTransactions(request) = message.to_enum()
        else {
            panic!("expected transaction request")
        };
        assert_eq!(
            request
                .tx_hashes()
                .iter()
                .map(|item| item.to_entity())
                .collect::<Vec<_>>(),
            vec![hash.clone()]
        );
        let retried_at = tokio::time::Instant::now();
        tokio::time::sleep_until(retried_at + ckb_constant::sync::RETRY_ASK_TX_TIMEOUT_INCREASE)
            .await;
        relayer
            .notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN)
            .await;
        assert!(
            receiver.try_recv().is_err(),
            "next retry must wait until after its own deadline"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        relayer
            .notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN)
            .await;
        let (_, destination, _) = receiver.try_recv().expect("second retry request");
        assert_eq!(destination, second);
        Ok(())
    });
    ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run()).unwrap();
}

#[test]
fn relay_marks_tx_known_when_pool_queue_is_closed() {
    check_relay_when_pool_unavailable(false);
}

#[test]
fn relay_marks_tx_known_when_pool_queue_is_full() {
    check_relay_when_pool_unavailable(true);
}

fn check_relay_when_pool_unavailable(full: bool) {
    let (_chain, mut relayer, _held_pool) = if full {
        let (chain, relayer, pool) = build_chain_with_held_pool();
        (chain, relayer, Some(pool))
    } else {
        let (chain, relayer, _) =
            build_chain_with_pool(0, ckb_systemtime::unix_time_as_millis(), false);
        (chain, relayer, None)
    };
    if full {
        let pool = relayer.shared().shared().tx_pool_controller();
        let mut count = 0;
        while pool.notify_txs(Vec::new()).is_ok() {
            count += 1;
            assert!(count < 10_000, "queue did not fill");
        }
        assert!(count > 0, "queue closed before it filled");
    }
    let (outbound, mut receiver) = tokio::sync::mpsc::channel(8);
    let context = Arc::new(MockProtocolContext::with_outbound(
        SupportProtocols::RelayV3,
        outbound,
    ));
    let protocol: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&context) as _;
    let peer = PeerIndex::from(0);
    let tx = ckb_types::core::TransactionBuilder::default().build();
    let hash = tx.hash();
    let announcement = packed::RelayMessage::new_builder()
        .set(
            packed::RelayTransactionHashes::new_builder()
                .tx_hashes(vec![hash.clone()])
                .build(),
        )
        .build()
        .as_bytes();
    let response = packed::RelayMessage::new_builder()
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

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(40))
        .build();
    sim.client("relay", async move {
        relayer.shared().state().use_simulation_clock();
        assert!(!relayer.shared().active_chain().is_initial_block_download());
        let pool = relayer.shared().shared().tx_pool_controller();
        let error = pool
            .submit_remote_tx(tx, 0, peer)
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

        relayer.connected(Arc::clone(&protocol), peer, "3").await;
        relayer
            .received(Arc::clone(&protocol), peer, announcement.clone())
            .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        relayer
            .notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN)
            .await;
        assert_eq!(
            receiver.try_recv().expect("initial transaction request").1,
            peer
        );
        relayer
            .received(Arc::clone(&protocol), peer, response)
            .await;
        assert!(relayer.shared().state().already_known_tx(&hash));
        assert!(
            relayer
                .shared()
                .state()
                .unknown_tx_hashes()
                .get_priority(&hash)
                .is_none()
        );

        relayer
            .received(Arc::clone(&protocol), peer, announcement.clone())
            .await;
        tokio::time::sleep(Duration::from_secs(31)).await;
        relayer
            .notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN)
            .await;
        assert!(receiver.try_recv().is_err(), "reannouncement is ignored");

        // Clearing the marker permits a later announcement to enqueue a new
        // request; it does not automatically restore the lost request.
        relayer.shared().state().remove_from_known_txs(&hash);
        relayer
            .notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN)
            .await;
        assert!(
            receiver.try_recv().is_err(),
            "clearing the known marker alone must not create a request"
        );
        relayer
            .received(Arc::clone(&protocol), peer, announcement)
            .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        relayer
            .notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN)
            .await;
        let (_, destination, bytes) = receiver.try_recv().expect("request after reannouncement");
        assert_eq!(destination, peer);
        let message = packed::RelayMessageReader::from_slice(&bytes).unwrap();
        let packed::RelayMessageUnionReader::GetRelayTransactions(request) = message.to_enum()
        else {
            panic!("expected transaction request");
        };
        assert_eq!(request.tx_hashes().get(0).unwrap().to_entity(), hash);
        Ok(())
    });
    sim.run().unwrap();
}

#[test]
fn relay_ignores_late_response_from_previous_request_peer() {
    let (chain, mut relayer, _) = build_chain(0);
    let mut sync = crate::synchronizer::Synchronizer::new(
        chain.chain_controller().clone(),
        Arc::clone(relayer.shared()),
    );
    let sync_context = Arc::new(MockProtocolContext::new(SupportProtocols::Sync));
    let (outbound, mut receiver) = tokio::sync::mpsc::channel(8);
    let context = Arc::new(MockProtocolContext::with_outbound(
        SupportProtocols::RelayV3,
        outbound,
    ));
    let protocol: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&context) as _;
    let first = PeerIndex::from(0);
    let second = PeerIndex::from(1);
    let tx = ckb_types::core::TransactionBuilder::default().build();
    let hash = tx.hash();
    let announcement = packed::RelayMessage::new_builder()
        .set(
            packed::RelayTransactionHashes::new_builder()
                .tx_hashes(vec![hash.clone()])
                .build(),
        )
        .build()
        .as_bytes();
    let response = packed::RelayMessage::new_builder()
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
    let mut sim = turmoil::Builder::new()
        .rng_seed(7)
        .simulation_duration(Duration::from_secs(65))
        .build();
    sim.client("relay", async move {
        relayer.shared().state().use_simulation_clock();
        for peer in [first, second] {
            register_session(&sync_context, &context, peer, "3");
            sync.connected(Arc::clone(&sync_context) as _, peer, "3")
                .await;
            relayer.connected(Arc::clone(&protocol), peer, "3").await;
            relayer
                .received(Arc::clone(&protocol), peer, announcement.clone())
                .await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        relayer
            .notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN)
            .await;
        let (_, peer, bytes) = receiver.try_recv().expect("first request");
        assert_eq!(peer, first);
        let message = packed::RelayMessageReader::from_slice(&bytes).unwrap();
        let packed::RelayMessageUnionReader::GetRelayTransactions(request) = message.to_enum()
        else {
            panic!("expected transaction request");
        };
        assert_eq!(request.tx_hashes().get(0).unwrap().to_entity(), hash);
        // An announcement from the same peer while its request is pending
        // does not add another request or change the next peer.
        relayer
            .received(Arc::clone(&protocol), first, announcement.clone())
            .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        relayer
            .notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN)
            .await;
        assert!(
            receiver.try_recv().is_err(),
            "duplicate announcement requested too early"
        );
        tokio::time::sleep(
            ckb_constant::sync::RETRY_ASK_TX_TIMEOUT_INCREASE + Duration::from_millis(100),
        )
        .await;
        relayer
            .notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN)
            .await;
        let (_, peer, bytes) = receiver.try_recv().expect("retry request");
        assert_eq!(peer, second);
        let message = packed::RelayMessageReader::from_slice(&bytes).unwrap();
        let packed::RelayMessageUnionReader::GetRelayTransactions(request) = message.to_enum()
        else {
            panic!("expected retry transaction request");
        };
        assert_eq!(request.tx_hashes().get(0).unwrap().to_entity(), hash);
        relayer
            .received(Arc::clone(&protocol), first, response.clone())
            .await;
        assert!(!relayer.shared().state().already_known_tx(&hash));
        assert_eq!(
            relayer
                .shared()
                .state()
                .unknown_tx_hashes()
                .get_priority(&hash)
                .unwrap()
                .requesting_peer(),
            Some(second)
        );
        // No response from the second peer: the request eventually leaves the queue.
        tokio::time::sleep(
            ckb_constant::sync::RETRY_ASK_TX_TIMEOUT_INCREASE + Duration::from_millis(100),
        )
        .await;
        relayer
            .notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN)
            .await;
        assert!(receiver.try_recv().is_err());
        assert!(
            relayer
                .shared()
                .state()
                .unknown_tx_hashes()
                .get_priority(&hash)
                .is_none()
        );
        assert!(!relayer.shared().state().already_known_tx(&hash));
        // A later announcement can enqueue the hash again.
        relayer
            .received(Arc::clone(&protocol), first, announcement)
            .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        relayer
            .notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN)
            .await;
        assert_eq!(
            receiver.try_recv().expect("request after reannouncement").1,
            first
        );
        relayer
            .received(Arc::clone(&protocol), first, response)
            .await;
        assert!(relayer.shared().state().already_known_tx(&hash));
        assert!(
            relayer
                .shared()
                .state()
                .unknown_tx_hashes()
                .get_priority(&hash)
                .is_none()
        );
        Ok(())
    });
    ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run()).unwrap();
}

#[test]
fn relay_retries_only_the_missing_transaction_from_a_partial_batch() {
    let (chain, mut relayer, _) = build_chain_at(0, REPLAY_EPOCH_MS);
    let mut sync = crate::synchronizer::Synchronizer::new(
        chain.chain_controller().clone(),
        Arc::clone(relayer.shared()),
    );
    let sync_context = Arc::new(MockProtocolContext::new(SupportProtocols::Sync));
    let (outbound, mut receiver) = tokio::sync::mpsc::channel(8);
    let context = Arc::new(MockProtocolContext::with_outbound(
        SupportProtocols::RelayV3,
        outbound,
    ));
    let protocol: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&context) as _;
    let first = PeerIndex::from(0);
    let second = PeerIndex::from(1);
    let received = ckb_types::core::TransactionBuilder::default().build();
    let missing = ckb_types::core::TransactionBuilder::default()
        .version(1u32)
        .build();
    let received_hash = received.hash();
    let missing_hash = missing.hash();
    let announcement = packed::RelayMessage::new_builder()
        .set(
            packed::RelayTransactionHashes::new_builder()
                .tx_hashes(vec![received_hash.clone(), missing_hash.clone()])
                .build(),
        )
        .build()
        .as_bytes();
    let response = |transaction: &ckb_types::core::TransactionView| {
        packed::RelayMessage::new_builder()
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
            .as_bytes()
    };
    let partial = response(&received);
    let retry_response = response(&missing);
    let mut sim = turmoil::Builder::new()
        .rng_seed(7)
        .epoch(std::time::UNIX_EPOCH + Duration::from_millis(REPLAY_EPOCH_MS))
        .simulation_duration(Duration::from_secs(35))
        .build();
    sim.client("relay", async move {
        relayer.shared().state().use_simulation_clock();
        for peer in [first, second] {
            register_session(&sync_context, &context, peer, "3");
            sync.connected(Arc::clone(&sync_context) as _, peer, "3")
                .await;
            relayer.connected(Arc::clone(&protocol), peer, "3").await;
            relayer
                .received(Arc::clone(&protocol), peer, announcement.clone())
                .await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        relayer
            .notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN)
            .await;
        let (_, peer, bytes) = receiver.try_recv().expect("initial batch request");
        assert_eq!(peer, first);
        let message = packed::RelayMessageReader::from_slice(&bytes).unwrap();
        let packed::RelayMessageUnionReader::GetRelayTransactions(request) = message.to_enum()
        else {
            panic!("expected transaction request");
        };
        let requested: std::collections::HashSet<_> = request
            .tx_hashes()
            .iter()
            .map(|hash| hash.to_entity())
            .collect();
        assert_eq!(request.tx_hashes().len(), 2);
        assert_eq!(
            requested,
            std::collections::HashSet::from([received_hash.clone(), missing_hash.clone()])
        );
        assert!(receiver.try_recv().is_err());

        relayer
            .received(Arc::clone(&protocol), first, partial)
            .await;
        assert!(relayer.shared().state().already_known_tx(&received_hash));
        assert!(!relayer.shared().state().already_known_tx(&missing_hash));
        assert!(
            relayer
                .shared()
                .state()
                .unknown_tx_hashes()
                .get_priority(&received_hash)
                .is_none()
        );
        assert_eq!(
            relayer
                .shared()
                .state()
                .unknown_tx_hashes()
                .get_priority(&missing_hash)
                .unwrap()
                .requesting_peer(),
            Some(first)
        );
        relayer
            .notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN)
            .await;
        assert!(
            receiver.try_recv().is_err(),
            "missing transaction retried before timeout"
        );

        tokio::time::sleep(
            ckb_constant::sync::RETRY_ASK_TX_TIMEOUT_INCREASE + Duration::from_millis(100),
        )
        .await;
        relayer
            .notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN)
            .await;
        let (_, peer, bytes) = receiver.try_recv().expect("missing transaction retry");
        assert_eq!(peer, second);
        let message = packed::RelayMessageReader::from_slice(&bytes).unwrap();
        let packed::RelayMessageUnionReader::GetRelayTransactions(request) = message.to_enum()
        else {
            panic!("expected retry transaction request");
        };
        assert_eq!(request.tx_hashes().len(), 1);
        assert_eq!(
            request.tx_hashes().get(0).unwrap().to_entity(),
            missing_hash
        );
        assert!(receiver.try_recv().is_err());
        relayer
            .received(Arc::clone(&protocol), second, retry_response)
            .await;
        assert!(relayer.shared().state().already_known_tx(&missing_hash));
        assert!(
            relayer
                .shared()
                .state()
                .unknown_tx_hashes()
                .get_priority(&missing_hash)
                .is_none()
        );
        Ok(())
    });
    ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run()).unwrap();
}

#[test]
fn inflight_block_timeout_follows_simulated_time() {
    let mut sim = turmoil::Builder::new()
        .rng_seed(7)
        .simulation_duration(Duration::from_secs(35))
        .build();
    sim.client("sync", async {
        let mut inflight = crate::types::InflightBlocks::default();
        let peer = PeerIndex::from(0);
        let block: ckb_types::BlockNumberAndHash = (1, packed::Byte32::zero()).into();
        inflight.use_simulation_time(1_000);
        assert!(inflight.insert(peer, block.clone()));
        assert_eq!(
            inflight.inflight_state_by_block(&block).unwrap().timestamp,
            1_000
        );
        tokio::time::sleep(Duration::from_millis(
            ckb_constant::sync::BLOCK_DOWNLOAD_TIMEOUT,
        ))
        .await;
        inflight.prune(0);
        assert!(inflight.inflight_state_by_block(&block).is_some());
        tokio::time::sleep(Duration::from_millis(1)).await;
        inflight.prune(0);
        assert!(inflight.inflight_state_by_block(&block).is_none());
        assert!(inflight.insert(peer, block.clone()));
        assert_eq!(
            inflight.inflight_state_by_block(&block).unwrap().timestamp,
            1_000 + ckb_constant::sync::BLOCK_DOWNLOAD_TIMEOUT + 1
        );
        Ok(())
    });
    ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run()).unwrap();
}

#[test]
fn sync_headers_moves_to_another_peer_after_disconnect() {
    let (_chain, relayer, _) = build_chain_at(0, 1);
    let consensus = relayer.shared().consensus().clone();
    let (outbound, mut receiver) = tokio::sync::mpsc::channel(4);
    let context = Arc::new(MockProtocolContext::with_outbound(
        SupportProtocols::Sync,
        outbound,
    ));
    let protocol: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&context) as _;
    let peers = [PeerIndex::from(0), PeerIndex::from(1)];
    let mut sim = turmoil::Builder::new()
        .rng_seed(7)
        .epoch(std::time::UNIX_EPOCH + Duration::from_millis(REPLAY_EPOCH_MS))
        .simulation_duration(Duration::from_secs(5))
        .build();
    sim.client("sync", async move {
        let handle = ckb_async_runtime::Handle::new(tokio::runtime::Handle::current(), None);
        let (shared, mut pack) = ckb_shared::SharedBuilder::with_temp_db()
            .consensus(consensus)
            .async_handle(handle)
            .build()
            .unwrap();
        let chain = ckb_chain::ChainServiceScope::new(pack.take_chain_services_builder());
        let shared = Arc::new(crate::SyncShared::new(
            shared,
            Default::default(),
            pack.take_relay_tx_receiver(),
        ));
        let mut sync =
            crate::synchronizer::Synchronizer::new(chain.chain_controller().clone(), shared);
        sync.shared().state().use_simulation_clock();
        assert!(sync.shared().active_chain().is_initial_block_download());
        for peer in peers {
            let mut info = simulated_peer(peer);
            info.is_whitelist = true;
            context.add_peer(info);
            sync.connected(Arc::clone(&protocol), peer, "3").await;
        }
        sync.notify(
            Arc::clone(&protocol),
            crate::synchronizer::SEND_GET_HEADERS_TOKEN,
        )
        .await;
        let (_, first, bytes) = receiver.recv().await.expect("first GetHeaders");
        let message = packed::SyncMessageReader::from_slice(&bytes).unwrap();
        assert!(matches!(
            message.to_enum(),
            packed::SyncMessageUnionReader::GetHeaders(_)
        ));
        assert!(receiver.try_recv().is_err(), "IBD starts only one peer");
        assert_eq!(
            sync.shared()
                .state()
                .n_sync_started()
                .load(Ordering::Acquire),
            1
        );

        sync.disconnected(Arc::clone(&protocol), first).await;
        context.remove_peer(first);
        assert_eq!(
            sync.shared()
                .state()
                .n_sync_started()
                .load(Ordering::Acquire),
            0
        );
        sync.notify(
            Arc::clone(&protocol),
            crate::synchronizer::SEND_GET_HEADERS_TOKEN,
        )
        .await;
        let (_, second, bytes) = receiver.recv().await.expect("backup GetHeaders");
        assert_ne!(first, second);
        assert!(peers.contains(&second));
        let message = packed::SyncMessageReader::from_slice(&bytes).unwrap();
        assert!(matches!(
            message.to_enum(),
            packed::SyncMessageUnionReader::GetHeaders(_)
        ));
        assert!(receiver.try_recv().is_err());
        assert_eq!(
            sync.shared()
                .state()
                .n_sync_started()
                .load(Ordering::Acquire),
            1
        );
        Ok(())
    });
    ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run()).unwrap();
}

#[test]
fn getheaders_dedup_follows_simulated_time() {
    use ckb_shared::SharedBuilder;
    let (_chain, relayer, _) = build_chain(0);
    let consensus = relayer.shared().consensus().clone();
    let mut sim = turmoil::Builder::new()
        .rng_seed(7)
        .simulation_duration(Duration::from_secs(20))
        .build();
    sim.client("sync", async move {
        let handle = ckb_async_runtime::Handle::new(tokio::runtime::Handle::current(), None);
        let (shared, mut pack) = SharedBuilder::with_temp_db()
            .consensus(consensus)
            .async_handle(handle)
            .build()
            .unwrap();
        let shared =
            crate::SyncShared::new(shared, Default::default(), pack.take_relay_tx_receiver());
        shared.state().use_simulation_clock();
        let (outbound, mut receiver) = tokio::sync::mpsc::channel(4);
        let context: Arc<dyn CKBProtocolContext + Sync> = Arc::new(
            MockProtocolContext::with_outbound(SupportProtocols::Sync, outbound),
        );
        let peer = PeerIndex::from(0);
        let active = shared.active_chain();
        let tip = active.tip_header();
        let start = tokio::time::Instant::now();
        active.send_getheaders_to_peer(&context, peer, tip.clone().into());
        let (_, target, first) = receiver.recv().await.expect("first GetHeaders");
        assert_eq!(target, peer);
        tokio::time::sleep_until(start + Duration::from_secs(15) - Duration::from_millis(1)).await;
        active.send_getheaders_to_peer(&context, peer, tip.clone().into());
        assert!(
            receiver.try_recv().is_err(),
            "request before the deadline must be suppressed"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
        active.send_getheaders_to_peer(&context, peer, tip.into());
        let (_, target, retry) = receiver.recv().await.expect("GetHeaders retry at deadline");
        assert_eq!(target, peer);
        assert_eq!(retry, first);
        Ok(())
    });
    ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run()).unwrap();
}

#[test]
fn relay_receives_transaction_announcement_over_simulated_tcp() {
    run_relay(7, false, false);
}

#[test]
fn relay_resumes_after_simulated_network_delay() {
    let trace = run_relay(7, true, false);
    assert!(
        trace
            .iter()
            .any(|(_, event)| event == "announcement delayed")
    );
    assert!(trace.iter().any(|(_, event)| event == "request received"));
}

#[test]
fn sync_and_relay_timers_share_one_simulated_node() {
    let trace = run_relay(7, false, true);
    assert!(trace.iter().any(|(_, event)| event == "sync request sent"));
    assert!(
        trace
            .iter()
            .any(|(_, event)| event == "sync response received")
    );
    assert!(
        trace
            .iter()
            .any(|(_, event)| event == "relay marked transaction known")
    );
}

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

async fn drive_real_sync_node(socket: TcpStream, config: SyncNodeConfig) -> std::io::Result<()> {
    let SyncNodeConfig {
        consensus,
        network,
        blocks,
        expected_tip,
        observe_tip,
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
        ckb_shared::SharedBuilder::with_temp_db()
            .consensus(consensus)
            .async_handle(handle)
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
    let mut request_expired = false;
    let mut chain_synchronized = false;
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
                let mut transactions = vec![transaction.clone().unwrap()];
                transactions.extend(extra_transaction.clone());
                shared.shared().tx_pool_controller().notify_txs_async(transactions).await.unwrap();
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
                    sync.received(Arc::clone(&sync_protocol), peer, bytes.into()).await;
                    if controlled_blocks {
                        while let Some(remote) = shared.take_ready_controlled_block() {
                            let started = tokio::time::Instant::now();
                            let result = if controlled_tx_pool {
                                let controller = controller.clone();
                                let block = Arc::clone(&remote.block);
                                let task = tokio::task::spawn_blocking(move || controller.blocking_process_block(block));
                                // Keep this host runnable so its paused runtime can process
                                // tx-pool requests without advancing the simulation tick.
                                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                                while !task.is_finished() {
                                    if std::time::Instant::now() >= deadline {
                                        return Err(std::io::Error::other("controlled chain processing timed out"));
                                    }
                                    tokio::task::yield_now().await;
                                }
                                task.await.map_err(std::io::Error::other)?
                            } else {
                                controller.blocking_process_block(Arc::clone(&remote.block))
                            };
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
                                block_requests.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        packed::SyncMessageUnionReader::SendBlock(block) if drop_block && !dropped.swap(true, Ordering::Relaxed) => {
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
                        packed::RelayMessageUnionReader::GetRelayTransactions(_) => 2,
                        packed::RelayMessageUnionReader::RelayTransactions(_) => 4,
                        _ => 0,
                    };
                    relay_messages.fetch_or(bit, Ordering::Relaxed);
                    if drop_relay_request && bit == 2 && !dropped.swap(true, Ordering::Relaxed) {
                        record(&|| "fault drop-get-relay-transactions".into());
                        continue;
                    }
                }
                write_frame(&mut connection.as_mut().expect("connected stream").writer, id, &bytes).await?;
            }
        }
        if drop_relay_request && !request_expired && turmoil::elapsed() >= Duration::from_secs(32)
            && let Some(tx) = &transaction
            && !shared.state().already_known_tx(&tx.hash())
            && shared.state().unknown_tx_hashes().get_priority(&tx.hash()).is_none()
        {
            record(&|| "transaction-request-expired".into());
            request_expired = true;
        }
        if observe_tip && shared.active_chain().tip_header().hash() == expected_tip {
            if !chain_synchronized {
                record(&|| format!("tip {}", expected_tip));
                chain_ready.send(true).unwrap();
                chain_synchronized = true;
            }
            let transaction_received = if let Some(tx) = &transaction {
                let mut expected = std::collections::HashSet::from([tx.hash()]);
                if let Some(extra) = &extra_transaction { expected.insert(extra.hash()); }
                let count = expected.len();
                shared.shared().tx_pool_controller().fetch_txs_with_cycles(expected)
                    .await.unwrap().len() == count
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
    if result.is_ok() && drop_relay_request && reconnect_transport.is_none() {
        let hash = transaction.as_ref().expect("transaction to request").hash();
        let fetched = shared
            .shared()
            .tx_pool_controller()
            .fetch_txs_with_cycles(std::collections::HashSet::from([hash.clone()]))
            .await
            .expect("query follower transaction pool");
        assert!(
            fetched.is_empty(),
            "transaction unexpectedly reached the follower pool"
        );
        assert!(!shared.state().already_known_tx(&hash));
        assert!(
            shared
                .state()
                .unknown_tx_hashes()
                .get_priority(&hash)
                .is_none()
        );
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
    disconnected.store(true, Ordering::Relaxed);
    result
}

#[test]
fn two_node_trace_records_protocol_and_tip_events() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("trace");
    let mut stdout = tempfile::tempfile().unwrap();
    let mut stderr = tempfile::tempfile().unwrap();
    let journal = worker_journal();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .env(JOURNAL, journal.path())
        .args([
            "--exact",
            "relayer::tests::turmoil::two_simulated_nodes_sync_real_blocks",
            "--nocapture",
        ])
        .env("CKB_DST_SEEDS", "7")
        .env("CKB_DST_TWO_NODE_TRACE", &path)
        .stdout(std::process::Stdio::from(stdout.try_clone().unwrap()))
        .stderr(std::process::Stdio::from(stderr.try_clone().unwrap()))
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            child.wait().unwrap();
            eprintln!("{}", preserve_journal(journal));
            panic!("two-node trace child timed out");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let status = child.wait().unwrap();
    if !status.success() {
        eprintln!("{}", preserve_journal(journal));
        use std::io::{Read, Seek};
        let mut output = String::new();
        stdout.rewind().unwrap();
        stdout.read_to_string(&mut output).unwrap();
        stderr.rewind().unwrap();
        stderr.read_to_string(&mut output).unwrap();
        panic!("two-node trace child failed: {output}");
    }
    let trace = std::fs::read_to_string(path).unwrap();
    for expected in [
        "leader connected",
        "follower connected",
        "leader outgoing protocol=100",
        "follower incoming protocol=100",
        "follower timer protocol=100",
        "follower tip",
        "follower disconnected",
        "leader disconnected",
    ] {
        assert!(trace.contains(expected), "missing {expected} in trace");
    }
}

#[test]
fn two_simulated_nodes_sync_real_blocks() {
    for seed in [7, 19] {
        run_two_nodes(false, false, false, false, seed);
    }
}

#[test]
fn two_simulated_nodes_retry_a_lost_block() {
    for seed in [7, 19] {
        run_two_nodes(true, false, false, false, seed);
    }
}

#[test]
fn two_simulated_nodes_relay_verified_transaction() {
    for seed in [7, 19] {
        run_two_nodes(false, true, false, false, seed);
    }
}

#[test]
fn two_simulated_nodes_relay_after_block_loss() {
    run_two_nodes(true, true, false, false, 7);
}

#[test]
fn two_simulated_nodes_resume_after_link_hold() {
    for seed in [7, 19] {
        run_two_nodes(false, true, true, false, seed);
    }
}

#[test]
fn simulated_node_persists_synced_chain() {
    run_two_nodes(false, true, false, true, 7);
}

#[test]
fn simulated_node_cleans_up_after_invalid_protocol() {
    let (_fixture_chain, fixture_relayer, _) = build_chain(0);
    let consensus = fixture_relayer.shared().consensus().clone();
    let network = super::helper::dummy_network(fixture_relayer.shared().shared());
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
    assert!(disconnected.load(Ordering::Relaxed));
}

#[test]
fn controlled_block_sync_replays_across_processes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("blocks.trace");
    let run = |seed: u64, lose_block: bool, relay_tx: bool| {
        let test = if lose_block {
            "two_simulated_nodes_retry_a_lost_block"
        } else if relay_tx {
            "two_simulated_nodes_relay_verified_transaction"
        } else {
            "two_simulated_nodes_sync_real_blocks"
        };
        let mut stdout = tempfile::tempfile().unwrap();
        let mut stderr = tempfile::tempfile().unwrap();
        let journal = worker_journal();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .env(JOURNAL, journal.path())
            .args([
                "--exact",
                &format!("relayer::tests::turmoil::{test}"),
                "--nocapture",
            ])
            .env("CKB_DST_SEEDS", seed.to_string())
            .env("CKB_DST_TWO_NODE_TRACE", &path)
            .env("CKB_DST_CONTROLLED_BLOCKS", "1")
            .env(
                "CKB_DST_CONTROLLED_TX_POOL",
                if relay_tx { "1" } else { "0" },
            )
            .stdout(std::process::Stdio::from(stdout.try_clone().unwrap()))
            .stderr(std::process::Stdio::from(stderr.try_clone().unwrap()))
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while child.try_wait().unwrap().is_none() {
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                child.wait().unwrap();
                eprintln!("{}", preserve_journal(journal));
                panic!("controlled block child timed out: {test}, seed {seed}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let status = child.wait().unwrap();
        if !status.success() {
            eprintln!("{}", preserve_journal(journal));
            use std::io::{Read, Seek};
            let mut output = String::new();
            stdout.rewind().unwrap();
            stdout.read_to_string(&mut output).unwrap();
            stderr.rewind().unwrap();
            stderr.read_to_string(&mut output).unwrap();
            panic!("controlled block child failed: {test}, seed {seed}: {output}");
        }
        std::fs::read_to_string(&path).unwrap()
    };
    for (lose_block, relay_tx) in [(false, false), (true, false), (false, true)] {
        for seed in [7, 19] {
            let first = run(seed, lose_block, relay_tx);
            for expected in [
                "follower outgoing protocol=100 kind=GetBlocks",
                "leader outgoing protocol=100 kind=SendBlock",
                "follower chain-processed number=1",
                "follower chain-processed number=2",
                "follower chain-processed number=3",
                "follower tip",
            ] {
                assert!(
                    first.contains(expected),
                    "seed {seed}, loss={lose_block}: missing {expected}"
                );
            }
            let first_commit = first.find("follower chain-processed number=1").unwrap();
            let second_commit = first.find("follower chain-processed number=2").unwrap();
            let third_commit = first.find("follower chain-processed number=3").unwrap();
            assert!(first_commit < second_commit && second_commit < third_commit);
            if lose_block {
                let dropped = first
                    .find("leader fault drop-block")
                    .expect("block was dropped");
                let pending = first
                    .find("follower chain-pending count=2")
                    .expect("children queued");
                assert!(dropped < pending && pending < first_commit);
                assert!(
                    first
                        .matches("follower outgoing protocol=100 kind=GetBlocks")
                        .count()
                        >= 2,
                    "missing block retry"
                );
            }
            if relay_tx {
                for expected in [
                    "leader outgoing protocol=101 kind=RelayTransactionHashes",
                    "follower outgoing protocol=101 kind=GetRelayTransactions",
                    "leader outgoing protocol=101 kind=RelayTransactions",
                    "follower transaction-verified",
                ] {
                    assert!(first.contains(expected), "seed {seed}: missing {expected}");
                }
            }
            let second = run(seed, lose_block, relay_tx);
            if first != second {
                let a: Vec<_> = first.lines().collect();
                let b: Vec<_> = second.lines().collect();
                let index = a
                    .iter()
                    .zip(&b)
                    .position(|(a, b)| a != b)
                    .unwrap_or(a.len().min(b.len()));
                panic!(
                    "controlled block trace differs: seed {seed}, loss={lose_block}, relay={relay_tx}, event {index}: {:?} vs {:?}",
                    a.get(index),
                    b.get(index)
                );
            }
        }
    }
}

#[test]
fn seeded_two_nodes_replay_across_processes() {
    const TRACE: &str = "CKB_DST_IDLE_TWO_NODE_TRACE";
    if let Some(path) = std::env::var_os(TRACE) {
        let seed = std::env::var("CKB_DST_REPLAY_SEED")
            .unwrap()
            .parse()
            .unwrap();
        let relay_tx = std::env::var("CKB_DST_IDLE_RELAY").as_deref() == Ok("1");
        let hold_link = std::env::var("CKB_DST_IDLE_HOLD").as_deref() == Ok("1");
        let drop_request = std::env::var("CKB_DST_IDLE_DROP_REQUEST").as_deref() == Ok("1");
        let batch = std::env::var("CKB_DST_IDLE_BATCH").as_deref() == Ok("1");
        let reconnect = std::env::var("CKB_DST_IDLE_RECONNECT").as_deref() == Ok("1");
        std::fs::write(
            path,
            run_seeded_two_nodes(seed, relay_tx, hold_link, drop_request, batch, reconnect)
                .join("\n"),
        )
        .unwrap();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("idle.trace");
    let run = |seed: u64,
               relay_tx: bool,
               hold_link: bool,
               drop_request: bool,
               batch: bool,
               reconnect: bool| {
        let mut stdout = tempfile::tempfile().unwrap();
        let mut stderr = tempfile::tempfile().unwrap();
        let journal = worker_journal();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .env(JOURNAL, journal.path())
            .args([
                "--exact",
                "relayer::tests::turmoil::seeded_two_nodes_replay_across_processes",
                "--nocapture",
            ])
            .env(TRACE, &path)
            .env("CKB_DST_REPLAY_SEED", seed.to_string())
            .env("CKB_DST_IDLE_RELAY", if relay_tx { "1" } else { "0" })
            .env("CKB_DST_IDLE_HOLD", if hold_link { "1" } else { "0" })
            .env(
                "CKB_DST_IDLE_DROP_REQUEST",
                if drop_request { "1" } else { "0" },
            )
            .env("CKB_DST_IDLE_BATCH", if batch { "1" } else { "0" })
            .env("CKB_DST_IDLE_RECONNECT", if reconnect { "1" } else { "0" })
            .stdout(std::process::Stdio::from(stdout.try_clone().unwrap()))
            .stderr(std::process::Stdio::from(stderr.try_clone().unwrap()))
            .spawn()
            .unwrap();
        let scenario = format!(
            "seed={seed}, relay={relay_tx}, hold={hold_link}, drop={drop_request}, batch={batch}, reconnect={reconnect}"
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while child.try_wait().unwrap().is_none() {
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                child.wait().unwrap();
                eprintln!("{}", preserve_journal(journal));
                use std::io::{Read, Seek};
                let mut output = Vec::new();
                stdout.rewind().unwrap();
                stdout.read_to_end(&mut output).unwrap();
                stderr.rewind().unwrap();
                stderr.read_to_end(&mut output).unwrap();
                panic!(
                    "idle two-node child timed out ({scenario}): {}",
                    String::from_utf8_lossy(&output)
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let status = child.wait().unwrap();
        if !status.success() {
            eprintln!("{}", preserve_journal(journal));
            use std::io::{Read, Seek};
            let mut output = Vec::new();
            stdout.rewind().unwrap();
            stdout.read_to_end(&mut output).unwrap();
            stderr.rewind().unwrap();
            stderr.read_to_end(&mut output).unwrap();
            panic!(
                "idle two-node child failed ({scenario}), status {status}: {}",
                String::from_utf8_lossy(&output)
            );
        }
        std::fs::read_to_string(&path).unwrap()
    };
    for (relay_tx, hold_link, drop_request, batch, reconnect) in [
        (false, false, false, false, false),
        (true, false, false, false, false),
        (true, true, false, false, false),
        (true, false, true, false, false),
        (true, false, false, true, false),
        (true, false, false, true, true),
        (true, false, false, false, true),
        (true, false, true, false, true),
        (true, false, true, true, true),
        (true, true, true, false, true),
    ] {
        for seed in [7, 19] {
            let first = run(seed, relay_tx, hold_link, drop_request, batch, reconnect);
            for expected in [
                "leader connected",
                "follower connected",
                "leader outgoing protocol=100 kind=GetHeaders",
                "follower incoming protocol=100 kind=GetHeaders",
                "follower outgoing protocol=100 kind=SendHeaders",
                "leader incoming protocol=100 kind=SendHeaders",
                "follower outgoing protocol=100 kind=GetHeaders",
                "leader incoming protocol=100 kind=GetHeaders",
                "leader outgoing protocol=100 kind=SendHeaders",
                "follower incoming protocol=100 kind=SendHeaders",
                "follower timer protocol=101",
                "follower tip",
                "leader disconnected",
                "follower disconnected",
            ] {
                assert!(first.contains(expected), "seed {seed}: missing {expected}");
            }
            if relay_tx && !drop_request {
                for expected in [
                    "leader outgoing protocol=101 kind=RelayTransactionHashes",
                    "follower incoming protocol=101 kind=RelayTransactionHashes",
                    "follower outgoing protocol=101 kind=GetRelayTransactions",
                    "leader incoming protocol=101 kind=GetRelayTransactions",
                    "leader outgoing protocol=101 kind=RelayTransactions",
                    "follower incoming protocol=101 kind=RelayTransactions",
                    "follower transaction-verified",
                ] {
                    assert!(first.contains(expected), "seed {seed}: missing {expected}");
                }
            }
            if batch {
                for expected in [
                    "leader outgoing protocol=101 kind=RelayTransactionHashes count=2",
                    "follower outgoing protocol=101 kind=GetRelayTransactions count=2",
                    "leader outgoing protocol=101 kind=RelayTransactions count=2",
                    "follower transaction-verified",
                ] {
                    assert!(first.contains(expected), "seed {seed}: missing {expected}");
                }
            }
            if drop_request {
                for expected in [
                    "leader outgoing protocol=101 kind=RelayTransactionHashes",
                    "follower incoming protocol=101 kind=RelayTransactionHashes",
                    "follower outgoing protocol=101 kind=GetRelayTransactions",
                    "fault drop-get-relay-transactions",
                ] {
                    assert!(first.contains(expected), "seed {seed}: missing {expected}");
                }
            }
            if drop_request && !reconnect {
                let dropped = first
                    .find("follower fault drop-get-relay-transactions")
                    .expect("transaction request was dropped");
                let expired = first
                    .find("follower transaction-request-expired")
                    .expect("single-peer request expired");
                assert!(dropped < expired, "request must expire after it is dropped");
                assert!(
                    !first.contains("follower transaction-verified"),
                    "transaction unexpectedly arrived after the only request was dropped"
                );
                assert!(
                    !first.contains("leader incoming protocol=101 kind=GetRelayTransactions"),
                    "dropped request unexpectedly reached the leader"
                );
            }
            if reconnect {
                let verified = first
                    .find("follower transaction-verified")
                    .expect("transaction verified");
                let mut last_connected = 0;
                for node in ["leader", "follower"] {
                    let disconnected = first
                        .find(&format!("{node} session-disconnected peer=0"))
                        .expect("old session disconnected");
                    let connected = first
                        .find(&format!("{node} session-reconnected peer=1"))
                        .expect("new session connected");
                    let transport_closed = first
                        .find(&format!("{node} transport-disconnected"))
                        .expect("old stream closed");
                    let transport_opened = first
                        .find(&format!("{node} transport-reconnected"))
                        .expect("new stream connected");
                    assert!(
                        (!drop_request || verified > connected)
                            && (drop_request || verified < transport_closed)
                            && transport_closed < disconnected
                            && disconnected < transport_opened
                            && transport_opened < connected
                    );
                    last_connected = last_connected.max(connected);
                }
                let after_reconnect = &first[last_connected..];
                if drop_request {
                    let injected = first
                        .find("leader fault reannounce-transaction")
                        .expect("reannouncement injected");
                    assert!(
                        injected < verified,
                        "transaction must be verified after reannouncement"
                    );
                    for expected in [
                        "follower outgoing protocol=101 kind=GetRelayTransactions",
                        "leader incoming protocol=101 kind=GetRelayTransactions",
                        "leader outgoing protocol=101 kind=RelayTransactions",
                        "follower incoming protocol=101 kind=RelayTransactions",
                        "follower transaction-verified",
                    ] {
                        assert!(
                            after_reconnect.contains(expected),
                            "seed {seed}: missing {expected} after reconnect"
                        );
                    }
                }
                for expected in [
                    "leader outgoing protocol=100 kind=GetHeaders",
                    "follower incoming protocol=100 kind=GetHeaders",
                    "follower outgoing protocol=100 kind=GetHeaders",
                    "leader incoming protocol=100 kind=GetHeaders",
                    "follower transaction-retained-after-reconnect",
                ] {
                    assert!(
                        after_reconnect.contains(expected),
                        "seed {seed}: missing {expected} after reconnect"
                    );
                }
            }
            if hold_link {
                let hold = first.find("fault hold").expect("link held");
                let release = first.find("fault release").expect("link released");
                let sent = first
                    .find("leader outgoing protocol=101 kind=RelayTransactionHashes")
                    .expect("announcement sent");
                let received = first
                    .find("follower incoming protocol=101 kind=RelayTransactionHashes")
                    .expect("announcement delivered");
                assert!(
                    hold < sent && sent < release && release < received,
                    "announcement must be sent while held and received after release"
                );
                if drop_request {
                    let dropped = first
                        .find("follower fault drop-get-relay-transactions")
                        .expect("transaction request was dropped");
                    assert!(
                        received < dropped,
                        "request must follow the delayed announcement"
                    );
                }
            }
            let second = run(seed, relay_tx, hold_link, drop_request, batch, reconnect);
            if first != second {
                let first_lines: Vec<_> = first.lines().collect();
                let second_lines: Vec<_> = second.lines().collect();
                let index = first_lines
                    .iter()
                    .zip(&second_lines)
                    .position(|(a, b)| a != b)
                    .unwrap_or(first_lines.len().min(second_lines.len()));
                panic!(
                    "seed {seed}, relay={relay_tx}, hold={hold_link}, drop={drop_request}, batch={batch}, reconnect={reconnect}: traces differ at event {index}: {:?} vs {:?}",
                    first_lines.get(index),
                    second_lines.get(index)
                );
            }
        }
    }
}

// Both nodes begin with the same immutable chain fixture. The startup barrier
// keeps real database initialization outside the timed protocol exchange.
fn run_seeded_two_nodes(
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
    let (fixture_chain, fixture_relayer, always_success) = build_chain_at(0, REPLAY_EPOCH_MS);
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
        relay_tx.then(|| super::helper::new_transaction(&fixture_relayer, 0, &always_success));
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
    let network = super::helper::dummy_network(fixture_relayer.shared().shared());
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
        stop.send(true).unwrap();
        Ok(())
    });
    let result = ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run());
    drop(sim);
    drop(leader_scope.lock().unwrap().take());
    drop(follower_scope.lock().unwrap().take());
    result.unwrap();
    assert!(leader_disconnected.load(Ordering::Relaxed));
    assert!(follower_disconnected.load(Ordering::Relaxed));
    if relay_tx && !drop_request {
        assert_eq!(
            relay_messages.load(Ordering::Relaxed) & 7,
            7,
            "missing Relay transaction exchange"
        );
    }
    if drop_request {
        assert!(
            dropped.load(Ordering::Relaxed),
            "transaction request was not dropped"
        );
    }
    trace.lock().unwrap().clone()
}

fn run_two_nodes(drop_block: bool, relay_tx: bool, hold_link: bool, persist: bool, seed: u64) {
    use ckb_store::ChainStore;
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
    let (fixture_chain, fixture_relayer, always_success) = if trace.is_some() {
        build_chain_at(0, REPLAY_EPOCH_MS)
    } else {
        build_chain(0)
    };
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
    let transaction =
        relay_tx.then(|| super::helper::new_transaction(&fixture_relayer, 0, &always_success));
    let leader_transaction = transaction.clone();
    let leader_network = super::helper::dummy_network(fixture_relayer.shared().shared());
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
    assert!(leader_disconnected.load(Ordering::Relaxed));
    assert!(follower_disconnected.load(Ordering::Relaxed));
    if drop_block {
        assert!(dropped.load(Ordering::Relaxed));
        assert!(
            block_requests.load(Ordering::Relaxed) >= 1,
            "missing block was not requested again"
        );
    }
    if relay_tx {
        assert_eq!(
            relay_messages.load(Ordering::Relaxed) & 7,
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
            ckb_async_runtime::new_background_runtime(),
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

// Collect child output in files so a full pipe cannot block the watchdog.
pub(super) fn run_trace_child(
    test_name: &str,
    env_key: &str,
    env_value: &str,
    timeout: Duration,
) -> std::io::Result<std::process::Output> {
    use std::io::{Read, Seek};
    use std::process::{Command, Stdio};
    let mut stdout = tempfile::tempfile()?;
    let mut stderr = tempfile::tempfile()?;
    let journal = worker_journal();
    let mut child = Command::new(std::env::current_exe()?)
        .env(JOURNAL, journal.path())
        .args(["--exact", test_name, "--nocapture"])
        .env(env_key, env_value)
        .stdout(Stdio::from(stdout.try_clone()?))
        .stderr(Stdio::from(stderr.try_clone()?))
        .spawn()?;
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = child.kill();
                child.wait()?;
                let progress = preserve_journal(journal);
                stdout.rewind()?;
                stderr.rewind()?;
                let mut out = Vec::new();
                let mut err = Vec::new();
                stdout.read_to_end(&mut out)?;
                stderr.read_to_end(&mut err)?;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "trace child timed out: {progress}\n{test_name}, {env_key}={env_value}:\n{}\n{}",
                        String::from_utf8_lossy(&out),
                        String::from_utf8_lossy(&err)
                    ),
                ));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        }
    };
    if !status.success() {
        eprintln!("{}", preserve_journal(journal));
    }
    stdout.rewind()?;
    stderr.rewind()?;
    let mut out = Vec::new();
    let mut err = Vec::new();
    stdout.read_to_end(&mut out)?;
    stderr.read_to_end(&mut err)?;
    Ok(std::process::Output {
        status,
        stdout: out,
        stderr: err,
    })
}

#[test]
fn trace_child_watchdog_stops_a_hung_child() {
    const CHILD: &str = "CKB_DST_WATCHDOG_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        use std::io::Write;
        progress(|| "watchdog progress".into());
        println!("watchdog-child-stdout");
        std::io::stdout().flush().unwrap();
        eprintln!("watchdog-child-ready");
        loop {
            std::thread::park();
        }
    }
    let error = run_trace_child(
        "relayer::tests::turmoil::trace_child_watchdog_stops_a_hung_child",
        CHILD,
        "1",
        Duration::from_secs(5),
    )
    .expect_err("hung child must be stopped");
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert!(error.to_string().contains("watchdog-child-ready"));
    assert!(error.to_string().contains("watchdog-child-stdout"));
    let message = error.to_string();
    let path = message
        .split_once("DST progress: ")
        .unwrap()
        .1
        .lines()
        .next()
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        "watchdog progress\n"
    );
    std::fs::remove_file(path).unwrap();
}

#[test]
fn sync_and_relay_node_replays_across_processes() {
    const CHILD: &str = "CKB_TURMOIL_NODE_REPLAY";
    if let Ok(seed) = std::env::var(CHILD) {
        eprintln!(
            "NODE_TRACE={:?}",
            run_relay(seed.parse().unwrap(), false, true)
        );
        return;
    }
    let run = |seed: u64| {
        let output = run_trace_child(
            "relayer::tests::turmoil::sync_and_relay_node_replays_across_processes",
            CHILD,
            &seed.to_string(),
            Duration::from_secs(30),
        )
        .expect("run simulated node child");
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stderr)
            .unwrap()
            .lines()
            .find(|line| line.starts_with("NODE_TRACE="))
            .expect("node trace")
            .to_owned()
    };
    for seed in [7, 19] {
        assert_eq!(run(seed), run(seed), "seed {seed}");
    }
}

fn run_relay(seed: u64, hold_network: bool, drive_sync: bool) -> Vec<(Duration, String)> {
    run_relay_with_recording(seed, hold_network, drive_sync, false, false, None)
}

fn run_relay_with_recording(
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
    let network = super::helper::dummy_network(fixture_relayer.shared().shared());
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

#[test]
fn relay_simulation_replays_across_processes() {
    const CHILD: &str = "CKB_TURMOIL_RELAY_REPLAY";
    if let Ok(seed) = std::env::var(CHILD) {
        eprintln!(
            "RELAY_TRACE={:?}",
            run_relay(seed.parse().unwrap(), true, false)
        );
        return;
    }
    let run = |seed: u64| {
        let output = run_trace_child(
            "relayer::tests::turmoil::relay_simulation_replays_across_processes",
            CHILD,
            &seed.to_string(),
            Duration::from_secs(30),
        )
        .expect("run simulation child");
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stderr)
            .unwrap()
            .lines()
            .find(|line| line.starts_with("RELAY_TRACE="))
            .expect("relay trace")
            .to_owned()
    };
    for seed in [7, 19] {
        assert_eq!(run(seed), run(seed), "seed {seed}");
    }
}

#[test]
fn sync_received_requires_a_multithread_runtime() {
    use crate::synchronizer::Synchronizer;
    use futures::FutureExt;

    let (chain, relayer, _) = build_chain(0);
    let mut sync = Synchronizer::new(
        chain.chain_controller().clone(),
        Arc::clone(relayer.shared()),
    );
    let context: Arc<dyn CKBProtocolContext + Sync> =
        Arc::new(MockProtocolContext::new(SupportProtocols::Sync));
    let request = packed::SyncMessage::new_builder()
        .set(packed::GetHeaders::new_builder().build())
        .build();
    let mut sim = turmoil::Builder::new().rng_seed(7).build();
    sim.client("sync", async move {
        let result = std::panic::AssertUnwindSafe(sync.received(
            context,
            PeerIndex::from(0),
            request.as_bytes(),
        ))
        .catch_unwind()
        .await;
        let panic = result.expect_err("Sync unexpectedly ran on a single-thread runtime");
        let message = panic
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
            .unwrap_or_default();
        assert!(
            message.contains("can call blocking only when running on the multi-threaded runtime"),
            "unexpected panic: {message}"
        );
        Ok(())
    });
    ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run()).unwrap();
}

#[test]
fn sync_and_relay_complete_over_simulated_tcp() {
    run_sync(false, false);
}

#[test]
fn sync_recovers_after_simulated_header_delay() {
    run_sync(true, false);
}

#[test]
fn sync_retries_lost_block_after_virtual_timeout() {
    run_sync(false, true);
}

const SYNC_BLOCKS: u64 = 3;

#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct SyncFaults {
    #[serde(default)]
    lose_first_headers: bool,
    lost_header_requests: usize,
    header_delay_ms: u64,
    lost_block: Option<u64>,
    block_delay_ms: u64,
}

fn run_sync(hold_headers: bool, drop_block: bool) {
    let seed = std::env::var("CKB_TURMOIL_SYNC_REPLAY")
        .map(|value| value.parse().expect("integer replay seed"))
        .unwrap_or(7);
    run_sync_schedule(
        seed,
        SyncFaults {
            header_delay_ms: if hold_headers { 250 } else { 0 },
            lost_block: drop_block.then_some(1),
            ..Default::default()
        },
    );
}

fn run_sync_schedule(seed: u64, faults: SyncFaults) {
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

#[test]
fn sync_simulation_replays_across_processes() {
    let run = |test_name: &str, seed: u64| {
        let output = run_trace_child(
            test_name,
            "CKB_TURMOIL_SYNC_REPLAY",
            &seed.to_string(),
            Duration::from_secs(30),
        )
        .expect("run sync simulation child");
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stderr)
            .unwrap()
            .lines()
            .find(|line| line.starts_with("SYNC_TRACE="))
            .expect("sync trace")
            .to_owned()
    };
    for test in [
        "relayer::tests::turmoil::sync_and_relay_complete_over_simulated_tcp",
        "relayer::tests::turmoil::sync_recovers_after_simulated_header_delay",
        "relayer::tests::turmoil::sync_retries_lost_block_after_virtual_timeout",
    ] {
        for seed in [7, 19] {
            assert_eq!(run(test, seed), run(test, seed), "{test}, seed {seed}");
        }
    }
}
