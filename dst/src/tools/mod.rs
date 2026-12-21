//! Command-line tools for the P2P simulation test binaries.
mod guided;
mod replay;
mod report;
mod triage;
mod worker;

use anyhow::{Context, Result, ensure};
use clap::{Arg, ArgMatches, Command, value_parser};
use serde_json::Value;
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process,
};

pub(super) fn dispatch(first: Option<&str>) -> Result<bool> {
    if !matches!(
        first,
        Some(
            "explore"
                | "report"
                | "replay"
                | "sweep"
                | "check-isolation"
                | "help"
                | "--help"
                | "-h"
        )
    ) {
        return Ok(false);
    }
    let matches = Command::new("ckb-dst")
        .after_help(concat!(
            "Node simulations: ckb-dst [seed] [height] [scenario] [sync|relay]\n",
            "Resource tests: ckb-dst --soak|--soak-mixed rounds [seed]"
        ))
        .subcommand(replay::command())
        .subcommand(guided::command())
        .subcommand(report::command())
        .subcommand(
            Command::new("sweep")
                .about("Run batches of Sync and Relay seeds")
                .arg(number("first", "0"))
                .arg(number("count", "128")),
        )
        .subcommand(Command::new("check-isolation").about("Check the node dependency graph"))
        .get_matches();
    match matches.subcommand() {
        Some(("replay", args)) => replay::run(args)?,
        Some(("explore", args)) => guided::run(args)?,
        Some(("report", args)) => report::run(args)?,
        Some(("sweep", args)) => sweep(args)?,
        Some(("check-isolation", _)) => isolation()?,
        _ => unreachable!(),
    }
    Ok(true)
}

fn number(key: &'static str, default: &'static str) -> Arg {
    Arg::new(key)
        .long(key)
        .value_parser(value_parser!(u64))
        .default_value(default)
}

fn failure_dir(default: PathBuf) -> Result<PathBuf> {
    let dir = env::var_os("CKB_DST_FAILURE_DIR")
        .map(PathBuf::from)
        .unwrap_or(default);
    Ok(std::path::absolute(dir)?)
}

// The libtest harness exits successfully even when the filter selects no tests.
fn invoke(
    binary: &Path,
    tests: &[&str],
    failures: &Path,
    settings: &[(&str, &std::ffi::OsStr)],
    log: Option<&Path>,
) -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let mut cmd = process::Command::new(binary);
    for (key, _) in env::vars_os() {
        if key.to_string_lossy().starts_with("CKB_DST_") {
            cmd.env_remove(key);
        }
    }
    for key in ["TMPDIR", "TMP", "TEMP"] {
        cmd.env(key, scratch.path());
    }
    for (key, value) in settings {
        cmd.env(key, value);
    }
    let runner = tests == ["standalone_runner_replays_saved_case"];
    cmd.current_dir(worker::root().join(if runner { "dst" } else { "sync" }))
        .env("CKB_DST_FAILURE_DIR", failures)
        .args(["--exact", "--color", "never", "--test-threads=1"]);
    if log.is_none() {
        cmd.arg("--nocapture");
    }
    for name in tests {
        if runner {
            cmd.arg(name);
        } else {
            cmd.arg(format!("relayer::tests::turmoil::{name}"));
        }
    }
    let output = cmd.output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    print!("{stdout}");
    std::io::stderr().write_all(&output.stderr)?;
    if !output.status.success()
        || !stdout.contains(&format!("test result: ok. {} passed;", tests.len()))
    {
        if let Some(path) = log {
            fs::write(path, [output.stdout, output.stderr].concat())?;
        }
        anyhow::bail!(
            "DST driver {tests:?} failed or did not run ({})",
            output.status
        );
    }
    Ok(())
}

fn sweep(args: &ArgMatches) -> Result<()> {
    let first = args.get_one::<u64>("first").copied().unwrap();
    let count = *args.get_one::<u64>("count").unwrap();
    let last = count
        .checked_sub(1)
        .and_then(|n| first.checked_add(n))
        .context("expected a nonempty range of u64 seeds")?;
    let dir = failure_dir(worker::root().join("target/dst-failures"))?;
    fs::create_dir_all(&dir)?;
    let mut log = fs::File::create(dir.join(format!("sweep-{first}.txt")))?;
    let binary = worker::executable(false)?;
    let mut failed = false;
    for start in (first..=last).step_by(8) {
        let seeds = (start..=last.min(start.saturating_add(7)))
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join(",");
        println!("CKB_DST_SEEDS={seeds}");
        writeln!(log, "started {seeds}")?;
        let path = dir.join(format!("batch-{start}.log"));
        let result = invoke(
            &binary,
            &[
                "explore::seeded_sync_faults",
                "explore::seeded_relay_faults",
            ],
            &dir,
            &[("CKB_DST_SEEDS", seeds.as_ref())],
            Some(&path),
        );
        if let Err(err) = result {
            writeln!(log, "failed {seeds}")?;
            if !fs::read_to_string(path)
                .unwrap_or_default()
                .contains("test result: FAILED")
            {
                return Err(err);
            }
            failed = true;
        } else {
            writeln!(log, "passed {seeds}")?;
        }
    }
    ensure!(!failed, "one or more batches failed");
    Ok(())
}

fn isolation() -> Result<()> {
    for features in [&[][..], &["--features", "with_sentry,with_dns_seeding"]] {
        let out = process::Command::new(env!("CARGO"))
            .current_dir(worker::root())
            .args([
                "tree",
                "--locked",
                "-p",
                "ckb",
                "--edges",
                "normal,build",
                "--prefix",
                "none",
                "--format",
                "{p}|{f}",
            ])
            .args(features)
            .stderr(process::Stdio::inherit())
            .output()?;
        ensure!(out.status.success(), "cargo tree failed");
        for line in String::from_utf8(out.stdout)?.lines() {
            let (package, flags) = line.rsplit_once('|').context("invalid cargo tree output")?;
            let name = package.split_whitespace().next().context("empty package")?;
            let simulation = flags
                .trim_end_matches(" (*)")
                .split(',')
                .any(|s| matches!(s, "simulation" | "turmoil-transport"));
            ensure!(
                !(matches!(name, "ckb-dst" | "turmoil") || name.starts_with("ckb") && simulation),
                "DST dependency in node build {features:?}: {line}"
            );
        }
    }
    Ok(())
}

fn read(path: impl AsRef<Path>) -> Result<Value> {
    let path = path.as_ref();
    serde_json::from_slice(&fs::read(path).with_context(|| format!("reading {}", path.display()))?)
        .with_context(|| format!("parsing {}", path.display()))
}
fn write(path: impl AsRef<Path>, data: &Value) -> Result<()> {
    fs::write(path, serde_json::to_vec_pretty(data)?)?;
    Ok(())
}
