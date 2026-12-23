use ckb_app_config::DBConfig;
use std::collections::HashMap;

use crate::{Result, RocksDB, Schema};

fn setup_db(prefix: &str, columns: u32) -> RocksDB {
    setup_db_with_check(prefix, columns).unwrap()
}

fn setup_db_with_check(prefix: &str, columns: u32) -> Result<RocksDB> {
    let tmp_dir = tempfile::Builder::new().prefix(prefix).tempdir().unwrap();
    let config = DBConfig {
        path: tmp_dir.as_ref().to_path_buf(),
        ..Default::default()
    };

    RocksDB::open_with_check_columns(&config, columns)
}

#[test]
fn test_set_rocksdb_options() {
    let tmp_dir = tempfile::Builder::new()
        .prefix("test_set_rocksdb_options")
        .tempdir()
        .unwrap();
    let config = DBConfig {
        path: tmp_dir.as_ref().to_path_buf(),
        options: {
            let mut opts = HashMap::new();
            opts.insert("disable_auto_compactions".to_owned(), "true".to_owned());
            opts
        },
        ..Default::default()
    };
    RocksDB::open_with_columns(&config, 2); // no panic
}

#[test]
fn test_set_rocksdb_options_empty() {
    let tmp_dir = tempfile::Builder::new()
        .prefix("test_set_rocksdb_options_empty")
        .tempdir()
        .unwrap();
    let config = DBConfig {
        path: tmp_dir.as_ref().to_path_buf(),
        options: HashMap::new(),
        ..Default::default()
    };
    RocksDB::open_with_columns(&config, 2); // no panic
}

#[test]
#[should_panic]
fn test_panic_on_invalid_rocksdb_options() {
    let tmp_dir = tempfile::Builder::new()
        .prefix("test_panic_on_invalid_rocksdb_options")
        .tempdir()
        .unwrap();
    let config = DBConfig {
        path: tmp_dir.as_ref().to_path_buf(),
        options: {
            let mut opts = HashMap::new();
            opts.insert("letsrock".to_owned(), "true".to_owned());
            opts
        },
        ..Default::default()
    };
    RocksDB::open_with_columns(&config, 2); // panic
}

#[test]
fn bulk_load_open_does_not_create_missing_db() {
    let tmp_dir = tempfile::Builder::new()
        .prefix("bulk_load_open_does_not_create_missing_db")
        .tempdir()
        .unwrap();
    let db_path = tmp_dir.as_ref().join("db");

    assert!(
        RocksDB::prepare_for_bulk_load_open(&db_path, Schema::V1)
            .unwrap()
            .is_none()
    );
    assert!(!db_path.exists());

    let db = RocksDB::create_for_bulk_load_open(&db_path, Schema::V1).unwrap();
    drop(db);
    assert!(db_path.exists());
}

#[test]
fn detect_schema_and_exclusive_migration_open() {
    let tmp_dir = tempfile::Builder::new()
        .prefix("detect_schema_and_exclusive_migration_open")
        .tempdir()
        .unwrap();

    // Missing directory returns None.
    let missing = tmp_dir.as_ref().join("missing");
    assert_eq!(RocksDB::detect_schema(&missing).unwrap(), None);

    // Empty directory (as created by app config mkdir) returns None without mutating it.
    let empty = tmp_dir.as_ref().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    assert_eq!(RocksDB::detect_schema(&empty).unwrap(), None);
    assert!(
        RocksDB::prepare_for_bulk_load_open(&empty, Schema::V1)
            .unwrap()
            .is_none()
    );
    assert!(std::fs::read_dir(&empty).unwrap().next().is_none());

    // V1 and Legacy schemas are detected cleanly from MANIFEST.
    let v1_path = tmp_dir.as_ref().join("v1");
    drop(RocksDB::open_in(&v1_path, Schema::V1));
    assert_eq!(RocksDB::detect_schema(&v1_path).unwrap(), Some(Schema::V1));

    let legacy_path = tmp_dir.as_ref().join("legacy");
    let live_legacy = RocksDB::open_in(&legacy_path, Schema::Legacy);
    assert_eq!(
        RocksDB::detect_schema(&legacy_path).unwrap(),
        Some(Schema::Legacy)
    );

    // Exclusive migration open must fail while another primary RocksDB holds LOCK.
    assert!(RocksDB::open_existing_for_migration(&legacy_path, Schema::Legacy).is_err());
    drop(live_legacy);

    // Once released, exclusive migration open succeeds.
    let locked = RocksDB::open_existing_for_migration(&legacy_path, Schema::Legacy)
        .unwrap()
        .unwrap();
    assert!(RocksDB::open_existing_for_migration(&legacy_path, Schema::Legacy).is_err());
    drop(locked);
}

#[test]
fn detect_schema_rejects_mixed_and_unknown_column_families() {
    use ckb_db_schema::{COLUMN_META, legacy};
    use rocksdb::{DB, Options, ops::OpenCF};

    let dir = tempfile::tempdir().unwrap();
    let mut opts = Options::default();
    opts.create_if_missing(true);
    opts.create_missing_column_families(true);
    for (columns, reason) in [
        (
            vec![legacy::COLUMN_META, COLUMN_META],
            "mixes legacy and V1",
        ),
        (vec!["unknown"], "unrecognized column families"),
    ] {
        let path = dir.path().join(columns[0]);
        drop(DB::open_cf(&opts, &path, columns).unwrap());
        let err = RocksDB::detect_schema(&path).unwrap_err();
        assert!(err.to_string().contains(reason), "{err}");
    }
}

#[test]
fn detect_schema_reports_corrupt_manifest_and_current() {
    let dir = tempfile::tempdir().unwrap();
    drop(RocksDB::open_in(dir.path(), Schema::V1));
    let current = dir.path().join("CURRENT");
    let manifest = dir
        .path()
        .join(std::fs::read_to_string(&current).unwrap().trim_end());
    let mut bytes = std::fs::read(&manifest).unwrap();
    bytes[0] ^= 1; // Break the first record's checksum.
    for (file, damaged) in [(manifest, bytes.as_slice()), (current, b"truncated")] {
        let original = std::fs::read(&file).unwrap();
        std::fs::write(&file, damaged).unwrap();
        let err = RocksDB::detect_schema(dir.path()).unwrap_err();
        assert!(err.to_string().contains("DB corrupted"), "{err}");
        std::fs::write(&file, original).unwrap();
    }
}

#[test]
fn rebuild_options_follow_rocksdb_escaping_and_legacy_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(r"db\part#1");
    let file = dir.path().join("default.db-options");
    let escaped = path
        .to_str()
        .unwrap()
        .replace('\\', "\\\\")
        .replace('#', "\\#");
    let options = format!(
        "[DBOptions]\nwal_dir = {escaped} # local\n[CFOptions \"default\"]\nnum_levels = 4 # too few for L6\n"
    );
    std::fs::write(&file, &options).unwrap();
    RocksDB::check_options_file_wal_dir(&path, &file).unwrap();
    let err = RocksDB::check_options_file_for_sst_rebuild(&path, &file).unwrap_err();
    assert!(err.to_string().contains("num_levels=4"), "{err}");

    // Legacy numeric CF options are replaced before opening the V1 target.
    std::fs::write(&file, format!("{options}[CFOptions \"1\"]\nnum_levels=4\n")).unwrap();
    RocksDB::validate_options_file(&file, Schema::Legacy).unwrap();
    RocksDB::check_options_file_for_sst_rebuild(&path, &file).unwrap();
}

#[test]
fn bulk_load_open_supports_l6_sst_files() {
    use rocksdb::ops::{GetColumnFamilys, GetPropertyCF};

    let tmp_dir = tempfile::Builder::new()
        .prefix("bulk_load_open_supports_l6_sst_files")
        .tempdir()
        .unwrap();
    let db_path = tmp_dir.as_ref().join("legacy");
    {
        let db = RocksDB::open_in(&db_path, Schema::Legacy);
        let txn = db.transaction();
        for i in 0u32..64 {
            txn.put(
                ckb_db_schema::legacy::COLUMN_BLOCK_HEADER,
                &i.to_be_bytes(),
                &[0xAAu8; 128],
            )
            .unwrap();
        }
        txn.commit().unwrap();
        drop(txn);
        db.compact_range(ckb_db_schema::legacy::COLUMN_BLOCK_HEADER, None, None)
            .unwrap();
        let inner = db.inner();
        let cf = inner
            .cf_handle(ckb_db_schema::legacy::COLUMN_BLOCK_HEADER)
            .unwrap();
        let l6_files = inner
            .property_int_value_cf(cf, "rocksdb.num-files-at-level6")
            .unwrap()
            .unwrap_or(0);
        assert!(l6_files > 0, "expected compacted SSTs at L6");
    }

    // Must reopen cleanly with num_levels=7 instead of failing with
    // "db has more levels than options.num_levels".
    let bulk_db = RocksDB::prepare_for_bulk_load_open(&db_path, Schema::Legacy)
        .unwrap()
        .unwrap();
    assert!(
        bulk_db
            .get_pinned(
                ckb_db_schema::legacy::COLUMN_BLOCK_HEADER,
                &0u32.to_be_bytes()
            )
            .unwrap()
            .is_some()
    );
}

#[test]
fn write_and_read() {
    let db = setup_db("write_and_read", 2);

    let txn = db.transaction();
    txn.put("0", &[0, 0], &[0, 0, 0]).unwrap();
    txn.put("1", &[1, 1], &[1, 1, 1]).unwrap();
    txn.put("1", &[2], &[1, 1, 1]).unwrap();
    txn.delete("1", &[2]).unwrap();
    txn.commit().unwrap();

    assert!(vec![0u8, 0, 0].as_slice() == db.get_pinned("0", &[0, 0]).unwrap().unwrap().as_ref());
    assert!(db.get_pinned("0", &[1, 1]).unwrap().is_none());

    assert!(db.get_pinned("1", &[0, 0]).unwrap().is_none());
    assert!(vec![1u8, 1, 1].as_slice() == db.get_pinned("1", &[1, 1]).unwrap().unwrap().as_ref());

    assert!(db.get_pinned("1", &[2]).unwrap().is_none());

    let mut r = HashMap::new();
    let mut callback = |k: &[u8], v: &[u8]| -> Result<()> {
        r.insert(k.to_vec(), v.to_vec());
        Ok(())
    };
    db.full_traverse("1", &mut callback).unwrap();
    assert!(r.len() == 1);
    assert_eq!(r.get(&vec![1, 1]), Some(&vec![1, 1, 1]));
}

#[test]
fn snapshot_isolation() {
    let db = setup_db("snapshot_isolation", 2);
    let snapshot = db.get_snapshot();
    let txn = db.transaction();
    txn.put("0", &[0, 0], &[5, 4, 3, 2]).unwrap();
    txn.put("1", &[1, 1], &[1, 2, 3, 4, 5]).unwrap();
    txn.commit().unwrap();

    assert!(snapshot.get_pinned("0", &[0, 0]).unwrap().is_none());
    assert!(snapshot.get_pinned("1", &[1, 1]).unwrap().is_none());
    let snapshot = db.get_snapshot();
    assert_eq!(
        snapshot.get_pinned("0", &[0, 0]).unwrap().unwrap().as_ref(),
        &[5, 4, 3, 2]
    );
    assert_eq!(
        snapshot.get_pinned("1", &[1, 1]).unwrap().unwrap().as_ref(),
        &[1, 2, 3, 4, 5]
    );
}

#[test]
fn write_and_partial_read() {
    let db = setup_db("write_and_partial_read", 2);

    let txn = db.transaction();
    txn.put("0", &[0, 0], &[5, 4, 3, 2]).unwrap();
    txn.put("1", &[1, 1], &[1, 2, 3, 4, 5]).unwrap();
    txn.commit().unwrap();

    let ret = db.get_pinned("1", &[1, 1]).unwrap().unwrap();

    assert!(vec![2u8, 3, 4].as_slice() == &ret.as_ref()[1..4]);
    assert!(db.get_pinned("1", &[0, 0]).unwrap().is_none());

    let ret = db.get_pinned("0", &[0, 0]).unwrap().unwrap();

    assert!(vec![4u8, 3, 2].as_slice() == &ret.as_ref()[1..4]);
}
