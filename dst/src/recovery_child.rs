//! Supervise restart and mined recovery without blocking the child on output.
use anyhow::{Result, bail};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

fn tail(mut file: File) -> std::io::Result<String> {
    let start = file.metadata()?.len().saturating_sub(8192);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub(super) fn run(command: &mut Command, stage: &str, crash_marker: Option<&Path>) -> Result<()> {
    // We poll for the crash checkpoint and deadline without reading either stream.
    let stdout = tempfile::tempfile()?;
    let stderr = tempfile::tempfile()?;
    let mut child = command
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?)
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(20);
    let failure = loop {
        match child.try_wait() {
            Ok(Some(status)) if crash_marker.is_some() => {
                break format!("crash stage exited before termination ({status})");
            }
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => break format!("{stage} failed ({status})"),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error.into());
            }
            Ok(None) => {}
        }
        if crash_marker.is_some_and(Path::exists) {
            child.kill()?;
            child.wait()?;
            return Ok(());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            child.wait()?;
            break format!("{stage} timed out");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    bail!("{failure}: {}\nstdout: {}", tail(stderr)?, tail(stdout)?)
}

#[test]
fn verbose_child_does_not_block_recovery() {
    use std::io::Write;

    const MODE: &str = "CKB_DST_TEST_VERBOSE_CHILD";
    if let Ok(mode) = std::env::var(MODE) {
        let bytes = vec![b'x'; 1024 * 1024];
        std::io::stdout().write_all(&bytes).unwrap();
        println!("end of stdout");
        std::io::stderr().write_all(&bytes).unwrap();
        eprintln!("end of stderr");
        // A panic backtrace can push the markers out of the captured tails.
        if mode == "failure" {
            std::process::exit(1);
        }
        return;
    }

    let run_child = |mode: &str| {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "recovery_child::verbose_child_does_not_block_recovery",
                "--nocapture",
            ])
            .env(MODE, mode);
        run(&mut command, "recovery", None)
    };
    run_child("success").unwrap();
    let error = run_child("failure").unwrap_err().to_string();
    assert!(error.contains("recovery failed"));
    assert!(error.contains("end of stdout"));
    assert!(error.contains("end of stderr"));
    assert!(error.len() < 20 * 1024);
}
