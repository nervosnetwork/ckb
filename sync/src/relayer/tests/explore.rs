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
    ExpectKnown,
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
    let (_runtime, chain, mut relay, _) =
        build_fixture_chain(ckb_systemtime::unix_time_as_millis());
    let mut sync = crate::synchronizer::Synchronizer::new(
        chain.chain_controller().clone(),
        Arc::clone(relay.shared()),
    );
    let sync_ctx = Arc::new(MockProtocolContext::new(SupportProtocols::Sync).with_ban_recording());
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
                        let violation = if early {
                            Some("early retry")
                        } else if state.already_known_tx(&hash) {
                            Some("request for known transaction")
                        } else if id != ctx.protocol_id() {
                            Some("unexpected protocol")
                        } else if requests.try_recv().is_ok() {
                            Some("duplicate request")
                        } else {
                            None
                        };
                        if let Some(reason) = violation {
                            return Err(std::io::Error::other(format!(
                                "{reason} at event {index}"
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
                Event::ExpectKnown => {
                    // Check before the automatic recovery peer can mask a missed reply.
                    if !state.already_known_tx(&hash)
                        || state.unknown_tx_hashes().get_priority(&hash).is_some()
                    {
                        return Err(std::io::Error::other(format!(
                            "transaction not resolved at event {index}"
                        ))
                        .into());
                    }
                }
                Event::DropReply => {
                    replies.pop_front();
                }
                Event::DeliverReply => {
                    if let Some(peer) = replies.pop_front()
                        && connected.contains(&peer)
                    {
                        let owner = || {
                            state
                                .unknown_tx_hashes()
                                .get_priority(&hash)
                                .and_then(|priority| priority.requesting_peer())
                        };
                        let previous = owner();
                        let known = state.already_known_tx(&hash);
                        relay
                            .received(Arc::clone(&protocol), peer, response.clone())
                            .await;
                        if previous != Some(peer)
                            && (known != state.already_known_tx(&hash) || previous != owner())
                        {
                            return Err(std::io::Error::other(format!(
                                "stale reply changed request state at event {index}"
                            ))
                            .into());
                        }
                        if previous == Some(peer) && !state.already_known_tx(&hash) {
                            return Err(std::io::Error::other(format!(
                                "current reply ignored at event {index}"
                            ))
                            .into());
                        }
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

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::relayer::tests) struct Case {
    version: u8,
    seed: u64,
    events: Vec<Event>,
}

impl Case {
    fn read(path: &std::path::Path) -> Self {
        let ReplayInput::Relay(case) = ReplayInput::read(path) else {
            panic!("expected a Relay schedule");
        };
        case.validate();
        case
    }

    fn validate(&self) {
        assert_eq!(self.version, 1, "unsupported Relay fault case");
        assert!(self.events.len() <= 32);
        for event in &self.events {
            match event {
                Event::Announce(slot) | Event::Disconnect(slot) => assert!(*slot < 3),
                Event::Poll(ms) => assert!(*ms <= 30_001),
                _ => {}
            }
        }
    }

    fn write(&self, path: &std::path::Path) {
        ReplayInput::Relay(self.clone()).write(path);
    }
}

fn signature(error: &str) -> &str {
    error
        .split_once(" at event ")
        .map_or(error, |(reason, _)| reason)
}

// Try large deletions first. Limit the number of fresh chain fixtures per failure.
pub(super) fn reduce<T: Clone>(
    mut events: Vec<T>,
    mut budget: usize,
    mut reproduces: impl FnMut(&[T]) -> bool,
) -> Vec<T> {
    let mut width = events.len().div_ceil(2);
    while width > 0 && budget > 0 {
        let mut start = 0;
        while start < events.len() && budget > 0 {
            let mut candidate = events.clone();
            candidate.drain(start..(start + width).min(events.len()));
            budget -= 1;
            if reproduces(&candidate) {
                events = candidate;
            } else {
                start += width;
            }
        }
        width /= 2;
    }
    events
}

fn exercise(
    mut case: Case,
    root: &std::path::Path,
    mut execute: impl FnMut(u64, &[Event]) -> Result<(), String>,
) -> Result<(), String> {
    std::fs::create_dir_all(root).unwrap();
    let dir = tempfile::Builder::new()
        .prefix("relay-")
        .tempdir_in(root)
        .unwrap()
        .keep();
    let original = dir.join("original.json");
    case.write(&original);
    eprintln!("Relay seed={} input={}", case.seed, original.display());
    let Err(error) = execute(case.seed, &case.events) else {
        std::fs::remove_file(original).unwrap();
        std::fs::remove_dir(dir).unwrap();
        return Ok(());
    };
    std::fs::write(dir.join("failure.txt"), &error).unwrap();
    let mut reproduces = |events: &[Event]| {
        execute(case.seed, events).is_err_and(|other| signature(&other) == signature(&error))
    };
    if reproduces(&case.events) {
        let length = case.events.len();
        case.events = reduce(case.events, 48, &mut reproduces);
        if case.events.len() < length && reproduces(&case.events) {
            case.write(&dir.join("reduced.json"));
        }
    }
    Err(format!(
        "seed={} artifacts={}: {error}",
        case.seed,
        dir.display()
    ))
}

#[test]
fn seeded_relay_faults() {
    if let Some(path) = std::env::var_os("CKB_DST_RELAY_CASE") {
        let case = Case::read(std::path::Path::new(&path));
        run(case.seed, case.events).unwrap();
        return;
    }
    let root = failure_root();
    for seed in super::super::tentacle_turmoil::simulation_seeds() {
        exercise(
            Case {
                version: 1,
                seed,
                events: generate(seed),
            },
            &root,
            |seed, events| run(seed, events.to_vec()).map(|_| ()),
        )
        .unwrap();
    }
}

#[test]
fn reduced_case_preserves_the_original_failure() {
    let root = tempfile::tempdir().unwrap();
    let events = vec![
        Event::Poll(100),
        Event::Announce(0),
        Event::DropReply,
        Event::Disconnect(0),
    ];
    let result = exercise(
        Case {
            version: 1,
            seed: 7,
            events: events.clone(),
        },
        root.path(),
        |_, input| {
            if input.contains(&Event::Announce(0)) && input.contains(&Event::Disconnect(0)) {
                Err(format!("missing peer at event {}", input.len()))
            } else {
                Err("different error".to_owned())
            }
        },
    );
    assert!(result.unwrap_err().contains("missing peer"));
    let dir = root
        .path()
        .read_dir()
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(Case::read(&dir.join("original.json")).events, events);
    let reduced = Case::read(&dir.join("reduced.json"));
    assert_eq!(
        reduced.events,
        vec![Event::Announce(0), Event::Disconnect(0)]
    );
    assert_eq!(reduced.seed, 7);
}

#[test]
fn intermittent_failure_keeps_only_the_original_case() {
    let root = tempfile::tempdir().unwrap();
    let mut first = true;
    let result = exercise(
        Case {
            version: 1,
            seed: 7,
            events: generate(7),
        },
        root.path(),
        |_, _| {
            if std::mem::take(&mut first) {
                Err("intermittent".to_owned())
            } else {
                Ok(())
            }
        },
    );
    assert!(result.is_err());
    let dir = root
        .path()
        .read_dir()
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(dir.join("original.json").is_file());
    assert!(!dir.join("reduced.json").exists());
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

#[test]
fn relay_expect_known_checks_before_recovery() {
    let events = vec![Event::Announce(0), Event::Poll(30_001), Event::DropReply];
    let mut checked = events.clone();
    checked.push(Event::ExpectKnown);
    let error = run(7, checked).unwrap_err();
    assert!(
        error.contains("transaction not resolved at event 3"),
        "{error}"
    );
    run(7, events).expect("automatic recovery should still work");
}

fn sync_faults(seed: u64) -> SyncFaults {
    let mut rng = StdRng::seed_from_u64(seed ^ 0x5359_4e43);
    let mut plan = SyncFaults {
        lost_header_requests: rng.gen_range(0..=3),
        header_delay_ms: rng.gen_range(150..=500),
        lost_block: rng.gen_bool(0.75).then(|| rng.gen_range(1..=SYNC_BLOCKS)),
        block_delay_ms: rng.gen_range(1..=100),
        lose_first_headers: rng.gen_ratio(1, 8),
        ..Default::default()
    };
    plan.churn_during_retry = plan.lose_first_headers && rng.gen_bool(0.5);
    plan
}

// Keep the original schedule for every seed. Add one longer paired run
// per eight consecutive seeds, independent of how a sweep is sharded.
fn sync_plans(seed: u64) -> impl Iterator<Item = SyncFaults> {
    let original = sync_faults(seed);
    let combined = (seed % 8 == 7).then(|| {
        let mut rng = StdRng::seed_from_u64(seed ^ 0x4348_5552_4e21);
        SyncFaults {
            lose_first_headers: true,
            churn_during_retry: true,
            sustained_churn: true,
            reverse_blocks: rng.gen_bool(0.5),
            lost_block: Some(rng.gen_range(1..=SYNC_BLOCKS)),
            ..original
        }
    });
    std::iter::once(original).chain(combined)
}

#[test]
fn combined_sync_plans_preserve_original_seeds_and_round_trip() {
    let mut losses = std::collections::BTreeSet::new();
    let mut orders = std::collections::BTreeSet::new();
    for seed in 0..128 {
        let mut plans = sync_plans(seed);
        assert_eq!(plans.next(), Some(sync_faults(seed)));
        if seed % 8 != 7 {
            assert_eq!(plans.next(), None);
            continue;
        }
        let plan = plans.next().unwrap();
        assert!(plan.lose_first_headers && plan.churn_during_retry && plan.sustained_churn);
        assert_eq!(sync_plans(seed).nth(1), Some(plan));
        let bytes = serde_json::to_vec(&plan).unwrap();
        assert_eq!(serde_json::from_slice::<SyncFaults>(&bytes).unwrap(), plan);
        losses.insert(plan.lost_block.unwrap());
        orders.insert(plan.reverse_blocks);
        assert_eq!(plans.next(), None);
    }
    assert!(losses.into_iter().eq(1..=SYNC_BLOCKS));
    assert_eq!(orders.len(), 2);
}

fn failure_root() -> std::path::PathBuf {
    std::env::var_os("CKB_DST_FAILURE_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::relayer::tests) struct SyncCase {
    version: u8,
    seed: u64,
    faults: SyncFaults,
}

impl SyncCase {
    fn replay(&self) {
        assert_eq!(self.version, 1, "unsupported Sync fault case");
        let plan = self.faults;
        assert!(plan.lost_header_requests <= 3);
        assert!(!plan.churn_during_retry || plan.lose_first_headers);
        assert!(!plan.sustained_churn || plan.churn_during_retry);
        assert!(plan.header_delay_ms == 0 || (150..=500).contains(&plan.header_delay_ms));
        assert!(plan.block_delay_ms <= 100);
        assert!(
            plan.lost_block
                .is_none_or(|n| (1..=SYNC_BLOCKS).contains(&n))
        );
        let retry = run_sync_schedule(self.seed, plan);
        if plan.sustained_churn {
            // Compare virtual time against the same faults without transient peers.
            // A faster retry policy should pass without updating the fixture.
            let control = run_sync_schedule(
                self.seed,
                SyncFaults {
                    sustained_churn: false,
                    churn_during_retry: false,
                    ..plan
                },
            )
            .expect("control must retry GetHeaders");
            let delay = retry.expect("stable peer must retry GetHeaders");
            assert!(
                delay <= control,
                "seed={}: churn delayed GetHeaders from {control:?} to {delay:?}",
                self.seed
            );
        }
    }
}

// Each attempt gets a fresh runtime, database and pair of Sync handlers.
// Match the first panic rather than Turmoil's subsequent JoinError.
fn panic_signature(stderr: &str) -> Option<(&str, &str)> {
    let mut lines = stderr.strip_prefix("test failure\n")?.lines();
    let site = lines.find_map(|line| line.split_once(" panicked at ").map(|(_, site)| site))?;
    let message = lines.next()?;
    (!site.is_empty() && !message.is_empty()).then_some((site, message))
}

fn shrink_sync(
    original: SyncFaults,
    mut reproduces: impl FnMut(SyncFaults) -> bool,
) -> Option<SyncFaults> {
    if !reproduces(original) {
        return None;
    }
    let mut best = original;
    let removals: [fn(&mut SyncFaults); 7] = [
        |p| p.reverse_blocks = false,
        |p| p.lost_block = None,
        |p| p.header_delay_ms = 0,
        |p| p.block_delay_ms = 0,
        |p| p.sustained_churn = false,
        |p| {
            p.churn_during_retry = false;
            p.sustained_churn = false;
        },
        |p| {
            p.sustained_churn = false;
            p.lose_first_headers = false;
            p.churn_during_retry = false;
        },
    ];
    for remove in removals {
        let mut next = best;
        remove(&mut next);
        if next != best && reproduces(next) {
            best = next;
        }
    }
    for count in 0..best.lost_header_requests {
        let next = SyncFaults {
            lost_header_requests: count,
            ..best
        };
        if reproduces(next) {
            best = next;
            break;
        }
    }
    (best != original && reproduces(best)).then_some(best)
}

const SYNC_WORKER: &str = "CKB_DST_SYNC_WORKER_CASE";

fn sync_worker(case: &SyncCase) -> Result<(), String> {
    let json = serde_json::to_string(case).unwrap();
    let output = run_trace_child(
        "relayer::tests::turmoil::explore::seeded_sync_faults",
        SYNC_WORKER,
        &json,
        Duration::from_secs(60),
    )
    .map_err(|err| err.to_string())?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if output.status.success() && stdout.lines().any(|line| line == "SYNC_CASE_COMPLETED") {
        return Ok(());
    }
    let category = if output.status.code() == Some(101) {
        "test failure"
    } else {
        "worker failure"
    };
    Err(format!(
        "{category}\n{}\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    ))
}

#[test]
fn sync_reduction_requires_stable_failure_and_preserves_required_faults() {
    let original = SyncFaults {
        outbound: false,
        lost_header_requests: 3,
        lose_first_headers: true,
        churn_during_retry: true,
        sustained_churn: true,
        reverse_blocks: true,
        header_delay_ms: 300,
        block_delay_ms: 55,
        lost_block: Some(2),
    };
    let reduced = shrink_sync(original, |p| {
        p.lost_header_requests >= 1 && p.lost_block == Some(2)
    });
    assert_eq!(
        reduced,
        Some(SyncFaults {
            lost_header_requests: 1,
            lost_block: Some(2),
            ..Default::default()
        })
    );
    assert_eq!(
        shrink_sync(original, |p| {
            assert!(!p.churn_during_retry || p.lose_first_headers);
            assert!(!p.sustained_churn || p.churn_during_retry);
            p.churn_during_retry
        }),
        Some(SyncFaults {
            lose_first_headers: true,
            churn_during_retry: true,
            ..Default::default()
        })
    );
    assert_eq!(
        shrink_sync(original, |p| p.sustained_churn),
        Some(SyncFaults {
            lose_first_headers: true,
            churn_during_retry: true,
            sustained_churn: true,
            ..Default::default()
        })
    );
    assert_eq!(
        shrink_sync(original, |p| p.reverse_blocks),
        Some(SyncFaults {
            reverse_blocks: true,
            ..Default::default()
        })
    );
    assert!(shrink_sync(original, |_| false).is_none());
    assert!(shrink_sync(original, |p| p == original).is_none());
    assert_eq!(
        panic_signature(
            "test failure\nthread 'worker' panicked at sync.rs:1:2:\nmissing headers\nthread 'parent' panicked at join.rs:4:1:\nJoinError"
        ),
        Some(("sync.rs:1:2:", "missing headers"))
    );
    assert_eq!(
        panic_signature(
            "worker timeout\nthread 'worker' panicked at sync.rs:1:2:\nmissing headers"
        ),
        None
    );
}

#[test]
fn seeded_sync_faults() {
    if let Some(input) = std::env::var_os(SYNC_WORKER) {
        let case: SyncCase = serde_json::from_str(input.to_str().unwrap()).unwrap();
        case.replay();
        println!("SYNC_CASE_COMPLETED");
        return;
    }
    let root = failure_root();
    std::fs::create_dir_all(&root).unwrap();
    let seeds = super::super::tentacle_turmoil::simulation_seeds();
    for (seed, faults) in seeds
        .into_iter()
        .flat_map(|seed| sync_plans(seed).map(move |plan| (seed, plan)))
    {
        let case = SyncCase {
            version: 1,
            seed,
            faults,
        };
        let dir = tempfile::Builder::new()
            .prefix("sync-")
            .tempdir_in(&root)
            .unwrap()
            .keep();
        let input = dir.join("original.json");
        ReplayInput::Sync(case.clone()).write(&input);
        eprintln!(
            "Sync seed={seed} {:?} input={}",
            case.faults,
            input.display()
        );
        if let Err(error) = sync_worker(&case) {
            std::fs::write(dir.join("failure.txt"), &error).unwrap();
            if let Some(signature) = panic_signature(&error)
                && let Some(faults) = shrink_sync(case.faults, |faults| {
                    sync_worker(&SyncCase { faults, ..case })
                        .is_err_and(|err| panic_signature(&err) == Some(signature))
                })
            {
                let reduced = SyncCase { faults, ..case };
                ReplayInput::Sync(reduced).write(&dir.join("reduced.json"));
            }
            panic!("Sync seed={seed} artifacts={}: {error}", dir.display());
        }
        std::fs::remove_file(input).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::relayer::tests) enum ReplayInput {
    Session(super::replay::ReplayCase),
    Relay(Case),
    Sync(SyncCase),
    Mixed(super::super::tentacle_turmoil::MixedCase),
}

impl ReplayInput {
    fn decode(bytes: &[u8]) -> Result<Self, serde_json::Error> {
        // Every legacy schema denies unknown fields, so a present but
        // invalid tag cannot fall back to an untagged case.
        serde_json::from_slice(bytes).or_else(|tagged_error| {
            serde_json::from_slice(bytes)
                .map(Self::Session)
                .or_else(|_| serde_json::from_slice(bytes).map(Self::Relay))
                .or_else(|_| serde_json::from_slice(bytes).map(Self::Sync))
                .or_else(|_| serde_json::from_slice(bytes).map(Self::Mixed))
                .map_err(|_| tagged_error)
        })
    }

    pub(super) fn read(path: &std::path::Path) -> Self {
        let bytes = std::fs::read(path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
        Self::decode(&bytes).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
    }

    pub(in crate::relayer::tests) fn write(&self, path: &std::path::Path) {
        std::fs::write(path, serde_json::to_vec_pretty(self).unwrap()).unwrap();
    }

    fn replay(self) {
        match self {
            Self::Session(case) => super::replay::replay_session(case),
            Self::Sync(case) => case.replay(),
            Self::Mixed(case) => case.replay(),
            Self::Relay(case) => {
                case.validate();
                run(case.seed, case.events).unwrap();
            }
        }
    }
}

#[test]
fn replay_input_preserves_legacy_files_and_rejects_wrong_tags() {
    assert!(
        ReplayInput::decode(br#"{"kind":"relay","version":1,"seed":7,"seed":9,"events":[]}"#)
            .is_err()
    );
    for (bytes, expected) in [
        (
            include_bytes!("fixtures/sync-relay-disconnect-seed7.json").as_slice(),
            "session",
        ),
        (
            include_bytes!("fixtures/corpus/relay-delayed-old-reply.json").as_slice(),
            "relay",
        ),
        (
            include_bytes!("fixtures/corpus/sync-churn-middle-block.json").as_slice(),
            "sync",
        ),
        (
            br#"{"seed":7,"version":1,"delays":{"sync_ms":1248,"relay_ms":2010}}"#.as_slice(),
            "mixed",
        ),
    ] {
        let input = ReplayInput::decode(bytes).unwrap();
        let mut tagged = serde_json::to_value(input).unwrap();
        assert_eq!(tagged["kind"], expected);
        let encoded = serde_json::to_vec(&tagged).unwrap();
        assert_eq!(
            serde_json::to_value(ReplayInput::decode(&encoded).unwrap()).unwrap(),
            tagged
        );
        tagged["kind"] = "invalid".into();
        assert!(ReplayInput::decode(&serde_json::to_vec(&tagged).unwrap()).is_err());
    }
    assert!(ReplayInput::decode(br#"{"seed":1,"version":1,"events":[],"faults":{}}"#).is_err());
}

// Read checked-in JSON files or a sweep artifact with one directory per
// failure. Prefer a verified reduction without deleting the original input.
fn corpus_paths(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    if root.is_file() {
        return vec![root.to_owned()];
    }
    if root.join("original.json").is_file() {
        let reduced = root.join("reduced.json");
        return vec![if reduced.is_file() {
            reduced
        } else {
            root.join("original.json")
        }];
    }
    let mut paths = Vec::new();
    for entry in root.read_dir().unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() && path.extension().is_some_and(|ext| ext == "json") {
            paths.push(path);
        } else if path.join("original.json").is_file() {
            paths.extend(corpus_paths(&path));
        }
    }
    paths.sort();
    assert!(!paths.is_empty(), "empty corpus: {}", root.display());
    paths
}

#[test]
fn replay_regression_corpus() {
    let fixtures =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/relayer/tests/fixtures/corpus");
    let paths = if let Some(root) = std::env::var_os("CKB_DST_REPLAY_ONLY") {
        corpus_paths(std::path::Path::new(&root))
    } else {
        let mut paths = corpus_paths(&fixtures);
        if let Some(root) = std::env::var_os("CKB_DST_CORPUS") {
            paths.extend(corpus_paths(std::path::Path::new(&root)));
        }
        paths
    };
    for path in paths {
        eprintln!("replaying {}", path.display());
        ReplayInput::read(&path).replay();
    }
}

#[test]
fn corpus_selects_reductions_in_stable_order() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["sync-b", "relay-a"] {
        let case = dir.path().join(name);
        std::fs::create_dir(&case).unwrap();
        std::fs::write(case.join("original.json"), "{}").unwrap();
    }
    let reduced = dir.path().join("relay-a/reduced.json");
    std::fs::write(&reduced, "{}").unwrap();
    assert_eq!(
        corpus_paths(dir.path()),
        vec![reduced, dir.path().join("sync-b/original.json")]
    );
}
