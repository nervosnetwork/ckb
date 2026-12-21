//! Resolve Cargo's exact test executable once per campaign, including custom target directories.
use anyhow::{Context, Result, ensure};
use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

pub fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap()
}

// Launch through PATH from the workspace so rustup applies rust-toolchain.toml
// to Cargo and to rustc subprocesses running in dependency source directories.
pub fn cargo() -> Command {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root());
    cmd
}

fn build(runner: bool) -> Result<PathBuf> {
    let (target, args) = if runner {
        ("runner", &["-p", "ckb-dst", "--test", "runner"][..])
    } else {
        ("ckb_sync", &["-p", "ckb-sync", "--lib"][..])
    };
    let output = cargo()
        .args([
            "test",
            "--locked",
            "--no-run",
            "--message-format=json-render-diagnostics",
        ])
        .args(args)
        .stderr(std::process::Stdio::inherit())
        .output()?;
    ensure!(output.status.success(), "failed to build {target}");
    String::from_utf8(output.stdout)?
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find_map(|item| {
            if item["reason"] == "compiler-artifact"
                && item["target"]["name"] == target
                && item["profile"]["test"] == true
            {
                item["executable"].as_str().map(PathBuf::from)
            } else {
                None
            }
        })
        .with_context(|| format!("no test executable for {target}"))
}

pub fn executable(runner: bool) -> Result<PathBuf> {
    let key = if runner {
        "CKB_DST_RUNNER_BIN"
    } else {
        "CKB_DST_SYNC_BIN"
    };
    match env::var_os(key) {
        Some(path) => Ok(std::path::absolute(path)?),
        None => build(runner),
    }
}
