//! Sync handlers with independent stores and Turmoil TCP connections.
use super::*;
use crate::synchronizer::{NOT_IBD_BLOCK_FETCH_TOKEN, SEND_GET_HEADERS_TOKEN, Synchronizer};
use ckb_chain::ChainServiceScope;
use ckb_chain_spec::consensus::Consensus;
use ckb_store::ChainStore;
use ckb_types::packed::Byte32;

mod continuous;
pub(super) mod late_backup;
pub(super) use continuous::{Schedule, run_continuous};

struct Node {
    sync: Synchronizer,
    context: Arc<MockProtocolContext>,
    trace: Vec<String>,
    chain: ChainServiceScope,
}

// Chain workers run on OS threads. Wait in wall time without advancing the
// simulated clock or preventing the host from servicing notifications.
pub(super) async fn wait_for_chain_worker(
    stage: &'static str,
    ready: impl Fn() -> bool + Send + 'static,
) {
    if ready() {
        return;
    }
    let now = tokio::time::Instant::now();
    tokio::task::spawn_blocking(move || {
        let start = std::time::Instant::now();
        while !ready() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "timed out waiting for {stage}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    })
    .await
    .unwrap();
    assert_eq!(
        now,
        tokio::time::Instant::now(),
        "clock advanced during {stage}"
    );
}

#[test]
fn chain_worker_wait_keeps_the_host_running_at_the_same_tick() {
    let mut sim = turmoil::Builder::new().rng_seed(7).build();
    sim.client("peer", async {
        let ready = Arc::new(AtomicBool::new(false));
        let signal = Arc::clone(&ready);
        tokio::spawn(async move { signal.store(true, Ordering::Release) });
        let start = tokio::time::Instant::now();
        wait_for_chain_worker("test worker", move || ready.load(Ordering::Acquire)).await;
        assert_eq!(tokio::time::Instant::now(), start);
        Ok(())
    });
    sim.run().unwrap();
}

impl Node {
    async fn new(consensus: Consensus, height: u64) -> Self {
        Self::with_held_pool(consensus, height).await.0
    }

    async fn with_held_pool(
        consensus: Consensus,
        height: u64,
    ) -> (Self, ckb_tx_pool::TxPoolServiceBuilder) {
        let handle = ckb_async_runtime::Handle::new(tokio::runtime::Handle::current(), None);
        let (shared, mut pack) = ckb_shared::SharedBuilder::with_temp_db_and_handle(handle)
            .consensus(consensus)
            .build()
            .unwrap();
        let chain = ChainServiceScope::new(pack.take_chain_services_builder());
        crate::tests::util::generate_blocks(&shared, chain.chain_controller(), height);
        let shared = Arc::new(crate::SyncShared::new(
            shared,
            Default::default(),
            pack.take_relay_tx_receiver(),
        ));
        (
            Self::start(shared, chain).await,
            pack.take_tx_pool_builder(),
        )
    }

    async fn start(shared: Arc<crate::SyncShared>, chain: ChainServiceScope) -> Self {
        // Sync skips fetch notifications while the startup scan is running.
        let controller = chain.chain_controller().clone();
        wait_for_chain_worker("startup scan", move || {
            !controller.is_verifying_unverified_blocks_on_startup()
        })
        .await;
        shared.use_simulation_clock(1_000);
        let mut sync = Synchronizer::new(chain.chain_controller().clone(), shared);
        sync.inline_blocking_for_simulation();
        let context =
            Arc::new(MockProtocolContext::new(SupportProtocols::Sync).with_ban_recording());
        sync.init(Arc::clone(&context) as _).await;
        Self {
            sync,
            context,
            trace: Vec::new(),
            chain,
        }
    }

    fn record(&mut self, event: impl std::fmt::Display) {
        let entry = format!("{} {event}", replay_now_ns());
        progress(|| entry.clone());
        self.trace.push(entry);
    }

    async fn connect(&mut self, peer: PeerIndex) {
        self.record(format!("connect {peer:?}"));
        let mut info = simulated_peer(peer);
        info.protocols
            .insert(self.context.protocol_id(), "3".into());
        self.context.add_peer(info);
        self.sync
            .connected(Arc::clone(&self.context) as _, peer, "3")
            .await;
    }

    async fn disconnect(&mut self, peer: PeerIndex) {
        self.record(format!("disconnect {peer:?}"));
        self.sync
            .disconnected(Arc::clone(&self.context) as _, peer)
            .await;
        self.context.remove_peer(peer);
        assert!(!self.sync.shared().state().peers().state.contains_key(&peer));
        assert!(self.context.take_bans().is_empty());
    }

    async fn deliver(&mut self, peer: PeerIndex, bytes: Vec<u8>) {
        self.record(format!(
            "incoming {peer:?} {:?}",
            ckb_hash::blake2b_256(&bytes)
        ));
        self.sync
            .received(Arc::clone(&self.context) as _, peer, bytes.into())
            .await;
    }

    async fn receive(&mut self, peer: PeerIndex, socket: &mut TcpStream) {
        let (id, bytes) = read_frame(socket).await.unwrap();
        assert_eq!(id, self.context.protocol_id());
        self.deliver(peer, bytes).await;
    }

    async fn send(&mut self, peer: PeerIndex, socket: &mut TcpStream, count: usize, limit: usize) {
        self.context.wait_for_sent_messages(count).await;
        let sent = self.context.take_sent_messages();
        assert_eq!(sent.len(), count);
        for (id, to, bytes) in sent.into_iter().take(limit) {
            assert_eq!((id, to), (self.context.protocol_id(), peer));
            self.record(format!(
                "outgoing {to:?} {:?}",
                ckb_hash::blake2b_256(&bytes)
            ));
            write_frame(socket, id, &bytes).await.unwrap();
        }
    }

    async fn request(&mut self, peer: PeerIndex, socket: &mut TcpStream, token: u64) {
        if token == NOT_IBD_BLOCK_FETCH_TOKEN {
            // The verifier publishes the tip before clearing its transient
            // status and header. A fetch in between can request the tip again.
            let shared = Arc::clone(self.sync.shared());
            let tip = shared.active_chain().tip_header().hash();
            wait_for_chain_worker("verified tip cleanup", move || {
                shared
                    .shared()
                    .get_block_status(&tip)
                    .contains(ckb_shared::block_status::BlockStatus::BLOCK_VALID)
            })
            .await;
        }
        self.record(format!("notify {token}"));
        self.sync
            .notify(Arc::clone(&self.context) as _, token)
            .await;
        self.send(peer, socket, 1, 1).await;
    }

    fn check_inflight(&self, peer: PeerIndex, hashes: &[Byte32], first: usize) {
        let inflight = self.sync.shared().state().read_inflight_blocks();
        assert_eq!(inflight.total_inflight_count(), hashes.len() - first);
        assert_eq!(inflight.peer_inflight_count(peer), hashes.len() - first);
        for (index, hash) in hashes.iter().enumerate().skip(first) {
            let key = (index as u64 + 1, hash.clone()).into();
            assert_eq!(inflight.inflight_state_by_block(&key).unwrap().peer, peer);
        }
    }
}

#[test]
fn reassigned_block_gets_a_fresh_download_timeout() {
    use ckb_constant::sync::BLOCK_DOWNLOAD_TIMEOUT;

    let timeout = Duration::from_millis(BLOCK_DOWNLOAD_TIMEOUT);
    let consensus = fixture_consensus();
    let mut sim = turmoil::Builder::new()
        .rng_seed(7)
        .epoch(std::time::UNIX_EPOCH + Duration::from_millis(REPLAY_EPOCH_MS))
        .simulation_duration(timeout * 2)
        .build();
    sim.client("c", async move {
        let mut c = Node::new(consensus, 0).await;
        let shared = Arc::clone(c.sync.shared());
        let state = shared.state();
        let [a, b] = [0, 1].map(PeerIndex::from);
        c.connect(a).await;
        c.connect(b).await;

        // Assign requests explicitly to isolate timeout accounting from peer selection.
        let hashes = [Byte32::zero()];
        let block: ckb_types::BlockNumberAndHash = (1, hashes[0].clone()).into();
        assert!(state.write_inflight_blocks().insert(a, block.clone()));
        c.check_inflight(a, &hashes, 0);
        tokio::time::sleep(timeout / 2).await;
        c.disconnect(a).await;
        c.check_inflight(a, &hashes, hashes.len());
        assert!(state.write_inflight_blocks().insert(b, block));
        c.check_inflight(b, &hashes, 0);

        // A's deadline has passed. B's request must survive through its own deadline.
        let tick = Duration::from_millis(1);
        for delay in [timeout / 2 + tick, timeout / 2 - tick] {
            tokio::time::sleep(delay).await;
            state.write_inflight_blocks().prune(0);
            c.check_inflight(b, &hashes, 0);
        }
        tokio::time::sleep(tick).await;
        state.write_inflight_blocks().prune(0);
        c.check_inflight(b, &hashes, hashes.len());
        c.disconnect(b).await;
        Ok(())
    });
    ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run()).unwrap();
}

enum Source {
    Primary,
    Middle,
    Final(u64),
    RelayPrimary(tokio::sync::oneshot::Receiver<()>),
    RelayBackup(bool),
}

async fn serve(consensus: Consensus, mut role: Source) -> turmoil::Result {
    let mut source = Node::new(consensus, SYNC_BLOCKS).await;
    let listener = TcpListener::bind("0.0.0.0:2345").await?;
    let (mut socket, _) = listener.accept().await?;
    let peer = PeerIndex::from(0);
    source.connect(peer).await;
    source.receive(peer, &mut socket).await;
    source.send(peer, &mut socket, 1, 1).await;
    let (id, request) = read_frame(&mut socket).await?;
    assert_eq!(id, source.context.protocol_id());
    // A buffers block 2 on the wire. The middle source closes after block 2.
    let first = match role {
        Source::Primary | Source::RelayPrimary(_) => 1,
        Source::Middle | Source::RelayBackup(_) => 2,
        Source::Final(first) => first,
    };
    let hashes = (first..=SYNC_BLOCKS)
        .map(|n| source.sync.shared().store().get_block_hash(n).unwrap())
        .collect::<Vec<_>>();
    let count = hashes.len();
    let expected = packed::SyncMessage::new_builder()
        .set(
            packed::GetBlocks::new_builder()
                .block_hashes(hashes)
                .build(),
        )
        .build();
    assert_eq!(request, expected.as_slice());
    source.deliver(peer, request).await;
    // The sources script Relay messages on the same streams as real Sync replies.
    let relay = SupportProtocols::RelayV3.protocol_id();
    if matches!(role, Source::RelayPrimary(_) | Source::RelayBackup(_)) {
        let announcement = packed::RelayTransactionHashes::new_builder()
            .tx_hashes(vec![relay_tx().hash()])
            .build();
        let message = packed::RelayMessage::new_builder()
            .set(announcement)
            .build();
        write_frame(&mut socket, relay, message.as_slice()).await?;
        if matches!(role, Source::RelayBackup(true)) {
            write_frame(&mut socket, relay, message.as_slice()).await?;
        }
    }
    if let Source::RelayPrimary(dropped) = &mut role {
        // Keep the primary connected until C has actually dropped its request.
        dropped.await?;
    }
    let limit = match role {
        Source::Primary => 2,
        Source::Middle | Source::RelayPrimary(_) => 1,
        Source::Final(_) | Source::RelayBackup(_) => count,
    };
    source.send(peer, &mut socket, count, limit).await;
    if matches!(role, Source::Primary) {
        drop(socket);
        source.disconnect(peer).await;
        let (mut socket, _) = listener.accept().await?;
        let new_peer = PeerIndex::from(1);
        source.connect(new_peer).await;
        source.receive(new_peer, &mut socket).await;
        source.send(new_peer, &mut socket, 1, 1).await;
        assert_eq!(socket.read(&mut [0]).await?, 0);
        source.disconnect(new_peer).await;
    } else {
        if matches!(role, Source::RelayBackup(_)) {
            let (id, bytes) = read_frame(&mut socket).await?;
            assert_eq!(id, relay);
            assert_eq!(bytes, relay_request().as_slice());
            let tx = packed::RelayTransaction::new_builder()
                .transaction(relay_tx().data())
                .build();
            let reply = packed::RelayTransactions::new_builder()
                .transactions(vec![tx])
                .build();
            let message = packed::RelayMessage::new_builder().set(reply).build();
            write_frame(&mut socket, relay, message.as_slice()).await?;
        }
        if matches!(role, Source::Final(_) | Source::RelayBackup(_)) {
            assert_eq!(socket.read(&mut [0]).await?, 0);
        }
        drop(socket);
        source.disconnect(peer).await;
    }
    Ok(())
}

#[test]
fn three_node_sync_failover() {
    const TRACE: &str = "CKB_DST_FAILOVER_TRACE";
    let Some(path) = std::env::var_os(TRACE) else {
        for seed in [7, 19] {
            for early in [false, true] {
                let run = || {
                    watchdog::node_trace(
                        "failover::three_node_sync_failover",
                        seed,
                        TRACE,
                        &format!("early={early}"),
                        |cmd| {
                            cmd.env("CKB_DST_EARLY_REPLY", early.to_string());
                        },
                    )
                };
                assert_eq!(run(), run(), "seed={seed}, early={early}");
            }
        }
        return;
    };
    let seed = std::env::var("CKB_DST_SEEDS")
        .unwrap()
        .parse::<u64>()
        .unwrap();
    let early = std::env::var("CKB_DST_EARLY_REPLY")
        .unwrap()
        .parse::<bool>()
        .unwrap();
    run_failover(seed, Scenario::Replay { early, path }).unwrap();
}

enum Scenario {
    Replay {
        early: bool,
        path: std::ffi::OsString,
    },
    IdleFetch,
    IdleDownload,
    SlowProgress,
}

#[test]
fn three_node_sync_failover_detects_stalls() {
    // Total delay exceeds the window, but each block arrives in time.
    run_failover(7, Scenario::SlowProgress).unwrap();
    for (scenario, height, inflight) in
        [(Scenario::IdleFetch, 1, 0), (Scenario::IdleDownload, 2, 1)]
    {
        let error = run_failover(7, scenario).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains(&format!(
                "Sync stalled for {STALL_WINDOW:?} at height {height},"
            )),
            "{message}"
        );
        assert!(
            message.contains(&format!("inflight={inflight}")),
            "{message}"
        );
    }
}

// Five fetch intervals are a budget for a healthy link in this fixture only.
const STALL_WINDOW: Duration = Duration::from_secs(1);

async fn watch_progress(
    shared: &crate::SyncShared,
    peer: PeerIndex,
    goal: u64,
    mut updates: tokio::sync::watch::Receiver<Byte32>,
) -> std::io::Result<()> {
    let state = shared.state();
    let target = state
        .peers()
        .get_best_known_header(peer)
        .expect("backup header");
    assert_eq!(target.hash(), state.shared_best_header().hash());
    let mut height = shared.active_chain().tip_header().number();
    assert!(
        height < goal && goal <= target.number(),
        "backup must be ahead"
    );
    while height < goal {
        let advanced = updates.wait_for(|_| shared.active_chain().tip_header().number() > height);
        match tokio::time::timeout(STALL_WINDOW, advanced).await {
            Ok(Ok(_)) => height = shared.active_chain().tip_header().number(),
            Ok(Err(_)) => return Err(std::io::Error::other("tip notifications closed")),
            Err(_) => {
                let inflight = state.read_inflight_blocks().peer_inflight_count(peer);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "Sync stalled for {STALL_WINDOW:?} at height {height}, peer={peer:?}, target={goal}, inflight={inflight}"
                    ),
                ));
            }
        }
    }
    Ok(())
}

fn run_failover(seed: u64, scenario: Scenario) -> turmoil::Result {
    let early = matches!(scenario, Scenario::Replay { early: true, .. });
    progress(|| format!("seed={seed} early={early}"));
    let consensus = fixture_consensus();
    let mut sim = turmoil::Builder::new()
        .rng_seed(seed)
        .epoch(std::time::UNIX_EPOCH + Duration::from_millis(REPLAY_EPOCH_MS))
        .simulation_duration(Duration::from_secs(10))
        .build();
    sim.client("a", serve(consensus.clone(), Source::Primary));
    sim.client("b", serve(consensus.clone(), Source::Final(2)));
    sim.client("c", async move {
        let mut c = Node::new(consensus, 0).await;
        let shared = Arc::clone(c.sync.shared());
        let mut updates = shared
            .shared()
            .notify_controller()
            .watch_new_block("failover")
            .await;
        let [a, b, new_a] = [0, 1, 2].map(PeerIndex::from);
        tokio::time::sleep(Duration::from_millis(10)).await;
        // Ask both sources before processing either response, so both
        // peers advertise the same tip to C.
        let mut primary = TcpStream::connect(("a", 2345)).await?;
        let mut backup = TcpStream::connect(("b", 2345)).await?;
        c.connect(a).await;
        c.request(a, &mut primary, SEND_GET_HEADERS_TOKEN).await;
        c.connect(b).await;
        c.request(b, &mut backup, SEND_GET_HEADERS_TOKEN).await;
        c.receive(a, &mut primary).await;
        c.receive(b, &mut backup).await;
        let tip = shared.state().shared_best_header();
        assert_eq!(tip.number(), SYNC_BLOCKS);
        let hashes = expected_hashes(&shared, &tip.hash());
        c.request(a, &mut primary, NOT_IBD_BLOCK_FETCH_TOKEN).await;
        c.check_inflight(a, &hashes, 0);
        c.receive(a, &mut primary).await;
        let (id, late) = read_frame(&mut primary).await?;
        assert_eq!(id, c.context.protocol_id());
        wait_for_tip(
            &c.context,
            &mut updates,
            || shared.active_chain().tip_header().number() == 1,
            Duration::from_secs(5),
        )
        .await?;
        c.record("block 1 verified");
        c.check_inflight(a, &hashes, 1);
        assert_eq!(primary.read(&mut [0]).await?, 0);
        drop(primary);
        c.disconnect(a).await;
        assert_eq!(
            shared.state().read_inflight_blocks().total_inflight_count(),
            0
        );
        assert!(c.context.get_peer(b).is_some());
        let monitor = watch_progress(&shared, b, SYNC_BLOCKS, updates.clone());
        let recover = async {
            match scenario {
                Scenario::IdleFetch => tokio::time::sleep(STALL_WINDOW * 2).await,
                Scenario::SlowProgress => tokio::time::sleep(STALL_WINDOW * 3 / 5).await,
                Scenario::IdleDownload | Scenario::Replay { .. } => {}
            }
            // Drive the next fetch callback without waiting for a download timeout.
            // The expected destination is only checked after Sync selects it.
            c.request(b, &mut backup, NOT_IBD_BLOCK_FETCH_TOKEN).await;
            c.check_inflight(b, &hashes, 1);
            let mut reconnected = TcpStream::connect(("a", 2345)).await?;
            c.connect(new_a).await;
            c.request(new_a, &mut reconnected, SEND_GET_HEADERS_TOKEN)
                .await;
            c.receive(new_a, &mut reconnected).await;
            c.check_inflight(b, &hashes, 1);
            // The old frame was buffered before EOF. Never relabel it with the new session ID.
            let (id, second) = read_frame(&mut backup).await?;
            assert_eq!(id, c.context.protocol_id());
            assert_eq!(second, late);
            let mut buffered = Some(late);
            if early {
                c.deliver(a, buffered.take().unwrap()).await;
                let remaining = shared.state().read_inflight_blocks().peer_inflight_count(b);
                c.record(format!("after old reply: {remaining} outstanding on B"));
                assert!(!shared.state().peers().state.contains_key(&a));
                // The buffered reply is for block 2. Block 3 still belongs to B.
                let last = (SYNC_BLOCKS, tip.hash()).into();
                let inflight = shared.state().read_inflight_blocks();
                assert_eq!(inflight.inflight_state_by_block(&last).unwrap().peer, b);
            }
            c.deliver(b, second).await;
            c.check_inflight(b, &hashes, 2);
            if matches!(scenario, Scenario::IdleDownload | Scenario::SlowProgress) {
                wait_for_tip(
                    &c.context,
                    &mut updates,
                    || shared.active_chain().tip_header().number() == 2,
                    Duration::from_secs(5),
                )
                .await?;
                // Keep the last response buffered on the healthy connection.
                let delay = if matches!(scenario, Scenario::SlowProgress) {
                    STALL_WINDOW * 3 / 5
                } else {
                    STALL_WINDOW * 2
                };
                tokio::time::sleep(delay).await;
            }
            c.receive(b, &mut backup).await;
            wait_for_tip(
                &c.context,
                &mut updates,
                || shared.active_chain().tip_header().hash() == tip.hash(),
                Duration::from_secs(5),
            )
            .await?;
            Ok::<_, std::io::Error>((reconnected, buffered))
        };
        let (_, (reconnected, buffered)) = tokio::try_join!(biased; monitor, recover)?;
        assert_eq!(
            shared.state().read_inflight_blocks().total_inflight_count(),
            0
        );
        // In the control case B must finish independently of the buffered reply.
        if let Some(bytes) = buffered {
            c.deliver(a, bytes).await;
            assert_eq!(shared.active_chain().tip_header().hash(), tip.hash());
        }
        assert!(!shared.state().peers().state.contains_key(&a));
        for peer in [b, new_a] {
            assert!(shared.state().peers().state.contains_key(&peer));
        }
        assert!(c.context.take_bans().is_empty());
        assert_eq!(shared.state().peers().state.len(), 2);
        for (i, hash) in hashes.iter().enumerate() {
            assert_eq!(shared.store().get_block_hash(i as u64 + 1).unwrap(), *hash);
        }
        c.record(format!("tip {:?}", tip.hash()));
        drop(backup);
        drop(reconnected);
        c.disconnect(b).await;
        c.disconnect(new_a).await;
        assert!(shared.state().peers().state.is_empty());
        assert_eq!(shared.state().n_sync_started().load(Ordering::Acquire), 0);
        assert_eq!(c.context.sent_messages_len(), 0);
        if let Scenario::Replay { path, .. } = scenario {
            std::fs::write(path, c.trace.join("\n"))?;
        }
        Ok(())
    });
    ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run())
}

fn expected_hashes(shared: &crate::SyncShared, tip: &Byte32) -> Vec<Byte32> {
    let chain = shared.active_chain();
    (1..=SYNC_BLOCKS)
        .map(|n| chain.get_ancestor(tip, n).unwrap().hash())
        .collect()
}

fn fixture_consensus() -> Consensus {
    let (_runtime, builder) = fixture_builder();
    let (_chain, relay, _, _) =
        build_chain_pool_mode(0, REPLAY_EPOCH_MS, PoolMode::Closed, builder);
    relay.shared().consensus().clone()
}

#[test]
fn four_node_sync_failover() {
    const TRACE: &str = "CKB_DST_FOUR_NODE_TRACE";
    let Some(path) = std::env::var_os(TRACE) else {
        for seed in [7, 19] {
            let run = || {
                watchdog::node_trace(
                    "failover::four_node_sync_failover",
                    seed,
                    TRACE,
                    "two disconnects",
                    |_| {},
                )
            };
            assert_eq!(run(), run(), "seed={seed}");
        }
        return;
    };
    let seed = std::env::var("CKB_DST_SEEDS").unwrap().parse().unwrap();
    progress(|| format!("seed={seed} two disconnects"));
    run_cascade(seed, Cascade::Replay(path)).unwrap();
}

enum Cascade {
    Replay(std::ffi::OsString),
    DropHeaders,
}

#[test]
fn four_node_sync_failover_detects_missing_headers() {
    let error = run_cascade(7, Cascade::DropHeaders).unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("GetHeaders stalled at height 2"),
        "{message}"
    );
    assert!(message.contains("phase=started"), "{message}");
}

fn run_cascade(seed: u64, scenario: Cascade) -> turmoil::Result {
    let consensus = fixture_consensus();
    let mut sim = turmoil::Builder::new()
        .rng_seed(seed)
        .epoch(std::time::UNIX_EPOCH + Duration::from_millis(REPLAY_EPOCH_MS))
        .simulation_duration(Duration::from_secs(10))
        .build();
    sim.client("a", serve(consensus.clone(), Source::Primary));
    sim.client("b", serve(consensus.clone(), Source::Middle));
    sim.client("c", serve(consensus.clone(), Source::Final(3)));
    sim.client("d", async move {
        let mut d = Node::new(consensus, 0).await;
        let shared = Arc::clone(d.sync.shared());
        let mut updates = shared
            .shared()
            .notify_controller()
            .watch_new_block("cascade")
            .await;
        let [a, b, c, new_a] = [0, 1, 2, 3].map(PeerIndex::from);
        tokio::time::sleep(Duration::from_millis(10)).await;
        let mut first = TcpStream::connect(("a", 2345)).await?;
        let mut middle = TcpStream::connect(("b", 2345)).await?;
        let mut last = TcpStream::connect(("c", 2345)).await?;
        for (peer, socket) in [(a, &mut first), (b, &mut middle)] {
            d.connect(peer).await;
            d.request(peer, socket, SEND_GET_HEADERS_TOKEN).await;
        }
        d.connect(c).await;
        let header_deadline = tokio::time::Instant::now() + STALL_WINDOW;
        d.request(c, &mut last, SEND_GET_HEADERS_TOKEN).await;
        d.receive(a, &mut first).await;
        d.receive(b, &mut middle).await;
        let tip = shared.state().shared_best_header();
        assert_eq!(tip.number(), SYNC_BLOCKS);
        let hashes = expected_hashes(&shared, &tip.hash());

        // Check C's real response before delaying or dropping its dispatch.
        let (id, headers) =
            tokio::time::timeout_at(header_deadline, read_frame(&mut last)).await??;
        assert_eq!(id, d.context.protocol_id());
        let msg = packed::SyncMessageReader::from_slice(&headers).unwrap();
        let packed::SyncMessageUnionReader::SendHeaders(reply) = msg.to_enum() else {
            panic!("expected SendHeaders from C")
        };
        assert_eq!(
            reply
                .headers()
                .iter()
                .map(|h| h.calc_header_hash())
                .collect::<Vec<_>>(),
            hashes
        );
        let mut late = None;
        for (index, (peer, mut socket)) in [(a, first), (b, middle)].into_iter().enumerate() {
            let height = index as u64 + 1;
            let monitor = watch_progress(&shared, peer, height, updates.clone());
            let fetch = async {
                d.request(peer, &mut socket, NOT_IBD_BLOCK_FETCH_TOKEN)
                    .await;
                d.check_inflight(peer, &hashes, index);
                let (id, block) = read_frame(&mut socket).await?;
                assert_eq!(id, d.context.protocol_id());
                if peer == b {
                    assert_eq!(late.as_ref(), Some(&block));
                }
                d.deliver(peer, block).await;
                if peer == a {
                    let (id, bytes) = read_frame(&mut socket).await?;
                    assert_eq!(id, d.context.protocol_id());
                    late = Some(bytes);
                }
                wait_for_tip(
                    &d.context,
                    &mut updates,
                    || shared.active_chain().tip_header().number() == height,
                    Duration::from_secs(5),
                )
                .await
            };
            tokio::try_join!(biased; monitor, fetch)?;
            assert_eq!(shared.active_chain().tip_header().hash(), hashes[index]);
            d.record(format!("block {height} verified"));
            d.check_inflight(peer, &hashes, index + 1);
            assert_eq!(socket.read(&mut [0]).await?, 0);
            d.disconnect(peer).await;
            d.check_inflight(peer, &hashes, hashes.len());
        }

        // Progress on A and B must not restart C's header deadline.
        assert!(d.context.get_peer(c).is_some());
        assert_eq!(shared.state().peers().state.len(), 1);
        assert!(shared.state().peers().get_best_known_header(c).is_none());
        assert!(tokio::time::Instant::now() < header_deadline);
        let dispatch = async {
            if matches!(scenario, Cascade::DropHeaders) {
                d.record("dropped C headers");
                d.receive(c, &mut last).await;
            } else {
                d.deliver(c, headers).await;
            }
        };
        tokio::time::timeout_at(header_deadline, dispatch)
            .await
            .map_err(|_| {
                let (phase, _) = shared
                    .state()
                    .peers()
                    .state
                    .get(&c)
                    .unwrap()
                    .chain_sync
                    .header_phase();
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "GetHeaders stalled at height {}, peer={c:?}, phase={phase}",
                        shared.active_chain().tip_header().number()
                    ),
                )
            })?;
        let monitor = watch_progress(&shared, c, SYNC_BLOCKS, updates.clone());
        let finish = async {
            d.request(c, &mut last, NOT_IBD_BLOCK_FETCH_TOKEN).await;
            d.check_inflight(c, &hashes, 2);
            let mut reconnected = TcpStream::connect(("a", 2345)).await?;
            d.connect(new_a).await;
            d.request(new_a, &mut reconnected, SEND_GET_HEADERS_TOKEN)
                .await;
            d.receive(new_a, &mut reconnected).await;
            d.check_inflight(c, &hashes, 2);
            d.deliver(a, late.expect("buffered block 2 from A")).await;
            d.check_inflight(c, &hashes, 2);
            for old in [a, b] {
                assert!(!shared.state().peers().state.contains_key(&old));
                assert_eq!(
                    shared
                        .state()
                        .read_inflight_blocks()
                        .peer_inflight_count(old),
                    0
                );
            }
            d.receive(c, &mut last).await;
            wait_for_tip(
                &d.context,
                &mut updates,
                || shared.active_chain().tip_header().hash() == tip.hash(),
                Duration::from_secs(5),
            )
            .await?;
            Ok::<_, std::io::Error>(reconnected)
        };
        let (_, reconnected) = tokio::try_join!(biased; monitor, finish)?;
        d.check_inflight(c, &hashes, hashes.len());
        d.record(format!("tip {:?}", tip.hash()));
        drop(last);
        drop(reconnected);
        d.disconnect(c).await;
        d.disconnect(new_a).await;
        assert!(shared.state().peers().state.is_empty());
        assert_eq!(shared.state().n_sync_started().load(Ordering::Acquire), 0);
        assert_eq!(d.context.sent_messages_len(), 0);
        if let Cascade::Replay(path) = scenario {
            std::fs::write(path, d.trace.join("\n"))?;
        }
        Ok(())
    });
    ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run())
}

fn relay_tx() -> ckb_types::core::TransactionView {
    ckb_types::core::TransactionBuilder::default().build()
}

fn relay_request() -> packed::RelayMessage {
    let request = packed::GetRelayTransactions::new_builder()
        .tx_hashes(vec![relay_tx().hash()])
        .build();
    packed::RelayMessage::new_builder().set(request).build()
}

#[test]
fn three_node_sync_relay_failover() {
    // Keep the two Relay-first baselines shared with the load test. Cover the
    // other announcement modes with Sync first, without adding load workers.
    let sync_first = [
        trace_case::Case::Failover {
            seed: 7,
            delay_ms: 0,
            drop_backup: false,
            repeat_backup: true,
            sync_first: true,
        },
        trace_case::Case::Failover {
            seed: 19,
            delay_ms: 100,
            drop_backup: true,
            repeat_backup: true,
            sync_first: true,
        },
    ];
    for case in trace_case::FAILOVER.into_iter().chain(sync_first) {
        eprintln!("checking {case:?}");
        trace_case::check(case);
    }
}

#[test]
#[ignore = "full Sync/Relay matrix runs two isolated workers per combination"]
fn sync_relay_failover_matrix() {
    for seed in crate::relayer::tests::tentacle_turmoil::simulation_seeds() {
        for sync_first in [false, true] {
            for delay_ms in [0, 100] {
                // Recovery requires at least one announcement from B to reach C.
                for (drop_backup, repeat_backup) in [(false, false), (false, true), (true, true)] {
                    let case = trace_case::Case::Failover {
                        seed,
                        delay_ms,
                        drop_backup,
                        repeat_backup,
                        sync_first,
                    };
                    eprintln!("checking {case:?}");
                    trace_case::check(case);
                }
            }
        }
    }
}

pub(super) fn joint_worker(
    seed: u64,
    delay_ms: u64,
    drop_backup: bool,
    sync_first: bool,
    repeat_backup: bool,
) {
    progress(|| format!("seed={seed} Sync and Relay failover"));
    let consensus = fixture_consensus();
    let mut sim = turmoil::Builder::new()
        .rng_seed(seed)
        .epoch(std::time::UNIX_EPOCH + Duration::from_millis(REPLAY_EPOCH_MS))
        .simulation_duration(Duration::from_secs(40))
        .build();
    let (drop_tx, drop_rx) = tokio::sync::oneshot::channel();
    sim.client("a", serve(consensus.clone(), Source::RelayPrimary(drop_rx)));
    sim.client(
        "b",
        serve(consensus.clone(), Source::RelayBackup(repeat_backup)),
    );
    sim.client("c", async move {
        // Relay rolls back the known hash if submission fails. Keep the
        // queue open without running verification on this synthetic body.
        let (mut c, _pool) = Node::with_held_pool(consensus, 0).await;
        let shared = Arc::clone(c.sync.shared());
        let mut updates = shared
            .shared()
            .notify_controller()
            .watch_new_block("joint-failover")
            .await;
        let mut relay =
            crate::Relayer::new(c.chain.chain_controller().clone(), Arc::clone(&shared));
        let context =
            Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3).with_ban_recording());
        let protocol: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&context) as _;
        relay.init(Arc::clone(&protocol)).await;
        let interval = context
            .take_notifications()
            .into_iter()
            .find_map(|(delay, token)| (token == ASK_FOR_TXS_TOKEN).then_some(delay))
            .unwrap();
        let [a, b] = [0, 1].map(PeerIndex::from);
        tokio::time::sleep(Duration::from_millis(10)).await;
        let mut primary = TcpStream::connect(("a", 2345)).await?;
        let mut backup = TcpStream::connect(("b", 2345)).await?;
        for (peer, socket) in [(a, &mut primary), (b, &mut backup)] {
            register_session(&c.context, &context, peer, "3");
            c.sync
                .connected(Arc::clone(&c.context) as _, peer, "3")
                .await;
            relay.connected(Arc::clone(&protocol), peer, "3").await;
            c.request(peer, socket, SEND_GET_HEADERS_TOKEN).await;
        }
        c.receive(a, &mut primary).await;
        c.receive(b, &mut backup).await;
        let best = shared.state().shared_best_header();
        assert_eq!(best.number(), SYNC_BLOCKS);
        let tip = best.hash();
        let hashes = expected_hashes(&shared, &tip);
        let hash = relay_tx().hash();
        let owner = || {
            shared
                .state()
                .unknown_tx_hashes()
                .get_priority(&hash)
                .and_then(|p| p.requesting_peer())
        };
        // Dispatch each announcement and a Relay tick while its source owns the downloads.
        let announce = async |c: &mut Node,
                              relay: &mut crate::Relayer,
                              peer,
                              socket: &mut TcpStream,
                              first| {
            c.request(peer, socket, NOT_IBD_BLOCK_FETCH_TOKEN).await;
            let (id, bytes) = read_frame(socket).await?;
            assert_eq!(id, context.protocol_id());
            let message = packed::RelayMessageReader::from_slice(&bytes).unwrap();
            let packed::RelayMessageUnionReader::RelayTransactionHashes(batch) = message.to_enum()
            else {
                panic!("expected announcement from {peer:?}");
            };
            assert_eq!(batch.tx_hashes().len(), 1);
            assert_eq!(batch.tx_hashes().get(0).unwrap().to_entity(), hash);
            if peer == b && delay_ms != 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            if peer == b && drop_backup {
                c.record("dropped B announcement");
            } else {
                relay
                    .received(Arc::clone(&protocol), peer, bytes.clone().into())
                    .await;
            }
            if peer == b && repeat_backup {
                let (retry_id, retry) = read_frame(socket).await?;
                assert_eq!(retry_id, id);
                assert_eq!(retry, bytes);
                relay
                    .received(Arc::clone(&protocol), peer, retry.into())
                    .await;
                c.record("B repeated announcement");
            }
            if peer != b || !drop_backup || repeat_backup {
                assert!(
                    shared
                        .state()
                        .unknown_tx_hashes()
                        .get_priority(&hash)
                        .is_some()
                );
                if peer == b {
                    c.record("B reannounced");
                }
            }
            tokio::time::sleep(interval).await;
            relay.notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN).await;
            if peer == b && context.sent_messages_len() > 0 {
                c.record("B retry queued during download");
            }
            c.check_inflight(peer, &hashes, first);
            Ok::<_, std::io::Error>(())
        };
        announce(&mut c, &mut relay, a, &mut primary, 0).await?;
        assert_eq!(
            context.take_sent_messages(),
            vec![(context.protocol_id(), a, relay_request().as_bytes())]
        );
        assert_eq!(owner(), Some(a));
        let retry_deadline = tokio::time::Instant::now()
            + ckb_constant::sync::RETRY_ASK_TX_TIMEOUT_INCREASE
            + interval * 2;
        c.record("dropped A request");
        drop_tx.send(()).unwrap();
        c.receive(a, &mut primary).await;
        wait_for_tip(
            &c.context,
            &mut updates,
            || shared.active_chain().tip_header().hash() == hashes[0],
            Duration::from_secs(5),
        )
        .await?;
        c.check_inflight(a, &hashes, 1);
        assert_eq!(primary.read(&mut [0]).await?, 0);
        drop(primary);
        if sync_first {
            c.disconnect(a).await;
            c.check_inflight(a, &hashes, hashes.len());
            c.record("Sync disconnected first");
        }
        relay.disconnected(Arc::clone(&protocol), a).await;
        context.remove_peer(a);
        if !sync_first {
            // Relay teardown alone must not discard the Sync download.
            c.check_inflight(a, &hashes, 1);
            c.disconnect(a).await;
        }
        // Compare both protocol views with the shared peer table only after
        // both disconnect callbacks have completed.
        let remaining = [b].into_iter().collect();
        check_session_state(&shared, &c.context, &context, &remaining, &hash).unwrap();
        c.check_inflight(a, &hashes, hashes.len());

        let monitor = watch_progress(&shared, b, SYNC_BLOCKS, updates.clone());
        let download = async {
            announce(&mut c, &mut relay, b, &mut backup, 1).await?;
            c.receive(b, &mut backup).await;
            c.receive(b, &mut backup).await;
            wait_for_tip(
                &c.context,
                &mut updates,
                || shared.active_chain().tip_header().hash() == tip,
                Duration::from_secs(5),
            )
            .await
        };
        tokio::try_join!(biased; monitor, download)?;
        c.check_inflight(b, &hashes, hashes.len());
        c.record("tip verified");
        assert!(!shared.state().already_known_tx(&hash));
        // Accept a retry on the first tick or after the old response window.
        while context.sent_messages_len() == 0 {
            assert!(
                shared
                    .state()
                    .unknown_tx_hashes()
                    .get_priority(&hash)
                    .is_some(),
                "Relay removed the pending hash before requesting it from B"
            );
            assert!(
                tokio::time::Instant::now() < retry_deadline,
                "Relay retry overdue after Sync reached the tip, owner={:?}",
                owner()
            );
            tokio::time::sleep(interval).await;
            relay.notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN).await;
        }
        let sent = context.take_sent_messages();
        assert_eq!(
            sent,
            vec![(context.protocol_id(), b, relay_request().as_bytes())]
        );
        assert_eq!(owner(), Some(b));
        c.record("B request");
        write_frame(&mut backup, sent[0].0, &sent[0].2).await?;
        let (id, bytes) = read_frame(&mut backup).await?;
        assert_eq!(id, context.protocol_id());
        relay.received(Arc::clone(&protocol), b, bytes.into()).await;
        assert!(shared.state().already_known_tx(&hash));
        assert!(
            shared
                .state()
                .unknown_tx_hashes()
                .get_priority(&hash)
                .is_none()
        );
        assert_eq!(shared.active_chain().tip_header().hash(), tip);
        for (height, expected) in (1..=SYNC_BLOCKS).zip(&hashes) {
            assert_eq!(&shared.store().get_block_hash(height).unwrap(), expected);
        }
        c.check_inflight(b, &hashes, hashes.len());
        check_session_state(&shared, &c.context, &context, &remaining, &hash).unwrap();
        c.record("transaction known");
        drop(backup);
        relay.disconnected(protocol, b).await;
        context.remove_peer(b);
        c.disconnect(b).await;
        assert!(context.take_bans().is_empty());
        assert_eq!(context.sent_messages_len(), 0);
        assert_eq!(c.context.sent_messages_len(), 0);
        assert!(shared.state().peers().state.is_empty());
        assert_eq!(shared.state().n_sync_started().load(Ordering::Acquire), 0);

        Ok(())
    });
    ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run()).unwrap();
}
