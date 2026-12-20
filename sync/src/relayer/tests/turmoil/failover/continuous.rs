//! Multiple downloads and verified transactions on the same three nodes.
use super::*;
use crate::relayer::tests::{helper, tentacle_turmoil::simulation_seeds};
use ckb_types::core::TransactionView;
use rand::{Rng, SeedableRng, rngs::StdRng};
use std::{collections::HashSet, path::PathBuf};

#[derive(Clone, Debug)]
struct Round {
    index: usize,
    primary: usize,
    failover: bool,
    reverse: bool,
    duplicate: bool,
    delay_ms: u64,
    height: u64,
    tip: Byte32,
    tx: TransactionView,
    cycles: u64,
}

const HOSTS: [&str; 2] = ["east", "west"];

impl Round {
    fn peer(&self, source: usize) -> PeerIndex {
        // Allocate session IDs in connection order. Sync breaks ties by ID.
        PeerIndex::from(self.index * 2 + usize::from(source != self.primary))
    }

    fn winner(&self) -> usize {
        self.primary ^ usize::from(self.failover)
    }
}

async fn serve_rounds(consensus: Consensus, source: usize, rounds: Vec<Round>) -> turmoil::Result {
    let mut node = Node::new(consensus, 0).await;
    let listener = TcpListener::bind("0.0.0.0:2345").await?;
    for round in rounds {
        if source != round.primary && source != round.winner() {
            continue;
        }
        let (mut socket, _) = listener.accept().await?;
        let peer = round.peer(source);
        crate::tests::util::generate_blocks(
            node.sync.shared().shared(),
            node.chain.chain_controller(),
            round.height,
        );
        assert_eq!(
            node.sync.shared().active_chain().tip_header().hash(),
            round.tip
        );
        node.connect(peer).await;
        node.receive(peer, &mut socket).await;
        node.send(peer, &mut socket, 1, 1).await;
        node.receive(peer, &mut socket).await;
        // The losing source drops the complete response batch and closes.
        let count = if source == round.winner() { 2 } else { 0 };
        node.send(peer, &mut socket, 2, count).await;
        if count > 0 {
            assert_eq!(socket.read(&mut [0]).await?, 0);
        }
        drop(socket);
        node.disconnect(peer).await;
    }
    Ok(())
}

async fn relay_transaction(
    round: &Round,
    relay: &mut crate::Relayer,
    context: &Arc<MockProtocolContext>,
    tick: Duration,
) {
    let peer = round.peer(round.winner());
    let protocol: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(context) as _;
    let hash = round.tx.hash();
    let announcement = packed::RelayMessage::new_builder()
        .set(
            packed::RelayTransactionHashes::new_builder()
                .tx_hashes(vec![hash.clone()])
                .build(),
        )
        .build();
    for _ in 0..=usize::from(round.duplicate) {
        relay
            .received(Arc::clone(&protocol), peer, announcement.as_bytes())
            .await;
    }
    tokio::time::sleep(tick).await;
    relay.notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN).await;
    let request = packed::RelayMessage::new_builder()
        .set(
            packed::GetRelayTransactions::new_builder()
                .tx_hashes(vec![hash.clone()])
                .build(),
        )
        .build();
    assert_eq!(
        context.take_sent_messages(),
        [(context.protocol_id(), peer, request.as_bytes())]
    );
    let shared = Arc::clone(relay.shared());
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
    relay.received(protocol, peer, response.as_bytes()).await;
    assert!(shared.state().already_known_tx(&hash));
    assert!(shared.state().unknown_tx_hashes().is_empty());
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

async fn follow(mut node: Node, rounds: Vec<Round>) -> turmoil::Result {
    let shared = Arc::clone(node.sync.shared());
    let mut updates = shared
        .shared()
        .notify_controller()
        .watch_new_block("continuous")
        .await;
    let mut relay = crate::Relayer::new(node.chain.chain_controller().clone(), Arc::clone(&shared));
    let context = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    let protocol: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&context) as _;
    relay.init(Arc::clone(&protocol)).await;
    let tick = context
        .take_notifications()
        .into_iter()
        .find_map(|(d, t)| (t == ASK_FOR_TXS_TOKEN).then_some(d))
        .unwrap();
    wait_pool_tip(&shared).await;
    let mut rejects = shared
        .shared()
        .notify_controller()
        .subscribe_reject_transaction("continuous")
        .await;
    let mut expected = HashSet::new();
    let mut connected = HashSet::new();
    for round in rounds {
        let hash = round.tx.hash();
        check_session_state(&shared, &node.context, &context, &connected, &hash).unwrap();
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
        progress(|| log);
        // Request both locators before delivering either reply.
        let mut links = Vec::new();
        for source in [round.primary, 1 - round.primary] {
            let peer = round.peer(source);
            let mut socket = TcpStream::connect((HOSTS[source], 2345)).await?;
            register_session(&node.context, &context, peer, "3");
            node.sync
                .connected(Arc::clone(&node.context) as _, peer, "3")
                .await;
            relay.connected(Arc::clone(&protocol), peer, "3").await;
            connected.insert(peer);
            node.request(peer, &mut socket, SEND_GET_HEADERS_TOKEN)
                .await;
            links.push((peer, socket));
            if !round.failover {
                break;
            }
        }
        check_session_state(&shared, &node.context, &context, &connected, &hash).unwrap();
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
            relay.disconnected(Arc::clone(&protocol), peer).await;
            context.remove_peer(peer);
            node.disconnect(peer).await;
            connected.remove(&peer);
            assert_eq!(
                shared.state().read_inflight_blocks().total_inflight_count(),
                0
            );
        }
        let (peer, mut socket) = links.pop().unwrap();
        assert_eq!(peer, round.peer(round.winner()));
        check_session_state(&shared, &node.context, &context, &connected, &hash).unwrap();
        let monitor = watch_progress(&shared, peer, round.height, updates.clone());
        let download = async {
            let frames = receive_blocks(&mut node, peer, &mut socket, &round).await?;
            relay_transaction(&round, &mut relay, &context, tick).await;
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
        drop(socket);
        relay.disconnected(Arc::clone(&protocol), peer).await;
        context.remove_peer(peer);
        node.disconnect(peer).await;
        connected.remove(&peer);
        check_session_state(&shared, &node.context, &context, &connected, &hash).unwrap();
        assert!(connected.is_empty());
        assert_eq!(context.sent_messages_len(), 0);
        assert_eq!(node.context.sent_messages_len(), 0);
        progress(|| {
            format!(
                "verified round={} owner={peer:?} pool={}",
                round.index,
                expected.len()
            )
        });
    }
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
    let mut sim = turmoil::Builder::new()
        .rng_seed(seed)
        .epoch(std::time::UNIX_EPOCH + Duration::from_millis(REPLAY_EPOCH_MS))
        .simulation_duration(Duration::from_secs(120))
        .build();
    for (i, name) in HOSTS.into_iter().enumerate() {
        sim.client(name, serve_rounds(consensus.clone(), i, rounds.clone()));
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
        let node = Node::start(shared, chain).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        follow(node, rounds).await
    });
    ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run()).unwrap();
}

#[test]
fn continuous_sync_relay_recovery() {
    for seed in simulation_seeds() {
        trace_case::check(trace_case::Case::Continuous {
            seed,
            rounds_per_stage: 4,
        });
    }
}

pub(in crate::relayer::tests::turmoil) fn run_continuous(seed: u64, rounds_per_stage: usize) {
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
    let mut rng = StdRng::seed_from_u64(seed);
    let db = tempfile::tempdir().unwrap();
    for phase in 0..2 {
        let mut rounds = Vec::new();
        for index in phase * rounds_per_stage..(phase + 1) * rounds_per_stage {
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
            rounds.push(Round {
                index,
                height,
                tip: shared.snapshot().tip_header().hash(),
                tx,
                cycles,
                primary: rng.gen_range(0..2),
                failover: rng.gen_bool(0.5),
                reverse: rng.gen_bool(0.5),
                duplicate: rng.gen_bool(0.5),
                delay_ms: rng.gen_range(5..=200),
            });
        }
        let tip = rounds.last().unwrap().tip.clone();
        stage(
            seed,
            consensus.clone(),
            network.clone(),
            db.path().join("db"),
            rounds,
            start,
        );
        start = tip;
    }
    progress(|| format!("complete {start}"));
}
