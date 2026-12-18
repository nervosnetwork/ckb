//! Controlled Sync inputs, exact wire outputs and stable chain boundaries.
use super::*;
use crate::synchronizer::{
    NOT_IBD_BLOCK_FETCH_TOKEN as FETCH, SEND_GET_HEADERS_TOKEN as HEADERS, Synchronizer,
};
use ckb_store::ChainStore;
use ckb_types::core::BlockView;
use std::io::Error;

pub(super) const FIXTURE: &str = "three-block-sync-v1";

struct Step {
    input: ReplayAction,
    request: Option<(usize, Vec<u8>)>,
    tip: u64,
}

pub(super) fn supports(name: &str) -> bool {
    matches!(
        name,
        "sync-block-retry" | "sync-block-failover" | "sync-block-download"
    )
}

fn schedule(scenario: &str, blocks: &[BlockView], genesis: packed::Byte32) -> Vec<Step> {
    let protocol = SupportProtocols::Sync.protocol_id().value();
    let headers = packed::SyncMessage::new_builder()
        .set(
            packed::SendHeaders::new_builder()
                .headers(blocks.iter().map(|b| b.header().data()).collect::<Vec<_>>())
                .build(),
        )
        .build();
    let locator = packed::SyncMessage::new_builder()
        .set(
            packed::GetHeaders::new_builder()
                .block_locator_hashes(vec![genesis])
                .build(),
        )
        .build();
    let fetch = |from: usize| {
        packed::SyncMessage::new_builder()
            .set(
                packed::GetBlocks::new_builder()
                    .block_hashes(
                        blocks[from..]
                            .iter()
                            .map(BlockView::hash)
                            .collect::<Vec<_>>(),
                    )
                    .build(),
            )
            .build()
            .as_slice()
            .to_vec()
    };
    let timer = |at_ns, token| ReplayAction::Timer {
        at_ns,
        protocol,
        token,
    };
    let incoming = |at_ns, peer, message: packed::SyncMessage| ReplayAction::Incoming {
        at_ns,
        protocol,
        peer,
        bytes: message.as_slice().to_vec(),
    };
    let block = |at_ns, peer, i: usize| Step {
        input: incoming(
            at_ns,
            peer,
            packed::SyncMessage::new_builder()
                .set(
                    packed::SendBlock::new_builder()
                        .block(blocks[i].data())
                        .build(),
                )
                .build(),
        ),
        request: None,
        tip: i as u64 + 1,
    };
    let start = 1_000_000_000;
    let deadline = start + ckb_constant::sync::BLOCK_DOWNLOAD_TIMEOUT * 1_000_000;
    let connect = |at_ns, peer| Step {
        input: ReplayAction::Connected {
            at_ns,
            peer,
            version: "3".into(),
        },
        request: None,
        tip: 0,
    };
    let disconnect = |at_ns, peer, tip| Step {
        input: ReplayAction::Disconnected { at_ns, peer },
        request: None,
        tip,
    };
    let ask = |at_ns, peer| Step {
        input: timer(at_ns, HEADERS),
        request: Some((peer, locator.as_slice().to_vec())),
        tip: 0,
    };
    let reply = |at_ns, peer| Step {
        input: incoming(at_ns, peer, headers.clone()),
        request: None,
        tip: 0,
    };
    let mut steps = vec![connect(10_000_000, 0), ask(500_000_000, 0)];
    if scenario == "sync-block-failover" {
        // Start the second peer while the first header reply is still in transit.
        steps.extend([connect(520_000_000, 1), ask(550_000_000, 1)]);
    }
    steps.extend([
        reply(600_000_000, 0),
        Step {
            input: timer(start, FETCH),
            request: Some((0, fetch(0))),
            tip: 0,
        },
    ]);
    match scenario {
        "sync-block-failover" => steps.extend([
            reply(start + 5_000_000, 1),
            block(start + 10_000_000, 0, 0),
            disconnect(start + 20_000_000, 0, 1),
            Step {
                input: timer(start + 30_000_000, FETCH),
                request: Some((1, fetch(1))),
                tip: 1,
            },
            block(start + 40_000_000, 1, 1),
            block(start + 50_000_000, 1, 2),
            disconnect(start + 60_000_000, 1, 3),
        ]),
        "sync-block-retry" => steps.extend([
            block(start + 10_000_000, 0, 0),
            block(start + 20_000_000, 0, 1),
            // Withhold the third response through the exact deadline.
            Step {
                input: timer(deadline, FETCH),
                request: None,
                tip: 2,
            },
            Step {
                input: timer(deadline + 1_000_000, FETCH),
                request: Some((0, fetch(2))),
                tip: 2,
            },
            block(deadline + 10_000_000, 0, 2),
            disconnect(deadline + 20_000_000, 0, 3),
        ]),
        "sync-block-download" => steps.extend([
            block(start + 10_000_000, 0, 0),
            block(start + 20_000_000, 0, 1),
            block(start + 30_000_000, 0, 2),
            disconnect(start + 40_000_000, 0, 3),
        ]),
        _ => unreachable!(),
    }
    steps
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Mode {
    Record,
    Replay,
    Prefix,
}

// A journal can stop after an input, an output, or a complete checkpoint.
// Never invent a subsequent timer or peer reply from the scenario seed.
fn prefix_steps(actions: &[ReplayAction]) -> Result<Vec<Step>, String> {
    let mut events = actions.iter().peekable();
    let mut steps = Vec::new();
    let mut peers = std::collections::BTreeSet::new();
    let sync = SupportProtocols::Sync.protocol_id().value();
    if actions.is_empty() || actions.windows(2).any(|a| a[0].at_ns() > a[1].at_ns()) {
        return Err("empty or unordered Sync prefix".into());
    }
    while let Some(input) = events.next() {
        let valid = match input {
            ReplayAction::Connected { peer, version, .. } => version == "3" && peers.insert(*peer),
            ReplayAction::Disconnected { peer, .. } => peers.remove(peer),
            ReplayAction::Incoming { protocol, peer, .. } => {
                *protocol == sync && peers.contains(peer)
            }
            ReplayAction::Timer {
                protocol,
                token: FETCH | HEADERS,
                ..
            } => *protocol == sync && !peers.is_empty(),
            _ => false,
        };
        if !valid || input.at_ns() >= 45_000_000_000 {
            return Err("invalid Sync prefix input".into());
        }
        let request =
            if let Some(ReplayAction::Outgoing { peer, bytes, .. }) = events.peek().copied() {
                let request = (*peer, bytes.clone());
                events.next();
                Some(request)
            } else {
                None
            };
        let tip = match events.next() {
            Some(ReplayAction::SyncCheckpoint { tip, .. }) if *tip <= SYNC_BLOCKS => *tip,
            // The unfinished step returns before reading the tip.
            None => 0,
            _ => return Err("invalid Sync prefix checkpoint".into()),
        };
        steps.push(Step {
            input: input.clone(),
            request,
            tip,
        });
    }
    Ok(steps)
}

struct Tape {
    case: ReplayCase,
    recording: bool,
    index: usize,
}

impl Tape {
    fn event(&mut self, expected: ReplayAction) -> Result<ReplayAction, Error> {
        let index = self.index;
        let event = if self.recording {
            progress(|| serde_json::to_string(&expected).unwrap());
            self.case.actions.push(expected.clone());
            expected
        } else {
            let Some(recorded) = self.case.actions.get(index) else {
                return Err(Error::other(format!("missing action {index}")));
            };
            progress(|| serde_json::to_string(recorded).unwrap());
            if recorded != &expected {
                let detail = match (recorded, &expected) {
                    (
                        ReplayAction::Outgoing { bytes, .. },
                        ReplayAction::Outgoing { bytes: actual, .. },
                    ) => payload_difference(bytes, actual),
                    (ReplayAction::SyncCheckpoint { .. }, ReplayAction::SyncCheckpoint { .. }) => {
                        format!("state mismatch: {}", state_difference(recorded, &expected))
                    }
                    _ => "unexpected input or order".into(),
                };
                return Err(Error::other(format!(
                    "scenario={} seed={} action {index} at {}ns: {detail}",
                    self.case.scenario,
                    self.case.seed,
                    expected.at_ns()
                )));
            }
            recorded.clone()
        };
        self.index += 1;
        Ok(event)
    }
}

pub(super) fn run(case: ReplayCase, mode: Mode) -> Result<ReplayCase, String> {
    if !matches!(case.version, 4 | 5)
        || case.epoch_ms != REPLAY_EPOCH_MS
        || !case.sync_timers
        || !supports(&case.scenario)
    {
        return Err("unsupported Sync session".into());
    }
    let (source, relay, _) = build_chain_at(0, REPLAY_EPOCH_MS);
    crate::tests::util::generate_blocks(
        relay.shared().shared(),
        source.chain_controller(),
        SYNC_BLOCKS,
    );
    let consensus = relay.shared().consensus().clone();
    let store = relay.shared().store();
    let blocks: Vec<_> = (1..=SYNC_BLOCKS)
        .map(|n| store.get_block(&store.get_block_hash(n).unwrap()).unwrap())
        .collect();
    let steps = if mode == Mode::Prefix {
        prefix_steps(&case.actions)?
    } else {
        schedule(&case.scenario, &blocks, consensus.genesis_hash())
    };
    let mut sim = turmoil::Builder::new()
        .rng_seed(case.seed)
        .epoch(std::time::UNIX_EPOCH + Duration::from_millis(REPLAY_EPOCH_MS))
        .simulation_duration(Duration::from_secs(45))
        .build();
    let (tx, rx) = std::sync::mpsc::channel();
    sim.client("sync", async move {
        let mut tape = Tape {
            case,
            recording: mode == Mode::Record,
            index: 0,
        };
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
        let mut sync = Synchronizer::new(chain.chain_controller().clone(), shared);
        sync.inline_blocking_for_simulation();
        let state = sync.shared().state();
        state.use_simulation_clock();
        state.write_inflight_blocks().use_simulation_time(1_000);
        let (outbound, mut outgoing) = tokio::sync::mpsc::channel(16);
        let context = Arc::new(MockProtocolContext::with_outbound(
            SupportProtocols::Sync,
            outbound,
        ));
        let nc: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&context) as _;
        sync.init(Arc::clone(&nc)).await;
        let start = tokio::time::Instant::now() - turmoil::elapsed();

        for step in steps {
            let at_ns = step.input.at_ns();
            tokio::time::sleep_until(start + Duration::from_nanos(at_ns)).await;
            assert_eq!(replay_now_ns(), at_ns);
            match tape.event(step.input)? {
                ReplayAction::Connected { peer, version, .. } => {
                    let peer = PeerIndex::from(peer);
                    let mut info = simulated_peer(peer);
                    info.protocols
                        .insert(context.protocol_id(), version.clone());
                    context.add_peer(info);
                    sync.connected(Arc::clone(&nc), peer, &version).await;
                }
                ReplayAction::Timer { token, .. } => sync.notify(Arc::clone(&nc), token).await,
                ReplayAction::Incoming { peer, bytes, .. } => {
                    let peer = PeerIndex::from(peer);
                    sync.received(Arc::clone(&nc), peer, bytes.into()).await
                }
                ReplayAction::Disconnected { peer, .. } => {
                    let peer = PeerIndex::from(peer);
                    sync.disconnected(Arc::clone(&nc), peer).await;
                    context.remove_peer(peer);
                }
                _ => unreachable!(),
            }
            if mode == Mode::Prefix && tape.index == tape.case.actions.len() {
                break;
            }
            if let Some((peer, request)) = step.request {
                let (id, destination, bytes) =
                    tokio::time::timeout(Duration::from_millis(50), outgoing.recv())
                        .await
                        .map_err(|_| {
                            Error::other(format!("missing request after action {}", tape.index - 1))
                        })?
                        .expect("Sync channel open");
                assert_eq!(id, context.protocol_id());
                assert_eq!(destination.value(), peer);
                assert_eq!(bytes.as_ref(), request.as_slice());
                tape.event(ReplayAction::Outgoing {
                    at_ns: replay_now_ns(),
                    protocol: id.value(),
                    peer: destination.value(),
                    bytes: bytes.to_vec(),
                })?;
            }
            if mode == Mode::Prefix && tape.index == tape.case.actions.len() {
                break;
            }
            // Wait for real verification before sampling the tip. Keep virtual time fixed.
            let limit = std::time::Instant::now() + Duration::from_secs(5);
            while sync.shared().active_chain().tip_header().number() < step.tip {
                assert!(
                    std::time::Instant::now() < limit,
                    "verification stalled at action {}",
                    tape.index - 1
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            let tip = sync.shared().active_chain().tip_header();
            assert_eq!(tip.number(), step.tip);
            if step.tip > 0 {
                assert_eq!(tip.hash(), blocks[step.tip as usize - 1].hash());
            }
            assert!(context.take_bans().is_empty());
            assert!(outgoing.try_recv().is_err(), "unexpected Sync request");
            let state = sync.shared().state();
            let requests = state.read_inflight_blocks();
            let inflight: Vec<_> = blocks
                .iter()
                .filter_map(|b| {
                    requests
                        .inflight_state_by_block(&(b.number(), b.hash()).into())
                        .map(|r| (b.number(), r.peer.value(), r.timestamp))
                })
                .collect();
            assert_eq!(requests.total_inflight_count(), inflight.len());
            drop(requests);
            tape.event(ReplayAction::SyncCheckpoint {
                headers: (tape.case.version == 5).then(|| HeaderSnapshot::capture(state)),
                at_ns: replay_now_ns(),
                tip: step.tip,
                best_header: state.shared_best_header().number(),
                inflight,
            })?;
        }
        if tape.index != tape.case.actions.len() {
            return Err(Error::other("unexpected trailing Sync actions").into());
        }
        tx.send(tape.case).unwrap();
        Ok(())
    });
    ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run())
        .map_err(|e| e.to_string())?;
    rx.recv().map_err(|e| e.to_string())
}
