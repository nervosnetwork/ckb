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
