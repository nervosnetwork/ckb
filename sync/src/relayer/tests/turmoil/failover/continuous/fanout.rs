//! Second-hop Relay links. Only verification checkpoints travel
//! over the harness channel. All protocol frames cross Turmoil TCP.
use super::*;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

pub(super) const HOSTS: [&str; 7] = [
    "leaf0", "leaf1", "leaf2", "leaf3", "leaf4", "leaf5", "leaf6",
];

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub(super) enum Delivery {
    Drop,
    Reannounce { reconnect: bool },
    Deliver { delay_ms: u64, duplicate: bool },
}

pub(super) fn plan(rng: &mut StdRng, count: usize, index: usize, rounds: usize) -> Vec<Delivery> {
    // Keep the first and last deliveries to check progress across faults.
    let lost = (count > 0 && index > 0 && index + 1 < rounds).then(|| rng.gen_range(0..count));
    (0..count)
        .map(|i| {
            if lost == Some(i) {
                if count < 3 {
                    Delivery::Drop
                } else {
                    Delivery::Reannounce {
                        reconnect: index.is_multiple_of(2),
                    }
                }
            } else {
                Delivery::Deliver {
                    delay_ms: rng.gen_range(1..=100),
                    duplicate: rng.gen_bool(0.5),
                }
            }
        })
        .collect()
}

async fn register(end: &mut Endpoint, peer: PeerIndex) {
    let mut info = simulated_peer(peer);
    info.protocols.insert(end.context.protocol_id(), "3".into());
    end.context.add_peer(info);
    end.relay
        .connected(Arc::clone(&end.protocol), peer, "3")
        .await;
}

async fn unregister(end: &mut Endpoint, peer: PeerIndex) {
    end.relay
        .disconnected(Arc::clone(&end.protocol), peer)
        .await;
    end.context.remove_peer(peer);
    // The harness owns session teardown on connections without Sync.
    end.relay.shared().state().disconnected(peer);
    assert!(!end.relay.shared().state().peers().state.contains_key(&peer));
    assert!(!end.context.connected_peers().contains(&peer));
    assert!(end.context.take_bans().is_empty());
}

type Checkpoint = (usize, Byte32, bool);

async fn serve_sync(
    node: &mut Node,
    peer: PeerIndex,
    mut socket: TcpStream,
    lose: bool,
) -> std::io::Result<()> {
    node.connect(peer).await;
    node.receive(peer, &mut socket).await;
    node.send(peer, &mut socket, 1, 1).await;
    node.receive(peer, &mut socket).await;
    node.send(peer, &mut socket, 2, if lose { 0 } else { 2 })
        .await;
    if !lose {
        assert_eq!(socket.read(&mut [0]).await?, 0);
    }
    node.disconnect(peer).await;
    Ok(())
}

pub(super) async fn run(
    consensus: Consensus,
    network: ckb_network::NetworkController,
    rounds: Vec<Round>,
    index: usize,
    verified: UnboundedSender<Checkpoint>,
) -> turmoil::Result {
    let mut node = pooled_node(consensus, network).await;
    let mut end = Endpoint::new(&node).await;
    let listener = TcpListener::bind("0.0.0.0:2345").await?;
    let (mut socket, _) = listener.accept().await?;
    let mut peer = PeerIndex::from(0);
    register(&mut end, peer).await;
    let shared = Arc::clone(node.sync.shared());
    extend_to(&node, rounds[0].height - 2).await;
    let mut updates = shared
        .shared()
        .notify_controller()
        .watch_new_block("leaf")
        .await;
    let mut all = HashSet::new();
    let mut expected = HashSet::new();
    for round in rounds {
        // Sync uses a short-lived session separate from the persistent Relay link.
        let (mut sync, _) = listener.accept().await?;
        let mut source = PeerIndex::from(1000 + round.index * 2);
        node.connect(source).await;
        node.request(source, &mut sync, SEND_GET_HEADERS_TOKEN)
            .await;
        if index == 1 && round.switch_source {
            // Both sources must advertise the extension before the first disconnect.
            let backup = PeerIndex::from(1001 + round.index * 2);
            let mut link = TcpStream::connect((HOSTS[0], 2345)).await?;
            node.connect(backup).await;
            node.request(backup, &mut link, SEND_GET_HEADERS_TOKEN)
                .await;
            node.receive(source, &mut sync).await;
            node.receive(backup, &mut link).await;
            node.request(source, &mut sync, NOT_IBD_BLOCK_FETCH_TOKEN)
                .await;
            assert_eq!(
                shared
                    .state()
                    .read_inflight_blocks()
                    .peer_inflight_count(source),
                2
            );
            assert_eq!(sync.read(&mut [0]).await?, 0);
            node.disconnect(source).await;
            assert_eq!(
                shared.state().read_inflight_blocks().total_inflight_count(),
                0
            );
            sync = link;
            source = backup;
        } else {
            node.receive(source, &mut sync).await;
        }
        assert_eq!(shared.state().shared_best_header().hash(), round.tip);
        for frame in receive_blocks(&mut node, source, &mut sync, &round).await? {
            node.deliver(source, frame).await;
        }
        wait_for_tip(
            &node.context,
            &mut updates,
            || shared.active_chain().tip_header().hash() == round.tip,
            Duration::from_secs(5),
        )
        .await?;
        assert_eq!(
            shared.state().read_inflight_blocks().total_inflight_count(),
            0
        );
        wait_pool_tip(&shared).await;
        node.disconnect(source).await;
        drop(sync);
        if index == 0 && round.switch_source {
            let (backup, _) = listener.accept().await?;
            serve_sync(
                &mut node,
                PeerIndex::from(1001 + round.index * 2),
                backup,
                false,
            )
            .await?;
        }
        assert_eq!(shared.active_chain().tip_header().hash(), round.tip);
        let hash = round.tx.hash();
        all.insert(hash.clone());
        match round.downstream[index] {
            Delivery::Drop => {}
            Delivery::Deliver {
                delay_ms,
                duplicate,
            } => {
                end.receive_transaction(&round, peer, &mut socket, delay_ms, duplicate)
                    .await?;
                expected.insert(hash.clone());
            }
            Delivery::Reannounce { reconnect } => {
                assert!(!shared.state().already_known_tx(&hash));
                assert!(shared.state().unknown_tx_hashes().is_empty());
                assert!(
                    shared
                        .shared()
                        .tx_pool_controller()
                        .fetch_txs_with_cycles(HashSet::from([hash.clone()]))
                        .await
                        .unwrap()
                        .is_empty()
                );
                verified.send((round.index, hash.clone(), false))?;
                if reconnect {
                    assert_eq!(socket.read(&mut [0]).await?, 0);
                    unregister(&mut end, peer).await;
                    (socket, _) = listener.accept().await?;
                    peer = PeerIndex::from(round.index + 1);
                    register(&mut end, peer).await;
                }
                end.receive_transaction(&round, peer, &mut socket, 0, false)
                    .await?;
                expected.insert(hash.clone());
            }
        }
        let pool = shared.shared().tx_pool_controller();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let found: HashSet<_> = pool
                    .fetch_txs_with_cycles(all.clone())
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|(tx, _)| tx.hash())
                    .collect();
                if found == expected {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("downstream pool disagrees with delivered transactions");
        assert_eq!(
            shared.state().already_known_tx(&hash),
            expected.contains(&hash)
        );
        assert!(shared.state().unknown_tx_hashes().is_empty());
        assert!(end.context.take_bans().is_empty());
        verified.send((round.index, hash.clone(), expected.contains(&hash)))?;
    }
    assert_eq!(socket.read(&mut [0]).await?, 0);
    unregister(&mut end, peer).await;
    Ok(())
}

pub(super) struct Fanout {
    verified: Vec<UnboundedReceiver<Checkpoint>>,
    // Indexed by leaf, independent of changing session IDs.
    links: Vec<(PeerIndex, TcpStream)>,
}

impl Fanout {
    pub(super) fn new(verified: Vec<UnboundedReceiver<Checkpoint>>) -> Self {
        Self {
            verified,
            links: Vec::new(),
        }
    }

    pub(super) async fn connect(&mut self, end: &mut Endpoint) -> std::io::Result<()> {
        for (index, name) in HOSTS.iter().take(self.verified.len()).enumerate() {
            // Reserve the low IDs for the transient Sync connections.
            let peer = PeerIndex::from(100 + index);
            let socket = TcpStream::connect((*name, 2345)).await?;
            register(end, peer).await;
            self.links.push((peer, socket));
        }
        Ok(())
    }

    pub(super) fn sessions(&self) -> impl Iterator<Item = PeerIndex> + '_ {
        self.links.iter().map(|(peer, _)| *peer)
    }

    pub(super) fn check(
        &self,
        node: &Node,
        end: &Endpoint,
        sync: &HashSet<PeerIndex>,
        hash: &Byte32,
    ) {
        let all = sync.iter().copied().chain(self.sessions()).collect();
        check_protocol_sessions(
            node.sync.shared(),
            &node.context,
            &end.context,
            sync,
            &all,
            hash,
        )
        .unwrap();
    }

    pub(super) async fn serve_blocks(&self, node: &mut Node, round: &Round) -> std::io::Result<()> {
        for (index, host) in HOSTS.iter().take(self.links.len()).enumerate() {
            let peer = PeerIndex::from(1000 + round.index * HOSTS.len() + index);
            let socket = TcpStream::connect((*host, 2345)).await?;
            serve_sync(node, peer, socket, index == 1 && round.switch_source).await?;
        }
        Ok(())
    }

    pub(super) async fn forward(
        &mut self,
        end: &mut Endpoint,
        round: &Round,
    ) -> std::io::Result<Vec<usize>> {
        assert_eq!(round.downstream.len(), self.links.len());
        let mut received = Vec::new();
        if self.links.is_empty() {
            return Ok(received);
        }
        end.announce().await;
        let sent = end.context.take_sent_messages();
        assert_eq!(sent.len(), self.links.len());
        let mut announcements = BTreeMap::new();
        for (id, to, data) in sent {
            assert_eq!(id, end.context.protocol_id());
            assert_eq!(data.as_ref(), round.announcement().as_slice());
            assert!(announcements.insert(to, data).is_none());
        }
        let id = end.context.protocol_id();
        for (index, (peer, socket)) in self.links.iter_mut().enumerate() {
            let data = &announcements[peer];
            if matches!(round.downstream[index], Delivery::Deliver { .. }) {
                write_frame(socket, id, data).await?;
            }
        }
        for (index, (peer, socket)) in self.links.iter_mut().enumerate() {
            let action = round.downstream[index];
            if let Delivery::Reannounce { reconnect } = action {
                assert_eq!(
                    self.verified[index].recv().await,
                    Some((round.index, round.tx.hash(), false))
                );
                let old = *peer;
                if reconnect {
                    socket.shutdown().await?;
                    unregister(end, old).await;
                    *socket = TcpStream::connect((HOSTS[index], 2345)).await?;
                    *peer = PeerIndex::from(100 + HOSTS.len() + round.index);
                    register(end, *peer).await;
                }
                // Explicitly replay the omitted frame. Relay does not promise an automatic retry.
                write_frame(socket, id, &announcements[&old]).await?;
                progress(|| {
                    format!(
                        "reannounce round={} leaf={index} session={old:?}->{peer:?} hash={:?}",
                        round.index,
                        round.tx.hash()
                    )
                });
            }
            let delivered = !matches!(action, Delivery::Drop);
            if delivered {
                end.respond(*peer, socket).await?;
            }
            let observed = self.verified[index]
                .recv()
                .await
                .expect("downstream stopped");
            assert_eq!(observed, (round.index, round.tx.hash(), delivered));
            if observed.2 {
                received.push(index);
            }
        }
        Ok(received)
    }

    pub(super) async fn close(self, end: &mut Endpoint) {
        for (peer, socket) in self.links {
            drop(socket);
            unregister(end, peer).await;
        }
    }
}

#[test]
fn persistent_relay_links_recover_after_loss() {
    trace_case::check(trace_case::Case::Continuous {
        schedule: None,
        seed: 7,
        rounds_per_stage: 4,
        nodes: 5,
    });
}

#[test]
fn reannouncements_recover_across_session_changes() {
    trace_case::check(trace_case::Case::Continuous {
        schedule: None,
        seed: 7,
        rounds_per_stage: 6,
        nodes: 6,
    });
}

#[test]
fn fault_plan_alternates_recovery_between_clean_rounds() {
    let mut rng = StdRng::seed_from_u64(7);
    for count in 0..=HOSTS.len() {
        for index in 0..4 {
            let actions = plan(&mut rng, count, index, 4);
            assert_eq!(actions.len(), count);
            let faults: Vec<_> = actions
                .iter()
                .filter(|a| !matches!(a, Delivery::Deliver { .. }))
                .collect();
            match (count, index) {
                (0, _) | (_, 0 | 3) => assert!(faults.is_empty()),
                (1 | 2, _) => assert!(matches!(faults.as_slice(), [Delivery::Drop])),
                _ => assert!(
                    matches!(faults.as_slice(), [Delivery::Reannounce { reconnect }] if *reconnect == (index == 2))
                ),
            }
        }
    }
}
