//! Multiple downloads and verified transactions on the same three nodes.
use super::*;
use crate::relayer::TX_HASHES_TOKEN;
use crate::relayer::tests::{helper, tentacle_turmoil::simulation_seeds};
use ckb_types::core::TransactionView;
use rand::{Rng, SeedableRng, rngs::StdRng};
use std::{collections::HashSet, path::PathBuf};

mod fanout;
mod soak;
use fanout::{Delivery, Fanout};

#[derive(Clone, Debug)]
struct Round {
    index: usize,
    interrupt: bool,
    partition_secs: u64,
    fork: bool,
    switch_source: bool,
    primary: usize,
    failover: bool,
    reverse: bool,
    duplicate: bool,
    delay_ms: u64,
    height: u64,
    tip: Byte32,
    tx: TransactionView,
    cycles: u64,
    downstream: Vec<Delivery>,
}

const HOSTS: [&str; 2] = ["east", "west"];

impl Round {
    fn announcement(&self) -> packed::RelayMessage {
        packed::RelayMessage::new_builder()
            .set(
                packed::RelayTransactionHashes::new_builder()
                    .tx_hashes(vec![self.tx.hash()])
                    .build(),
            )
            .build()
    }

    fn peer(&self, source: usize) -> PeerIndex {
        // Allocate session IDs in connection order. Sync breaks ties by ID.
        PeerIndex::from(self.index * 2 + usize::from(source != self.primary))
    }

    fn winner(&self) -> usize {
        self.primary ^ usize::from(self.failover)
    }
}

async fn pooled_node(consensus: Consensus, network: ckb_network::NetworkController) -> Node {
    let handle = ckb_async_runtime::Handle::new(tokio::runtime::Handle::current(), None);
    let (shared, mut pack) = ckb_shared::SharedBuilder::with_temp_db_and_handle(handle)
        .consensus(consensus)
        .build()
        .unwrap();
    let chain = ChainServiceScope::new(pack.take_chain_services_builder());
    pack.take_tx_pool_builder().start(network);
    let shared = Arc::new(crate::SyncShared::new(
        shared,
        Default::default(),
        pack.take_relay_tx_receiver(),
    ));
    soak::watch(&shared);
    Node::start(shared, chain).await
}

async fn extend_to(node: &Node, height: u64) {
    let state = node.sync.shared().shared().clone();
    let controller = node.chain.chain_controller().clone();
    tokio::task::spawn_blocking(move || {
        crate::tests::util::generate_blocks(&state, &controller, height)
    })
    .await
    .unwrap();
    wait_pool_tip(node.sync.shared()).await;
}

struct Endpoint {
    relay: crate::Relayer,
    context: Arc<MockProtocolContext>,
    protocol: Arc<dyn CKBProtocolContext + Sync>,
    ask: Duration,
    announce: Duration,
}

impl Endpoint {
    async fn new(node: &Node) -> Self {
        let mut relay = crate::Relayer::new(
            node.chain.chain_controller().clone(),
            Arc::clone(node.sync.shared()),
        );
        let context =
            Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3).with_ban_recording());
        let protocol: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&context) as _;
        relay.init(Arc::clone(&protocol)).await;
        let timers = context.take_notifications();
        let interval = |token| {
            timers
                .iter()
                .find_map(|(delay, t)| (*t == token).then_some(*delay))
                .unwrap()
        };
        Self {
            relay,
            context,
            protocol,
            ask: interval(ASK_FOR_TXS_TOKEN),
            announce: interval(TX_HASHES_TOKEN),
        }
    }

    async fn announce(&mut self) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while self.context.sent_messages_len() == 0 {
                tokio::time::sleep(self.announce).await;
                self.relay
                    .notify(Arc::clone(&self.protocol), TX_HASHES_TOKEN)
                    .await;
            }
        })
        .await
        .expect("verified transaction was not announced");
    }

    async fn send_one(&self, peer: PeerIndex, socket: &mut TcpStream) -> std::io::Result<()> {
        self.context.wait_for_sent_messages(1).await;
        let messages = self.context.take_sent_messages();
        assert_eq!(messages.len(), 1);
        let (id, to, bytes) = &messages[0];
        assert_eq!((*id, *to), (self.context.protocol_id(), peer));
        write_frame(socket, *id, bytes).await
    }

    // Compare actual wire frames against the fixture, including declared cycles.
    async fn receive_transaction(
        &mut self,
        round: &Round,
        peer: PeerIndex,
        socket: &mut TcpStream,
        delay_ms: u64,
        duplicate: bool,
    ) -> std::io::Result<()> {
        let hash = round.tx.hash();
        let (id, bytes) = read_frame(socket).await?;
        assert_eq!(id, self.context.protocol_id());
        assert_eq!(bytes, round.announcement().as_slice());
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        let bytes = ckb_types::bytes::Bytes::from(bytes);
        for _ in 0..=usize::from(duplicate) {
            self.relay
                .received(Arc::clone(&self.protocol), peer, bytes.clone())
                .await;
        }
        tokio::time::sleep(self.ask).await;
        self.relay
            .notify(Arc::clone(&self.protocol), ASK_FOR_TXS_TOKEN)
            .await;
        let request = packed::RelayMessage::new_builder()
            .set(
                packed::GetRelayTransactions::new_builder()
                    .tx_hashes(vec![hash.clone()])
                    .build(),
            )
            .build();
        let sent = self.context.take_sent_messages();
        assert_eq!(
            sent,
            [(self.context.protocol_id(), peer, request.as_bytes())]
        );
        write_frame(socket, sent[0].0, &sent[0].2).await?;
        let shared = Arc::clone(self.relay.shared());
        assert_eq!(
            shared
                .state()
                .unknown_tx_hashes()
                .get_priority(&hash)
                .unwrap()
                .requesting_peer(),
            Some(peer)
        );
        let response = packed::RelayMessage::new_builder()
            .set(
                packed::RelayTransactions::new_builder()
                    .transactions(vec![
                        packed::RelayTransaction::new_builder()
                            .transaction(round.tx.data())
                            .cycles(round.cycles)
                            .build(),
                    ])
                    .build(),
            )
            .build();
        let (id, bytes) = read_frame(socket).await?;
        assert_eq!(id, self.context.protocol_id());
        assert_eq!(bytes, response.as_slice());
        self.relay
            .received(Arc::clone(&self.protocol), peer, bytes.into())
            .await;
        assert!(shared.state().already_known_tx(&hash));
        assert!(shared.state().unknown_tx_hashes().is_empty());
        Ok(())
    }

    async fn respond(&mut self, peer: PeerIndex, socket: &mut TcpStream) -> std::io::Result<()> {
        let (id, request) = read_frame(socket).await?;
        assert_eq!(id, self.context.protocol_id());
        self.relay
            .received(Arc::clone(&self.protocol), peer, request.into())
            .await;
        self.send_one(peer, socket).await
    }
}

async fn serve_rounds(
    consensus: Consensus,
    network: ckb_network::NetworkController,
    source: usize,
    rounds: Vec<Round>,
) -> turmoil::Result {
    let mut node = pooled_node(consensus, network).await;
    let mut end = Endpoint::new(&node).await;
    let listener = TcpListener::bind("0.0.0.0:2345").await?;
    for round in rounds {
        // Both sources can build their longer branch while the follower is isolated.
        if round.partition_secs > 0 {
            extend_to(&node, round.height).await;
        }
        if source != round.primary && source != round.winner() {
            continue;
        }
        let (mut socket, _) = listener.accept().await?;
        let peer = round.peer(source);
        if round.partition_secs == 0 {
            extend_to(&node, round.height).await;
        }
        assert_eq!(
            node.sync.shared().active_chain().tip_header().hash(),
            round.tip
        );
        register_session(&node.context, &end.context, peer, "3");
        node.sync
            .connected(Arc::clone(&node.context) as _, peer, "3")
            .await;
        end.relay
            .connected(Arc::clone(&end.protocol), peer, "3")
            .await;
        node.receive(peer, &mut socket).await;
        node.send(peer, &mut socket, 1, 1).await;
        node.receive(peer, &mut socket).await;
        // The losing source drops the complete response batch and closes.
        let count = if source == round.winner() { 2 } else { 0 };
        node.send(peer, &mut socket, 2, count).await;
        if count > 0 {
            let pool = node.sync.shared().shared().tx_pool_controller();
            pool.notify_txs_async(vec![round.tx.clone()]).await.unwrap();
            end.announce().await;
            end.send_one(peer, &mut socket).await?;
            end.respond(peer, &mut socket).await?;
            assert_eq!(socket.read(&mut [0]).await?, 0);
        }
        drop(socket);
        end.relay
            .disconnected(Arc::clone(&end.protocol), peer)
            .await;
        end.context.remove_peer(peer);
        assert!(end.context.take_bans().is_empty());
        node.disconnect(peer).await;
    }
    Ok(())
}

async fn wait_pool_tip(shared: &Arc<crate::SyncShared>) {
    let tip = shared.active_chain().tip_header().hash();
    let started = std::time::Instant::now();
    loop {
        let pool = shared.shared().tx_pool_controller().clone();
        let hash = tokio::task::spawn_blocking(move || pool.get_tx_pool_info().unwrap().tip_hash)
            .await
            .unwrap();
        if hash == tip {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "pool at {hash}, expected {tip}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// Read the whole batch before scheduling delivery. Check ownership before
// processing either response, since the first can change the in-flight set.
async fn receive_blocks(
    node: &mut Node,
    peer: PeerIndex,
    socket: &mut TcpStream,
    round: &Round,
) -> std::io::Result<Vec<Vec<u8>>> {
    let shared = Arc::clone(node.sync.shared());
    node.request(peer, socket, NOT_IBD_BLOCK_FETCH_TOKEN).await;
    let mut frames = Vec::new();
    for _ in 0..2 {
        let (id, bytes) = read_frame(socket).await?;
        assert_eq!(id, node.context.protocol_id());
        let packed::SyncMessageUnionReader::SendBlock(response) =
            packed::SyncMessageReader::from_compatible_slice(&bytes)
                .unwrap()
                .to_enum()
        else {
            panic!("expected SendBlock")
        };
        let header = response.block().header();
        let number = u64::from(header.raw().number());
        let key = (number, header.calc_header_hash()).into();
        assert_eq!(
            shared
                .state()
                .read_inflight_blocks()
                .inflight_state_by_block(&key)
                .unwrap()
                .peer,
            peer
        );
        frames.push((number, bytes));
    }
    assert_eq!(
        shared
            .state()
            .read_inflight_blocks()
            .peer_inflight_count(peer),
        2
    );
    frames.sort_by_key(|(height, _)| *height);
    assert_eq!([frames[0].0, frames[1].0], [round.height - 1, round.height]);
    if round.reverse {
        frames.reverse();
    }

    Ok(frames.into_iter().map(|(_, bytes)| bytes).collect())
}

// Give the follower a valid one-block competing branch. Its peers will
// advertise the longer two-block branch rooted at the same parent.
async fn install_short_branch(node: &Node) -> Byte32 {
    let shared = node.sync.shared();
    let parent = shared.active_chain().tip_header().hash();
    let block = crate::tests::util::inherit_block(shared.shared(), &parent)
        .nonce(1u128)
        .build();
    let hash = block.hash();
    let controller = node.chain.chain_controller().clone();
    tokio::task::spawn_blocking(move || {
        controller.blocking_process_block(Arc::new(block)).unwrap()
    })
    .await
    .unwrap();
    assert_eq!(shared.active_chain().tip_header().hash(), hash);
    wait_pool_tip(shared).await;
    hash
}

// The follower and its downstream peers stay together. Only the upstream
// links are partitioned. No TCP session is reused across a dropped segment.
async fn isolated_branch(node: &Node, seconds: u64) -> std::io::Result<Byte32> {
    if seconds == 0 {
        return Ok(install_short_branch(node).await);
    }
    for source in HOSTS {
        turmoil::partition("follower", source);
    }
    let local = install_short_branch(node).await;
    for probe in 0..=1 {
        if probe == 1 {
            tokio::time::sleep(Duration::from_secs(seconds)).await;
        }
        for source in HOSTS {
            let err = TcpStream::connect((source, 2345))
                .await
                .expect_err("upstream reachable during partition");
            assert_eq!(err.kind(), std::io::ErrorKind::ConnectionRefused);
        }
        assert_eq!(node.sync.shared().active_chain().tip_header().hash(), local);
    }
    for source in HOSTS {
        turmoil::repair("follower", source);
    }
    Ok(local)
}

async fn follow(mut node: Node, rounds: Vec<Round>, mut downstream: Fanout) -> turmoil::Result {
    let shared = Arc::clone(node.sync.shared());
    let mut updates = shared
        .shared()
        .notify_controller()
        .watch_new_block("continuous")
        .await;
    let mut end = Endpoint::new(&node).await;
    wait_pool_tip(&shared).await;
    let mut rejects = shared
        .shared()
        .notify_controller()
        .subscribe_reject_transaction("continuous")
        .await;
    downstream.connect(&mut end).await?;
    let mut expected = HashSet::new();
    let mut connected = HashSet::new();
    for round in rounds {
        let hash = round.tx.hash();
        downstream.check(&node, &end, &connected, &hash);
        assert_eq!(
            shared.active_chain().tip_header().number() + 2,
            round.height
        );
        assert!(shared.state().unknown_tx_hashes().is_empty());
        assert_eq!(
            shared.state().read_inflight_blocks().total_inflight_count(),
            0
        );
        assert!(!shared.state().already_known_tx(&hash));
        let short_tip = if round.fork {
            assert!(
                round
                    .downstream
                    .iter()
                    .any(|a| matches!(a, Delivery::Reannounce { reconnect: true }))
            );
            Some(isolated_branch(&node, round.partition_secs).await?)
        } else {
            None
        };
        let log = format!(
            "round={} source={} failover={} reverse={} duplicate={} delay={} tip={} tx={}",
            round.index,
            round.primary,
            round.failover,
            round.reverse,
            round.duplicate,
            round.delay_ms,
            round.tip,
            hash
        );
        progress(|| {
            if round.downstream.is_empty() {
                log
            } else {
                format!(
                    "{log} downstream={:?} switch_source={} fork={short_tip:?}",
                    round.downstream, round.switch_source
                )
            }
        });
        // Request both locators before delivering either reply.
        let mut links = Vec::new();
        for source in [round.primary, 1 - round.primary] {
            let peer = round.peer(source);
            let mut socket =
                tokio::time::timeout(STALL_WINDOW, TcpStream::connect((HOSTS[source], 2345)))
                    .await
                    .expect("source did not accept connection")?;
            register_session(&node.context, &end.context, peer, "3");
            node.sync
                .connected(Arc::clone(&node.context) as _, peer, "3")
                .await;
            end.relay
                .connected(Arc::clone(&end.protocol), peer, "3")
                .await;
            connected.insert(peer);
            node.request(peer, &mut socket, SEND_GET_HEADERS_TOKEN)
                .await;
            links.push((peer, socket));
            if !round.failover {
                break;
            }
        }
        downstream.check(&node, &end, &connected, &hash);
        tokio::time::timeout(STALL_WINDOW, async {
            for (peer, socket) in &mut links {
                node.receive(*peer, socket).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("headers stalled in round {}", round.index));
        assert_eq!(shared.state().shared_best_header().hash(), round.tip);
        if round.failover {
            let (peer, mut socket) = links.remove(0);
            node.request(peer, &mut socket, NOT_IBD_BLOCK_FETCH_TOKEN)
                .await;
            assert_eq!(
                shared
                    .state()
                    .read_inflight_blocks()
                    .peer_inflight_count(peer),
                2
            );
            assert_eq!(
                tokio::time::timeout(STALL_WINDOW, socket.read(&mut [0]))
                    .await
                    .expect("primary remained connected")?,
                0
            );
            end.relay
                .disconnected(Arc::clone(&end.protocol), peer)
                .await;
            end.context.remove_peer(peer);
            node.disconnect(peer).await;
            connected.remove(&peer);
            assert_eq!(
                shared.state().read_inflight_blocks().total_inflight_count(),
                0
            );
        }
        let (peer, mut socket) = links.pop().unwrap();
        assert_eq!(peer, round.peer(round.winner()));
        downstream.check(&node, &end, &connected, &hash);
        let monitor = watch_progress(&shared, peer, round.height, updates.clone());
        let download = async {
            let frames = receive_blocks(&mut node, peer, &mut socket, &round).await?;
            if round.interrupt {
                // Both frames are still owned by Sync. Exit only the isolated worker,
                // without dropping the chain services or closing RocksDB cleanly.
                assert_eq!(
                    shared
                        .state()
                        .read_inflight_blocks()
                        .peer_inflight_count(peer),
                    2
                );
                progress(|| {
                    format!(
                        "interrupted round={} tip={}",
                        round.index,
                        shared.active_chain().tip_header().hash()
                    )
                });
                std::process::exit(trace_case::INTERRUPTED);
            }
            end.receive_transaction(&round, peer, &mut socket, 0, round.duplicate)
                .await?;
            tokio::time::sleep(Duration::from_millis(round.delay_ms)).await;
            for frame in frames {
                node.deliver(peer, frame).await;
            }
            wait_for_tip(
                &node.context,
                &mut updates,
                || shared.active_chain().tip_header().hash() == round.tip,
                Duration::from_secs(5),
            )
            .await
        };
        tokio::try_join!(biased; monitor, download)?;
        assert_eq!(
            shared.state().read_inflight_blocks().total_inflight_count(),
            0
        );
        wait_pool_tip(&shared).await;
        let replacement = if let Some(old) = short_tip {
            let tip = shared.active_chain().tip_header();
            assert_eq!(tip.hash(), round.tip);
            let new = tip.parent_hash();
            assert_ne!(old, new);
            assert_eq!(
                shared.shared().snapshot().get_block_hash(round.height - 1),
                Some(new.clone())
            );
            let isolation = if round.partition_secs > 0 {
                format!(" partition_secs={}", round.partition_secs)
            } else {
                String::new()
            };
            format!(" replaced={old}->{new}{isolation}")
        } else {
            String::new()
        };
        assert!(expected.insert(hash.clone()));
        let pool = shared.shared().tx_pool_controller();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok((_, reason)) = rejects.try_recv() {
                    panic!("rejected {reason:?}")
                }
                let found = pool.fetch_txs_with_cycles(expected.clone()).await.unwrap();
                if found.len() == expected.len() {
                    let actual: HashSet<_> = found.into_iter().map(|(tx, _)| tx.hash()).collect();
                    assert_eq!(actual, expected);
                    assert!(
                        actual
                            .iter()
                            .all(|hash| shared.state().already_known_tx(hash))
                    );
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("pool did not retain all transactions");
        tokio::time::timeout(
            Duration::from_secs(15),
            downstream.serve_blocks(&mut node, &round),
        )
        .await
        .expect("downstream Sync stalled")?;
        let previous: Vec<_> = downstream.sessions().collect();
        let received = tokio::time::timeout(
            Duration::from_secs(10),
            downstream.forward(&mut end, &round),
        )
        .await
        .expect("downstream stalled")?;
        for ((old, current), action) in previous
            .into_iter()
            .zip(downstream.sessions())
            .zip(&round.downstream)
        {
            assert_eq!(
                old != current,
                matches!(action, Delivery::Reannounce { reconnect: true })
            );
        }
        // Wait for the source to observe EOF before a partition can drop
        // the final FIN. Turmoil does not retransmit it after repair.
        socket.shutdown().await?;
        assert_eq!(
            tokio::time::timeout(STALL_WINDOW, socket.read(&mut [0]))
                .await
                .expect("source did not close the previous session")?,
            0
        );
        drop(socket);
        end.relay
            .disconnected(Arc::clone(&end.protocol), peer)
            .await;
        end.context.remove_peer(peer);
        node.disconnect(peer).await;
        connected.remove(&peer);
        downstream.check(&node, &end, &connected, &hash);
        assert!(connected.is_empty());
        assert_eq!(end.context.sent_messages_len(), 0);
        assert_eq!(node.context.sent_messages_len(), 0);
        progress(|| {
            let leaves = if round.downstream.is_empty() {
                String::new()
            } else {
                let sessions: Vec<_> = downstream.sessions().collect();
                format!(
                    " synced={} delivered={received:?} sessions={sessions:?}",
                    sessions.len()
                )
            };
            format!(
                "verified round={} owner={peer:?}{leaves}{replacement} pool={}",
                round.index,
                expected.len()
            )
        });
    }
    downstream.close(&mut end).await;
    check_session_state(
        &shared,
        &node.context,
        &end.context,
        &connected,
        &Byte32::zero(),
    )
    .unwrap();
    Ok(())
}

fn stage(
    seed: u64,
    consensus: Consensus,
    network: ckb_network::NetworkController,
    path: PathBuf,
    rounds: Vec<Round>,
    start: Byte32,
) {
    let isolated: u64 = rounds.iter().map(|r| r.partition_secs).sum();
    let mut builder = turmoil::Builder::new();
    if isolated > 0 {
        builder.tick_duration(Duration::from_millis(10));
    }
    let mut sim = builder
        .rng_seed(seed)
        .epoch(std::time::UNIX_EPOCH + Duration::from_millis(REPLAY_EPOCH_MS))
        .simulation_duration(Duration::from_secs(120 + isolated))
        .build();
    for (i, name) in HOSTS.into_iter().enumerate() {
        sim.client(
            name,
            serve_rounds(consensus.clone(), network.clone(), i, rounds.clone()),
        );
    }
    let mut receivers = Vec::new();
    for index in 0..rounds[0].downstream.len() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        receivers.push(rx);
        sim.client(
            fanout::HOSTS[index],
            fanout::run(
                consensus.clone(),
                network.clone(),
                rounds.clone(),
                index,
                tx,
            ),
        );
    }
    sim.client("follower", async move {
        let handle = ckb_async_runtime::Handle::new(tokio::runtime::Handle::current(), None);
        let db = ckb_app_config::DBConfig {
            path: path.clone(),
            ..Default::default()
        };
        let (shared, mut pack) =
            ckb_shared::SharedBuilder::new("ckb", &path, &db, None, handle, consensus)
                .unwrap()
                .build()
                .unwrap();
        let chain = ChainServiceScope::new(pack.take_chain_services_builder());
        // The pool must observe the prefix. Its callbacks need this runtime
        // while the chain controller synchronously waits for verification.
        pack.take_tx_pool_builder().start(network);
        if rounds[0].index == 0 {
            let state = shared.clone();
            let controller = chain.chain_controller().clone();
            let height = rounds[0].height - 2;
            tokio::task::spawn_blocking(move || {
                crate::tests::util::generate_blocks(&state, &controller, height)
            })
            .await
            .unwrap();
        }
        assert_eq!(shared.snapshot().tip_header().hash(), start);
        assert!(shared.store().get_block(&start).is_some());
        if rounds[0].index > 0 {
            progress(|| format!("reopened {start}"));
        }
        let shared = Arc::new(crate::SyncShared::new(
            shared,
            Default::default(),
            pack.take_relay_tx_receiver(),
        ));
        soak::watch(&shared);
        let node = Node::start(shared, chain).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        follow(node, rounds, Fanout::new(receivers)).await
    });
    ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run()).unwrap();
}

#[test]
fn continuous_sync_relay_recovery() {
    for seed in simulation_seeds() {
        trace_case::check(trace_case::Case::Continuous {
            schedule: None,
            seed,
            rounds_per_stage: 4,
            nodes: 3,
        });
    }
}

mod schedule;
pub(in crate::relayer::tests::turmoil) use schedule::Schedule;

pub(in crate::relayer::tests::turmoil) fn run_continuous(
    seed: u64,
    rounds_per_stage: usize,
    schedule: Schedule,
    recovery: Option<trace_case::Recovery>,
) {
    progress(|| format!("seed={seed} continuous"));
    let (_runtime, chain, relay, dep) = build_fixture_chain(REPLAY_EPOCH_MS);
    let shared = relay.shared().shared();
    let consensus = shared.consensus().clone();
    let network = helper::dummy_network(shared);
    let base = consensus.finalization_delay_length() + 1;
    let extend =
        |height| crate::tests::util::generate_blocks(shared, chain.chain_controller(), height);
    extend(base);
    let mut start = shared.snapshot().tip_header().hash();
    let scratch;
    let path = if let Some(run) = &recovery {
        run.path.clone()
    } else {
        scratch = tempfile::tempdir().unwrap();
        scratch.path().join("db")
    };
    let resume = recovery.as_ref().is_some_and(|run| run.resume);
    let interrupt = recovery.is_some() && !resume;
    for phase in 0..2 {
        let mut rounds = Vec::new();
        // Interrupt during the first download of the next stage. The new
        // process regenerates the same inputs but only runs the second stage.
        let end = (phase + 1) * rounds_per_stage + usize::from(interrupt);
        for index in phase * rounds_per_stage..end {
            let started = std::time::Instant::now();
            while shared
                .tx_pool_controller()
                .get_tx_pool_info()
                .unwrap()
                .tip_hash
                != shared.snapshot().tip_header().hash()
            {
                assert!(
                    started.elapsed() < Duration::from_secs(5),
                    "fixture pool lagging"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            let tx = helper::new_transaction(&relay, index, &dep);
            let cycles = shared
                .tx_pool_controller()
                .test_accept_tx(tx.clone())
                .unwrap()
                .unwrap()
                .cycles;
            let height = base + 2 * (index as u64 + 1);
            extend(height);
            let action = &schedule.rounds[index];
            rounds.push(Round {
                index,
                interrupt: interrupt && index == rounds_per_stage,
                fork: action.fork,
                partition_secs: if action.fork {
                    recovery.as_ref().unwrap().partition_secs[phase]
                } else {
                    0
                },
                switch_source: action.switch_source,
                height,
                tip: shared.snapshot().tip_header().hash(),
                tx,
                cycles,
                primary: action.primary,
                failover: action.failover,
                reverse: action.reverse,
                duplicate: action.duplicate,
                delay_ms: action.delay_ms,
                downstream: action.downstream.clone(),
            });
        }
        let tip = rounds.last().unwrap().tip.clone();
        if resume && phase == 0 {
            start = tip;
            continue;
        }
        stage(
            seed,
            consensus.clone(),
            network.clone(),
            path.clone(),
            rounds,
            start,
        );
        start = tip;
    }
    progress(|| format!("complete {start}"));
}

#[test]
fn restart_with_inflight_downloads() {
    trace_case::check(trace_case::Case::Interrupted {
        partition_secs: [0; 2],
        schedule: None,
        seed: 7,
        fork: false,
    });
}

#[test]
fn fork_switch_with_relay_churn_and_restart() {
    trace_case::check(trace_case::Case::Interrupted {
        partition_secs: [0; 2],
        schedule: None,
        seed: 7,
        fork: true,
    });
}
