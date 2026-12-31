use super::{failure_dir, invoke, worker};
use anyhow::{Context, Result, ensure};
use clap::{Arg, ArgAction, ArgMatches, Command, value_parser};
use std::{
    env,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

const SESSION: &str = "replay::recorded_sync_relay_session_replays_in_new_process";
const TRACE: &str = "trace_case::replay_saved_trace";
const RUNNER: &str = "standalone_runner_replays_saved_case";

pub(super) fn command() -> Command {
    let mut cmd = Command::new("replay")
        .about("Replay a session file or corpus, or select a trace, runner or failure operation")
        .arg(
            Arg::new("path")
                .required(true)
                .value_parser(value_parser!(PathBuf)),
        )
        .arg(
            Arg::new("record")
                .long("record")
                .group("mode")
                .value_parser([
                    "initial-link-hold",
                    "disconnect-before-announcement",
                    "failed-send-retry",
                    "sync-block-retry",
                    "sync-block-failover",
                    "sync-block-download",
                ]),
        )
        .arg(
            Arg::new("seed")
                .long("seed")
                .requires("record")
                .value_parser(value_parser!(u64)),
        );
    for key in [
        "trace",
        "reproduce-trace",
        "runner",
        "reproduce-runner",
        "reproduce",
        "rerun",
    ] {
        cmd = cmd.arg(
            Arg::new(key)
                .long(key)
                .group("mode")
                .action(ArgAction::SetTrue),
        );
    }
    for key in [
        "record-trace",
        "promote-trace",
        "minimize-trace",
        "minimize-runner",
        "promote",
        "minimize",
    ] {
        cmd = cmd.arg(
            Arg::new(key)
                .long(key)
                .group("mode")
                .value_name("OUTPUT")
                .value_parser(value_parser!(PathBuf)),
        );
    }
    cmd
}

pub(super) enum Trace<'a> {
    Replay,
    Reproduce,
    Record(&'a Path),
    Promote(&'a Path),
    Minimize(&'a Path),
}

pub(super) fn trace(
    binary: &Path,
    failures: &Path,
    input: &Path,
    mode: Trace<'_>,
    guided: bool,
) -> Result<()> {
    let mut vars = vec![("CKB_DST_TRACE_INPUT", input.as_os_str())];
    let timeout =
        env::var_os("CKB_DST_TRACE_TIMEOUT_SECS").or_else(|| guided.then(|| "180".into()));
    if let Some(value) = &timeout {
        vars.push(("CKB_DST_TRACE_TIMEOUT_SECS", value));
    }
    let output = match mode {
        Trace::Replay => None,
        Trace::Reproduce => {
            vars.push(("CKB_DST_TRACE_REPRODUCE", OsStr::new("1")));
            None
        }
        Trace::Record(path) => Some(("CKB_DST_TRACE_RECORD", path)),
        Trace::Promote(path) => Some(("CKB_DST_TRACE_PROMOTE", path)),
        Trace::Minimize(path) => Some(("CKB_DST_TRACE_MINIMIZE", path)),
    };
    if let Some((key, path)) = output {
        ensure!(
            !path.try_exists()? && !path.is_symlink(),
            "output already exists"
        );
        vars.push((key, path.as_os_str()));
    }
    invoke(binary, &[TRACE], failures, &vars, None)
}

pub(super) fn run(args: &ArgMatches) -> Result<()> {
    let mut path = std::path::absolute(args.get_one::<PathBuf>("path").unwrap())?;
    let failures = failure_dir(env::temp_dir())?;
    let mode = args
        .get_one::<clap::Id>("mode")
        .map_or("", |id| id.as_str());
    let output = if matches!(
        mode,
        "promote"
            | "minimize"
            | "record-trace"
            | "promote-trace"
            | "minimize-trace"
            | "minimize-runner"
    ) {
        std::path::absolute(args.get_one::<PathBuf>(mode).unwrap())?
    } else {
        path.clone()
    };
    if mode.starts_with("promote") {
        ensure!(
            output.extension() == Some(OsStr::new("json")),
            "corpus cases must use a .json extension"
        );
    }
    if mode != "record" {
        ensure!(path.exists(), "input does not exist: {}", path.display());
    }
    if mode.ends_with("trace") {
        ensure!(
            path.is_file() || (mode == "trace" && path.is_dir()),
            "expected a trace JSON file"
        );
        let action = match mode {
            "record-trace" => Trace::Record(&output),
            "minimize-trace" => Trace::Minimize(&output),
            "promote-trace" => Trace::Promote(&output),
            "reproduce-trace" => Trace::Reproduce,
            _ => Trace::Replay,
        };
        return trace(&worker::executable(false)?, &failures, &path, action, false);
    }
    if mode.ends_with("runner") {
        if path.is_dir() {
            path.push("runner.json");
        }
        ensure!(path.is_file(), "missing runner input: {}", path.display());
        let mut vars = vec![("CKB_DST_RUNNER_CASE", path.as_os_str())];
        if mode != "runner" {
            let dir = path.parent().unwrap();
            ensure!(
                path.file_name() == Some(OsStr::new("runner.json"))
                    && dir.join("failure.txt").is_file(),
                "missing runner failure: {}",
                dir.display()
            );
            vars.push(("CKB_DST_RUNNER_EXPECT_FAILURE", dir.as_os_str()));
        }
        if mode == "minimize-runner" {
            ensure!(
                !output.try_exists()? && !output.is_symlink(),
                "output already exists"
            );
            vars.push(("CKB_DST_RUNNER_MINIMIZE", output.as_os_str()));
        }
        return invoke(
            &worker::executable(true)?,
            &[RUNNER],
            &failures,
            &vars,
            None,
        );
    }
    if mode.is_empty() {
        return invoke(
            &worker::executable(false)?,
            &["explore::replay_regression_corpus"],
            &failures,
            &[("CKB_DST_REPLAY_ONLY", path.as_os_str())],
            None,
        );
    }
    let mut vars = Vec::new();
    let seed = args.get_one::<u64>("seed").unwrap_or(&7).to_string();
    if let Some(scenario) = args.get_one::<String>("record") {
        vars.push(("CKB_DST_REPLAY_SEED", OsStr::new(&seed)));
        vars.push(("CKB_DST_REPLAY_SCENARIO", OsStr::new(scenario)));
    } else {
        if path.is_dir() {
            path.push("failure.json");
        }
        ensure!(
            path.is_file(),
            "missing session failure: {}",
            path.display()
        );
        vars.push(("CKB_DST_REPRODUCE", path.as_os_str()));
        if mode == "rerun" {
            vars.push(("CKB_DST_RERUN", OsStr::new("1")));
        }
    }
    let key = match mode {
        "record" => "CKB_DST_RECORD_CASE",
        "promote" => "CKB_DST_PROMOTE",
        "minimize" => "CKB_DST_MINIMIZE",
        _ => {
            return invoke(
                &worker::executable(false)?,
                &[SESSION],
                &failures,
                &vars,
                None,
            );
        }
    };
    // Publish complete files without overwriting a concurrent writer.
    ensure!(
        !output.try_exists()? && !output.is_symlink(),
        "refusing to replace {}",
        output.display()
    );
    let parent = output.parent().context("missing output directory")?;
    let tmp = tempfile::tempdir_in(parent)?;
    let saved = tmp.path().join("session.json");
    vars.push((key, saved.as_os_str()));
    invoke(
        &worker::executable(false)?,
        &[SESSION],
        &failures,
        &vars,
        None,
    )?;
    fs::hard_link(saved, &output)?;
    println!("Saved {}", output.display());
    Ok(())
}
