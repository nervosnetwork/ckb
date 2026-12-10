use std::{
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[test]
fn standalone_runner_exercises_node_scenarios() {
    for seed in simulation_seeds() {
        run_scenarios(seed);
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

fn run_scenarios(seed: u64) {
    let run_case = |height, fault, workload| run_case(seed, height, fault, workload);
    run_case("3", "none", "sync");
    run_case("3", "hold", "sync");
    run_case("12", "hold", "relay");
    run_case("12", "hold-connected", "relay");
    run_case("12", "hold-block", "relay");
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
    run_case("12", "fork", "relay");
    let first = run_case("12", "multi-peer", "relay");
    let second = run_case("12", "multi-peer", "relay");
    assert_eq!(
        first, second,
        "multi-peer produced different outcome fingerprints; rerun with `cargo run -p ckb-dst -- {seed} 12 multi-peer relay`"
    );
    run_case("12", "reconnect", "relay");
    run_case("12", "message-reconnect", "relay");
    run_case("12", "dial-failure", "relay");
    run_case("12", "restart", "relay");
    run_case("12", "crash", "relay");
}

fn run_case(seed: u64, height: &str, fault: &str, workload: &str) -> String {
    let seed = seed.to_string();
    let command = format!("cargo run -p ckb-dst -- {seed} {height} {fault} {workload}");
    let mut child = Command::new(env!("CARGO_BIN_EXE_ckb-dst"))
        .args([seed.as_str(), height, fault, workload])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(50);
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!(
                "runner timed out; rerun with `{command}`: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "runner failed; rerun with `{command}`: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(&format!(
            "seed={seed} height={height}: follower synchronized (fault={fault}, workload={workload})"
        )),
        "runner output missing success marker; rerun with `{command}`: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    String::from_utf8(output.stdout).unwrap()
}
