//! Record and replay controlled Sync/Relay protocol sessions.
//!
//! This tests handler inputs and outputs, not Tentacle framing or real sockets.

use super::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::relayer::tests) struct ReplayCase {
    version: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    environment: Option<Environment>,
    seed: u64,
    epoch_ms: u64,
    fixture: String,
    scenario: String,
    #[serde(default = "default_sync_timers")]
    sync_timers: bool,
    actions: Vec<ReplayAction>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Environment {
    revision: Option<String>,
    tracked_changes: Option<bool>,
    rustc: Option<String>,
    platform: String,
    features: Vec<String>,
    debug_assertions: bool,
    lock_hash: Option<String>,
    dependencies: BTreeMap<String, Vec<String>>,
}

impl Environment {
    fn current() -> &'static Self {
        static CURRENT: std::sync::LazyLock<Environment> = std::sync::LazyLock::new(|| {
            use std::process::Command;
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .unwrap();
            let read = |program: &str, args: &[&str]| {
                let output = Command::new(program)
                    .args(args)
                    .current_dir(root)
                    .output()
                    .ok()?;
                output
                    .status
                    .success()
                    .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            };
            let lock = std::fs::read_to_string(root.join("Cargo.lock")).ok();
            let mut dependencies = BTreeMap::<String, Vec<String>>::new();
            if let Some(packages) = lock
                .as_deref()
                .and_then(|s| toml::from_str::<toml::Value>(s).ok())
                .as_ref()
                .and_then(|v| v.get("package")?.as_array())
            {
                for package in packages {
                    if let Some(name @ ("tokio" | "tentacle" | "turmoil" | "rand")) =
                        package.get("name").and_then(toml::Value::as_str)
                        && let Some(version) = package.get("version").and_then(toml::Value::as_str)
                    {
                        dependencies
                            .entry(name.into())
                            .or_default()
                            .push(version.into());
                    }
                }
            }
            Environment {
                revision: read("git", &["rev-parse", "HEAD"]),
                tracked_changes: read("git", &["status", "--porcelain", "--untracked-files=no"])
                    .map(|s| !s.is_empty()),
                rustc: read("rustc", &["--version"]),
                platform: format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS),
                features: [
                    ("simulation", cfg!(feature = "simulation")),
                    ("stats", cfg!(feature = "stats")),
                    ("with_sentry", cfg!(feature = "with_sentry")),
                ]
                .into_iter()
                .filter(|(_, enabled)| *enabled)
                .map(|(name, _)| name.to_owned())
                .collect(),
                debug_assertions: cfg!(debug_assertions),
                lock_hash: lock.map(|s| {
                    format!(
                        "{:#x}",
                        ckb_types::H256::from(ckb_hash::blake2b_256(s.as_bytes()))
                    )
                }),
                dependencies,
            }
        });
        &CURRENT
    }

    fn warn_if_changed(&self) {
        let current = Self::current();
        if self != current {
            eprintln!("DST environment changed: recorded {self:?}, current {current:?}");
        }
    }
}

fn default_sync_timers() -> bool {
    true
}

// Only serialize on divergence. Report the first unequal leaf rather than
// dumping the complete peer list and every in-flight block.
fn state_difference<T: Serialize>(expected: &T, actual: &T) -> String {
    use serde_json::Value;
    fn first(path: String, a: &Value, b: &Value) -> String {
        match (a, b) {
            (Value::Object(x), Value::Object(y)) => {
                for key in x.keys().chain(y.keys()) {
                    if x.get(key) != y.get(key) {
                        return first(format!("{path}.{key}"), &a[key], &b[key]);
                    }
                }
            }
            (Value::Array(x), Value::Array(y)) => {
                for (i, (left, right)) in x.iter().zip(y).enumerate() {
                    if left != right {
                        return first(format!("{path}[{i}]"), left, right);
                    }
                }
                return format!("{path}.length: expected {}, observed {}", x.len(), y.len());
            }
            _ => {}
        }
        format!("{path}: expected {a}, observed {b}")
    }
    first(
        "state".into(),
        &serde_json::to_value(expected).unwrap(),
        &serde_json::to_value(actual).unwrap(),
    )
}

fn payload_difference(expected: &[u8], actual: &[u8]) -> String {
    let offset = expected
        .iter()
        .zip(actual)
        .position(|(a, b)| a != b)
        .unwrap_or(expected.len().min(actual.len()));
    if expected.len() == actual.len() && offset == expected.len() {
        return "identical payloads".into();
    }
    format!(
        "first differing byte {offset}: expected {:?}, observed {:?} (lengths {} and {})",
        expected.get(offset),
        actual.get(offset),
        expected.len(),
        actual.len()
    )
}

pub(super) fn replay_case(case: ReplayCase) -> Result<(), String> {
    replay_actions(case, false)
}

// Only failure reproduction may end inside an unfinished session.
fn replay_actions(case: ReplayCase, prefix: bool) -> Result<(), String> {
    if case.fixture == blocks::FIXTURE {
        let mode = if prefix {
            blocks::Mode::Prefix
        } else {
            blocks::Mode::Replay
        };
        return blocks::run(case, mode).map(|_| ());
    }
    let valid_fixture = matches!(
        (
            case.fixture.as_str(),
            case.scenario.as_str(),
            case.sync_timers
        ),
        ("single-peer-sync-relay-v1", "initial-link-hold", true)
            | (
                "multi-peer-sync-relay-v1",
                "disconnect-before-announcement",
                false
            )
            | ("multi-peer-sync-relay-v1", "failed-send-retry", false)
    );
    if !matches!(case.version, 1..=3 | 5)
        || case.epoch_ms != REPLAY_EPOCH_MS
        || !valid_fixture
        || case.actions.is_empty()
    {
        return Err("unsupported or empty replay case".into());
    }
    if let Some(previous) = case
        .actions
        .windows(2)
        .position(|pair| pair[0].at_ns() > pair[1].at_ns())
    {
        return Err(format!(
            "action {}: replay times are not monotonic",
            previous + 1
        ));
    }
    if !matches!(case.actions.first(), Some(ReplayAction::Connected { .. })) {
        return Err("invalid replay action order: missing initial connection".into());
    }

    let (_fixture_chain, fixture_relayer, _) = build_chain_at(0, REPLAY_EPOCH_MS);
    let consensus = fixture_relayer.shared().consensus().clone();
    let network = super::super::helper::dummy_network(fixture_relayer.shared().shared());
    let chain_scope = Arc::new(Mutex::new(None));
    let receiver_chain_scope = Arc::clone(&chain_scope);
    let mut sim = turmoil::Builder::new()
        .rng_seed(case.seed)
        .epoch(std::time::UNIX_EPOCH + Duration::from_millis(REPLAY_EPOCH_MS))
        .simulation_duration(Duration::from_secs(45))
        .build();

    sim.client("receiver", async move {
        let result: std::io::Result<()> = async {
            let handle = ckb_async_runtime::Handle::new(tokio::runtime::Handle::current(), None);
            let (shared, mut pack) = ckb_shared::SharedBuilder::with_temp_db()
                .consensus(consensus)
                .async_handle(handle)
                .build()
                .map_err(|error| std::io::Error::other(format!("shared: {error:?}")))?;
            pack.take_tx_pool_builder().start(network);
            let chain = ckb_chain::ChainServiceScope::new(pack.take_chain_services_builder());
            let controller = chain.chain_controller().clone();
            *receiver_chain_scope.lock().unwrap() = Some(chain);
            let shared = Arc::new(crate::SyncShared::new(
                shared,
                Default::default(),
                pack.take_relay_tx_receiver(),
            ));
            let mut relayer = crate::Relayer::new(controller.clone(), Arc::clone(&shared));
            let mut sync = crate::synchronizer::Synchronizer::new(controller, shared);
            sync.inline_blocking_for_simulation();
            relayer.shared().state().use_simulation_clock();
            let (outbound, mut outgoing) = tokio::sync::mpsc::channel(16);
            let sync_context = Arc::new(MockProtocolContext::with_outbound(
                SupportProtocols::Sync,
                outbound.clone(),
            ));
            let relay_context = Arc::new(MockProtocolContext::with_outbound(
                SupportProtocols::RelayV3,
                outbound,
            ));
            let sync_protocol: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&sync_context) as _;
            let relay_protocol: Arc<dyn CKBProtocolContext + Sync> =
                Arc::clone(&relay_context) as _;
            relayer.init(Arc::clone(&relay_protocol)).await;
            if case.sync_timers {
                sync.init(Arc::clone(&sync_protocol)).await;
            }
            let mut timers = SimulationTimers::default();
            timers.update(&relay_context);
            timers.update(&sync_context);
            let expected_hash = ckb_types::core::TransactionBuilder::default()
                .build()
                .hash();
            let mut connected = std::collections::HashSet::new();
            let mut loop_ready = false;
            let mut nested_input = None;
            let mut marked_known = false;
            let start = tokio::time::Instant::now()
                .checked_sub(turmoil::elapsed())
                .ok_or_else(|| std::io::Error::other("simulation epoch is out of range"))?;

            for (index, action) in case.actions.into_iter().enumerate() {
                progress(|| serde_json::to_string(&action).unwrap());
                let at = Duration::from_nanos(action.at_ns());
                let location = format!("scenario={} seed={} action {index} at {at:?}", case.scenario, case.seed);
                let deadline = start.checked_add(at).ok_or_else(|| {
                    std::io::Error::other(format!("{location} time is out of range"))
                })?;
                let dispatch = matches!(
                    &action,
                    ReplayAction::Incoming { .. }
                        | ReplayAction::Timer { .. }
                        | ReplayAction::Outgoing { .. }
                );
                if case.version >= 2 && dispatch && !loop_ready {
                    return Err(std::io::Error::other(format!(
                        "{location}: missing event-loop readiness marker"
                    )));
                }
                let previous_input = nested_input.take();
                if let ReplayAction::NestedIncoming { protocol, peer, bytes, .. } = &action
                    && (case.version < 2
                        || loop_ready
                        || case.scenario != "failed-send-retry"
                        || !matches!(previous_input, Some((previous_protocol, previous_peer, previous_bytes))
                            if previous_protocol == *protocol && previous_peer != *peer && previous_bytes == *bytes))
                {
                    return Err(std::io::Error::other(format!(
                        "{location}: invalid nested input"
                    )));
                }
                if case.version >= 2 && case.scenario == "failed-send-retry"
                    && let ReplayAction::Incoming { protocol, peer, bytes, .. } = &action
                {
                    nested_input = Some((*protocol, *peer, bytes.clone()));
                }
                // Only a recorded idle interval proves the event loop could
                // have dispatched a timer. A callback or write may await across
                // a deadline before the next LoopReady marker.
                if loop_ready
                    && deadline > tokio::time::Instant::now()
                    && let Some(next) = timers.next_deadline()
                    && next < deadline
                {
                    return Err(std::io::Error::other(format!(
                        "{location}: unrecorded timer due before {at:?}"
                    )));
                }
                if loop_ready && dispatch {
                    loop_ready = false;
                }
                tokio::time::sleep_until(deadline).await;
                if start.elapsed() != at {
                    return Err(std::io::Error::other(format!(
                        "{location} missed its recorded time: expected {at:?}, observed {:?}",
                        start.elapsed()
                    )));
                }
                match action {
                    ReplayAction::LoopReady { state, .. } if case.version >= 2 && !marked_known && !loop_ready => {
                        if (case.version >= 3) != state.is_some() {
                            return Err(std::io::Error::other(format!("{location}: invalid checkpoint for version {}", case.version)));
                        }
                        if let Some(expected) = state {
                            let mut actual = SessionState::capture(relayer.shared(), &relay_context, &expected_hash);
                            if case.version < 5 {
                                actual.headers = None;
                                actual.tx_retry_in_ms = None;
                            }
                            if actual != expected {
                                return Err(std::io::Error::other(format!("{location}: state mismatch: {}",state_difference(&expected,&actual))));
                            }
                        }
                        loop_ready = true;
                    }
                    ReplayAction::Connected {
                        peer: recorded_peer,
                        version,
                        ..
                    } if !marked_known && !connected.contains(&PeerIndex::from(recorded_peer)) => {
                        let peer = PeerIndex::from(recorded_peer);
                        register_session(&sync_context, &relay_context, peer, &version);
                        sync.connected(Arc::clone(&sync_protocol), peer, &version)
                            .await;
                        relayer
                            .connected(Arc::clone(&relay_protocol), peer, &version)
                            .await;
                        connected.insert(peer);
                    }
                    ReplayAction::Incoming {
                        protocol,
                        peer: recorded_peer,
                        bytes,
                        ..
                    } | ReplayAction::NestedIncoming {
                        protocol,
                        peer: recorded_peer,
                        bytes,
                        ..
                    } if !marked_known && connected.contains(&PeerIndex::from(recorded_peer)) => {
                        let peer = PeerIndex::from(recorded_peer);
                        let id = ProtocolId::new(protocol);
                        if id == SupportProtocols::Sync.protocol_id() {
                            sync.received(Arc::clone(&sync_protocol), peer, bytes.into())
                                .await;
                        } else if id == SupportProtocols::RelayV3.protocol_id() {
                            relayer
                                .received(Arc::clone(&relay_protocol), peer, bytes.into())
                                .await;
                        } else {
                            return Err(std::io::Error::other(format!("{location}: unexpected input protocol")));
                        }
                    }
                    ReplayAction::Timer {
                        protocol, token, ..
                    } if !marked_known => {
                        let id = ProtocolId::new(protocol);
                        let due = timers.pop_due();
                        if due != Some((id, token)) {
                            return Err(std::io::Error::other(format!(
                                "{location}: recorded timer ({id:?}, {token}) differs from next due {due:?}"
                            )));
                        }
                        if id == SupportProtocols::Sync.protocol_id() {
                            sync.notify(Arc::clone(&sync_protocol), token).await;
                            timers.schedule((id, token));
                            timers.update(&sync_context);
                        } else if id == SupportProtocols::RelayV3.protocol_id() {
                            relayer.notify(Arc::clone(&relay_protocol), token).await;
                            timers.schedule((id, token));
                            timers.update(&relay_context);
                        } else {
                            return Err(std::io::Error::other(format!("{location}: unexpected timer protocol")));
                        }
                    }
                    ReplayAction::Outgoing {
                        protocol,
                        peer: destination,
                        bytes,
                        ..
                    } if !marked_known => {
                        let (actual_protocol, actual_peer, actual_bytes) =
                            tokio::time::timeout(Duration::from_secs(1), outgoing.recv())
                                .await
                                .map_err(|_| std::io::Error::other(format!("{location}: timed out waiting for protocol={protocol} peer={destination}")))?
                                .ok_or_else(|| std::io::Error::other(format!("{location}: outgoing queue closed")))?;
                        if actual_protocol.value() != protocol
                            || actual_peer.value() != destination
                            || actual_bytes.as_ref() != bytes
                            || start.elapsed() != at
                        {
                            return Err(std::io::Error::other(format!(
                                "{location}: outgoing message differs from recording: expected protocol={protocol} peer={destination}, observed protocol={actual_protocol:?} peer={actual_peer:?} at {:?}, {}",
                                start.elapsed(), payload_difference(&bytes, &actual_bytes)
                            )));
                        }
                        sync_context.take_sent_messages();
                        relay_context.take_sent_messages();
                    }
                    ReplayAction::FailNextSend { .. } if !marked_known && !relay_context.send_failure_pending() => {
                        relay_context.fail_next_send();
                    }
                    ReplayAction::FailedSend { protocol, peer, bytes, .. } if !marked_known => {
                        let failed = relay_context.take_failed_sends();
                        if failed.len() != 1 || failed[0].0.value() != protocol
                            || failed[0].1.value() != peer || failed[0].2.as_ref() != bytes {
                            let detail = match failed.as_slice() {
                                [(id, destination, actual)] => format!("observed protocol={id:?} peer={destination:?}, {}", payload_difference(&bytes, actual)),
                                _ => format!("observed {} failed sends", failed.len()),
                            };
                            return Err(std::io::Error::other(format!("{location}: failed send differs from recording: expected protocol={protocol} peer={peer}, {detail}")));
                        }
                    }
                    ReplayAction::RelayMarkedKnown { tx_hash, .. } if !connected.is_empty() && !marked_known => {
                        if tx_hash != expected_hash.as_slice()
                            || !relayer.shared().state().already_known_tx(&expected_hash)
                            || relayer
                                .shared()
                                .state()
                                .unknown_tx_hashes()
                                .get_priority(&expected_hash)
                                .is_some()
                        {
                            return Err(std::io::Error::other(
                                format!("{location}: Relay known state differs from recording"),
                            ));
                        }
                        marked_known = true;
                    }
                    ReplayAction::Disconnected {
                        peer: recorded_peer,
                        ..
                    } if connected.contains(&PeerIndex::from(recorded_peer)) => {
                        let peer = PeerIndex::from(recorded_peer);
                        relayer
                            .disconnected(Arc::clone(&relay_protocol), peer)
                            .await;
                        sync.disconnected(Arc::clone(&sync_protocol), peer).await;
                        unregister_session(&sync_context, &relay_context, peer);
                        connected.remove(&peer);
                    }
                    _ => return Err(std::io::Error::other(format!("{location}: invalid replay action order"))),
                }
                check_session_state(relayer.shared(), &sync_context, &relay_context, &connected, &expected_hash)
                    .map_err(|reason| std::io::Error::other(format!("{location}: {reason}")))?;
            }
            if prefix { return Ok(()); }
            if !connected.is_empty() || !marked_known || outgoing.try_recv().is_ok()
                || relay_context.send_failure_pending()
                || !relay_context.take_failed_sends().is_empty() {
                return Err(std::io::Error::other(
                    "replay ended with incomplete or unexpected state",
                ));
            }
            Ok(())
        }
        .await;
        result.map_err(|error| -> Box<dyn std::error::Error> { Box::new(error) })
    });
    let result = ckb_systemtime::with_simulation_clock(simulated_unix_time, || sim.run());
    drop(sim);
    drop(chain_scope.lock().unwrap().take());
    result.map_err(|error| error.to_string())
}

#[test]
fn payload_difference_handles_equal_and_truncated_messages() {
    assert_eq!(payload_difference(&[1], &[1]), "identical payloads");
    assert!(payload_difference(&[1, 2], &[1]).contains("byte 1: expected Some(2), observed None"));
    assert!(payload_difference(&[], &[3]).contains("byte 0: expected None, observed Some(3)"));
}

#[test]
fn pinned_sync_relay_case_replays() {
    let case = serde_json::from_slice(include_bytes!("fixtures/sync-relay-hold-seed7.json"))
        .expect("valid pinned replay case");
    replay_session(case);
}

// These synthetic cases use the pinned fixture as a starting point and
// explicitly model that each callback completed at the previous timestamp.
fn with_ready_markers(mut case: ReplayCase) -> ReplayCase {
    case.version = 2;
    let mut actions = Vec::new();
    let mut previous = 0;
    for action in case.actions {
        if matches!(
            action,
            ReplayAction::Incoming { .. }
                | ReplayAction::Timer { .. }
                | ReplayAction::Outgoing { .. }
        ) {
            actions.push(ReplayAction::LoopReady {
                at_ns: previous,
                state: None,
            });
        }
        previous = action.at_ns();
        actions.push(action);
    }
    case.actions = actions;
    case
}

#[test]
fn replay_rejects_a_missing_due_timer() {
    let mut case: ReplayCase =
        serde_json::from_slice(include_bytes!("fixtures/sync-relay-disconnect-seed7.json"))
            .expect("valid pinned replay case");
    case = with_ready_markers(case);
    // Delay the response and its completion beyond the next scheduled timer,
    // without adding the timer callbacks that should happen in between.
    for action in &mut case.actions {
        match action {
            ReplayAction::Incoming { at_ns, .. }
            | ReplayAction::RelayMarkedKnown { at_ns, .. }
            | ReplayAction::Disconnected { at_ns, .. }
                if *at_ns >= 177_000_000 =>
            {
                *at_ns += 100_000_000
            }
            _ => {}
        }
    }
    let error = replay_case(case).expect_err("missing timer must fail replay");
    assert!(
        error.contains("unrecorded timer"),
        "unexpected error: {error}"
    );
}

#[test]
fn replay_rejects_a_missing_ready_marker() {
    let case: ReplayCase =
        serde_json::from_slice(include_bytes!("fixtures/sync-relay-disconnect-seed7.json"))
            .expect("valid pinned replay case");
    let mut case = with_ready_markers(case);
    let marker = case
        .actions
        .iter()
        .position(|action| matches!(action, ReplayAction::LoopReady { .. }))
        .unwrap();
    case.actions.remove(marker);
    let error = replay_case(case).expect_err("a dispatch needs its readiness marker");
    assert!(
        error.contains("missing event-loop readiness marker"),
        "unexpected error: {error}"
    );
}

#[test]
fn relay_known_marker_preserves_the_legacy_wire_name() {
    let wire = r#"{"Accepted":{"at_ns":7,"tx_hash":[1]}}"#;
    let action: ReplayAction = serde_json::from_str(wire).unwrap();
    assert!(matches!(action, ReplayAction::RelayMarkedKnown { .. }));
    assert_eq!(serde_json::to_string(&action).unwrap(), wire);
}

#[test]
fn replay_rejects_a_mismatched_known_transaction() {
    let mut case: ReplayCase =
        serde_json::from_slice(include_bytes!("fixtures/sync-relay-disconnect-seed7.json"))
            .expect("valid pinned replay case");
    let tx_hash = case
        .actions
        .iter_mut()
        .find_map(|action| match action {
            ReplayAction::RelayMarkedKnown { tx_hash, .. } => Some(tx_hash),
            _ => None,
        })
        .expect("recorded Relay known marker");
    tx_hash[0] ^= 1;

    let error = replay_case(case).expect_err("wrong transaction hash must fail replay");
    assert!(
        error.contains("Relay known state differs from recording"),
        "unexpected error: {error}"
    );
}

#[test]
fn replay_rejects_nonmonotonic_events_before_running_simulation() {
    let mut case: ReplayCase =
        serde_json::from_slice(include_bytes!("fixtures/sync-relay-disconnect-seed7.json"))
            .expect("valid pinned replay case");
    assert!(case.actions.len() > 1);
    let last = case.actions.len() - 1;
    case.actions.swap(0, last);

    let error = replay_case(case).expect_err("events must be chronological");
    assert!(
        error.contains("replay times are not monotonic"),
        "unexpected error: {error}"
    );
}

#[test]
fn replay_rejects_duplicate_connection_for_same_peer() {
    let mut case: ReplayCase =
        serde_json::from_slice(include_bytes!("fixtures/sync-relay-disconnect-seed7.json"))
            .expect("valid pinned replay case");
    assert!(matches!(case.actions[0], ReplayAction::Connected { .. }));
    case.actions.insert(1, case.actions[0].clone());

    let error = replay_case(case).expect_err("a peer must not connect twice without disconnecting");
    assert!(
        error.contains("invalid replay action order"),
        "unexpected error: {error}"
    );
}

#[test]
fn replay_rejects_a_mismatched_failed_send() {
    let mut case: ReplayCase =
        serde_json::from_slice(include_bytes!("fixtures/sync-relay-failed-send-seed7.json"))
            .expect("valid pinned replay case");
    let bytes = case
        .actions
        .iter_mut()
        .find_map(|action| match action {
            ReplayAction::FailedSend { bytes, .. } => Some(bytes),
            _ => None,
        })
        .expect("recorded failed send");
    bytes[0] ^= 1;

    let error = replay_case(case).expect_err("a modified failed send must fail replay");
    assert!(
        error.contains("failed send differs from recording"),
        "unexpected error: {error}"
    );
}

#[test]
fn replay_rejects_trace_truncated_before_relay_marks_transaction_known() {
    let mut case: ReplayCase =
        serde_json::from_slice(include_bytes!("fixtures/sync-relay-disconnect-seed7.json"))
            .expect("valid pinned replay case");
    let marker = case
        .actions
        .iter()
        .position(|action| matches!(action, ReplayAction::RelayMarkedKnown { .. }))
        .expect("recorded Relay known marker");
    case.actions.truncate(marker);

    let error = replay_case(case).expect_err("a truncated trace must not report success");
    assert!(
        error.contains("replay ended with incomplete or unexpected state"),
        "unexpected error: {error}"
    );
}

#[test]
fn replay_rejects_an_input_disguised_as_nested() {
    let case: ReplayCase =
        serde_json::from_slice(include_bytes!("fixtures/sync-relay-disconnect-seed7.json"))
            .expect("valid pinned replay case");
    let mut case = with_ready_markers(case);
    let index = case
        .actions
        .iter()
        .rposition(|action| matches!(action, ReplayAction::Incoming { .. }))
        .unwrap();
    // Move the response past a due timer and remove its readiness marker.
    // Treating it as a nested callback would otherwise hide the idle interval.
    for action in &mut case.actions[index..] {
        match action {
            ReplayAction::Incoming { at_ns, .. }
            | ReplayAction::RelayMarkedKnown { at_ns, .. }
            | ReplayAction::Disconnected { at_ns, .. } => *at_ns += 100_000_000,
            _ => panic!("unexpected pinned action"),
        }
    }
    case.actions.remove(index - 1);
    if let ReplayAction::Incoming {
        at_ns,
        protocol,
        peer,
        bytes,
    } = case.actions[index - 1].clone()
    {
        case.actions[index - 1] = ReplayAction::NestedIncoming {
            at_ns,
            protocol,
            peer,
            bytes,
        };
    } else {
        panic!("expected incoming message");
    }
    let error = replay_case(case).expect_err("a normal dispatch cannot masquerade as nested input");
    assert!(
        error.contains("invalid nested input"),
        "unexpected error: {error}"
    );
}

#[test]
fn replay_rejects_a_mismatched_nested_announcement() {
    let mut case: ReplayCase =
        serde_json::from_slice(include_bytes!("fixtures/sync-relay-failed-send-seed7.json"))
            .expect("valid pinned replay case");
    let bytes = case
        .actions
        .iter_mut()
        .find_map(|action| match action {
            ReplayAction::NestedIncoming { peer: 1, bytes, .. } => Some(bytes),
            _ => None,
        })
        .expect("recorded nested announcement");
    bytes[0] ^= 1;
    let error = replay_case(case).expect_err("nested announcement must match the original");
    assert!(
        error.contains("invalid nested input"),
        "unexpected error: {error}"
    );
}

#[test]
fn replay_allows_input_at_the_timer_deadline() {
    let mut case: ReplayCase =
        serde_json::from_slice(include_bytes!("fixtures/sync-relay-disconnect-seed7.json"))
            .expect("valid pinned replay case");
    case = with_ready_markers(case);
    // The recorded event loop prioritizes an incoming frame over a timer when
    // both become ready at the same virtual instant.
    for action in &mut case.actions {
        match action {
            ReplayAction::Incoming { at_ns, .. }
            | ReplayAction::RelayMarkedKnown { at_ns, .. }
            | ReplayAction::Disconnected { at_ns, .. }
                if *at_ns == 177_000_000 =>
            {
                *at_ns = 200_000_000
            }
            _ => {}
        }
    }
    replay_session(case);
}

#[test]
fn replay_allows_a_callback_to_cross_a_timer_deadline() {
    let case: ReplayCase =
        serde_json::from_slice(include_bytes!("fixtures/sync-relay-disconnect-seed7.json"))
            .expect("valid pinned replay case");
    let mut case = with_ready_markers(case);
    let response = case
        .actions
        .iter()
        .position(|action| {
            matches!(
                action,
                ReplayAction::Incoming {
                    at_ns: 177_000_000,
                    ..
                }
            )
        })
        .unwrap();
    // The preceding write completes at 250 ms; both 200 ms timers are then
    // dispatched before the response arrives at 277 ms.
    if let ReplayAction::LoopReady { at_ns, .. } = &mut case.actions[response - 1] {
        *at_ns = 250_000_000;
    } else {
        panic!("expected loop-ready marker");
    }
    for action in &mut case.actions[response..] {
        match action {
            ReplayAction::Incoming { at_ns, .. }
            | ReplayAction::RelayMarkedKnown { at_ns, .. }
            | ReplayAction::Disconnected { at_ns, .. } => *at_ns += 100_000_000,
            _ => panic!("unexpected pinned action"),
        }
    }
    for (offset, token) in [0, 1].into_iter().enumerate() {
        case.actions.insert(
            response + offset * 2,
            ReplayAction::Timer {
                at_ns: 250_000_000,
                protocol: SupportProtocols::RelayV3.protocol_id().value(),
                token,
            },
        );
        case.actions.insert(
            response + offset * 2 + 1,
            ReplayAction::LoopReady {
                at_ns: 250_000_000,
                state: None,
            },
        );
    }
    replay_session(case);
}

#[test]
fn replay_allows_a_timer_due_before_the_first_connection() {
    let mut case: ReplayCase =
        serde_json::from_slice(include_bytes!("fixtures/sync-relay-disconnect-seed7.json"))
            .expect("valid pinned replay case");
    // The recorder initializes timers before accepting a connection, but it
    // starts dispatching them only after the connection callbacks complete.
    for action in &mut case.actions {
        match action {
            ReplayAction::Connected { at_ns, peer, .. } => {
                *at_ns = if *peer == 0 { 150_000_000 } else { 160_000_000 };
            }
            ReplayAction::Disconnected { at_ns, .. } if *at_ns == 29_000_000 => {
                *at_ns = 160_000_000;
            }
            ReplayAction::Incoming { at_ns, .. } if *at_ns == 32_000_000 => {
                *at_ns = 160_000_000;
            }
            ReplayAction::Timer { at_ns, .. } | ReplayAction::Outgoing { at_ns, .. }
                if *at_ns == 100_000_000 =>
            {
                *at_ns = 260_000_000
            }
            ReplayAction::Incoming { at_ns, .. }
            | ReplayAction::RelayMarkedKnown { at_ns, .. }
            | ReplayAction::Disconnected { at_ns, .. }
                if *at_ns == 177_000_000 =>
            {
                *at_ns = 337_000_000;
            }
            _ => panic!("unexpected pinned action"),
        }
    }
    let first_timer = case.actions[4].clone();
    let second_timer = case.actions[5].clone();
    for (offset, mut timer) in [first_timer, second_timer].into_iter().enumerate() {
        if let ReplayAction::Timer { at_ns, .. } = &mut timer {
            *at_ns = 160_000_000;
        } else {
            panic!("expected pinned timer");
        }
        case.actions.insert(4 + offset, timer);
    }
    let response = case
        .actions
        .iter()
        .position(|action| action.at_ns() == 337_000_000)
        .unwrap();
    case.actions.insert(
        response,
        ReplayAction::Timer {
            at_ns: 300_000_000,
            protocol: SupportProtocols::RelayV3.protocol_id().value(),
            token: crate::relayer::TX_HASHES_TOKEN,
        },
    );
    replay_case(with_ready_markers(case))
        .expect("an overdue timer can run after the first connection");
}

#[test]
fn pinned_multi_peer_disconnect_case_replays() {
    let case: ReplayCase =
        serde_json::from_slice(include_bytes!("fixtures/sync-relay-disconnect-seed7.json"))
            .expect("valid pinned multi-peer replay case");
    assert_eq!(case.scenario, "disconnect-before-announcement");
    assert!(
        case.actions
            .iter()
            .any(|action| matches!(action, ReplayAction::Disconnected { peer: 0, .. }))
    );
    replay_session(case);
}

#[test]
fn pinned_send_failure_retry_case_replays() {
    let case: ReplayCase =
        serde_json::from_slice(include_bytes!("fixtures/sync-relay-failed-send-seed7.json"))
            .expect("valid pinned send failure replay case");
    assert_eq!(case.scenario, "failed-send-retry");
    assert!(
        case.actions
            .iter()
            .any(|action| matches!(action, ReplayAction::FailedSend { peer: 0, .. }))
    );
    assert!(
        case.actions
            .iter()
            .any(|action| matches!(action, ReplayAction::Outgoing { peer: 1, .. }))
    );
    replay_session(case);
}

fn read_session(path: &std::path::Path) -> ReplayCase {
    let input = super::explore::ReplayInput::read(path);
    let super::explore::ReplayInput::Session(case) = input else {
        panic!("expected a recorded Sync/Relay session");
    };
    case
}

#[path = "block_session.rs"]
mod blocks;

#[path = "session_failure.rs"]
pub(super) mod failure;
use failure::Job;

pub(super) fn replay_session(case: ReplayCase) {
    if let Some(environment) = &case.environment {
        environment.warn_if_changed();
    }
    Job::Replay(case).check(None);
}

fn session_case(seed: u64, scenario: String, actions: Vec<ReplayAction>) -> ReplayCase {
    let (version, fixture, sync_timers) = match scenario.as_str() {
        "initial-link-hold" => (3, "single-peer-sync-relay-v1", true),
        "disconnect-before-announcement" | "failed-send-retry" => {
            (3, "multi-peer-sync-relay-v1", false)
        }
        name if blocks::supports(name) => (4, blocks::FIXTURE, true),
        _ => panic!("unknown replay scenario: {scenario}"),
    };
    // Older failed recordings carry only the events, without a session version.
    let legacy = actions.iter().any(|a| {
        matches!(
            a,
            ReplayAction::LoopReady {
                state: Some(SessionState { headers: None, .. }),
                ..
            } | ReplayAction::SyncCheckpoint { headers: None, .. }
        )
    });
    ReplayCase {
        version: if legacy { version } else { 5 },
        environment: Some(Environment::current().clone()),
        seed,
        epoch_ms: REPLAY_EPOCH_MS,
        fixture: fixture.into(),
        scenario,
        sync_timers,
        actions,
    }
}

fn record_session(seed: u64, scenario: String) -> ReplayCase {
    let mut case = session_case(seed, scenario, Vec::new());
    if case.fixture == blocks::FIXTURE {
        return blocks::run(case, blocks::Mode::Record).expect("record block session");
    }
    let actions = Arc::new(Mutex::new(Vec::new()));
    run_relay_with_recording(
        seed,
        case.scenario == "initial-link-hold",
        case.sync_timers,
        case.scenario == "disconnect-before-announcement",
        case.scenario == "failed-send-retry",
        Some(Arc::clone(&actions)),
    );
    case.actions = Arc::try_unwrap(actions).unwrap().into_inner().unwrap();
    case
}

#[test]
fn recorded_sync_relay_session_replays_in_new_process() {
    if failure::dispatch() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.json");
    let reject = || Job::Replay(read_session(&path)).reject();
    let mut seeds = std::collections::BTreeSet::from([7_u64, 19]);
    if let Ok(extra) = std::env::var("CKB_DST_REPLAY_EXTRA_SEEDS") {
        for value in extra.split(',') {
            seeds.insert(value.trim().parse().expect("invalid extra session seed"));
        }
    }
    let runs = std::env::var("CKB_DST_REPLAY_RUNS").map_or(2, |value| {
        value
            .parse::<usize>()
            .expect("invalid session repeat count")
    });
    assert!(runs >= 2, "need at least two recordings");
    for scenario in [
        "initial-link-hold",
        "disconnect-before-announcement",
        "failed-send-retry",
        "sync-block-download",
        "sync-block-retry",
        "sync-block-failover",
    ] {
        for &seed in &seeds {
            eprintln!("checking {scenario} seed={seed} runs={runs}");
            let mut first_recording: Option<Vec<u8>> = None;
            for attempt in 1..=runs {
                Job::Record {
                    seed,
                    scenario: scenario.into(),
                }
                .check(Some(&path));
                let recorded = std::fs::read(&path).unwrap();
                if let Some(first) = &first_recording {
                    if *first != recorded {
                        let root = std::env::var_os("CKB_DST_FAILURE_DIR")
                            .map(std::path::PathBuf::from)
                            .unwrap_or_else(std::env::temp_dir);
                        let drift = tempfile::Builder::new()
                            .prefix("drift-")
                            .tempdir_in(root)
                            .unwrap()
                            .keep();
                        std::fs::write(drift.join("first.json"), first).unwrap();
                        std::fs::write(drift.join("divergent.json"), &recorded).unwrap();
                        panic!(
                            "scenario {scenario}, seed {seed}, run {attempt}: recordings differ: {}, artifacts={}",
                            payload_difference(first, &recorded),
                            drift.display()
                        );
                    }
                } else {
                    first_recording = Some(recorded);
                }
                replay_session(read_session(&path));
            }
            if blocks::supports(scenario) || !matches!(seed, 7 | 19) {
                continue;
            }
            let original = read_session(&path);
            assert_eq!(original.version, 5);
            if seed == 7 && scenario == "failed-send-retry" {
                let mut altered = original.clone();
                let checkpoint = altered
                    .actions
                    .iter_mut()
                    .find_map(|action| match action {
                        ReplayAction::LoopReady { state, .. }
                            if state.as_ref().is_some_and(|s| s.fail_next_send) =>
                        {
                            Some(state)
                        }
                        _ => None,
                    })
                    .expect("armed failure checkpoint");
                checkpoint.as_mut().unwrap().queued = false;
                assert!(
                    replay_case(altered.clone())
                        .unwrap_err()
                        .contains("state mismatch")
                );
                for action in &mut altered.actions {
                    if let ReplayAction::LoopReady { state, .. } = action {
                        *state = None;
                        break;
                    }
                }
                assert!(
                    replay_case(altered)
                        .unwrap_err()
                        .contains("invalid checkpoint")
                );
            }
            if scenario == "disconnect-before-announcement" {
                let connected: Vec<_> = original
                    .actions
                    .iter()
                    .filter_map(|action| match action {
                        ReplayAction::Connected { peer, .. } => Some(*peer),
                        _ => None,
                    })
                    .collect();
                let disconnected = original
                    .actions
                    .iter()
                    .position(|action| matches!(action, ReplayAction::Disconnected { peer: 0, .. }))
                    .unwrap();
                let incoming = original
                    .actions
                    .iter()
                    .position(|action| matches!(action, ReplayAction::Incoming { .. }))
                    .unwrap();
                assert_eq!(connected, [0, 1]);
                assert!(disconnected < incoming);
                assert!(
                    original
                        .actions
                        .iter()
                        .any(|action| matches!(action, ReplayAction::Outgoing { peer: 1, .. }))
                );
            }
            if scenario == "disconnect-before-announcement" {
                let mut case = original.clone();
                let peer = case
                    .actions
                    .iter_mut()
                    .find_map(|action| match action {
                        ReplayAction::Incoming { peer, .. } => Some(peer),
                        _ => None,
                    })
                    .expect("recorded incoming message");
                *peer = 0;
                std::fs::write(&path, serde_json::to_vec(&case).unwrap()).unwrap();
                let output = reject();
                assert!(
                    !output.status.success(),
                    "input from disconnected peer must fail replay"
                );
                assert!(
                    String::from_utf8_lossy(&output.stderr).contains("invalid replay action order")
                );
            }
            if scenario == "failed-send-retry" {
                let failed = original
                    .actions
                    .iter()
                    .find_map(|action| match action {
                        ReplayAction::FailedSend { at_ns, peer, .. } => Some((*at_ns, *peer)),
                        _ => None,
                    })
                    .expect("recorded failed send");
                let retry = original
                    .actions
                    .iter()
                    .find_map(|action| match action {
                        ReplayAction::Outgoing { at_ns, peer, .. } => Some((*at_ns, *peer)),
                        _ => None,
                    })
                    .expect("recorded retry");
                assert_eq!((failed.1, retry.1), (0, 1));
                assert!(retry.0 >= failed.0 + 30_000_000_000);
                let mut case = original.clone();
                let marked_known = case
                    .actions
                    .iter()
                    .position(|action| matches!(action, ReplayAction::RelayMarkedKnown { .. }))
                    .unwrap();
                let at_ns = case.actions[marked_known].at_ns();
                case.actions
                    .insert(marked_known, ReplayAction::FailNextSend { at_ns });
                std::fs::write(&path, serde_json::to_vec(&case).unwrap()).unwrap();
                let output = reject();
                assert!(
                    !output.status.success(),
                    "unconsumed failure must fail replay"
                );
                assert!(
                    String::from_utf8_lossy(&output.stderr)
                        .contains("incomplete or unexpected state")
                );
                let mut case = original.clone();
                let bytes = case
                    .actions
                    .iter_mut()
                    .find_map(|action| match action {
                        ReplayAction::FailedSend { bytes, .. } => Some(bytes),
                        _ => None,
                    })
                    .unwrap();
                bytes[0] ^= 1;
                std::fs::write(&path, serde_json::to_vec(&case).unwrap()).unwrap();
                let output = reject();
                assert!(
                    !output.status.success(),
                    "altered failed send must fail replay"
                );
                assert!(
                    String::from_utf8_lossy(&output.stderr)
                        .contains("failed send differs from recording")
                );
            }
            let mut case = original.clone();
            let (index, at, peer, bytes) = case
                .actions
                .iter_mut()
                .enumerate()
                .find_map(|(index, action)| match action {
                    ReplayAction::Outgoing {
                        bytes, peer, at_ns, ..
                    } if !bytes.is_empty() => {
                        Some((index, Duration::from_nanos(*at_ns), *peer, bytes))
                    }
                    _ => None,
                })
                .expect("recorded outgoing message");
            bytes[0] ^= 1;
            std::fs::write(&path, serde_json::to_vec(&case).unwrap()).unwrap();
            let output = reject();
            assert!(!output.status.success(), "altered output must fail replay");
            let diagnostic = String::from_utf8_lossy(&output.stderr);
            assert!(diagnostic.contains(&format!("scenario={scenario} seed={seed} action {index} at {at:?}: outgoing message differs from recording"))
                && diagnostic.contains(&format!("peer={peer},"))
                && diagnostic.contains("first differing byte 0"), "{diagnostic}");
            let mut case = original.clone();
            let token = case
                .actions
                .iter_mut()
                .find_map(|action| match action {
                    ReplayAction::Timer { token, .. } => Some(token),
                    _ => None,
                })
                .expect("recorded timer");
            *token ^= 1;
            std::fs::write(&path, serde_json::to_vec(&case).unwrap()).unwrap();
            let output = reject();
            assert!(!output.status.success(), "altered timer must fail replay");
            assert!(String::from_utf8_lossy(&output.stderr).contains("differs from next due"));

            let mut case = original;
            case.actions
                .retain(|action| !matches!(action, ReplayAction::Connected { .. }));
            std::fs::write(&path, serde_json::to_vec(&case).unwrap()).unwrap();
            let output = reject();
            assert!(
                !output.status.success(),
                "missing connection must fail replay"
            );
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("invalid replay action order")
            );
        }
    }
}
