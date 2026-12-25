//! Exercise the public CLI outside the workspace using one build per worker type.
#[path = "../src/tools/worker.rs"]
mod worker;

use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
};

fn fixture(name: &str) -> PathBuf {
    worker::root()
        .join("sync/src/relayer/tests/fixtures")
        .join(name)
}
fn read(file: impl AsRef<Path>) -> Value {
    serde_json::from_slice(&fs::read(file).unwrap()).unwrap()
}
fn save(file: impl AsRef<Path>, v: &Value) {
    fs::write(file, v.to_string()).unwrap();
}
fn dirs(root: &Path, prefix: &str) -> Vec<PathBuf> {
    fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with(prefix))
        .collect()
}
fn only(root: &Path, prefix: &str) -> PathBuf {
    let mut paths = dirs(root, prefix);
    assert_eq!(paths.len(), 1);
    paths.pop().unwrap()
}

struct Cli(tempfile::TempDir);
impl Cli {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }
    fn file(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }
    fn command(&self, sub: &str, runner: bool) -> Command {
        static SYNC: OnceLock<PathBuf> = OnceLock::new();
        static RUNNER: OnceLock<PathBuf> = OnceLock::new();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ckb-dst"));
        let (key, slot) = if runner {
            ("CKB_DST_RUNNER_BIN", &RUNNER)
        } else {
            ("CKB_DST_SYNC_BIN", &SYNC)
        };
        cmd.current_dir(self.0.path()).arg(sub).env(
            key,
            slot.get_or_init(|| worker::executable(runner).unwrap()),
        );
        for key in ["TMPDIR", "TEMP", "TMP"] {
            cmd.env(key, self.0.path());
        }
        cmd.env("CKB_DST_FAILURE_DIR", self.file("failures"));
        cmd
    }
    fn replay(&self, input: &Path, args: &[&str], reason: &str) -> String {
        check(
            self.command("replay", args.iter().any(|s| s.ends_with("runner")))
                .arg(input)
                .args(args),
            reason,
        )
    }
    fn record(&self, scenario: &str) -> (PathBuf, Value) {
        let path = self.file(scenario);
        self.replay(&path, &["--record", scenario, "--seed", "19"], "");
        let data = read(&path);
        (path, data)
    }
}
fn check(cmd: &mut Command, reason: &str) -> String {
    // Unexpected worker failures should survive cleanup for CI artifact upload.
    if reason.is_empty()
        && let Some(dir) = std::env::var_os("CKB_DST_FAILURE_DIR")
    {
        cmd.env("CKB_DST_FAILURE_DIR", std::path::absolute(dir).unwrap());
    }
    let out = cmd.output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.success(), reason.is_empty(), "{cmd:?}\n{text}");
    assert!(text.contains(reason), "missing {reason}\n{text}");
    text
}

#[test]
#[ignore = "run serially with make test-dst-p2p-replay"]
fn trace_round_trip() {
    let t = Cli::new();
    let case = t.file("case");
    save(
        &case,
        &json!({"scenario":"continuous","seed":7,"rounds_per_stage":1,"nodes":4}),
    );
    let args = ["--record-trace", "recording.json"];
    t.replay(&case, &args, "");
    t.replay(&case, &args, "already exists");
    let path = t.file("recording.json");
    let mut data = read(&path);
    assert_eq!(data["case"]["schedule"]["version"], 1);
    assert_eq!(
        data["case"]["schedule"]["rounds"].as_array().unwrap().len(),
        2
    );
    t.replay(&path, &["--trace"], "");
    data["expected"] = json!(format!("{}unexpected", data["expected"].as_str().unwrap()));
    save(&path, &data);
    t.replay(&path, &["--trace"], "recorded checkpoints changed");
}

#[test]
#[ignore = "run serially with make test-dst-p2p-replay"]
fn bounds_and_exclusive_modes() {
    let t = Cli::new();
    let file = t.file("continuous");
    for n in [3, 2, 11] {
        save(
            &file,
            &json!({"scenario":"continuous","seed":7,"rounds_per_stage":1,"nodes":n}),
        );
        if n == 3 {
            check(
                t.command("replay", false)
                    .env("CKB_DST_TRACE_TIMEOUT_SECS", "0")
                    .arg(&file)
                    .arg("--trace"),
                "integer from 30 to 300 seconds",
            );
        } else {
            t.replay(&file, &["--trace"], "3..=10");
        }
    }
    t.replay(
        &file,
        &["--trace", "--record", "failed-send-retry"],
        "cannot be used",
    );
    t.replay(&file, &["--seed", "4"], "--record");
    check(
        t.command("sweep", false)
            .args(["--first", &u64::MAX.to_string(), "--count", "2"]),
        "nonempty range",
    );
}

#[test]
#[ignore = "run serially with make test-dst-p2p-replay"]
fn trace_reduction_and_promotion() {
    let t = Cli::new();
    let file = t.file("case");
    save(
        &file,
        &json!({"scenario":"failover","seed":7,"delay_ms":100,"drop_backup":true,"sync_first":true}),
    );
    t.replay(&file, &["--trace"], "trace failure saved");
    let folder = only(&t.file("failures"), "p2p-trace-");
    assert_eq!(read(folder.join("case.json")), read(&file));
    let failure = folder.join("failure.json");
    t.replay(
        &failure,
        &["--promote-trace", "bad.json"],
        "trace failure saved",
    );
    assert!(!t.file("bad.json").exists());
    let pending = folder.join("pending.json");
    t.replay(
        &failure,
        &["--minimize-trace", pending.to_str().unwrap()],
        "",
    );
    let mut reduced = read(&pending);
    assert_eq!(
        reduced["case"],
        json!({"scenario":"failover","seed":7,"delay_ms":0,"drop_backup":true})
    );
    assert!(
        reduced["attempts"][0]["panic"]
            .as_str()
            .unwrap()
            .contains("pending hash")
    );
    t.replay(&pending, &["--reproduce-trace"], "");
    let mut changed = reduced.clone();
    changed["attempts"][0]["journal"] = json!("changed");
    save(&file, &changed);
    t.replay(&file, &["--reproduce-trace"], "failure changed");
    let promote = || {
        let mut c = t.command("explore", false);
        c.args([".", "--promote", "corpus"]);
        c
    };
    check(&mut promote(), "failed to promote");
    t.replay(&t.file("corpus"), &["--trace"], "empty trace corpus");
    reduced["case"] = read(fixture("traces/reconnect-at-capacity.json"));
    save(&pending, &reduced);
    for _ in 0..2 {
        check(&mut promote(), "");
    }
    let output = only(&t.file("corpus"), "guided-");
    assert_eq!(read(&output), reduced["case"]);
    t.replay(
        &pending,
        &["--promote-trace", output.to_str().unwrap()],
        "output already exists",
    );
    t.replay(&t.file("corpus"), &["--trace"], "");
}

#[test]
#[ignore = "run serially with make test-dst-p2p-replay"]
fn corpus_reclaims_databases() {
    let t = Cli::new();
    t.replay(&fixture("corpus/sync-churn-middle-block.json"), &[], "");
    assert!(
        walkdir::WalkDir::new(t.0.path())
            .into_iter()
            .all(|entry| entry.unwrap().file_name() != "CURRENT")
    );
}

#[test]
#[ignore = "run serially with make test-dst-p2p-replay"]
fn runner_round_trip_and_signature() {
    let t = Cli::new();
    let input = t.file("runner input.json");
    let mut case =
        json!({"version":1,"seed":19,"height":100,"fault":"multi-peer-churn","workload":"relay"});
    save(&input, &case);
    let reason = "require height below 100";
    t.replay(&input, &["--runner"], reason);
    let root = t.file("failures");
    let folder = only(&root, "runner-");
    let saved = folder.join("runner.json");
    assert_eq!(read(&saved), case);
    let error = folder.join("failure.txt");
    let original = fs::read_to_string(&error).unwrap();
    assert!(original.contains(reason));
    let stderr = folder.join("1.stderr");
    let text = fs::read_to_string(&stderr).unwrap();
    assert!(text.contains(reason) && folder.join("1.stdout").is_file());
    t.replay(&folder, &["--runner"], reason);
    assert_eq!(dirs(&root, "runner-").len(), 2);
    t.replay(
        &folder,
        &["--minimize-runner", "reduced"],
        "need a worker error with a recorded schedule",
    );
    assert!(!t.file("reduced").exists());
    t.replay(
        &folder,
        &["--minimize-runner", folder.to_str().unwrap()],
        "output already exists",
    );
    let repeat = ["--reproduce-runner"];
    assert!(
        t.replay(&folder, &repeat, "")
            .contains("Reproduced runner failure")
    );
    assert_eq!(fs::read_to_string(&error).unwrap(), original);
    fs::write(
        &stderr,
        format!("{text}\nDST_CHECKPOINT sources-ready peers=2\n"),
    )
    .unwrap();
    t.replay(&saved, &repeat, "different runner failure");
    fs::write(stderr, text).unwrap();
    case["height"] = json!(3);
    save(&saved, &case);
    t.replay(&folder, &repeat, "different runner failure");
    case["height"] = json!(12);
    save(&saved, &case);
    t.replay(&folder, &repeat, "not reproduced: runner completed");
    assert!(
        t.replay(&saved, &["--runner"], "")
            .contains("Replaying runner seed=19 height=12 fault=multi-peer-churn")
    );
    save(t.file("runner.json"), &case);
    t.replay(t.0.path(), &repeat, "missing runner failure");
    case["version"] = json!(2);
    save(&input, &case);
    t.replay(&input, &["--runner"], "unsupported runner case version");
    case["extra"] = json!(true);
    save(&input, &case);
    t.replay(&input, &["--runner"], "invalid runner case");
}

fn actions(v: &Value) -> &[Value] {
    v["actions"].as_array().unwrap()
}
fn position(v: &Value, name: &str) -> usize {
    actions(v)
        .iter()
        .position(|a| a.get(name).is_some())
        .unwrap()
}

#[test]
#[ignore = "run serially with make test-dst-p2p-replay"]
fn sync_download_and_failover() {
    let t = Cli::new();
    for scenario in ["sync-block-download", "sync-block-failover"] {
        let (file, session) = t.record(scenario);
        t.replay(&file, &[], "");
        let a = actions(&session);
        let end = &a.last().unwrap()["SyncCheckpoint"];
        assert_eq!(
            (&end["tip"], &end["best_header"], &end["inflight"]),
            (&json!(3), &json!(3), &json!([]))
        );
        let peers = a
            .iter()
            .filter_map(|v| v["Outgoing"]["peer"].as_u64())
            .collect::<Vec<_>>();
        if scenario == "sync-block-download" {
            assert_eq!(peers, [0, 0]);
            continue;
        }
        assert_eq!(peers, [0, 1, 0, 1]);
        let i = position(&session, "Disconnected");
        assert_eq!(a[i]["Disconnected"]["peer"], 0);
        assert_eq!(
            a[i - 1]["SyncCheckpoint"]["inflight"],
            json!([[2, 0, 2000], [3, 0, 2000]])
        );
        let after = &a[i + 1]["SyncCheckpoint"];
        assert_eq!(after["inflight"], json!([]));
        let remaining = after["headers"]["peers"].as_array().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0]["peer"], 1);
        assert_eq!(remaining[0]["best_known"], 3);
        assert_eq!(
            a[i + 4]["SyncCheckpoint"]["inflight"],
            json!([[2, 1, 2030], [3, 1, 2030]])
        );
        let again = t.file("repeat");
        t.replay(&again, &["--record", scenario, "--seed", "19"], "");
        assert_eq!(fs::read(again).unwrap(), fs::read(file).unwrap());
    }
}

#[test]
#[ignore = "run serially with make test-dst-p2p-replay"]
fn interrupted_recording_uses_saved_prefix() {
    let t = Cli::new();
    let name = "sync-block-failover";
    let (file, mut session) = t.record(name);
    let i = position(&session, "Disconnected");
    let a = session["actions"].as_array_mut().unwrap();
    // A timestamp absent from the script distinguishes the saved prefix from a fresh run.
    for (idx, kind) in [(i, "Disconnected"), (i + 1, "SyncCheckpoint")] {
        let at = &mut a[idx][kind]["at_ns"];
        *at = json!(at.as_u64().unwrap() - 1_000_000);
    }
    for item in a[i + 1]["SyncCheckpoint"]["headers"]["getheaders"]
        .as_array_mut()
        .unwrap()
    {
        item[2] = json!(item[2].as_u64().unwrap() + 1);
    }
    let failure = t.file("failure.json");
    let mut artifact =
        json!({"version":1,"reason":"timeout","job":{"record":{"seed":19,"scenario":name}}});
    for end in [i, i + 3, i + 4] {
        artifact["actions"] = json!(a[..=end]);
        save(&failure, &artifact);
        t.replay(&failure, &["--reproduce"], "saved prefix completed");
    }
    t.replay(&failure, &["--rerun"], "not reproduced: session completed");
    artifact["actions"][i + 4]["SyncCheckpoint"]["inflight"] = json!([]);
    save(&failure, &artifact);
    t.replay(&failure, &["--reproduce"], "different failure");
    a.truncate(i + 1);
    let at = &mut a[i]["Disconnected"]["at_ns"];
    *at = json!(at.as_u64().unwrap() + 1_000_000);
    save(&file, &session);
    t.replay(&file, &[], "missing action");
}

#[test]
#[ignore = "run serially with make test-dst-p2p-replay"]
fn retry_boundary_and_legacy_checkpoints() {
    let t = Cli::new();
    let file = t.file("block.json");
    t.replay(&file, &["--record", "sync-block-retry"], "");
    t.replay(&file, &[], "");
    let mut data = read(&file);
    let indices = |name: &str| {
        actions(&data)
            .iter()
            .enumerate()
            .filter_map(|(i, a)| a.get(name).map(|_| i))
            .collect::<Vec<_>>()
    };
    let states = indices("SyncCheckpoint");
    let outgoing = indices("Outgoing");
    let end = &data["actions"][*states.last().unwrap()]["SyncCheckpoint"];
    assert_eq!(end["tip"], 3);
    assert_eq!(end["inflight"], json!([]));
    assert_eq!(data["version"], 5);
    let h = &mut data["actions"][states[1]]["SyncCheckpoint"]["headers"];
    assert_eq!(h["peers"][0]["phase"], "started");
    assert_eq!(h["getheaders"][0][2], 15000);
    h["getheaders"][0][2] = json!(14999);
    save(&file, &data);
    t.replay(
        &file,
        &[],
        "headers.getheaders[0][2]: expected 14999, observed 15000",
    );
    data["version"] = json!(4);
    for &idx in &states {
        data["actions"][idx]["SyncCheckpoint"]
            .as_object_mut()
            .unwrap()
            .remove("headers");
    }
    save(&file, &data);
    t.replay(&file, &[], "");
    let last = states.len();
    let idx = states[last - 3];
    assert_eq!(
        data["actions"][states[last - 4]]["SyncCheckpoint"]["inflight"],
        json!([[3, 0, 2000]])
    );
    assert_eq!(
        data["actions"][idx]["SyncCheckpoint"]["inflight"],
        json!([[3, 0, 32001]])
    );
    data["actions"][idx]["SyncCheckpoint"]["inflight"][0][2] = json!(32000);
    save(&file, &data);
    t.replay(&file, &[], "inflight[0][2]: expected 32000, observed 32001");
    data["actions"][idx]["SyncCheckpoint"]["inflight"][0][2] = json!(32001);
    assert_eq!(outgoing.len(), 3);
    let byte = &mut data["actions"][outgoing[2]]["Outgoing"]["bytes"][0];
    *byte = json!(byte.as_u64().unwrap() ^ 1);
    save(&file, &data);
    t.replay(&file, &[], "first differing byte 0");
}

#[test]
#[ignore = "run serially with make test-dst-p2p-replay"]
fn promote_only_verified_sessions() {
    let t = Cli::new();
    let scenario = "disconnect-before-announcement";
    let (path, data) = t.record(scenario);
    let env = &data["environment"];
    assert!(env["rustc"].as_str().unwrap().contains("rustc"));
    assert!(env["lock_hash"].is_string());
    assert!(env["dependencies"].get("turmoil").is_some());
    let mut changed = data.clone();
    changed["environment"]["revision"] = json!("other-revision");
    save(&path, &changed);
    assert!(t.replay(&path, &[], "").contains("DST environment changed"));
    let corpus = t.file("corpus");
    fs::create_dir(&corpus).unwrap();
    let file = t.file("failure.json");
    let mut failure = json!({"version":1,"reason":"timeout","actions":actions(&data)[..3]});
    let mut job = data.clone();
    job.as_object_mut().unwrap().remove("kind");
    for (mode, value) in [
        ("record", json!({"seed":19,"scenario":scenario})),
        ("replay", job),
    ] {
        failure["job"] = json!({(mode):value});
        save(&file, &failure);
        let out = corpus.join(format!("{mode}.json"));
        t.replay(&file, &["--promote", out.to_str().unwrap()], "");
        assert_eq!(read(out), data);
    }
    t.replay(&corpus, &[], "");
    failure["actions"][0]["Connected"]["peer"] = json!(100);
    save(&file, &failure);
    t.replay(&file, &["--promote", "drift.json"], "session diverged");
    assert!(!t.file("drift.json").exists());
}

#[test]
#[ignore = "run serially with make test-dst-p2p-replay"]
fn minimize_preserves_original() {
    let t = Cli::new();
    let mut data = read(fixture("sync-relay-disconnect-seed7.json"));
    let a = data["actions"].as_array_mut().unwrap();
    a.insert(2, a[0].clone());
    let path = t.file("input.json");
    save(&path, &data);
    t.replay(&path, &[], "invalid replay action order");
    let artifact = only(&t.file("failures"), "session-").join("failure.json");
    t.replay(
        &artifact,
        &["--promote", "still-failing.json"],
        "invalid replay action order",
    );
    assert!(!t.file("still-failing.json").exists());
    let original = fs::read(&artifact).unwrap();
    t.replay(&artifact, &["--minimize", "short.json"], "");
    assert_eq!(fs::read(&artifact).unwrap(), original);
    let file = t.file("short.json");
    let result = read(&file);
    assert_eq!(
        actions(&result),
        [actions(&data)[0].clone(), actions(&data)[0].clone()]
    );
    assert_eq!(result["job"]["replay"]["actions"], result["actions"]);
    t.replay(&file, &["--reproduce"], "");
    t.replay(
        &artifact,
        &["--minimize", artifact.to_str().unwrap()],
        "refusing to replace",
    );
    t.replay(
        &file,
        &["--minimize", "unchanged.json"],
        "no smaller reproducing",
    );
    assert!(!t.file("unchanged.json").exists());
}

#[test]
#[ignore = "run serially with make test-dst-p2p-replay"]
fn session_round_trip_and_divergence() {
    let t = Cli::new();
    let corpus = t.file("saved sessions");
    fs::create_dir(&corpus).unwrap();
    let record = ["--record", "disconnect-before-announcement", "--seed", "19"];
    for name in ["saved sessions/first.json", "saved sessions/second.json"] {
        t.replay(Path::new(name), &record, "");
    }
    let first = corpus.join("first.json");
    let second = corpus.join("second.json");
    assert_eq!(fs::read(&first).unwrap(), fs::read(&second).unwrap());
    t.replay(&first, &record, "refusing to replace");
    let output = t.replay(&corpus, &[], "");
    for p in [&first, &second] {
        assert!(output.contains(&format!("replaying {}", p.display())));
    }
    t.replay(&fixture("sync-relay-disconnect-seed7.json"), &[], "");
    let mut data = read(&first);
    assert_eq!(data["kind"], "session");
    assert_eq!(data["seed"], 19);
    assert_eq!(data["scenario"], record[1]);
    let i = position(&data, "Outgoing");
    let msg = &mut data["actions"][i]["Outgoing"];
    let expected = format!("> {i} @ {}ns Outgoing peer={}", msg["at_ns"], msg["peer"]);
    let bytes = msg["bytes"].as_array_mut().unwrap();
    let last = bytes.len() - 1;
    let byte = bytes[last].as_u64().unwrap();
    bytes[last] = json!(byte ^ 1);
    save(&second, &data);
    let text = t.replay(
        &corpus,
        &[],
        &format!("scenario={} seed=19 action {i} at ", record[1]),
    );
    assert!(text.contains(&format!("first differing byte {last}:")));
    let folder = only(&t.file("failures"), "session-");
    let context = fs::read_to_string(folder.join("context.log")).unwrap();
    assert!(context.contains(&expected) && context.contains(&format!("  {} @ ", i + 1)));
    let file = folder.join("failure.json");
    let mut failure = read(&file);
    assert_eq!(failure["environment"], data["environment"]);
    assert_eq!(actions(&failure), &actions(&data)[..=i]);
    fs::remove_file(second).unwrap();
    assert!(
        t.replay(&file, &["--reproduce"], "")
            .contains("matching failure")
    );
    let reason = failure["reason"].clone();
    failure["reason"]["panic"]["message"] = json!("different panic");
    save(&file, &failure);
    t.replay(&file, &["--reproduce"], "different failure: expected Panic");
    failure["reason"] = reason;
    failure["actions"].as_array_mut().unwrap().pop();
    save(&file, &failure);
    t.replay(&folder, &["--reproduce"], "first divergent action");
    failure["job"]["replay"]["actions"][i]["Outgoing"]["bytes"][last] = json!(byte);
    save(&file, &failure);
    t.replay(&file, &["--reproduce"], "not reproduced: session completed");
}
