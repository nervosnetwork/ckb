use super::*;
use std::fs::remove_dir_all;

#[test]
fn temp_path_buf_leak_keeps_directory() {
    let temp = TempPathBuf::new("test", "leak");
    let path = temp.path().to_owned();
    let returned = temp.leak();
    assert_eq!(returned, path);
    assert!(
        path.exists(),
        "leak() should keep the temporary directory alive"
    );
    // Clean up manually since the test intentionally bypassed automatic cleanup.
    remove_dir_all(&path).unwrap();
}

#[test]
fn spec_run_dir_groups_child_nodes_and_disambiguates_duplicates() {
    let spec_dir = TempPathBuf::new_spec_dir("DemoSpec [1/2]").expect("create spec dir");
    let spec_root = spec_dir.path().to_owned();
    assert!(spec_dir.is_owned_root());

    {
        let _guard = SpecRunDirGuard::enter(spec_root.clone());
        let node0 = TempPathBuf::new("DemoSpec", "node0");
        let node0_dup = TempPathBuf::new("DemoSpec", "node0");
        let node1 = TempPathBuf::new("DemoSpec", "node1");

        assert!(!node0.is_owned_root());
        assert_eq!(node0.path(), spec_root.join("node0"));
        assert_eq!(node0_dup.path(), spec_root.join("node0-1"));
        assert_eq!(node1.path(), spec_root.join("node1"));
        assert!(node0.path().is_dir());
        assert!(node0_dup.path().is_dir());
        assert!(node1.path().is_dir());
    }

    // Dropping the spec root removes the grouped directory and all child node dirs.
    drop(spec_dir);
    assert!(!spec_root.exists());
}

#[test]
fn adaptive_poll_interval_caps_at_max() {
    assert_eq!(
        adaptive_poll_interval(0, 10, 100),
        Duration::from_millis(10)
    );
    assert_eq!(
        adaptive_poll_interval(1, 10, 100),
        Duration::from_millis(20)
    );
    assert_eq!(
        adaptive_poll_interval(3, 10, 100),
        Duration::from_millis(80)
    );
    assert_eq!(
        adaptive_poll_interval(4, 10, 100),
        Duration::from_millis(100)
    );
    assert_eq!(
        adaptive_poll_interval(100, 10, 100),
        Duration::from_millis(100)
    );
}

#[test]
fn find_available_port_stays_in_non_ephemeral_band() {
    let mut seen = std::collections::HashSet::new();
    for _ in 0..32 {
        let port = find_available_port();
        assert!(
            (PORT_RANGE_START..PORT_RANGE_START + PORT_RANGE_LEN).contains(&port),
            "allocated port {port} outside safe non-ephemeral band"
        );
        assert!(seen.insert(port), "duplicate port allocated: {port}");
    }
}

#[test]
fn next_candidate_port_preserves_explicit_start_and_wraps_auto_band() {
    let explicit = std::sync::atomic::AtomicU16::new(40_000);
    assert_eq!(next_candidate_port(&explicit, false), 40_000);
    assert_eq!(next_candidate_port(&explicit, false), 40_001);
    assert_eq!(next_candidate_port(&explicit, false), 40_002);

    let auto = std::sync::atomic::AtomicU16::new(PORT_RANGE_END - 1);
    assert_eq!(next_candidate_port(&auto, true), PORT_RANGE_END - 1);
    assert_eq!(next_candidate_port(&auto, true), PORT_RANGE_START);
    assert_eq!(next_candidate_port(&auto, true), PORT_RANGE_START + 1);
}

#[test]
fn run_in_spec_scope_inherits_context_and_forwards_child_panic() {
    use std::io::Write;

    let spec_dir = TempPathBuf::new_spec_dir("SpecScopeUnitTest").expect("create spec dir");
    let spec_root = spec_dir.path().to_owned();
    let runner_log = spec_root.join("runner.log");

    let panic_res = {
        let _dir_guard = SpecRunDirGuard::enter(spec_root.clone());
        let _log_guard = crate::logger::SpecLogGuard::enter(&runner_log);

        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_in_spec_scope(["node0", "node1"], |node_name| {
                assert_eq!(
                    SpecRunDirGuard::current_dir().as_deref(),
                    Some(spec_root.as_path())
                );
                if let Some(sink) = crate::logger::SpecLogGuard::current_sink() {
                    writeln!(sink.lock(), "starting {node_name}").unwrap();
                }
                if node_name == "node1" {
                    panic!("node1 exited during startup");
                }
            });
        }))
    };

    let payload = panic_res.expect_err("scoped child panic should propagate");
    let msg = crate::extract_panic_message(payload.as_ref());
    assert_eq!(
        msg, "node1 exited during startup",
        "should preserve child panic payload instead of generic scoped thread panic"
    );

    let log_content = std::fs::read_to_string(&runner_log).unwrap();
    assert!(log_content.contains("starting node0"));
    assert!(log_content.contains("starting node1"));
}
