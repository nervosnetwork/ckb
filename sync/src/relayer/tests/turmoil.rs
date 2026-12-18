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

mod relay_schedule;
mod sync_schedule;
mod two_nodes;

use relay_schedule::run_relay_with_recording;
use sync_schedule::run_sync_schedule;
use two_nodes::{run_seeded_two_nodes, run_two_nodes};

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

fn two_node_seeds() -> Vec<u64> {
    let seeds = super::tentacle_turmoil::simulation_seeds();
    if std::env::var_os("CKB_DST_TWO_NODE_TRACE").is_some() {
        assert_eq!(
            seeds.len(),
            1,
            "set exactly one CKB_DST_SEEDS value per two-node trace"
        );
    }
    seeds
}

#[test]
fn two_simulated_nodes_sync_real_blocks() {
    for seed in two_node_seeds() {
        run_two_nodes(false, false, false, false, seed);
    }
}

#[test]
fn two_simulated_nodes_retry_a_lost_block() {
    for seed in two_node_seeds() {
        run_two_nodes(true, false, false, false, seed);
    }
}

#[test]
fn two_simulated_nodes_relay_verified_transaction() {
    for seed in two_node_seeds() {
        run_two_nodes(false, true, false, false, seed);
    }
}

#[test]
fn two_simulated_nodes_relay_after_block_loss() {
    run_two_nodes(true, true, false, false, 7);
}

#[test]
fn two_simulated_nodes_resume_after_link_hold() {
    for seed in two_node_seeds() {
        run_two_nodes(false, true, true, false, seed);
    }
}

#[test]
fn simulated_node_persists_synced_chain() {
    run_two_nodes(false, true, false, true, 7);
}

#[test]
fn simulated_node_cleans_up_after_invalid_protocol() {
    two_nodes::check_invalid_protocol_cleanup();
}

#[test]
fn controlled_block_sync_replays_across_processes() {
    let dir = tempfile::tempdir().unwrap();
    let run = |seed: u64, lose_block: bool, relay_tx: bool| {
        let path = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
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
            .env("CKB_DST_TWO_NODE_TRACE", path.path())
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
        let progress = std::fs::read_to_string(journal.path()).unwrap();
        let runs: Vec<_> = progress
            .lines()
            .filter_map(|line| line.strip_prefix("seed=")?.split_whitespace().next())
            .collect();
        assert_eq!(runs, [seed.to_string()], "unexpected child runs for {test}");
        std::fs::read_to_string(path.path()).unwrap()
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
