//! Integration tests for the standalone simulation runner.

use std::{
    io::{Read, Seek},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[test]
fn standalone_runner_exercises_p2p_scenarios() {
    for seed in simulation_seeds() {
        run_p2p_scenarios(seed);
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
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p2p-trace.txt");
    run_case_with_trace(7, "12", "none", "relay", Some(&path));
    let trace = std::fs::read_to_string(path).unwrap();
    assert!(trace.starts_with("seed=7 height=12 fault=none workload=relay\n"));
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
    let (status, _, stderr) = run_runner(process, &command);
    assert!(!status.success());
    assert!(stderr.contains("protocol tracing does not support"));
    assert!(!path.exists());
}

#[test]
fn standalone_runner_rejects_invalid_scenario_arguments() {
    for (args, expected_error) in [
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
            ["7", "100", "multi-peer-churn", "sync"],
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
        let (status, stdout, stderr) = run_runner(process, &command);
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
    let first = run_case("12", "multi-peer", "relay");
    let second = run_case("12", "multi-peer", "relay");
    assert_eq!(
        first, second,
        "multi-peer produced different outcome fingerprints; rerun with `cargo run -p ckb-dst -- {seed} 12 multi-peer relay`"
    );
    run_case("12", "multi-peer-hold", "relay");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("churn.trace");
    let churn = run_case_with_trace(seed, "12", "multi-peer-churn", "relay", Some(&path));
    assert_eq!(churn, run_case("12", "multi-peer-churn", "relay"));
    let trace = std::fs::read_to_string(path).unwrap();
    let (before, offline) = trace.split_once("churn all sources disconnected").unwrap();
    assert_eq!(before.matches("churn reconnected").count(), 4);
    let (_, recovery) = offline.split_once("churn backup advanced").unwrap();
    assert_eq!(recovery.matches("churn reconnected").count(), 1);
    let (_, synced) = recovery.split_once("node=2 tip-synchronized").unwrap();
    assert!(synced.contains("node=3 rpc=send_transaction dispatch"));
    run_case("3", "multi-peer-longer-chain", "sync");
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
    let mined_first = run_case("12", "mine-reconnect", "relay");
    let mined_second = run_case("12", "mine-reconnect", "relay");
    assert_eq!(
        mined_first, mined_second,
        "mine-reconnect produced different results; rerun with `cargo run -p ckb-dst -- {seed} 12 mine-reconnect relay`"
    );
    run_case("12", "restart", "relay");
    run_case("12", "crash", "relay");
}

fn run_case(seed: u64, height: &str, fault: &str, workload: &str) -> String {
    run_case_with_trace(seed, height, fault, workload, None)
}

fn run_case_with_trace(
    seed: u64,
    height: &str,
    fault: &str,
    workload: &str,
    trace: Option<&std::path::Path>,
) -> String {
    let seed = seed.to_string();
    let command = format!("cargo run -p ckb-dst -- {seed} {height} {fault} {workload}");
    let mut process = Command::new(env!("CARGO_BIN_EXE_ckb-dst"));
    process.args([seed.as_str(), height, fault, workload]);
    if let Some(path) = trace {
        process.env("CKB_DST_PROTOCOL_TRACE", path);
    } else {
        process.env_remove("CKB_DST_PROTOCOL_TRACE");
    }
    let (status, stdout, stderr) = run_runner(process, &command);
    assert!(
        status.success(),
        "runner failed; rerun with `{command}`: {stderr}"
    );
    assert!(
        stdout.contains(&format!(
            "seed={seed} height={height}: follower synchronized (fault={fault}, workload={workload})"
        )),
        "runner output missing success marker; rerun with `{command}`: {}",
        stdout
    );
    stdout
}

fn run_runner(mut process: Command, command: &str) -> (std::process::ExitStatus, String, String) {
    // Files prevent the child from blocking on unread output while it is polled.
    let mut stdout = tempfile::tempfile().unwrap();
    let mut stderr = tempfile::tempfile().unwrap();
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
