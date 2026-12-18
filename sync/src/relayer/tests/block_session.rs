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
    request: Option<Vec<u8>>,
    tip: u64,
}

fn schedule(blocks: &[BlockView], genesis: packed::Byte32) -> Vec<Step> {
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
    let incoming = |at_ns, message: packed::SyncMessage| ReplayAction::Incoming {
        at_ns,
        protocol,
        peer: 0,
        bytes: message.as_slice().to_vec(),
    };
    let block = |at_ns, i: usize| Step {
        input: incoming(
            at_ns,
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
    vec![
        Step {
            input: ReplayAction::Connected {
                at_ns: 10_000_000,
                peer: 0,
                version: "3".into(),
            },
            request: None,
            tip: 0,
        },
        Step {
            input: timer(500_000_000, HEADERS),
            request: Some(locator.as_slice().to_vec()),
            tip: 0,
        },
        Step {
            input: incoming(600_000_000, headers),
            request: None,
            tip: 0,
        },
        Step {
            input: timer(start, FETCH),
            request: Some(fetch(0)),
            tip: 0,
        },
        block(start + 10_000_000, 0),
        block(start + 20_000_000, 1),
        // Withhold the third response through the exact deadline.
        Step {
            input: timer(deadline, FETCH),
            request: None,
            tip: 2,
        },
        Step {
            input: timer(deadline + 1_000_000, FETCH),
            request: Some(fetch(2)),
            tip: 2,
        },
        block(deadline + 10_000_000, 2),
        Step {
            input: ReplayAction::Disconnected {
                at_ns: deadline + 20_000_000,
                peer: 0,
            },
            request: None,
            tip: 3,
        },
    ]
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
                    (ReplayAction::SyncCheckpoint { .. }, _) => {
                        format!("expected {recorded:?}, observed {expected:?}")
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

pub(super) fn run(case: ReplayCase, recording: bool) -> Result<ReplayCase, String> {
    if case.version != 4
        || case.epoch_ms != REPLAY_EPOCH_MS
        || !case.sync_timers
        || case.scenario != "sync-block-retry"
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
    let steps = schedule(&blocks, consensus.genesis_hash());
    let mut sim = turmoil::Builder::new()
        .rng_seed(case.seed)
        .epoch(std::time::UNIX_EPOCH + Duration::from_millis(REPLAY_EPOCH_MS))
        .simulation_duration(Duration::from_secs(45))
        .build();
    let (tx, rx) = std::sync::mpsc::channel();
    sim.client("sync", async move {
        let mut tape = Tape {
            case,
            recording,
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
        let peer = PeerIndex::from(0);
        for step in steps {
            let at_ns = step.input.at_ns();
            tokio::time::sleep_until(start + Duration::from_nanos(at_ns)).await;
            assert_eq!(replay_now_ns(), at_ns);
            match tape.event(step.input)? {
                ReplayAction::Connected { version, .. } => {
                    let mut info = simulated_peer(peer);
                    info.protocols
                        .insert(context.protocol_id(), version.clone());
                    context.add_peer(info);
                    sync.connected(Arc::clone(&nc), peer, &version).await;
                }
                ReplayAction::Timer { token, .. } => sync.notify(Arc::clone(&nc), token).await,
                ReplayAction::Incoming { bytes, .. } => {
                    sync.received(Arc::clone(&nc), peer, bytes.into()).await
                }
                ReplayAction::Disconnected { .. } => {
                    sync.disconnected(Arc::clone(&nc), peer).await;
                    context.remove_peer(peer);
                }
                _ => unreachable!(),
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
            if let Some(request) = step.request {
                let (id, destination, bytes) =
                    tokio::time::timeout(Duration::from_millis(50), outgoing.recv())
                        .await
                        .map_err(|_| {
                            Error::other(format!("missing request after action {}", tape.index - 1))
                        })?
                        .expect("Sync channel open");
                assert_eq!(id, context.protocol_id());
                assert_eq!(destination, peer);
                assert_eq!(bytes.as_ref(), request.as_slice());
                tape.event(ReplayAction::Outgoing {
                    at_ns: replay_now_ns(),
                    protocol: id.value(),
                    peer: destination.value(),
                    bytes: bytes.to_vec(),
                })?;
            }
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
