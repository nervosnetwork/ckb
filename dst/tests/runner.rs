//! Integration tests for the standalone simulation runner.

#[path = "../src/churn.rs"]
mod churn;
#[path = "runner/reduce.rs"]
mod reduce;

use std::{
    io::{Read, Seek},
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[test]
fn standalone_runner_replays_saved_case() {
    let input = match std::env::var_os("CKB_DST_RUNNER_CASE") {
        Some(path) => std::fs::read(path).unwrap(),
        None => br#"{"version":1,"seed":7,"height":3,"fault":"none","workload":"sync"}"#.to_vec(),
    };
    let case: RunnerCase = serde_json::from_slice(&input).expect("invalid runner case");
    assert_eq!(case.version, 1, "unsupported runner case version");
    eprintln!(
        "Replaying runner seed={} height={} fault={} workload={}",
        case.seed, case.height, case.fault, case.workload
    );
    let expected = std::env::var_os("CKB_DST_RUNNER_EXPECT_FAILURE").map(|dir| {
        runner_signature(Path::new(&dir)).expect("inconclusive: no comparable runner failure")
    });
    if let Some(output) = std::env::var_os("CKB_DST_RUNNER_MINIMIZE") {
        reduce::minimize(
            &case,
            &expected.expect("missing original runner failure"),
            Path::new(&output),
        );
        return;
    }
    case.run(expected);
}

#[test]
fn standalone_runner_exercises_p2p_scenarios() {
    for seed in simulation_seeds() {
        run_p2p_scenarios(seed);
    }
}

#[test]
fn standalone_runner_exercises_mixed_forks() {
    for seed in simulation_seeds() {
        run_case(seed, "19", churn::MIXED, "relay");
    }
}

// Keep host contention out of the default serial regression suite. Each
// scenario still uses its normal two processes, watchdog and failure bundle.
#[test]
#[ignore = "run with make test-dst-p2p-load"]
fn standalone_runner_replays_under_load() {
    for seed in simulation_seeds() {
        let cases = [
            ("12", "multi-peer-line"),
            ("12", churn::LONG),
            ("19", churn::MIXED),
            ("17", "multi-peer-fork-tx-pool"),
        ];
        // If spawning a thread fails under load, unwinding releases the gate
        // instead of leaving the other workers waiting for a missing participant.
        let start = std::sync::Mutex::new(());
        eprintln!("load seed={seed} concurrent scenarios={}", cases.len());
        std::thread::scope(|scope| {
            let gate = start.lock().unwrap();
            for (height, fault) in cases {
                let start = &start;
                scope.spawn(move || {
                    drop(start.lock().unwrap());
                    run_case(seed, height, fault, "relay");
                    eprintln!("load seed={seed} replayed {fault}");
                });
            }
            drop(gate);
        });
    }
}

#[test]
fn standalone_runner_exercises_extended_scenarios() {
    for seed in simulation_seeds() {
        run_extended_scenarios(seed);
    }
}

#[test]
fn standalone_runner_protocol_trace_records_events() {
    run_case(7, "12", "none", "relay");
}

fn check_protocol_trace(trace: &str) {
    for protocol in ["sync", "relay"] {
        for event in [
            "connected peer=",
            "received peer=",
            "received-complete peer=",
            "notify token=",
        ] {
            assert!(
                trace
                    .lines()
                    .any(|line| line.contains(&format!("protocol={protocol} {event}"))),
                "missing {protocol} {event}"
            );
        }
    }
    for event in [
        "rpc=send_transaction dispatch",
        "rpc=send_transaction complete ok=true",
        "node=2 chain-notification",
    ] {
        assert!(trace.contains(event), "missing {event}");
    }
}

#[test]
fn protocol_trace_rejects_multi_process_scenarios() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p2p-trace.txt");
    let mut process = Command::new(env!("CARGO_BIN_EXE_ckb-dst"));
    process
        .args(["7", "3", "restart", "sync"])
        .env("CKB_DST_PROTOCOL_TRACE", &path);
    let command = format!(
        "CKB_DST_PROTOCOL_TRACE={:?} cargo run -p ckb-dst -- 7 3 restart sync",
        path
    );
    let (status, _, stderr) = run_runner(process, &command, None);
    assert!(!status.success());
    assert!(stderr.contains("protocol tracing does not support"));
    assert!(!path.exists());
}

// The parent can still clean up if the watchdog kills the runner.
fn runner_scratch(process: &mut Command) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    for key in ["TMPDIR", "TMP", "TEMP"] {
        process.env(key, root.path());
    }
    root
}

#[test]
fn standalone_runner_releases_temporary_databases() {
    let mut process = Command::new(env!("CARGO_BIN_EXE_ckb-dst"));
    process.args(["7", "3", "multi-peer-churn", "sync"]);
    let root = runner_scratch(&mut process);
    let (status, _, stderr) = run_runner(process, "ckb-dst 7 3 multi-peer-churn sync", None);
    assert!(status.success(), "{stderr}");
    assert_eq!(
        std::fs::read_dir(root.path()).unwrap().count(),
        0,
        "temporary data survived runner exit"
    );
}

#[test]
fn standalone_runner_rejects_invalid_soak_settings() {
    let dir = tempfile::tempdir().unwrap();
    let trace = dir.path().join("previous.trace");
    std::fs::write(&trace, "previous").unwrap();
    for (rounds, reason) in [
        ("5", "soak requires at least 6 rounds"),
        ("6", "soak would overwrite the protocol trace"),
    ] {
        let mut process = Command::new(env!("CARGO_BIN_EXE_ckb-dst"));
        process
            .args(["--soak", rounds])
            .env("CKB_DST_PROTOCOL_TRACE", &trace);
        let (status, _, stderr) = run_runner(process, "ckb-dst --soak", None);
        assert!(!status.success());
        assert!(stderr.contains(reason), "{stderr}");
        assert_eq!(std::fs::read_to_string(&trace).unwrap(), "previous");
    }
}

#[test]
fn standalone_runner_rejects_invalid_scenario_arguments() {
    for (args, expected_error) in [
        (
            ["7", "12", "multi-peer-line", "sync"],
            "multi-peer-line requires relay",
        ),
        (["not-a-seed", "3", "none", "sync"], "seed must be a u64"),
        (
            ["7", "0", "none", "sync"],
            "height must be between 1 and 100",
        ),
        (
            ["7", "101", "none", "sync"],
            "height must be between 1 and 100",
        ),
        (
            ["7", "16", "multi-peer-fork-tx-pool", "sync"],
            "pool reorg requires height 17",
        ),
        (
            ["7", "4", "multi-peer-fork-convergence", "sync"],
            "growing forks require height >= 5",
        ),
        (
            ["7", "4", "multi-peer-growing-forks", "sync"],
            "growing forks require height >= 5",
        ),
        (
            ["7", "3", "multi-peer-fork-partition", "sync"],
            "fork workload requires height >= 4",
        ),
        (
            ["7", "100", "multi-peer-churn", "sync"],
            "require height below 100",
        ),
        (
            ["7", "100", churn::SEEDED, "sync"],
            "require height below 100",
        ),
        (
            ["7", "3", "unknown-fault", "sync"],
            "unknown fault scenario",
        ),
        (
            ["7", "3", "none", "unknown-workload"],
            "workload must be sync or relay",
        ),
    ] {
        let mut process = Command::new(env!("CARGO_BIN_EXE_ckb-dst"));
        process.args(args);
        let command = format!("ckb-dst {}", args.join(" "));
        let (status, stdout, stderr) = run_runner(process, &command, None);
        assert!(!status.success(), "invalid arguments succeeded: {command}");
        assert!(
            stderr.contains(expected_error),
            "unexpected error for {command}: {stderr}"
        );
        assert!(
            !stdout.contains("follower synchronized"),
            "invalid scenario reported success: {command}"
        );
    }
}

fn simulation_seeds() -> Vec<u64> {
    match std::env::var("CKB_DST_SEEDS") {
        Ok(seeds) => seeds
            .split(',')
            .map(|seed| {
                seed.trim()
                    .parse()
                    .expect("CKB_DST_SEEDS must contain comma-separated u64 values")
            })
            .collect(),
        Err(std::env::VarError::NotPresent) => vec![7],
        Err(err) => panic!("invalid CKB_DST_SEEDS: {err}"),
    }
}

fn run_p2p_scenarios(seed: u64) {
    let run_case = |height, fault, workload| run_case(seed, height, fault, workload);
    run_case("3", "none", "sync");
    run_case("3", "hold", "sync");
    run_case("12", "hold", "relay");
    run_case("12", "hold-connected", "relay");
    run_case("12", "hold-block", "relay");
    run_case("12", "fork", "relay");
    run_case("12", "multi-peer", "relay");
    run_case("12", "multi-peer-line", "relay");
    run_case("12", "multi-peer-hold", "relay");
    run_case("12", "multi-peer-churn", "relay");
    run_case("12", churn::SEEDED, "relay");
    run_case("12", churn::LONG, "relay");
    run_case("3", "multi-peer-longer-chain", "sync");
    run_case("3", "multi-peer-lost-headers", "sync");
    run_case("4", "multi-peer-fork-partition", "sync");
    run_case("12", "multi-peer-fork-partition", "relay");
    run_case("12", "multi-peer-growing-forks", "relay");
    run_case("5", "multi-peer-fork-convergence", "sync");
    run_case("12", "multi-peer-fork-convergence", "relay");
    run_case("17", "multi-peer-fork-tx-pool", "relay");
    run_case("3", "multi-peer-discovery", "sync");
    run_case("12", "multi-peer-discovery", "relay");
    run_case("12", "multi-peer-discovery-retry", "relay");
    run_case("12", "reconnect", "relay");
    run_case("12", "message-reconnect", "relay");
    run_case("12", "dial-failure", "relay");
}

fn run_extended_scenarios(seed: u64) {
    let run_case = |height, fault, workload| run_case(seed, height, fault, workload);
    run_case("12", "hold-rpc", "relay");
    run_case("12", "mine", "relay");
    run_case("12", "mine-hold", "relay");
    run_case("12", "mine-wallet-hold", "relay");
    run_case("12", "mine-crash", "relay");
    run_case("12", "mine-indexer", "relay");
    run_case("12", "mine-rich-indexer", "relay");
    run_case("12", "mine-subscription", "relay");
    run_case("12", "mine-http", "relay");
    run_case("12", "mine-websocket", "relay");
    run_case("12", "mine-reject", "relay");
    run_case("12", "mine-future", "relay");
    run_case("80", "mine-epoch", "relay");
    run_case("80", "fork-epoch-indexer", "relay");
    run_case("12", "fork-indexer", "relay");
    run_case("12", "fork-rich-indexer", "relay");
    run_case("12", "mine-reconnect", "relay");
    run_case("12", "restart", "relay");
    run_case("12", "crash", "relay");
}

#[derive(Debug, PartialEq)]
struct RunnerSignature {
    reason: String,
    // Keep each launch separate, even when it emitted no checkpoints.
    attempts: Vec<Vec<String>>,
}

fn runner_signature(dir: &Path) -> Option<RunnerSignature> {
    let failure = std::fs::read_to_string(dir.join("failure.txt")).ok()?;
    let reason = runner_reason(&failure)?;
    let mut attempts = Vec::new();
    for attempt in 1..=2 {
        let log = dir.join(format!("{attempt}.stderr"));
        if attempt == 2 && !log.try_exists().ok()? && !dir.join("2.stdout").try_exists().ok()? {
            break;
        }
        let stderr = std::fs::read_to_string(log).ok()?;
        attempts.push(
            stderr
                .lines()
                .filter_map(|line| line.strip_prefix("DST_CHECKPOINT ").map(str::to_owned))
                .collect(),
        );
    }
    Some(RunnerSignature { reason, attempts })
}

// Ignore incidental logging and machine-specific backtraces. A timeout or
// unexplained worker exit alone cannot identify the original failure.
fn runner_reason(failure: &str) -> Option<String> {
    if failure.starts_with("runner failed;") {
        let (command, stderr) = failure.split_once("`: ")?;
        let error = stderr
            .strip_prefix("Error: ")
            .or_else(|| stderr.split_once("\nError: ").map(|(_, error)| error))?;
        let detail = error.split("\nStack backtrace:").next()?.trim_end();
        return (!detail.is_empty()).then(|| format!("{command}`: {detail}"));
    }
    // Preserve the original signature for older artifacts. Both complete
    // checkpoint streams are compared separately, including extra events.
    if let Some((fault, _)) = failure.split_once(": unexpected trailing checkpoint at index ")
        && !fault.contains(char::is_whitespace)
    {
        return Some(format!("{fault}: unexpected trailing checkpoint"));
    }
    let assertion = failure.starts_with("missing ")
        || failure.starts_with("churn trace ")
        || failure
            .strip_prefix("assertion `left == right` failed: unexpected hold durations\n  left: ")
            .and_then(|values| values.split_once("\n right: "))
            .is_some_and(|(actual, expected)| !actual.is_empty() && !expected.is_empty())
        || failure.starts_with("assertion `left == right` failed: ")
            && failure.contains(" produced different outcome fingerprints")
        || failure.split_once(": ").is_some_and(|(fault, reason)| {
            !fault.contains(char::is_whitespace)
                && (reason.starts_with("checkpoint ") || reason == "unexpected trailing checkpoint")
        });
    assertion.then(|| failure.to_owned())
}

#[test]
fn runner_failure_requires_comparable_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let failure = root.join("failure.txt");
    let prefix = "runner failed; rerun with `cmd`: ";
    std::fs::write(root.join("1.stderr"), "DST_CHECKPOINT ready\n").unwrap();
    std::fs::write(&failure, format!("{prefix}Error: lost block")).unwrap();
    let first = runner_signature(root).unwrap();
    std::fs::write(
        &failure,
        format!("{prefix}noise\nError: lost block\n\nStack backtrace:\n0: test"),
    )
    .unwrap();
    assert_eq!(runner_signature(root).unwrap(), first);
    std::fs::write(&failure, format!("{prefix}Error: lost headers")).unwrap();
    assert_ne!(runner_signature(root).unwrap(), first);
    std::fs::write(&failure, format!("{prefix}Error: lost block")).unwrap();
    std::fs::write(root.join("2.stdout"), "").unwrap();
    assert!(runner_signature(root).is_none());
    std::fs::write(root.join("2.stderr"), "").unwrap();
    assert_ne!(runner_signature(root).unwrap(), first);
    for message in ["runner timed out; rerun", prefix, "runner assertion failed"] {
        std::fs::write(&failure, message).unwrap();
        assert!(runner_signature(root).is_none());
    }
}

fn check_churn_trace(trace: &str, expected: usize) {
    let (before, offline) = trace
        .split_once("churn all sources disconnected")
        .expect("churn trace missing outage");
    let count = before.matches("churn reconnected").count();
    assert!(
        count == expected,
        "churn trace expected {expected} reconnects before outage, got {count}"
    );
    let (_, recovery) = offline
        .split_once("churn backup advanced")
        .expect("churn trace missing backup advance");
    let count = recovery.matches("churn reconnected").count();
    assert!(
        count == 1,
        "churn trace expected 1 reconnect after advance, got {count}"
    );
    let (_, synced) = recovery
        .split_once("node=2 tip-synchronized")
        .expect("churn trace missing synchronization");
    assert!(
        synced.contains("node=3 rpc=send_transaction dispatch"),
        "churn trace missing transaction dispatch"
    );
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RunnerCase {
    version: u8,
    seed: u64,
    height: u64,
    fault: String,
    workload: String,
}

fn run_case(seed: u64, height: &str, fault: &str, workload: &str) {
    RunnerCase {
        version: 1,
        seed,
        height: height.parse().unwrap(),
        fault: fault.into(),
        workload: workload.into(),
    }
    .run(None);
}

// Compare semantic transitions only. Raw diagnostics include session IDs,
// TCP timing and interleaved callbacks that can differ between processes.
fn compare_checkpoints(
    expected: &[impl AsRef<str>],
    left: &str,
    right: &str,
) -> Result<(), String> {
    let mut first = left
        .lines()
        .filter_map(|line| line.strip_prefix("DST_CHECKPOINT "));
    let mut second = right
        .lines()
        .filter_map(|line| line.strip_prefix("DST_CHECKPOINT "));
    let mut fork_height = 3;
    for (index, stage) in expected.iter().enumerate() {
        let stage = stage.as_ref();
        let a = first.next();
        let b = second.next();
        // A trailing '=' marks a value supplied by the fixture, such as a
        // block hash. Fixed fields must match exactly in both processes.
        let matches = a.is_some_and(|event| {
            if let Some(height) = stage.strip_prefix("fork-round height=") {
                let height = if height.is_empty() {
                    let current = fork_height;
                    fork_height += 1;
                    current
                } else {
                    height.parse().expect("fixed fork height")
                };
                let prefix = format!("fork-round height={height} primary=");
                event
                    .strip_prefix(&prefix)
                    .and_then(|tips| tips.split_once(" backup="))
                    .is_some_and(|(primary, backup)| {
                        !primary.is_empty() && !backup.is_empty() && primary != backup
                    })
            } else if stage == "complete tip=" {
                let Some((tip, rest)) = event
                    .strip_prefix(stage)
                    .and_then(|s| s.split_once(" best="))
                else {
                    return false;
                };
                let Some((best, pool)) = rest.split_once(" inflight=0 in_pool=") else {
                    return false;
                };
                [tip, best]
                    .iter()
                    .all(|hash| !hash.is_empty() && !hash.contains(char::is_whitespace))
                    && matches!(pool, "true" | "false")
            } else if stage == "header-recovery stable=true churn=" {
                // The tenth reconnect runs on tick 600, after sampling the stall.
                event
                    .strip_prefix(stage)
                    .and_then(|state| state.split_once(" stalled_600s="))
                    .is_some_and(|(count, stalled)| {
                        matches!(
                            (count.parse::<u8>(), stalled),
                            (Ok(0..=10), "false") | (Ok(10), "true")
                        )
                    })
            } else if stage.ends_with('=') {
                event
                    .strip_prefix(stage)
                    .is_some_and(|value| !value.is_empty())
            } else {
                event == stage
            }
        });
        if a != b || !matches {
            return Err(format!(
                "checkpoint {index} expected {stage:?}, first={a:?}, second={b:?}"
            ));
        }
    }
    let a = first.next();
    let b = second.next();
    if a.is_some() || b.is_some() {
        return Err(format!(
            "unexpected trailing checkpoint at index {}, first={a:?}, second={b:?}",
            expected.len()
        ));
    }
    Ok(())
}

#[test]
fn checkpoints_require_complete_outcome_even_when_runs_agree() {
    let stages = ["complete tip="];
    let log = "DST_CHECKPOINT complete tip=A best=B inflight=0 in_pool=false";
    compare_checkpoints(&stages, log, log).unwrap();
    for invalid in [
        log.replace("tip=A", "tip="),
        log.replace("best=B", "best="),
        log.replace(" best=B", ""),
        log.replace(" inflight=0", ""),
        log.replace(" in_pool=false", ""),
        log.replace("inflight=0", "inflight=1"),
        log.replace("in_pool=false", "in_pool=unknown"),
    ] {
        assert!(
            compare_checkpoints(&stages, &invalid, &invalid).is_err(),
            "{invalid}"
        );
    }
}

#[test]
fn checkpoints_require_lost_headers_recovery_observations() {
    let stages = ["header-recovery stable=true churn="];
    for observation in [
        "0 stalled_600s=false",
        "10 stalled_600s=true",
        "10 stalled_600s=false",
    ] {
        let log = format!("DST_CHECKPOINT header-recovery stable=true churn={observation}");
        compare_checkpoints(&stages, &log, &log).unwrap();
    }
    for observation in [
        "10",
        "11 stalled_600s=false",
        "9 stalled_600s=true",
        "0 stalled_600s=unknown",
    ] {
        let log = format!("DST_CHECKPOINT header-recovery stable=true churn={observation}");
        assert!(compare_checkpoints(&stages, &log, &log).is_err(), "{log}");
    }
}

#[test]
fn checkpoints_detect_intermediate_drift_even_when_tips_match() {
    let stages = ["proposal tip=", "complete tip="];
    let log = "DST_CHECKPOINT proposal tip=A\nDST_CHECKPOINT complete tip=B best=B inflight=0 in_pool=false";
    compare_checkpoints(&stages, log, &format!("noise\n{log}")).unwrap();
    for other in [
        log.replace("tip=A", "tip=C"),
        log.replace("proposal", "complete"),
        format!("{log}\nDST_CHECKPOINT complete tip=B best=B inflight=0 in_pool=false"),
        "DST_CHECKPOINT complete tip=B best=B inflight=0 in_pool=false".into(),
    ] {
        assert!(compare_checkpoints(&stages, log, &other).is_err());
    }
    assert!(compare_checkpoints(&stages, "", "").is_err());
    let wrong = "DST_CHECKPOINT sources-ready peers=20";
    assert!(compare_checkpoints(&["sources-ready peers=2"], wrong, wrong).is_err());
    let missing = "DST_CHECKPOINT proposal tip=";
    assert!(compare_checkpoints(&["proposal tip="], missing, missing).is_err());
}

#[test]
fn checkpoints_detect_missing_discovery_retry_even_when_both_runs_agree() {
    let mut case = RunnerCase {
        version: 1,
        seed: 7,
        height: 12,
        fault: "multi-peer-discovery-retry".into(),
        workload: "relay".into(),
    };
    let log = "DST_CHECKPOINT sources-ready peers=1
DST_CHECKPOINT discovery feeler_selected=true
DST_CHECKPOINT probe-failed cleared=true
DST_CHECKPOINT primary-offline missing_blocks=3
DST_CHECKPOINT failover peers=1
DST_CHECKPOINT complete tip=A best=A inflight=0 in_pool=false";
    let stages = &case.checkpoints();
    compare_checkpoints(stages, log, log).unwrap();
    for invalid in [
        log.replace("DST_CHECKPOINT probe-failed cleared=true\n", ""),
        log.replace("cleared=true", "cleared=false"),
        log.replace("failover peers=1", "failover peers=2"),
    ] {
        assert!(compare_checkpoints(stages, &invalid, &invalid).is_err());
    }
    let drift = log.replace("missing_blocks=3", "missing_blocks=2");
    assert!(compare_checkpoints(stages, log, &drift).is_err());
    assert!(compare_checkpoints(stages, &drift, &drift).is_err());

    for fault in ["multi-peer-discovery", "multi-peer-discovery-retry"] {
        for (height, missing) in [(97, 3), (98, 2), (99, 1)] {
            case.height = height;
            case.fault = fault.into();
            let mut expected =
                log.replace("missing_blocks=3", &format!("missing_blocks={missing}"));
            if fault == "multi-peer-discovery" {
                expected = expected.replace("DST_CHECKPOINT probe-failed cleared=true\n", "");
            }
            compare_checkpoints(&case.checkpoints(), &expected, &expected).unwrap();
        }
    }
}

#[test]
fn checkpoints_locate_first_line_divergence_across_processes() {
    let case = RunnerCase {
        version: 1,
        seed: 7,
        height: 12,
        fault: "multi-peer-line".into(),
        workload: "relay".into(),
    };
    let dir = tempfile::tempdir().unwrap();
    let stages = case.checkpoints();
    let (_, first) = case.launch(dir.path(), 1, None, true);
    let (_, second) = case.launch(dir.path(), 2, None, true);
    compare_checkpoints(&stages, &first, &second).unwrap();

    // Perturb both hops after capture. Only the first divergence should be reported.
    let drift = second.replace(
        "message=SendBlock digest=",
        "message=SendBlock digest=changed-",
    );
    let error = compare_checkpoints(&stages, &first, &drift).unwrap_err();
    assert!(error.starts_with("checkpoint 3 expected "), "{error}");
    assert!(
        error.contains("node=3 message=SendBlock digest=changed-"),
        "{error}"
    );
    assert!(!error.contains("node=2"), "{error}");
    let reason = format!("{}: {error}", case.fault);
    std::fs::write(dir.path().join("2.stderr"), drift).unwrap();
    std::fs::write(dir.path().join("failure.txt"), &reason).unwrap();
    let saved = runner_signature(dir.path()).unwrap();
    assert_eq!(saved.reason, reason);
    assert_ne!(saved.attempts[0][3], saved.attempts[1][3]);

    let extra = format!("{second}\nDST_CHECKPOINT duplicate\n");
    let error = compare_checkpoints(&stages, &first, &extra).unwrap_err();
    assert_eq!(
        error,
        r#"unexpected trailing checkpoint at index 16, first=None, second=Some("duplicate")"#
    );
    assert_eq!(
        runner_reason(&format!("{}: {error}", case.fault)),
        runner_reason("multi-peer-line: unexpected trailing checkpoint")
    );
}

#[test]
fn checkpoints_detect_skipped_or_reordered_line_messages() {
    let stages = RunnerCase {
        version: 1,
        seed: 7,
        height: 12,
        fault: "multi-peer-line".into(),
        workload: "relay".into(),
    }
    .checkpoints();
    let log = stages
        .iter()
        .map(|stage| {
            format!(
                "DST_CHECKPOINT {stage}{}\n",
                match stage.as_str() {
                    "complete tip=" => "tip best=tip inflight=0 in_pool=true",
                    _ if stage.ends_with('=') => "tip",
                    _ => "",
                }
            )
        })
        .collect::<String>();
    compare_checkpoints(&stages, &log, &log).unwrap();
    let request = "DST_CHECKPOINT line node=3 message=GetRelayTransactions\n";
    let payload = "DST_CHECKPOINT line node=2 message=RelayTransactions digest=tip\n";
    assert!(
        compare_checkpoints(
            &stages,
            &log,
            &log.replacen("digest=tip", "digest=other", 1)
        )
        .is_err()
    );
    for invalid in [
        log.replace(request, ""),
        log.replace("node=3 message=GetBlocks", "node=1 message=GetBlocks"),
        log.replace(
            &format!("{request}{payload}"),
            &format!("{payload}{request}"),
        ),
        log.replace(payload, &payload.repeat(2)),
    ] {
        assert!(compare_checkpoints(&stages, &invalid, &invalid).is_err());
    }
}

#[test]
fn checkpoints_detect_skipped_fork_even_when_final_tips_match() {
    let case = RunnerCase {
        version: 1,
        seed: 7,
        height: 4,
        fault: "multi-peer-fork-partition".into(),
        workload: "sync".into(),
    };
    let log = "DST_CHECKPOINT sources-ready peers=1
DST_CHECKPOINT partition backup_dial_failed=true tip=A
DST_CHECKPOINT primary-offline backup_missing=true
DST_CHECKPOINT failover peers=1
DST_CHECKPOINT reorganized block3=B
DST_CHECKPOINT complete tip=C best=C inflight=0 in_pool=false";
    let stages = case.checkpoints();
    compare_checkpoints(&stages, log, log).unwrap();
    for invalid in [
        log.replace("backup_dial_failed=true", "backup_dial_failed=false"),
        log.replace("backup_missing=true", "backup_missing=false"),
        log.replace("DST_CHECKPOINT reorganized block3=B\n", ""),
    ] {
        assert!(compare_checkpoints(&stages, &invalid, &invalid).is_err());
    }
    assert!(compare_checkpoints(&stages, log, &log.replace("block3=B", "block3=D")).is_err());
}

#[test]
fn checkpoints_detect_missing_or_repeated_fork_rounds() {
    let case = RunnerCase {
        version: 1,
        seed: 7,
        height: 5,
        fault: "multi-peer-growing-forks".into(),
        workload: "sync".into(),
    };
    let log = "DST_CHECKPOINT sources-ready peers=1
DST_CHECKPOINT partition backup_dial_failed=true tip=A
DST_CHECKPOINT fork-round height=3 primary=B backup=C
DST_CHECKPOINT fork-round height=4 primary=D backup=E
DST_CHECKPOINT backup-ahead tip=F
DST_CHECKPOINT primary-grown tip=D
DST_CHECKPOINT primary-offline backup_missing=true
DST_CHECKPOINT failover peers=1
DST_CHECKPOINT reorganized block3=C
DST_CHECKPOINT complete tip=F best=F inflight=0 in_pool=false";
    let stages = case.checkpoints();
    compare_checkpoints(&stages, log, log).unwrap();
    for invalid in [
        log.replace(
            "DST_CHECKPOINT fork-round height=3 primary=B backup=C\n",
            "",
        ),
        log.replace("height=4", "height=3"),
        log.replace("primary=D", "primary=E"),
    ] {
        assert!(compare_checkpoints(&stages, &invalid, &invalid).is_err());
    }
    assert!(compare_checkpoints(&stages, log, &log.replace("backup=E", "backup=X")).is_err());
}

#[test]
fn checkpoints_detect_incomplete_fork_convergence() {
    let case = RunnerCase {
        version: 1,
        seed: 7,
        height: 5,
        fault: "multi-peer-fork-convergence".into(),
        workload: "sync".into(),
    };
    let log = "DST_CHECKPOINT sources-ready peers=1
DST_CHECKPOINT partition backup_dial_failed=true tip=A
DST_CHECKPOINT fork-round height=3 primary=B backup=C
DST_CHECKPOINT fork-round height=4 primary=D backup=E
DST_CHECKPOINT backup-ahead tip=F
DST_CHECKPOINT primary-grown tip=D
DST_CHECKPOINT primary-offline backup_missing=true
DST_CHECKPOINT failover peers=1
DST_CHECKPOINT reorganized block3=C
DST_CHECKPOINT primary-isolated on_short_fork=true
DST_CHECKPOINT primary-restored peers=2
DST_CHECKPOINT converged nodes=3 inflight=0
DST_CHECKPOINT complete tip=F best=F inflight=0 in_pool=false";
    let stages = case.checkpoints();
    compare_checkpoints(&stages, log, log).unwrap();
    for invalid in [
        log.replace("on_short_fork=true", "on_short_fork=false"),
        log.replace("primary-restored peers=2", "primary-restored peers=1"),
        log.replace("DST_CHECKPOINT converged nodes=3 inflight=0\n", ""),
        log.replace("nodes=3", "nodes=2"),
        log.replace("inflight=0", "inflight=1"),
    ] {
        assert!(compare_checkpoints(&stages, &invalid, &invalid).is_err());
    }
}

#[test]
fn checkpoints_require_pool_checks_before_and_after_reconnect() {
    let case = RunnerCase {
        version: 1,
        seed: 7,
        height: 17,
        fault: "multi-peer-fork-tx-pool".into(),
        workload: "sync".into(),
    };
    let log = "DST_CHECKPOINT sources-ready peers=1
DST_CHECKPOINT partition backup_dial_failed=true tip=A
DST_CHECKPOINT fork-round height=14 primary=B backup=C
DST_CHECKPOINT fork-round height=15 primary=D backup=E
DST_CHECKPOINT fork-round height=16 primary=F backup=G
DST_CHECKPOINT backup-ahead tip=H
DST_CHECKPOINT fork-commits primary=2 follower=2 backup=1
DST_CHECKPOINT primary-grown tip=F
DST_CHECKPOINT primary-offline backup_missing=true
DST_CHECKPOINT failover peers=1
DST_CHECKPOINT reorganized block14=C
DST_CHECKPOINT follower-pool restored=1 conflicts=0
DST_CHECKPOINT primary-isolated on_short_fork=true
DST_CHECKPOINT primary-restored peers=2
DST_CHECKPOINT pool-reorg restored=2 conflicts=0
DST_CHECKPOINT converged nodes=3 inflight=0
DST_CHECKPOINT complete tip=H best=H inflight=0 in_pool=false";
    let stages = case.checkpoints();
    compare_checkpoints(&stages, log, log).unwrap();
    for invalid in [
        log.replace("height=15", "height=14"),
        log.replace("follower=2", "follower=1"),
        log.replace("DST_CHECKPOINT follower-pool restored=1 conflicts=0\n", ""),
        log.replace("restored=2", "restored=1"),
        log.replace("conflicts=0", "conflicts=1"),
    ] {
        assert!(compare_checkpoints(&stages, &invalid, &invalid).is_err());
    }
}

#[test]
fn checkpoints_detect_wrong_seeded_churn_order() {
    let case = RunnerCase {
        version: 1,
        seed: 7,
        height: 12,
        fault: churn::SEEDED.into(),
        workload: "relay".into(),
    };
    // Pin all six balanced orders so dependency changes cannot silently
    // reinterpret saved schedules.
    for (seed, expected) in [
        (0, "PPBB"),
        (1, "BPBP"),
        (2, "BPPB"),
        (5, "PBPB"),
        (7, "PBBP"),
        (11, "BBPP"),
    ] {
        let order: String = churn::order(Some(seed), 'P', 'B').into_iter().collect();
        assert_eq!(order, expected, "seed {seed}");
    }
    // Both processes silently falling back to the old fixed case must fail.
    let fixed = "DST_CHECKPOINT sources-ready peers=2
DST_CHECKPOINT replaced role=primary retired_inflight=0
DST_CHECKPOINT replaced role=backup retired_inflight=0
DST_CHECKPOINT replaced role=primary retired_inflight=0
DST_CHECKPOINT replaced role=backup retired_inflight=0
DST_CHECKPOINT failover backup_ready=true
DST_CHECKPOINT offline target_missing=true
DST_CHECKPOINT backup-advanced tip=A
DST_CHECKPOINT backup-restored peers=1
DST_CHECKPOINT complete tip=A best=A inflight=0 in_pool=false";
    assert!(compare_checkpoints(&case.checkpoints(), fixed, fixed).is_err());
    let original = RunnerCase {
        fault: "multi-peer-churn".into(),
        ..case
    };
    compare_checkpoints(&original.checkpoints(), fixed, fixed).unwrap();
}

#[test]
fn checkpoints_churn_masks_preserve_draws() {
    for seed in [0, 7, 19, 42, u64::MAX] {
        for base in [churn::FIXED, churn::SEEDED, churn::LONG] {
            let all = churn::Plan::parse(base).unwrap().events(seed);
            assert_eq!(all.len(), if base == churn::LONG { 32 } else { 4 });
            assert_eq!(all.iter().filter(|e| e.primary).count(), all.len() / 2);
            for mask in 0..16 {
                let events = churn::Plan::parse(&format!("{base}-{mask}"))
                    .unwrap()
                    .events(seed);
                assert!(
                    events
                        .iter()
                        .eq(all.iter().filter(|e| mask & (1 << e.group) != 0))
                );
            }
            for suffix in ["-16", "-00", "-1-2", "-"] {
                assert!(churn::Plan::parse(&format!("{base}{suffix}")).is_none());
            }
        }
    }
}

#[test]
fn checkpoints_reject_identical_mixed_schedule_drift() {
    let mut case = RunnerCase {
        version: 1,
        seed: 7,
        height: 19,
        fault: churn::MIXED.into(),
        workload: "relay".into(),
    };
    // Pin the draws independently of the worker, including masked-out delays.
    let log = "DST_CHECKPOINT sources-ready peers=1
DST_CHECKPOINT partition backup_dial_failed=true tip=A
DST_CHECKPOINT schedule mask=15 delays=[460, 373, 488] backup_first=[false, true, true]
DST_CHECKPOINT primary-replaced height=13
DST_CHECKPOINT link-released height=14 delay_ms=460
DST_CHECKPOINT fork-round height=14 primary=B backup=C
DST_CHECKPOINT link-released height=15 delay_ms=373
DST_CHECKPOINT fork-round height=15 primary=D backup=E
DST_CHECKPOINT link-released height=16 delay_ms=488";
    let stages = &case.checkpoints()[..9];
    compare_checkpoints(stages, log, log).unwrap();
    for (from, to, index) in [
        ("mask=15", "mask=0", 2),
        ("[460,", "[461,", 2),
        ("[false,", "[true,", 2),
        ("delay_ms=460", "delay_ms=0", 4),
        ("delay_ms=373", "delay_ms=488", 6),
        ("delay_ms=488", "delay_ms=373", 8),
    ] {
        let wrong = log.replace(from, to);
        let error = compare_checkpoints(stages, &wrong, &wrong).unwrap_err();
        assert!(
            error.starts_with(&format!("checkpoint {index} ")),
            "{error}"
        );
    }

    case.fault = format!("{}-2", churn::MIXED);
    let reduced = log
        .replace("mask=15", "mask=2")
        .replace("DST_CHECKPOINT primary-replaced height=13\n", "")
        .replace("DST_CHECKPOINT link-released height=14 delay_ms=460\n", "")
        .replace("DST_CHECKPOINT link-released height=16 delay_ms=488", "");
    compare_checkpoints(&case.checkpoints()[..6], &reduced, &reduced).unwrap();
}

#[test]
fn runner_failure_recognizes_hold_duration_mismatch() {
    let failure = "assertion `left == right` failed: unexpected hold durations\n  left: [\"0\"]\n right: [\"460\"]";
    assert_eq!(runner_reason(failure).as_deref(), Some(failure));
    assert!(runner_reason(&failure.replace("unexpected hold durations", "unrelated")).is_none());
    assert!(runner_reason(failure.split_once("\n right: ").unwrap().0).is_none());
    assert_ne!(
        runner_reason(failure),
        runner_reason(&failure.replace("460", "461"))
    );
}

#[test]
fn checkpoints_keep_seeded_replacement_in_its_original_phase() {
    let mut phases = std::collections::BTreeSet::new();
    for seed in 0..32 {
        let case = RunnerCase {
            version: 1,
            seed,
            height: 19,
            fault: churn::MIXED.into(),
            workload: "relay".into(),
        };
        let stages = case.checkpoints();
        let phase = churn::replacement_height(seed, 15).unwrap();
        phases.insert(phase);
        let replacement = stages
            .iter()
            .position(|stage| stage.starts_with("primary-replaced"))
            .unwrap();
        if phase == 13 {
            assert!(stages[replacement + 1].starts_with("link-released height=14 delay_ms="));
        } else {
            assert_eq!(stages[replacement - 1], "primary-grown tip=");
        }
        assert_eq!(churn::replacement_height(seed, 8), Some(phase));
        assert_eq!(churn::replacement_height(seed, 7), None);
    }
    assert_eq!(phases, std::collections::BTreeSet::from([13, 16]));
}

impl RunnerCase {
    fn checkpoints(&self) -> Vec<String> {
        if let Some(plan) = churn::Plan::parse(&self.fault) {
            if self.fault == churn::FIXED && self.workload != "relay" {
                return vec![];
            }
            let mut stages = vec!["sources-ready peers=2"];
            for event in plan.events(self.seed) {
                if event.hold_ms > 0 {
                    stages.push("churn-hold ms=");
                }
                stages.push(if event.primary {
                    "replaced role=primary retired_inflight=0"
                } else {
                    "replaced role=backup retired_inflight=0"
                });
            }
            stages.extend([
                "failover backup_ready=true",
                "offline target_missing=true",
                "backup-advanced tip=",
                "backup-restored peers=1",
                "complete tip=",
            ]);
            return stages.into_iter().map(str::to_owned).collect();
        }
        if let Some(mask) = churn::mixed_mask(&self.fault) {
            use rand::{Rng, SeedableRng, rngs::StdRng};

            // Reconstruct the full schedule independently of the worker's log.
            // Removing a fault must not shift subsequent draws.
            let mut rng = StdRng::seed_from_u64(self.seed ^ u64::from_le_bytes(*b"ckbmixed"));
            let delays: [u64; 3] = std::array::from_fn(|_| rng.gen_range(50..=500));
            let backup_first: [bool; 3] = std::array::from_fn(|_| rng.gen_bool(0.5));
            let mut stages = vec![
                "sources-ready peers=1".into(),
                "partition backup_dial_failed=true tip=".into(),
                format!("schedule mask={mask} delays={delays:?} backup_first={backup_first:?}"),
            ];
            let replacement = churn::replacement_height(self.seed, mask);
            if replacement == Some(13) {
                stages.push("primary-replaced height=13".into());
            }
            for (index, delay) in delays.into_iter().enumerate() {
                let height = 14 + index;
                if mask & (1 << index) != 0 {
                    stages.push(format!("link-released height={height} delay_ms={delay}"));
                }
                stages.push(format!("fork-round height={height}"));
            }
            stages.extend([
                "backup-ahead tip=".to_owned(),
                "primary-grown tip=".to_owned(),
            ]);
            if replacement == Some(16) {
                stages.push("primary-replaced height=16".into());
            }
            stages.extend(
                [
                    "primary-offline backup_missing=true",
                    "failover peers=1",
                    "reorganized block14=",
                    "primary-isolated on_short_fork=true",
                    "submitted node=3 tx=",
                    "primary-restored peers=2",
                    "submitted node=1 tx=",
                    "primary-ahead tip=",
                    "backup-released tip=",
                    "relay-pair tx=",
                    "relay-pair tx=",
                    "mixed-pool follower=2",
                    "converged nodes=3 inflight=0",
                    "complete tip=",
                ]
                .map(str::to_owned),
            );
            return stages;
        }
        match self.fault.as_str() {
            "multi-peer-line" => vec![
                "line node=1 message=GetHeaders",
                "line node=3 message=SendHeaders",
                "line node=1 message=GetBlocks",
                "line node=3 message=SendBlock digest=",
                "bridge-ready tip=",
                "line node=3 message=GetHeaders",
                "line node=2 message=SendHeaders",
                "line node=3 message=GetBlocks",
                "line node=2 message=SendBlock digest=",
                "line node=3 message=RelayTransactionHashes",
                "line node=1 message=GetRelayTransactions",
                "line node=3 message=RelayTransactions digest=",
                "line node=2 message=RelayTransactionHashes",
                "line node=3 message=GetRelayTransactions",
                "line node=2 message=RelayTransactions digest=",
                "complete tip=",
            ],
            "multi-peer" => vec![
                "sources-ready peers=2",
                "failover backup_ready=true",
                "complete tip=",
            ],
            "multi-peer-fork-partition"
            | "multi-peer-growing-forks"
            | "multi-peer-fork-convergence"
            | "multi-peer-fork-tx-pool" => {
                let pool = self.fault == "multi-peer-fork-tx-pool";
                let mut stages = vec![
                    "sources-ready peers=1",
                    "partition backup_dial_failed=true tip=",
                ];
                if pool {
                    stages.extend([
                        "fork-round height=14",
                        "fork-round height=15",
                        "fork-round height=16",
                        "backup-ahead tip=",
                        "fork-commits primary=2 follower=2 backup=1",
                        "primary-grown tip=",
                    ]);
                } else if self.fault != "multi-peer-fork-partition" {
                    // Bound the plan before the child validates the saved height.
                    let rounds = self.height.min(100).saturating_sub(3) as usize;
                    stages.extend(std::iter::repeat_n("fork-round height=", rounds));
                    stages.extend(["backup-ahead tip=", "primary-grown tip="]);
                }
                stages.extend([
                    "primary-offline backup_missing=true",
                    "failover peers=1",
                    if pool {
                        "reorganized block14="
                    } else {
                        "reorganized block3="
                    },
                ]);
                if pool {
                    stages.push("follower-pool restored=1 conflicts=0");
                }
                if pool || self.fault == "multi-peer-fork-convergence" {
                    stages.extend([
                        "primary-isolated on_short_fork=true",
                        "primary-restored peers=2",
                    ]);
                    if pool {
                        stages.push("pool-reorg restored=2 conflicts=0");
                    }
                    stages.push("converged nodes=3 inflight=0");
                }
                stages.push("complete tip=");
                stages
            }
            "multi-peer-lost-headers" => vec![
                "sources-ready peers=2",
                "lost-headers dropped=1",
                "header-recovery stable=true churn=",
                "complete tip=",
            ],
            "multi-peer-longer-chain" => vec![
                "sources-ready peers=1",
                "primary-offline missing_blocks=1",
                "failover peers=1",
                "complete tip=",
            ],
            "multi-peer-discovery" | "multi-peer-discovery-retry" => {
                let mut stages = vec!["sources-ready peers=1", "discovery feeler_selected=true"];
                if self.fault == "multi-peer-discovery-retry" {
                    stages.push("probe-failed cleared=true");
                }
                // The backup adds three blocks, capped at fixture height 100.
                stages.push(match self.height {
                    99 => "primary-offline missing_blocks=1",
                    98 => "primary-offline missing_blocks=2",
                    _ => "primary-offline missing_blocks=3",
                });
                stages.extend(["failover peers=1", "complete tip="]);
                stages
            }
            "mine-reconnect" => vec![
                "proposal tip=",
                "miner-offline tip=",
                "miner-restored tip=",
                "complete tip=",
            ],
            _ => vec![],
        }
        .into_iter()
        .map(str::to_owned)
        .collect()
    }

    fn run(&self, expected: Option<RunnerSignature>) {
        let root = std::env::var_os("CKB_DST_FAILURE_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        std::fs::create_dir_all(&root).unwrap();
        let dir = tempfile::Builder::new()
            .prefix("runner-")
            .tempdir_in(root)
            .unwrap();
        let input = dir.path().join("runner.json");
        std::fs::write(&input, serde_json::to_vec_pretty(self).unwrap()).unwrap();
        if let Some((error, reason)) = self.failure(dir.path()) {
            if let Err(err) = std::fs::write(dir.path().join("failure.txt"), reason) {
                panic!("cannot save runner failure in {:?}: {err}", dir.keep());
            }
            let observed = expected.as_ref().and_then(|_| runner_signature(dir.path()));
            if let Some(signature) = &observed
                && expected.as_ref() == Some(signature)
            {
                eprintln!("Reproduced runner failure: {}", signature.reason);
                return;
            }
            let _ = dir.keep();
            eprintln!(
                "Runner failure: cargo run --locked -p ckb-dst -- replay --runner {:?}",
                input
            );
            if let Some(expected) = expected {
                let observed = observed.expect("inconclusive: no comparable runner failure");
                panic!("different runner failure: expected {expected:?}, observed {observed:?}");
            }
            std::panic::resume_unwind(error);
        }
        assert!(expected.is_none(), "not reproduced: runner completed");
    }

    fn failure(&self, dir: &Path) -> Option<(Box<dyn std::any::Any + Send>, String)> {
        // Keep the parent assertions inside the same failure boundary as the
        // worker. A successful process can still have a divergent fingerprint.
        let error = std::panic::catch_unwind(|| self.check(dir)).err()?;
        let reason = error
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| error.downcast_ref::<&str>().copied())
            .unwrap_or("runner assertion failed");
        let reason = reason.to_owned();
        Some((error, reason))
    }

    fn check(&self, dir: &Path) {
        let churn = churn::Plan::parse(&self.fault).filter(|_| self.workload == "relay");
        let protocol = self.fault == "none" && self.workload == "relay";
        let trace = (churn.is_some() || protocol).then(|| dir.join("protocol.trace"));
        let stages = self.checkpoints();
        let (first, first_log) = self.launch(dir, 1, trace.as_deref(), !stages.is_empty());
        if !stages.is_empty() {
            let (second, second_log) = self.launch(dir, 2, None, true);
            compare_checkpoints(&stages, &first_log, &second_log)
                .unwrap_or_else(|error| panic!("{}: {error}", self.fault));
            assert_eq!(
                first, second,
                "{} produced different outcome fingerprints",
                self.fault
            );
        }
        if let Some(path) = trace {
            let trace = std::fs::read_to_string(path).unwrap();
            assert!(trace.starts_with(&format!(
                "seed={} height={} fault={} workload={}\n",
                self.seed, self.height, self.fault, self.workload
            )));
            if let Some(plan) = churn {
                let events = plan.events(self.seed);
                check_churn_trace(&trace, events.len());
                let holds = first_log
                    .lines()
                    .filter_map(|line| line.strip_prefix("DST_CHECKPOINT churn-hold ms="))
                    .collect::<Vec<_>>();
                let expected = events
                    .iter()
                    .filter(|e| e.hold_ms > 0)
                    .map(|e| e.hold_ms.to_string())
                    .collect::<Vec<_>>();
                assert_eq!(holds, expected, "unexpected hold durations");
            } else {
                check_protocol_trace(&trace);
            }
        }
    }

    fn launch(
        &self,
        dir: &Path,
        attempt: u8,
        trace: Option<&Path>,
        checkpoints: bool,
    ) -> (String, String) {
        let seed = self.seed.to_string();
        let height = self.height.to_string();
        let fault = self.fault.as_str();
        let workload = self.workload.as_str();
        let command = format!("cargo run -p ckb-dst -- {seed} {height} {fault} {workload}");
        let mut process = Command::new(env!("CARGO_BIN_EXE_ckb-dst"));
        process.args([seed.as_str(), height.as_str(), fault, workload]);
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("CKB_DST_") {
                process.env_remove(key);
            }
        }
        if checkpoints {
            process.env("CKB_DST_RUNNER_CHECKPOINTS", "1");
        }
        if let Some(path) = trace {
            process.env("CKB_DST_PROTOCOL_TRACE", path);
        }
        let _scratch = runner_scratch(&mut process);
        let (status, stdout, stderr) = run_runner(process, &command, Some((dir, attempt)));
        assert!(
            status.success(),
            "runner failed; rerun with `{command}`: {stderr}"
        );
        let marker = format!(
            "seed={seed} height={height}: follower synchronized (fault={fault}, workload={workload})"
        );
        assert!(
            stdout.contains(&marker),
            "runner output missing success marker; rerun with `{command}`: {stdout}"
        );
        (stdout, stderr)
    }
}

fn run_runner(
    mut process: Command,
    command: &str,
    output: Option<(&Path, u8)>,
) -> (std::process::ExitStatus, String, String) {
    // Files prevent the child from blocking on unread output while it is polled.
    let log = |stream| match output {
        Some((dir, attempt)) => {
            std::fs::File::create_new(dir.join(format!("{attempt}.{stream}"))).unwrap()
        }
        None => tempfile::tempfile().unwrap(),
    };
    let mut stdout = log("stdout");
    let mut stderr = log("stderr");
    process.stdout(Stdio::from(stdout.try_clone().unwrap()));
    process.stderr(Stdio::from(stderr.try_clone().unwrap()));
    let mut child = process.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(50);
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            child.wait().unwrap();
            let stdout = read_output(&mut stdout);
            let stderr = read_output(&mut stderr);
            panic!("runner timed out; rerun with `{command}`: {stdout}\n{stderr}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let status = child.wait().unwrap();
    (status, read_output(&mut stdout), read_output(&mut stderr))
}

fn read_output(file: &mut std::fs::File) -> String {
    file.rewind().unwrap();
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}
