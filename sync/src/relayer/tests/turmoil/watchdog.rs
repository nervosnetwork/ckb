//! Parent-side deadlines and diagnostics for trace workers.
use super::JOURNAL;
use std::io::{self, Read, Seek, SeekFrom};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;

const TRACE_TIMEOUT: &str = "CKB_DST_TRACE_TIMEOUT_SECS";

pub(super) fn trace_timeout() -> Duration {
    parse_trace_timeout(std::env::var_os(TRACE_TIMEOUT).as_deref())
        .unwrap_or_else(|| panic!("{TRACE_TIMEOUT} must be an integer from 30 to 300 seconds"))
}

fn parse_trace_timeout(value: Option<&std::ffi::OsStr>) -> Option<Duration> {
    let seconds = match value {
        None => 30,
        Some(raw) => raw.to_str()?.parse::<u64>().ok()?,
    };
    (30..=300)
        .contains(&seconds)
        .then(|| Duration::from_secs(seconds))
}

fn worker_journal() -> NamedTempFile {
    let root = std::env::var_os("CKB_DST_FAILURE_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    std::fs::create_dir_all(&root).unwrap();
    tempfile::Builder::new()
        .prefix("worker-")
        .suffix(".log")
        .tempfile_in(root)
        .unwrap()
}

// Only inspect wall time after terminating the worker. Never put it in a trace.
fn last_progress(file: &mut std::fs::File) -> io::Result<String> {
    let metadata = file.metadata()?;
    if metadata.len() == 0 {
        return Ok("no journal entries".into());
    }
    let age = metadata
        .modified()
        .ok()
        .and_then(|time| time.elapsed().ok())
        .map_or_else(
            || "unknown".to_string(),
            |age| format!("{} ms", age.as_millis()),
        );
    file.seek(SeekFrom::Start(metadata.len().saturating_sub(2048)))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    let tail = String::from_utf8_lossy(&tail);
    let label = if tail.ends_with('\n') {
        "last event"
    } else {
        "partial entry"
    };
    Ok(format!(
        "journal age {age}, {label}: {}",
        tail.lines().next_back().unwrap_or_default()
    ))
}

// SharedBuilder caches a process-wide temporary database root. Static
// destructors do not run at exit, and a timed-out worker may be killed.
// Let the parent reclaim the scratch files after it has reaped the child.
pub(super) fn worker_scratch(command: &mut Command) -> io::Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    for key in ["TMPDIR", "TMP", "TEMP"] {
        command.env(key, dir.path());
    }
    Ok(dir)
}

// Capture output in files so a full pipe cannot block the child.
pub(super) fn run(
    test: &str,
    timeout: Duration,
    expected_exit: i32,
    scenario: &str,
    configure: impl FnOnce(&mut Command),
) -> io::Result<(Output, NamedTempFile)> {
    let mut stdout = tempfile::tempfile()?;
    let mut stderr = tempfile::tempfile()?;
    let mut journal = worker_journal();
    let mut command = Command::new(std::env::current_exe()?);
    configure(&mut command);
    let _scratch = worker_scratch(&mut command)?;
    let mut child = command
        .env(JOURNAL, journal.path())
        .args(["--exact", test, "--nocapture"])
        .stdout(Stdio::from(stdout.try_clone()?))
        .stderr(Stdio::from(stderr.try_clone()?))
        .spawn()?;
    let start = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() < timeout => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                timed_out = true;
                let _ = child.kill();
                break child.wait()?;
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        }
    };
    if timed_out || status.code() != Some(expected_exit) {
        journal.disable_cleanup(true);
        eprintln!("DST progress: {}", journal.path().display());
    }
    let mut output = Output {
        status,
        stdout: Vec::new(),
        stderr: Vec::new(),
    };
    stdout.rewind()?;
    stderr.rewind()?;
    stdout.read_to_end(&mut output.stdout)?;
    stderr.read_to_end(&mut output.stderr)?;
    if timed_out {
        let progress = last_progress(journal.as_file_mut())
            .unwrap_or_else(|err| format!("journal unavailable: {err}"));
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "trace child timed out after {:?} (limit {timeout:?}): {test}, {scenario}\n{progress}\nDST progress: {}\n{}\n{}",
                start.elapsed(),
                journal.path().display(),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        ));
    }
    Ok((output, journal))
}

pub(super) fn node_trace(
    test: &str,
    seed: u64,
    trace_key: &str,
    scenario: &str,
    configure: impl FnOnce(&mut Command),
) -> String {
    let path = NamedTempFile::new().unwrap();
    let context = format!("seed={seed}, {scenario}");
    let (output, journal) = run(
        &format!("relayer::tests::turmoil::{test}"),
        trace_timeout(),
        0,
        &context,
        |command| {
            command
                .env("CKB_DST_SEEDS", seed.to_string())
                .env(trace_key, path.path());
            configure(command);
        },
    )
    .unwrap_or_else(|err| panic!("{err}"));
    assert!(
        output.status.success(),
        "{test} ({context}) failed: {}\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let progress = std::fs::read_to_string(journal.path()).unwrap();
    let runs: Vec<_> = progress
        .lines()
        .filter_map(|line| line.strip_prefix("seed=")?.split_whitespace().next())
        .collect();
    assert_eq!(runs, [seed.to_string()], "unexpected child runs for {test}");
    let trace = std::fs::read_to_string(path.path()).unwrap();
    assert!(!trace.is_empty(), "missing trace for {test} ({context})");
    trace
}

#[test]
fn timeout_diagnostics_handle_empty_and_interrupted_journals() {
    use std::io::Write;
    let mut file = tempfile::tempfile().unwrap();
    assert_eq!(last_progress(&mut file).unwrap(), "no journal entries");
    file.write_all(&[b'x'; 4096]).unwrap();
    file.write_all(b"\nwaiting for retry\npartial\xff").unwrap();
    let summary = last_progress(&mut file).unwrap();
    assert!(summary.contains("partial entry: partial"));
    assert!(!summary.contains("waiting for retry"));
}

#[test]
fn trace_timeout_defaults_to_thirty_seconds_and_stays_bounded() {
    assert_eq!(parse_trace_timeout(None), Some(Duration::from_secs(30)));
    for seconds in [30, 120, 300] {
        assert_eq!(
            parse_trace_timeout(Some(seconds.to_string().as_ref())),
            Some(Duration::from_secs(seconds))
        );
    }
    for invalid in ["", "none", "0", "29", "301", "1.5", "-1"] {
        assert_eq!(parse_trace_timeout(Some(invalid.as_ref())), None);
    }
}
