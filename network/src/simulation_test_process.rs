use std::time::Duration;

// Collect child output in files so a full pipe cannot block the watchdog.
pub(crate) fn run_trace_child(
    test_name: &str,
    env_key: &str,
    env_value: &str,
    timeout: Duration,
) -> std::io::Result<std::process::Output> {
    use std::io::{Read, Seek};
    use std::process::{Command, Stdio};
    let mut stdout = tempfile::tempfile()?;
    let mut stderr = tempfile::tempfile()?;
    let mut child = Command::new(std::env::current_exe()?)
        .args(["--exact", test_name, "--nocapture"])
        .env(env_key, env_value)
        .stdout(Stdio::from(stdout.try_clone()?))
        .stderr(Stdio::from(stderr.try_clone()?))
        .spawn()?;
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = child.kill();
                child.wait()?;
                stdout.rewind()?;
                stderr.rewind()?;
                let mut out = Vec::new();
                let mut err = Vec::new();
                stdout.read_to_end(&mut out)?;
                stderr.read_to_end(&mut err)?;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "trace child timed out: {test_name}, {env_key}={env_value}:\n{}\n{}",
                        String::from_utf8_lossy(&out),
                        String::from_utf8_lossy(&err)
                    ),
                ));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        }
    };
    stdout.rewind()?;
    stderr.rewind()?;
    let mut out = Vec::new();
    let mut err = Vec::new();
    stdout.read_to_end(&mut out)?;
    stderr.read_to_end(&mut err)?;
    Ok(std::process::Output {
        status,
        stdout: out,
        stderr: err,
    })
}

#[test]
fn trace_child_watchdog_stops_a_hung_child() {
    const CHILD: &str = "CKB_NETWORK_DST_WATCHDOG_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        use std::io::Write;
        println!("watchdog-child-stdout");
        std::io::stdout().flush().unwrap();
        eprintln!("watchdog-child-ready");
        loop {
            std::thread::park();
        }
    }
    let error = run_trace_child(
        "simulation_test_process::trace_child_watchdog_stops_a_hung_child",
        CHILD,
        "1",
        Duration::from_secs(5),
    )
    .expect_err("hung child must be stopped");
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert!(error.to_string().contains("watchdog-child-ready"));
    assert!(error.to_string().contains("watchdog-child-stdout"));
}
