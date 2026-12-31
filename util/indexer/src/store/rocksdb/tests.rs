use super::*;

#[test]
fn put_and_get() {
    let tmp_dir = tempfile::Builder::new()
        .prefix("put_and_get")
        .tempdir()
        .unwrap();
    let store = RocksdbStore::new(
        &RocksdbStore::default_options(),
        tmp_dir.path().to_str().unwrap(),
    );
    let mut batch = store.batch().unwrap();
    batch.put([0, 0], [0, 0, 0]).unwrap();
    batch.put([1, 1], [1, 1, 1]).unwrap();
    batch.commit().unwrap();

    assert_eq!(Some(vec![0, 0, 0]), store.get([0, 0]).unwrap());
    assert_eq!(Some(vec![1, 1, 1]), store.get([1, 1]).unwrap());
    assert_eq!(None, store.get([2, 2]).unwrap());
}

#[test]
fn exists() {
    let tmp_dir = tempfile::Builder::new().prefix("exists").tempdir().unwrap();
    let store = RocksdbStore::new(
        &RocksdbStore::default_options(),
        tmp_dir.path().to_str().unwrap(),
    );
    assert!(!store.exists([0, 0]).unwrap());

    let mut batch = store.batch().unwrap();
    batch.put([0, 0], [0, 0, 0]).unwrap();
    batch.commit().unwrap();

    assert!(store.exists([0, 0]).unwrap());
}

#[test]
fn delete() {
    let tmp_dir = tempfile::Builder::new().prefix("delete").tempdir().unwrap();
    let store = RocksdbStore::new(
        &RocksdbStore::default_options(),
        tmp_dir.path().to_str().unwrap(),
    );
    let mut batch = store.batch().unwrap();
    batch.put([0, 0], [0, 0, 0]).unwrap();
    batch.commit().unwrap();
    assert_eq!(Some(vec![0, 0, 0]), store.get([0, 0]).unwrap());

    let mut batch = store.batch().unwrap();
    batch.delete([0, 0]).unwrap();
    batch.commit().unwrap();
    assert_eq!(None, store.get([0, 0]).unwrap());
}

#[test]
fn iter() {
    let tmp_dir = tempfile::Builder::new().prefix("iter").tempdir().unwrap();
    let store = RocksdbStore::new(
        &RocksdbStore::default_options(),
        tmp_dir.path().to_str().unwrap(),
    );
    let mut batch = store.batch().unwrap();
    batch.put([0, 0, 0], [0, 0, 0]).unwrap();
    batch.put([0, 0, 1], [0, 0, 1]).unwrap();
    batch.put([1, 0, 0], [1, 0, 0]).unwrap();
    batch.put([1, 0, 1], [1, 0, 1]).unwrap();
    batch.put([2, 0, 0, 1], [2, 0, 0, 1]).unwrap();
    batch.put([2, 0, 1, 1], [2, 0, 1, 1]).unwrap();
    batch.put([2, 0, 2, 1], [2, 0, 2, 1]).unwrap();
    batch.commit().unwrap();

    let mut iter = store.iter([0, 0, 1], IteratorDirection::Forward).unwrap();
    assert_eq!(
        Some((vec![0, 0, 1], vec![0, 0, 1])),
        iter.next().map(|i| (i.0.to_vec(), i.1.to_vec()))
    );
    assert_eq!(
        Some((vec![1, 0, 0], vec![1, 0, 0])),
        iter.next().map(|i| (i.0.to_vec(), i.1.to_vec()))
    );

    let mut iter = store.iter([0, 0, 1], IteratorDirection::Reverse).unwrap();
    assert_eq!(
        Some((vec![0, 0, 1], vec![0, 0, 1])),
        iter.next().map(|i| (i.0.to_vec(), i.1.to_vec()))
    );
    assert_eq!(
        Some((vec![0, 0, 0], vec![0, 0, 0])),
        iter.next().map(|i| (i.0.to_vec(), i.1.to_vec()))
    );
    assert!(iter.next().is_none());

    let mut iter = store.iter([2, 0, 1], IteratorDirection::Reverse).unwrap();
    assert_eq!(
        Some((vec![2, 0, 0, 1], vec![2, 0, 0, 1])),
        iter.next().map(|i| (i.0.to_vec(), i.1.to_vec()))
    );
}
