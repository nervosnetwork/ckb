//! Seeded application-message faults for one transaction. The driver owns
//! session lifetimes and explicitly dispatches the production Relay timer.
use super::*;
use rand::{Rng, SeedableRng, rngs::StdRng};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
enum Event {
    Announce(u8),
    Disconnect(u8),
    Poll(u32),
    DropReply,
    DeliverReply,
}

fn generate(seed: u64) -> Vec<Event> {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut events = vec![Event::Announce(0), Event::Poll(100)];
    for _ in 0..30 {
        events.push(match rng.gen_range(0..10) {
            0..=2 => Event::Announce(rng.gen_range(0..3)),
            3..=4 => Event::Disconnect(rng.gen_range(0..3)),
            5 => Event::DropReply,
            6 => Event::DeliverReply,
            _ => Event::Poll([100, 29_999, 30_000, 30_001][rng.gen_range(0..4)]),
        });
    }
    events
}

fn run(seed: u64, events: Vec<Event>) -> Result<Vec<usize>, String> {
    let (chain, mut relay, _) = build_chain(0);
    let mut sync = crate::synchronizer::Synchronizer::new(
        chain.chain_controller().clone(),
        Arc::clone(relay.shared()),
    );
    let sync_ctx = Arc::new(MockProtocolContext::new(SupportProtocols::Sync));
    let (outbound, mut requests) = tokio::sync::mpsc::channel(8);
    let ctx = Arc::new(MockProtocolContext::with_outbound(
        SupportProtocols::RelayV3,
        outbound,
    ));
    let protocol: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&ctx) as _;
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
    let destinations = Arc::new(Mutex::new(Vec::new()));
    let trace = Arc::clone(&destinations);
    let mut sim = turmoil::Builder::new()
        .rng_seed(seed)
        .simulation_duration(Duration::from_secs(3600))
        .build();
    sim.client("relay", async move {
        let shared = Arc::clone(relay.shared());
        let state = shared.state();
        state.use_simulation_clock();
        let mut sessions = HashMap::new();
        let mut connected = HashSet::new();
        let mut replies = VecDeque::new();
        let mut next_id = 0;
        let mut last_request = None;
        // A fresh live peer announces after faults stop. Allow a timeout
        // per previous announcement, including requests to closed sessions.
        let recovery = std::iter::once(Event::Announce(3)).chain(
            [Event::Poll(30_001), Event::DeliverReply]
                .into_iter()
                .cycle()
                .take(2 * (events.len() + 2)),
        );
        let fault_count = events.len();
        for (index, event) in events.into_iter().chain(recovery).enumerate() {
            if index == fault_count {
                replies.clear();
            }
            if index >= fault_count && state.already_known_tx(&hash) {
                break;
            }
            match event {
                Event::Announce(slot) => {
                    let peer = if let Some(&peer) = sessions.get(&slot) {
                        peer
                    } else {
                        let peer = PeerIndex::from(next_id);
                        next_id += 1;
                        sessions.insert(slot, peer);
                        connected.insert(peer);
                        register_session(&sync_ctx, &ctx, peer, "3");
                        sync.connected(Arc::clone(&sync_ctx) as _, peer, "3").await;
                        relay.connected(Arc::clone(&protocol), peer, "3").await;
                        peer
                    };
                    relay
                        .received(Arc::clone(&protocol), peer, announcement.clone())
                        .await;
                }
                Event::Disconnect(slot) => {
                    if let Some(peer) = sessions.remove(&slot) {
                        relay.disconnected(Arc::clone(&protocol), peer).await;
                        sync.disconnected(Arc::clone(&sync_ctx) as _, peer).await;
                        unregister_session(&sync_ctx, &ctx, peer);
                        connected.remove(&peer);
                    }
                }
                Event::Poll(ms) => {
                    tokio::time::sleep(Duration::from_millis(ms.into())).await;
                    let now = turmoil::elapsed();
                    let early = last_request.is_some_and(|last: Duration| {
                        now - last < ckb_constant::sync::RETRY_ASK_TX_TIMEOUT_INCREASE
                    });
                    relay.notify(Arc::clone(&protocol), ASK_FOR_TXS_TOKEN).await;
                    if let Ok((id, peer, bytes)) = requests.try_recv() {
                        if early
                            || state.already_known_tx(&hash)
                            || id != ctx.protocol_id()
                            || requests.try_recv().is_ok()
                        {
                            return Err(std::io::Error::other(format!(
                                "unexpected request at event {index}"
                            ))
                            .into());
                        }
                        let message = packed::RelayMessageReader::from_slice(&bytes)?;
                        let packed::RelayMessageUnionReader::GetRelayTransactions(request) =
                            message.to_enum()
                        else {
                            return Err(std::io::Error::other("wrong Relay message").into());
                        };
                        if request.tx_hashes().len() != 1
                            || request.tx_hashes().get(0).unwrap().to_entity() != hash
                        {
                            return Err(std::io::Error::other("wrong transaction hash").into());
                        }
                        last_request = Some(now);
                        if state
                            .unknown_tx_hashes()
                            .get_priority(&hash)
                            .and_then(|p| p.requesting_peer())
                            != Some(peer)
                        {
                            return Err(std::io::Error::other(format!(
                                "request owner mismatch at event {index}"
                            ))
                            .into());
                        }
                        trace.lock().unwrap().push(peer.value());
                        if connected.contains(&peer) {
                            replies.push_back(peer);
                        }
                    }
                }
                Event::DropReply => {
                    replies.pop_front();
                }
                Event::DeliverReply => {
                    if let Some(peer) = replies.pop_front()
                        && connected.contains(&peer)
                    {
                        relay
                            .received(Arc::clone(&protocol), peer, response.clone())
                            .await;
                    }
                }
            }
            check_session_state(&shared, &sync_ctx, &ctx, &connected, &hash).map_err(|reason| {
                std::io::Error::other(format!("{reason} at event {index} {event:?}"))
            })?;
        }
        if !state.already_known_tx(&hash) {
            return Err(std::io::Error::other("Relay did not recover after faults stopped").into());
        }
        Ok(())
    });
    sim.run().map_err(|e| e.to_string())?;
    Ok(destinations.lock().unwrap().clone())
}

#[test]
fn seeded_relay_faults() {
    for seed in super::super::tentacle_turmoil::simulation_seeds() {
        let events = generate(seed);
        let result = run(seed, events.clone())
            .unwrap_or_else(|error| panic!("seed={seed} {events:?}: {error}"));
        assert!(!result.is_empty(), "seed={seed}");
    }
}

#[test]
fn fault_schedule_repeats_and_recovery_uses_a_new_session() {
    assert_eq!(generate(7), generate(7));
    assert_ne!(generate(7), generate(19));
    let events = vec![
        Event::Announce(0),
        Event::Poll(100),
        Event::Disconnect(0),
        Event::Announce(0),
        Event::DeliverReply,
        Event::Poll(30_001),
        Event::DeliverReply,
    ];
    assert_eq!(run(7, events.clone()).unwrap(), vec![0, 1]);
    assert_eq!(run(7, events).unwrap(), vec![0, 1]);
}
