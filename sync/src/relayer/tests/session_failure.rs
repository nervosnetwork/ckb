//! The parent owns the input and progress log even when the worker is killed.
use super::*;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

const WORKER: &str = "CKB_DST_SESSION_WORKER";
const REPRODUCE: &str = "CKB_DST_REPRODUCE";
const TEST: &str =
    "relayer::tests::turmoil::replay::recorded_sync_relay_session_replays_in_new_process";

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Job {
    Record { seed: u64, scenario: String },
    Replay(ReplayCase),
    Prefix(ReplayCase),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Reason {
    Timeout,
    Panic { site: String, message: String },
    WorkerExit,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Failure {
    version: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    environment: Option<Environment>,
    job: Job,
    reason: Reason,
    actions: Vec<ReplayAction>,
}

struct Run {
    dir: tempfile::TempDir,
    output: Output,
    timed_out: bool,
}

impl Run {
    fn reason(&self) -> Reason {
        if self.timed_out {
            return Reason::Timeout;
        }
        let text = String::from_utf8_lossy(&self.output.stderr);
        let mut lines = text.lines();
        if let Some(site) = lines.find_map(|s| s.split_once(" panicked at ").map(|(_, site)| site))
            && let Some(message) = lines.next()
            && !message.is_empty()
        {
            return Reason::Panic {
                site: site.into(),
                message: message.into(),
            };
        }
        Reason::WorkerExit
    }

    fn actions(dir: &Path) -> Vec<ReplayAction> {
        let bytes = fs::read(dir.join("worker.log")).unwrap();
        // A killed writer can leave a partial last line. Keep the raw log too.
        bytes
            .split_inclusive(|b| *b == b'\n')
            .filter(|line| line.ends_with(b"\n") && line.starts_with(b"{"))
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect()
    }

    fn context(job: &Job, journal: &[ReplayAction]) -> String {
        use std::fmt::Write;
        let Some(index) = journal.len().checked_sub(1) else {
            return "No complete journal entries".into();
        };
        let events = match job {
            Job::Record { .. } => journal,
            Job::Replay(case) | Job::Prefix(case) => &case.actions,
        };
        let mut text = String::from("Last attempted action (>) and adjacent recorded events:\n");
        for (i, event) in events
            .iter()
            .enumerate()
            .take(index + 3)
            .skip(index.saturating_sub(2))
        {
            let marker = if i == index { ">" } else { " " };
            let json = serde_json::to_value(event).unwrap();
            let (name, fields) = json.as_object().unwrap().iter().next().unwrap();
            write!(text, "{marker} {i} @ {}ns {name}", event.at_ns()).unwrap();
            for key in ["peer", "protocol", "token", "tip", "best_header"] {
                if let Some(value) = fields.get(key) {
                    write!(text, " {key}={value}").unwrap();
                }
            }
            if let Some(bytes) = fields.get("bytes").and_then(|v| v.as_array()) {
                write!(text, " len={}", bytes.len()).unwrap();
            }
            text.push('\n');
        }
        text
    }

    fn save(self, job: Job) -> PathBuf {
        let reason = self.reason();
        let dir = self.dir.keep();
        fs::write(dir.join("status.txt"), self.output.status.to_string()).unwrap();
        let failure = Failure {
            version: 1,
            environment: Some(Environment::current().clone()),
            job,
            reason,
            actions: Self::actions(&dir),
        };
        let path = dir.join("failure.json");
        fs::write(&path, serde_json::to_vec_pretty(&failure).unwrap()).unwrap();
        let context = Self::context(&failure.job, &failure.actions);
        eprintln!("{context}");
        if let Err(error) = fs::write(dir.join("context.log"), context) {
            eprintln!("Could not save event context: {error}");
        }
        path
    }
}

impl Job {
    fn run(&self, root: &Path, probe: Option<&str>) -> Run {
        fs::create_dir_all(root).unwrap();
        let dir = tempfile::Builder::new()
            .prefix("session-")
            .tempdir_in(root)
            .unwrap();
        let path = dir.path();
        fs::write(path.join("job.json"), serde_json::to_vec(self).unwrap()).unwrap();
        let log = path.join("worker.log");
        fs::File::create(&log).unwrap();
        let mut cmd = Command::new(env::current_exe().unwrap());
        let _scratch = watchdog::worker_scratch(&mut cmd).unwrap();
        cmd.args(["--exact", TEST, "--nocapture", "--color", "never"])
            .env(WORKER, path)
            .env(JOURNAL, &log)
            .env_remove("CKB_DST_SESSION_PROBE")
            .stdout(Stdio::from(
                fs::File::create(path.join("stdout.log")).unwrap(),
            ))
            .stderr(Stdio::from(
                fs::File::create(path.join("stderr.log")).unwrap(),
            ));
        if let Some(mode) = probe {
            cmd.env("CKB_DST_SESSION_PROBE", mode);
        }
        let mut child = cmd.spawn().unwrap();
        let mut deadline = std::time::Instant::now() + Duration::from_secs(30);
        let mut timed_out = false;
        while child.try_wait().unwrap().is_none() {
            let now = std::time::Instant::now();
            // Exercise the real deadline branch without sleeping 30s per probe.
            if probe == Some("hang") && path.join("blocked").exists() {
                deadline = deadline.min(now + Duration::from_millis(100));
            }
            if now >= deadline {
                child.kill().unwrap();
                timed_out = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let output = Output {
            status: child.wait().unwrap(),
            stdout: fs::read(path.join("stdout.log")).unwrap(),
            stderr: fs::read(path.join("stderr.log")).unwrap(),
        };
        if output.status.success() {
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("test result: ok. 1 passed;"),
                "session worker did not run"
            );
        }
        Run {
            dir,
            output,
            timed_out,
        }
    }

    fn supervised(self, expected: &[&str]) -> Run {
        let root = env::var_os("CKB_DST_FAILURE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(env::temp_dir);
        let run = self.run(&root, None);
        self.finish(run, expected)
    }

    fn finish(self, run: Run, expected: &[&str]) -> Run {
        let status = run.output.status;
        if status.success() && !run.timed_out {
            assert!(
                expected.is_empty(),
                "replay unexpectedly succeeded, expected {expected:?}"
            );
            return run;
        }
        let reason = run.reason();
        let diagnostic = String::from_utf8_lossy(&run.output.stderr);
        // A failed assertion is expected only when it reports the specific replay mismatch.
        if !expected.is_empty()
            && status.code() == Some(101)
            && matches!(reason, Reason::Panic { .. })
            && expected.iter().all(|part| diagnostic.contains(part))
        {
            return run;
        }
        let path = run.save(self);
        panic!(
            "session failed: {reason:?} ({status}), expected {expected:?}\nReproduce with cargo run --locked -p ckb-dst -- replay '{}' --reproduce\n{}",
            path.display(),
            fs::read_to_string(path.with_file_name("stderr.log")).unwrap_or_default()
        );
    }

    pub(super) fn check(self, destination: Option<&Path>) {
        let run = self.supervised(&[]);
        if let Some(path) = destination {
            fs::copy(run.dir.path().join("session.json"), path).unwrap();
        }
    }

    pub(super) fn reject(self, expected: &[&str]) {
        assert!(!expected.is_empty());
        self.supervised(expected);
    }
}

impl Failure {
    fn reproduce(&self, root: &Path, rerun: bool) -> Result<Run, String> {
        if let Job::Record { seed, scenario } = &self.job
            && !rerun
        {
            if self.actions.is_empty() {
                return Err("inconclusive: no recorded actions".into());
            }
            let case = session_case(*seed, scenario.clone(), self.actions.clone());
            println!("replaying {} journal actions directly", case.actions.len());
            let run = Job::Prefix(case).run(root, None);
            if run.output.status.success() {
                if Run::actions(run.dir.path()) != self.actions {
                    return Err("inconclusive: worker did not consume the saved prefix".into());
                }
                return Err("not reproduced: saved prefix completed".into());
            }
            return Ok(run);
        }
        Ok(self.job.run(root, None))
    }

    fn verify(&self) -> Result<(), String> {
        self.compare(&self.reproduce(&env::temp_dir(), false)?)
    }

    fn promote(&self, output: &Path) {
        assert!(!self.actions.is_empty(), "missing failure journal");
        let case = match &self.job {
            Job::Record { .. } => {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("session.json");
                self.job.clone().check(Some(&path));
                read_session(&path)
            }
            Job::Replay(case) => case.clone(),
            Job::Prefix(_) => panic!("cannot promote a partial session"),
        };
        assert!(
            case.actions.starts_with(&self.actions),
            "session diverged from the failure journal"
        );
        // Normal replay enforces completion, including disconnect and queue checks.
        for _ in 0..2 {
            replay_session(case.clone());
        }
        explore::ReplayInput::Session(case).write(output);
    }

    fn minimize(&self) -> Result<Self, String> {
        self.verify()?;
        let (last, rest) = self.actions.split_last().ok_or("empty failure journal")?;
        let mut best = self.clone();
        let mut candidate = |events: &[ReplayAction]| {
            let mut next = self.clone();
            next.actions = events.to_vec();
            next.actions.push(last.clone());
            if !matches!(next.actions.first(), Some(ReplayAction::Connected { .. })) {
                return false;
            }
            if let Job::Replay(case) | Job::Prefix(case) = &mut next.job {
                case.actions.clone_from(&next.actions);
            }
            // Only the action position can change. Preserve the virtual time,
            // panic site, peer, bytes and every other part of the diagnostic.
            if let Reason::Panic { message, .. } = &mut next.reason {
                *message = message.replacen(
                    &format!(" action {} at ", rest.len()),
                    &format!(" action {} at ", events.len()),
                    1,
                );
            }
            if next.verify().is_err() {
                return false;
            }
            best = next;
            true
        };
        // Replay failures can have a long, unexecuted suffix.
        if matches!(&self.job, Job::Replay(case) if case.actions.len() > self.actions.len()) {
            candidate(rest);
        }
        let budget = if self.reason == Reason::Timeout {
            4
        } else {
            24
        };
        explore::reduce(rest.to_vec(), budget, candidate);
        let size = |f: &Self| match &f.job {
            Job::Replay(case) | Job::Prefix(case) => case.actions.len(),
            Job::Record { .. } => f.actions.len(),
        };
        if size(&best) >= size(self) {
            return Err("no smaller reproducing session within the attempt budget".into());
        }
        best.verify()?;
        Ok(best)
    }

    fn compare(&self, run: &Run) -> Result<(), String> {
        if !run.timed_out && run.output.status.success() {
            return Err("not reproduced: session completed".into());
        }
        let observed = run.reason();
        if self.reason != observed {
            return Err(format!(
                "different failure: expected {:?}, observed {observed:?}",
                self.reason
            ));
        }
        if self.reason == Reason::WorkerExit || self.actions.is_empty() {
            return Err("inconclusive: no panic signature or no recorded actions".into());
        }
        let actions = Run::actions(run.dir.path());
        if self.actions != actions {
            let index = self
                .actions
                .iter()
                .zip(&actions)
                .take_while(|(a, b)| a == b)
                .count();
            return Err(format!(
                "different failure: first divergent action {index} (recorded {}, observed {})",
                self.actions.len(),
                actions.len()
            ));
        }
        Ok(())
    }
}

pub(super) fn dispatch() -> bool {
    if let Some(dir) = env::var_os(WORKER) {
        let dir = PathBuf::from(dir);
        let job: Job = serde_json::from_slice(&fs::read(dir.join("job.json")).unwrap()).unwrap();
        match job {
            Job::Record { seed, scenario } => {
                let case = record_session(seed, scenario);
                let bytes = serde_json::to_vec(&explore::ReplayInput::Session(case)).unwrap();
                fs::write(dir.join("session.json"), bytes).unwrap();
            }
            Job::Replay(case) => replay_case(case).expect("recorded session replay"),
            Job::Prefix(case) => replay_actions(case, true).expect("recorded failure prefix"),
        }
    } else if let Some(path) = env::var_os(REPRODUCE) {
        let failure: Failure = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(failure.version, 1, "unsupported failure format");
        if let Some(environment) = &failure.environment {
            environment.warn_if_changed();
        }
        if let Some(output) = env::var_os("CKB_DST_PROMOTE") {
            failure.promote(Path::new(&output));
            return true;
        }
        if let Some(output) = env::var_os("CKB_DST_MINIMIZE") {
            let reduced = failure.minimize().unwrap_or_else(|e| panic!("{e}"));
            fs::write(output, serde_json::to_vec_pretty(&reduced).unwrap()).unwrap();
            println!(
                "verified reduced failure with {} executed actions",
                reduced.actions.len()
            );
            return true;
        }
        let rerun = env::var_os("CKB_DST_RERUN").is_some();
        let run = failure
            .reproduce(&env::temp_dir(), rerun)
            .unwrap_or_else(|error| panic!("{error}"));
        if let Err(error) = failure.compare(&run) {
            panic!("{error}");
        }
        println!(
            "matching failure after {} actions: {:?}",
            failure.actions.len(),
            failure.reason
        );
    } else if let Some(path) = env::var_os("CKB_DST_RECORD_CASE") {
        Job::Record {
            seed: env::var("CKB_DST_REPLAY_SEED").unwrap().parse().unwrap(),
            scenario: env::var("CKB_DST_REPLAY_SCENARIO")
                .unwrap_or_else(|_| "initial-link-hold".into()),
        }
        .check(Some(Path::new(&path)));
    } else if let Some(path) = env::var_os("CKB_DST_REPLAY_CASE") {
        replay_session(read_session(Path::new(&path)));
    } else {
        return false;
    }
    true
}

// Only the watchdog test opts into these probes. A saved job cannot arm one.
pub(in crate::relayer::tests::turmoil) fn probe_after_record() {
    match env::var("CKB_DST_SESSION_PROBE").as_deref() {
        Ok("exit") => std::process::exit(23),
        Ok("panic") => panic!("session probe after recording"),
        Ok("hang") => {
            let dir = PathBuf::from(env::var_os(WORKER).unwrap());
            use std::io::Write;
            // Model a worker killed in the middle of its next journal write.
            fs::OpenOptions::new()
                .append(true)
                .open(dir.join("worker.log"))
                .unwrap()
                .write_all(b"{")
                .unwrap();
            fs::write(dir.join("blocked"), []).unwrap();
            loop {
                std::thread::park();
            }
        }
        _ => {}
    }
}

#[test]
fn unexpected_exit_during_rejection_keeps_evidence() {
    let root = tempfile::tempdir().unwrap();
    let job = Job::Record {
        seed: 7,
        scenario: "disconnect-before-announcement".into(),
    };
    let run = job.run(root.path(), Some("exit"));
    assert_eq!(run.output.status.code(), Some(23));
    assert!(run.output.stderr.is_empty());
    let dir = run.dir.path().to_owned();
    let result = std::panic::catch_unwind(|| job.finish(run, &["invalid replay action order"]));
    assert!(result.is_err());
    let failure: Failure =
        serde_json::from_slice(&fs::read(dir.join("failure.json")).unwrap()).unwrap();
    assert_eq!(failure.reason, Reason::WorkerExit);
    assert_eq!(failure.actions.len(), 1);
    assert!(
        fs::read_to_string(dir.join("status.txt"))
            .unwrap()
            .contains("23")
    );
    assert!(dir.join("stderr.log").exists());
}

#[test]
fn recording_failure_preserves_last_action_and_checks_signature() {
    let root = tempfile::tempdir().unwrap();
    for probe in ["panic", "hang"] {
        let job = Job::Record {
            seed: 7,
            scenario: "disconnect-before-announcement".into(),
        };
        let run = job.run(root.path(), Some(probe));
        assert!(!run.output.status.success());
        assert_eq!(run.timed_out, probe == "hang");
        if probe == "hang" {
            assert!(run.dir.path().join("blocked").exists());
        } else {
            assert!(matches!(run.reason(), Reason::Panic { .. }));
        }
        let path = run.save(job);
        let mut failure: Failure = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert!(matches!(
            failure.actions.as_slice(),
            [ReplayAction::Connected { peer: 0, .. }]
        ));
        // Fault injection is local to the original worker. A direct replay
        // consumes exactly the saved input without rearming the test probe.
        assert!(
            matches!(failure.reproduce(root.path(), false), Err(reason) if reason.contains("saved prefix completed"))
        );
        let repeated = failure.job.run(root.path(), Some(probe));
        failure.compare(&repeated).unwrap();
        let different = failure.job.run(
            root.path(),
            Some(if probe == "hang" { "panic" } else { "hang" }),
        );
        assert!(
            failure
                .compare(&different)
                .unwrap_err()
                .contains("different failure")
        );
        failure.actions.clear();
        assert!(
            failure
                .compare(&repeated)
                .unwrap_err()
                .contains("inconclusive")
        );
    }
}
