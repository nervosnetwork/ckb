use super::helper::{
    MockProtocolContext, PoolMode, TimerUpdate, build_chain_pool_mode, build_fixture_chain,
    fixture_builder,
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

mod watchdog;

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

mod failover;
mod relay_schedule;
mod sync_schedule;
mod trace_case;
mod two_nodes;

use relay_schedule::run_relay_with_recording;
use sync_schedule::run_sync_schedule;
use two_nodes::{RelayTiming, run_seeded_two_nodes, run_two_nodes};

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
        // A one-byte buffer forces partial reads of both header and payload.
        let (mut writer, mut reader) = tokio::io::duplex(1);
        let send = tokio::spawn(async move {
            write_frame(
                &mut writer,
                SupportProtocols::Sync.protocol_id(),
                &[1, 2, 3],
            )
            .await?;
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
    check_protocol_sessions(shared, sync, relay, connected, connected, hash)
}

// Relay-only sessions also appear in the shared peer table, but never in Sync.
fn check_protocol_sessions(
    shared: &crate::SyncShared,
    sync: &MockProtocolContext,
    relay: &MockProtocolContext,
    sync_peers: &std::collections::HashSet<PeerIndex>,
    all_peers: &std::collections::HashSet<PeerIndex>,
    hash: &packed::Byte32,
) -> Result<(), String> {
    for (context, peers) in [(sync, sync_peers), (relay, all_peers)] {
        let mut expected: Vec<_> = peers.iter().copied().collect();
        expected.sort();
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
    if peers.len() != all_peers.len() {
        return Err(format!(
            "expected {all_peers:?}, shared state has {} peers",
            peers.len()
        ));
    }
    let mut started = 0;
    for &peer in all_peers {
        let entry = peers
            .get(&peer)
            .ok_or_else(|| format!("missing shared peer {peer:?}"))?;
        if entry.sync_started() && !sync_peers.contains(&peer) {
            return Err(format!("Sync started on Relay-only peer {peer:?}"));
        }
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
    let (_runtime, _chain, relayer, _) = build_fixture_chain(ckb_systemtime::unix_time_as_millis());
    let sync = MockProtocolContext::new(SupportProtocols::Sync).with_ban_recording();
    let relay = MockProtocolContext::new(SupportProtocols::RelayV3).with_ban_recording();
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

// Keep Tokio's paused clock from advancing during real chain verification.
// The host must stay runnable to dispatch new-block notifications.
async fn wait_for_tip(
    context: &MockProtocolContext,
    updates: &mut tokio::sync::watch::Receiver<packed::Byte32>,
    reached: impl Fn() -> bool,
    timeout: Duration,
) -> std::io::Result<()> {
    if reached() {
        return Ok(());
    }
    let start = tokio::time::Instant::now();
    let (cancel, stop) = std::sync::mpsc::channel::<()>();
    let mut deadline = tokio::task::spawn_blocking(move || {
        let _ = stop.recv_timeout(timeout);
    });
    let ready = tokio::select! {
        biased;
        result = &mut deadline => {
            result?;
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut, "block validation did not complete",
            ));
        }
        bans = context.wait_for_ban() => Err(std::io::Error::other(format!("block rejected: {bans:?}"))),
        // Release the watch read guard before waiting for worker shutdown.
        result = updates.wait_for(|_| reached()) => result.map(|_| ()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "chain tip notifications closed")
        }),
    };
    drop(cancel);
    deadline.await?;
    ready?;
    assert_eq!(
        start,
        tokio::time::Instant::now(),
        "virtual time advanced during verification"
    );
    Ok(())
}

#[test]
fn tip_wait_services_the_host_without_advancing_time() {
    let mut sim = turmoil::Builder::new().rng_seed(7).build();
    sim.client("peer", async {
        let (send, mut updates) = tokio::sync::watch::channel(packed::Byte32::zero());
        let reached = Arc::new(AtomicBool::new(false));
        let tip = Arc::clone(&reached);
        let start = tokio::time::Instant::now();
        tokio::spawn(async move {
            tip.store(true, Ordering::Release);
            send.send(packed::Byte32::zero()).unwrap();
        });
        let context = MockProtocolContext::new(SupportProtocols::Sync).with_ban_recording();
        wait_for_tip(
            &context,
            &mut updates,
            || reached.load(Ordering::Acquire),
            Duration::from_secs(5),
        )
        .await?;
        assert_eq!(tokio::time::Instant::now(), start);
        Ok(())
    });
    sim.run().unwrap();
}

#[tokio::test]
async fn tip_wait_reports_rejection_without_a_new_block() {
    let (_send, mut updates) = tokio::sync::watch::channel(packed::Byte32::zero());
    let context = MockProtocolContext::new(SupportProtocols::Sync).with_ban_recording();
    let reject = async {
        context.ban_peer(
            PeerIndex::from(0),
            Duration::from_secs(1),
            "invalid block".into(),
        );
    };
    let (result, ()) = tokio::join!(
        biased;
        wait_for_tip(&context, &mut updates, || false, Duration::from_secs(5)),
        reject,
    );
    assert!(result.unwrap_err().to_string().contains("invalid block"));
}

#[tokio::test]
async fn tip_wait_distinguishes_timeout_from_shutdown() {
    let (send, mut updates) = tokio::sync::watch::channel(packed::Byte32::zero());
    let context = MockProtocolContext::new(SupportProtocols::Sync).with_ban_recording();
    let timeout = wait_for_tip(&context, &mut updates, || false, Duration::ZERO)
        .await
        .unwrap_err();
    assert_eq!(timeout.kind(), std::io::ErrorKind::TimedOut);
    drop(send);
    let closed = wait_for_tip(&context, &mut updates, || false, Duration::from_secs(5))
        .await
        .unwrap_err();
    assert_eq!(closed.kind(), std::io::ErrorKind::BrokenPipe);
}

#[tokio::test(start_paused = true)]
async fn simulated_context_waits_for_the_complete_batch() {
    let context = MockProtocolContext::new(SupportProtocols::Sync);
    let peer = PeerIndex::from(0);
    context.send_message_to(peer, vec![1].into()).unwrap();
    context.send_message_to(peer, vec![2].into()).unwrap();
    context.wait_for_sent_messages(2).await;
    assert_eq!(context.take_sent_messages().len(), 2);

    // A notification left over from the previous batch must not satisfy this wait.
    let send = async {
        tokio::time::sleep(Duration::from_millis(5)).await;
        context.send_message_to(peer, vec![3].into()).unwrap();
    };
    let receive = async {
        context.wait_for_sent_messages(1).await;
        assert_eq!(context.take_sent_messages()[0].2.as_ref(), &[3]);
    };
    tokio::join!(receive, send);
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
fn simulated_relay_refills_rate_limit_on_virtual_time() {
    let (_runtime, _chain, mut relay, _) =
        build_fixture_chain(ckb_systemtime::unix_time_as_millis());
    let mut sim = turmoil::Builder::new().rng_seed(7).build();
    sim.client("relay", async move {
        let state = relay.shared().state();
        state.use_simulation_clock();
        let peer = PeerIndex::from(0);
        let other = PeerIndex::from(1);
        for id in [peer, other] {
            state.peers().sync_connected(id, false, false, true);
        }
        let context: Arc<dyn CKBProtocolContext + Sync> =
            Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
        let hashes = packed::RelayTransactionHashes::default();
        let message = packed::RelayMessageUnionReader::RelayTransactionHashes(hashes.as_reader());
        let mut announce = async |id| relay.try_process(Arc::clone(&context), id, message).await;
        for _ in 0..30 {
            assert!(announce(peer).await.is_ok());
        }
        assert!(announce(other).await.is_ok());
        // At 30 messages/s, one slot becomes available between 33 and 34 ms.
        tokio::time::sleep(Duration::from_millis(33)).await;
        assert_eq!(
            announce(peer).await.code(),
            crate::StatusCode::TooManyRequests
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(announce(peer).await.is_ok());
        assert_eq!(
            announce(peer).await.code(),
            crate::StatusCode::TooManyRequests
        );

        assert!(relay.rate_limiter.is_empty());
        assert_eq!(relay.simulation_limiter.as_ref().unwrap().len(), 2);
        tokio::time::sleep(Duration::from_secs(2)).await;
        relay.disconnected(context, peer).await;
        assert!(relay.simulation_limiter.as_ref().unwrap().is_empty());
        Ok(())
    });
    ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run()).unwrap();
}

#[test]
fn simulated_relay_sends_batches_in_peer_order() {
    let (_runtime, builder) = fixture_builder();
    let (shared, mut pack) = builder.build().unwrap();
    let chain = ckb_chain::ChainServiceScope::new(pack.take_chain_services_builder());
    let (sender, receiver) = ckb_channel::unbounded();
    let shared = Arc::new(crate::SyncShared::new(shared, Default::default(), receiver));
    let relayer = crate::Relayer::new(chain.chain_controller().clone(), shared);
    let mut sim = turmoil::Builder::new().rng_seed(7).build();
    sim.client("relay", async move {
        let state = relayer.shared().state();
        state.use_simulation_clock();
        let context = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
        let protocol: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&context) as _;
        let peers: Vec<_> = (0..8).map(PeerIndex::from).collect();
        for &peer in peers.iter().rev() {
            let mut info = simulated_peer(peer);
            info.protocols.insert(context.protocol_id(), "3".into());
            context.add_peer(info);
            state.peers().sync_connected(peer, false, false, true);
            let hash = packed::Byte32::from_slice(&[peer.value() as u8; 32]).unwrap();
            assert!(state.add_ask_for_txs(peer, vec![hash]).is_ok());
        }
        let destinations = || {
            context
                .take_sent_messages()
                .into_iter()
                .map(|(_, peer, _)| peer)
                .collect::<Vec<_>>()
        };
        tokio::time::sleep(Duration::from_millis(1)).await;
        relayer.ask_for_txs(&protocol).await;
        assert_eq!(destinations(), peers);
        sender
            .send(ckb_tx_pool::service::TxVerificationResult::Ok {
                original_peer: Some(peers[0]),
                tx_hash: packed::Byte32::from_slice(&[99; 32]).unwrap(),
            })
            .unwrap();
        relayer.send_bulk_of_tx_hashes(&protocol).await;
        assert_eq!(destinations(), peers[1..]);
        Ok(())
    });
    ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run()).unwrap();
}

// Characterize the current stale-peer behavior. A fix should change only the
// disconnected case, leaving B's active request and the online control intact.
#[test]
fn relay_consumes_unknown_parents_after_disconnect() {
    for case in trace_case::UNKNOWN_PARENTS {
        trace_case::check(case);
    }
}

fn check_delayed_unknown_parents(seed: u64, disconnect: bool, reconnects: u8, pressure: bool) {
    progress(|| format!("seed={seed} UnknownParents disconnect={disconnect}"));
    use crate::relayer::TX_HASHES_TOKEN;
    use ckb_tx_pool::service::TxVerificationResult;
    use ckb_types::{
        core::TransactionBuilder,
        packed::{Byte32, CellInput, CellOutput, OutPoint},
    };

    let (runtime, builder) = fixture_builder();
    let (shared, mut pack) = builder.build().unwrap();
    let epoch = shared.snapshot().tip_header().timestamp();
    let chain = ckb_chain::ChainServiceScope::new(pack.take_chain_services_builder());
    let pool = pack.take_tx_pool_builder();
    let sender = pool.tx_relay_sender();
    let receiver = pack.take_relay_tx_receiver();
    pool.start(super::helper::dummy_network(&shared));

    let [a, b] = [1, 2].map(PeerIndex::from);
    let [fresh, queued, active] = [1, 2, 3].map(|byte| Byte32::from_slice(&[byte; 32]).unwrap());
    let parents = [fresh.clone(), queued.clone(), active.clone()];
    let tx = TransactionBuilder::default()
        .inputs(
            parents
                .iter()
                .map(|hash| CellInput::new(OutPoint::new(hash.clone(), 0), 0)),
        )
        .output(
            CellOutput::new_builder()
                .capacity(50_000_000_000u64)
                .build(),
        )
        .output_data(packed::Bytes::default())
        .build();

    // Wait outside virtual time for the real orphan check, then restore the
    // exact result to the channel before driving Relay notifications.
    runtime
        .block_on(shared.tx_pool_controller().submit_remote_tx(tx, 0, a))
        .unwrap();
    let result = receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("orphan verification result");
    let TxVerificationResult::UnknownParents {
        peer,
        parents: missing,
    } = &result
    else {
        panic!("expected UnknownParents");
    };
    assert_eq!(*peer, a);
    assert_eq!(*missing, parents.into_iter().collect());

    let shared = Arc::new(crate::SyncShared::new(shared, Default::default(), receiver));
    let mut relay = crate::Relayer::new(chain.chain_controller().clone(), Arc::clone(&shared));
    let mut sync = crate::synchronizer::Synchronizer::new(
        chain.chain_controller().clone(),
        Arc::clone(&shared),
    );
    let mut sim = turmoil::Builder::new()
        .rng_seed(seed)
        .epoch(std::time::UNIX_EPOCH + Duration::from_millis(epoch))
        .simulation_duration(Duration::from_secs(65))
        .build();
    sim.client("relay", async move {
        shared.use_simulation_clock(1000);
        assert!(!shared.active_chain().is_initial_block_download());
        let state = shared.state();
        let context =
            Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3).with_ban_recording());
        let protocol: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&context) as _;
        let sync_context = Arc::new(MockProtocolContext::new(SupportProtocols::Sync));
        relay.init(Arc::clone(&protocol)).await;
        for peer in [a, b] {
            register_session(&sync_context, &context, peer, "3");
            sync.connected(Arc::clone(&sync_context) as _, peer, "3")
                .await;
            relay.connected(Arc::clone(&protocol), peer, "3").await;
        }

        let announce = |hash: Byte32| {
            packed::RelayMessage::new_builder()
                .set(
                    packed::RelayTransactionHashes::new_builder()
                        .tx_hashes(vec![hash])
                        .build(),
                )
                .build()
                .as_bytes()
        };
        let requests = || {
            let mut sent = Vec::new();
            for (id, peer, bytes) in context.take_sent_messages() {
                assert_eq!(id, context.protocol_id());
                let message = packed::RelayMessageReader::from_slice(&bytes).unwrap();
                let packed::RelayMessageUnionReader::GetRelayTransactions(batch) =
                    message.to_enum()
                else {
                    panic!("expected GetRelayTransactions")
                };
                sent.extend(
                    batch
                        .tx_hashes()
                        .iter()
                        .map(|hash| (peer, hash.to_entity())),
                );
            }
            sent.sort();
            progress(|| {
                format!(
                    "{} queue={} requests={sent:?}",
                    replay_now_ns(),
                    state.unknown_tx_hashes().len()
                )
            });
            sent
        };

        let tick = context
            .take_notifications()
            .into_iter()
            .find_map(|(delay, token)| (token == ASK_FOR_TXS_TOKEN).then_some(delay))
            .unwrap();
        // B has one in-flight request and one queued announcement when
        // Relay processes the delayed result. Only the third hash is new.
        relay
            .received(Arc::clone(&protocol), b, announce(active.clone()))
            .await;
        tokio::time::sleep(tick).await;
        relay.notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN).await;
        assert_eq!(requests(), [(b, active.clone())]);
        let deadline = state
            .unknown_tx_hashes()
            .get_priority(&active)
            .unwrap()
            .next_request_at();
        relay
            .received(Arc::clone(&protocol), b, announce(queued.clone()))
            .await;

        sender.send(result).unwrap();
        if disconnect {
            unregister_session(&sync_context, &context, a);
            relay.disconnected(Arc::clone(&protocol), a).await;
            sync.disconnected(Arc::clone(&sync_context) as _, a).await;
            assert_eq!(context.full_relay_connected_peers(), [b]);
        }
        for index in 0..reconnects {
            let peer = PeerIndex::from(3 + usize::from(index));
            register_session(&sync_context, &context, peer, "3");
            sync.connected(Arc::clone(&sync_context) as _, peer, "3")
                .await;
            relay.connected(Arc::clone(&protocol), peer, "3").await;
            assert!(context.full_relay_connected_peers().contains(&peer));
            tokio::time::sleep(tick).await;
            unregister_session(&sync_context, &context, peer);
            relay.disconnected(Arc::clone(&protocol), peer).await;
            sync.disconnected(Arc::clone(&sync_context) as _, peer)
                .await;
            assert_eq!(context.full_relay_connected_peers(), [b]);
            assert_eq!(state.peers().state.len(), 1);
            progress(|| format!("{} churn {peer:?}", replay_now_ns()));
        }
        assert_eq!(state.unknown_tx_hashes().len(), 2);
        // Leave B one registration below its limit when the delayed result arrives.
        let mut filler = Vec::new();
        if pressure {
            let limit = ckb_constant::sync::MAX_UNKNOWN_TX_HASHES_SIZE_PER_PEER;
            for i in 0..limit - 3 {
                let mut bytes = [0u8; 32];
                bytes[..8].copy_from_slice(&(i as u64).to_le_bytes());
                filler.push(Byte32::from_slice(&bytes).unwrap());
            }
            assert!(state.add_ask_for_txs(b, filler.clone()).is_ok());
            assert_eq!(state.unknown_tx_hashes().len(), limit - 1);
        }
        tokio::time::sleep(tick * 2).await;
        relay.notify(Arc::clone(&protocol), TX_HASHES_TOKEN).await;
        if pressure {
            let size = state.unknown_tx_hashes().len();
            progress(|| format!("{} pressure queue={size}", replay_now_ns()));
            assert_eq!(
                size,
                ckb_constant::sync::MAX_UNKNOWN_TX_HASHES_SIZE_PER_PEER
            );
            state.mark_as_known_txs(filler.into_iter());
        }
        {
            let queue = state.unknown_tx_hashes();
            assert_eq!(queue.len(), 3);
            assert_eq!(queue.get_priority(&fresh).unwrap().requesting_peer(), None);
            assert_eq!(queue.get_priority(&queued).unwrap().requesting_peer(), None);
            let pending = queue.get_priority(&active).unwrap();
            assert_eq!(pending.requesting_peer(), Some(b));
            assert_eq!(pending.next_request_at(), deadline);
        }
        tokio::time::sleep(tick).await;
        relay.notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN).await;
        // The context captures send attempts even when A has disconnected.
        assert_eq!(requests(), [(a, fresh), (b, queued.clone())]);
        let retry = ckb_constant::sync::RETRY_ASK_TX_TIMEOUT_INCREASE + tick;
        tokio::time::sleep(retry).await;
        relay.notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN).await;
        assert_eq!(requests(), [(a, queued), (a, active)]);
        assert_eq!(state.unknown_tx_hashes().len(), 2);
        tokio::time::sleep(retry).await;
        relay.notify(protocol, ASK_FOR_TXS_TOKEN).await;
        assert!(requests().is_empty());
        assert!(state.unknown_tx_hashes().is_empty());
        assert!(context.take_bans().is_empty());
        progress(|| format!("{} queue drained", replay_now_ns()));
        Ok(())
    });
    ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run()).unwrap();
}

#[test]
fn relay_retries_failed_send_at_virtual_timeout() {
    let (_runtime, chain, mut relayer, _) =
        build_fixture_chain(ckb_systemtime::unix_time_as_millis());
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
    let (_runtime, builder) = fixture_builder();
    let mode = if full {
        PoolMode::Held
    } else {
        PoolMode::Closed
    };
    let (_chain, mut relayer, _, _held_pool) =
        build_chain_pool_mode(0, ckb_systemtime::unix_time_as_millis(), mode, builder);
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
    let (_runtime, chain, mut relayer, _) =
        build_fixture_chain(ckb_systemtime::unix_time_as_millis());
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
    let (_runtime, chain, mut relayer, _) = build_fixture_chain(REPLAY_EPOCH_MS);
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
        // The restart scenario retries on the BlockDownload OS thread.
        std::thread::scope(|scope| {
            scope
                .spawn(|| assert!(inflight.insert(peer, block.clone())))
                .join()
                .unwrap();
        });
        inflight.prune(0);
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
    check_ibd_failover(7);
}

fn check_ibd_failover(seed: u64) {
    let (_runtime, _chain, relayer, _) = build_fixture_chain(1);
    let consensus = relayer.shared().consensus().clone();
    let (outbound, mut receiver) = tokio::sync::mpsc::channel(4);
    let context = Arc::new(MockProtocolContext::with_outbound(
        SupportProtocols::Sync,
        outbound,
    ));
    let protocol: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&context) as _;
    let peers = [PeerIndex::from(0), PeerIndex::from(1)];
    let mut sim = turmoil::Builder::new()
        .rng_seed(seed)
        .epoch(std::time::UNIX_EPOCH + Duration::from_millis(REPLAY_EPOCH_MS))
        .simulation_duration(Duration::from_secs(5))
        .build();
    sim.client("sync", async move {
        let handle = ckb_async_runtime::Handle::new(tokio::runtime::Handle::current(), None);
        let (shared, mut pack) = ckb_shared::SharedBuilder::with_temp_db_and_handle(handle)
            .consensus(consensus)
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
        for peer in peers.into_iter().rev() {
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
        assert_eq!(first, peers[0]);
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
        assert_eq!(second, peers[1]);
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
    let (_runtime, _chain, relayer, _) = build_fixture_chain(ckb_systemtime::unix_time_as_millis());
    let consensus = relayer.shared().consensus().clone();
    let mut sim = turmoil::Builder::new()
        .rng_seed(7)
        .simulation_duration(Duration::from_secs(20))
        .build();
    sim.client("sync", async move {
        let handle = ckb_async_runtime::Handle::new(tokio::runtime::Handle::current(), None);
        let (shared, mut pack) = SharedBuilder::with_temp_db_and_handle(handle)
            .consensus(consensus)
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
    let trace = watchdog::node_trace(
        "two_simulated_nodes_sync_real_blocks",
        7,
        "CKB_DST_TWO_NODE_TRACE",
        "sync",
        |_| {},
    );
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
        run_two_nodes(false, RelayTiming::Disabled, false, false, seed);
    }
}

#[test]
fn two_simulated_nodes_retry_a_lost_block() {
    for seed in two_node_seeds() {
        run_two_nodes(true, RelayTiming::Disabled, false, false, seed);
    }
}

#[test]
fn two_simulated_nodes_relay_verified_transaction() {
    for seed in two_node_seeds() {
        run_two_nodes(false, RelayTiming::AfterTip, false, false, seed);
    }
}

#[test]
fn two_simulated_nodes_verify_transaction_during_block_download() {
    for seed in two_node_seeds() {
        run_two_nodes(false, RelayTiming::DuringDownload, false, false, seed);
    }
}

#[test]
fn two_simulated_nodes_relay_after_block_loss() {
    run_two_nodes(true, RelayTiming::AfterTip, false, false, 7);
}

#[test]
fn two_simulated_nodes_resume_after_link_hold() {
    for seed in two_node_seeds() {
        run_two_nodes(false, RelayTiming::AfterTip, true, false, seed);
    }
}

#[test]
fn simulated_node_persists_synced_chain() {
    run_two_nodes(false, RelayTiming::AfterTip, false, true, 7);
}

#[test]
fn simulated_node_cleans_up_fixture_runtime() {
    let task = std::thread::spawn(|| {
        let (_runtime, _chain, relay, _) = build_fixture_chain(REPLAY_EPOCH_MS);
        // Use the underlying Tokio handle so the probe itself holds no CKB guard.
        relay
            .shared()
            .shared()
            .async_handle()
            .clone()
            .into_inner()
            .spawn(std::future::pending::<()>())
    })
    .join()
    .unwrap();
    assert!(
        task.is_finished(),
        "fixture runtime outlived the test thread"
    );
    assert!(
        futures::executor::block_on(task)
            .unwrap_err()
            .is_cancelled()
    );
}

#[test]
fn simulated_node_cleans_up_after_invalid_protocol() {
    two_nodes::check_invalid_protocol_cleanup();
}

#[test]
fn controlled_block_sync_replays_across_processes() {
    let run = |seed: u64, lose_block: bool, relay_tx: bool| {
        let test = if lose_block {
            "two_simulated_nodes_retry_a_lost_block"
        } else if relay_tx {
            "two_simulated_nodes_relay_verified_transaction"
        } else {
            "two_simulated_nodes_sync_real_blocks"
        };
        watchdog::node_trace(
            test,
            seed,
            "CKB_DST_TWO_NODE_TRACE",
            "controlled",
            |command| {
                command.env("CKB_DST_CONTROLLED_BLOCKS", "1").env(
                    "CKB_DST_CONTROLLED_TX_POOL",
                    if relay_tx { "1" } else { "0" },
                );
            },
        )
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
    let run = |seed: u64,
               relay_tx: bool,
               hold_link: bool,
               drop_request: bool,
               batch: bool,
               reconnect: bool| {
        let scenario = format!(
            "relay={relay_tx}, hold={hold_link}, drop={drop_request}, batch={batch}, reconnect={reconnect}"
        );
        watchdog::node_trace(
            "seeded_two_nodes_replay_across_processes",
            seed,
            TRACE,
            &scenario,
            |command| {
                command
                    .env("CKB_DST_REPLAY_SEED", seed.to_string())
                    .env("CKB_DST_IDLE_RELAY", if relay_tx { "1" } else { "0" })
                    .env("CKB_DST_IDLE_HOLD", if hold_link { "1" } else { "0" })
                    .env(
                        "CKB_DST_IDLE_DROP_REQUEST",
                        if drop_request { "1" } else { "0" },
                    )
                    .env("CKB_DST_IDLE_BATCH", if batch { "1" } else { "0" })
                    .env("CKB_DST_IDLE_RECONNECT", if reconnect { "1" } else { "0" });
            },
        )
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
        (true, true, true, true, false),
        (true, true, true, true, true),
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
                ] {
                    assert!(first.contains(expected), "seed {seed}: missing {expected}");
                }
                if !drop_request || reconnect {
                    assert!(
                        first.contains(
                            "leader outgoing protocol=101 kind=RelayTransactions count=2"
                        )
                    );
                    assert!(first.contains("follower transaction-verified"));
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
                    let dropped = first
                        .find("follower fault drop-get-relay-transactions")
                        .unwrap();
                    assert!(dropped < first.find("transport-disconnected").unwrap());
                    assert!(
                        !first[..last_connected]
                            .contains("leader incoming protocol=101 kind=GetRelayTransactions")
                    );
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

pub(super) fn run_trace_child(
    test_name: &str,
    env_key: &str,
    env_value: &str,
    timeout: Duration,
) -> std::io::Result<std::process::Output> {
    let (output, _) = watchdog::run(
        test_name,
        timeout,
        0,
        &format!("{env_key}={env_value}"),
        |command| {
            command.env(env_key, env_value);
        },
    )?;
    Ok(output)
}

#[test]
fn trace_child_watchdog_stops_a_hung_child() {
    const CHILD: &str = "CKB_DST_WATCHDOG_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        use std::io::Write;
        progress(|| "watchdog progress".into());
        println!("watchdog-child-stdout");
        eprintln!("worker-scratch={}", std::env::temp_dir().display());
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
    let scratch = message
        .lines()
        .find_map(|line| line.strip_prefix("worker-scratch="))
        .unwrap();
    assert!(
        !std::path::Path::new(scratch).exists(),
        "worker scratch leaked"
    );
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
    assert!(
        message.contains("last event: watchdog progress"),
        "{message}"
    );
    assert!(message.contains("journal age"), "{message}");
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
            watchdog::trace_timeout(),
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
            watchdog::trace_timeout(),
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

    let (_runtime, chain, relayer, _) = build_fixture_chain(ckb_systemtime::unix_time_as_millis());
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    outbound: bool,
    #[serde(default)]
    lose_first_headers: bool,
    #[serde(default)]
    churn_during_retry: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    sustained_churn: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    reverse_blocks: bool,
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
            watchdog::trace_timeout(),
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
