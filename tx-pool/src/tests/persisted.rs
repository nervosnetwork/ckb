use super::*;
use ckb_types::{
    bytes::Bytes,
    core::{Capacity, DepType, TransactionBuilder, TransactionView},
    packed::{Byte32, CellDep, CellInput, CellOutput, OutPoint, OutPointVec, TransactionVec},
};

impl PersistenceSnapshot {
    pub(crate) fn prepare_replay(self) -> Result<PreparedReplay, AnyError> {
        self.prepare_replay_with_cell_data(|_| None)
    }
}

fn transaction(seed: u8) -> TransactionView {
    TransactionBuilder::default()
        .input(CellInput::new(OutPoint::new(Byte32::new([seed; 32]), 0), 0))
        .build()
}

fn temp_base() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::TempDir::new().expect("temporary persistence directory");
    let base = dir.path().join("tx_pool");
    (dir, base)
}

fn config(base: &Path) -> TxPoolConfig {
    TxPoolConfig {
        persisted_data: base.to_path_buf(),
        // Exercise the internal residency floor for a small serialized pool.
        // Oversized fixtures use sparse files and never allocate their payload.
        max_tx_pool_size: 1,
        ..TxPoolConfig::default()
    }
}

fn write_v1(base: &Path, txs: &[TransactionView]) {
    let vector = TransactionVec::new_builder()
        .extend(txs.iter().map(TransactionView::data))
        .build();
    std::fs::write(versioned_path(base, LEGACY_VERSION), vector.as_slice()).unwrap();
}

fn load_replay_hashes(base: &Path) -> Vec<Byte32> {
    load_persistence_snapshot(&config(base))
        .and_then(PersistenceSnapshot::prepare_replay)
        .unwrap()
        .into_iter()
        .map(|tx| tx.hash())
        .collect()
}

#[test]
fn persistence_v2_roundtrip_preserves_partitions_and_recovery_order() {
    let (_dir, base) = temp_base();
    let (accepted, r1, r2) = (transaction(1), transaction(3), transaction(2));
    write_snapshot(
        &base,
        PersistenceSnapshot::new(vec![accepted.clone()], vec![r1.clone(), r2.clone()]),
    )
    .expect("v2 snapshot writes atomically");
    let loaded = load_persistence_snapshot(&config(&base)).expect("v2 snapshot is readable");
    assert_eq!(loaded.accepted, vec![accepted]);
    assert_eq!(loaded.recovery, vec![r1, r2]);
}

#[test]
fn persistence_v2_rejects_broken_partition_framing_without_loading_v1() {
    let (_dir, base) = temp_base();
    write_v1(&base, &[transaction(9)]);
    let empty = TransactionVec::new_builder().build();
    let mut valid = MAGIC.to_vec();
    valid.extend_from_slice(&u64::try_from(empty.as_slice().len()).unwrap().to_le_bytes());
    valid.extend_from_slice(empty.as_slice());
    valid.extend_from_slice(empty.as_slice());

    let mut wrong_magic = valid.clone();
    wrong_magic[0] = b'X';
    let mut accepted_too_long = valid.clone();
    accepted_too_long[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
    let mut invalid_accepted = MAGIC.to_vec();
    invalid_accepted.extend_from_slice(&1u64.to_le_bytes());
    invalid_accepted.push(0);
    invalid_accepted.extend_from_slice(empty.as_slice());
    let mut invalid_recovery = valid;
    invalid_recovery.pop();

    for bytes in [
        MAGIC[..4].to_vec(),
        MAGIC.to_vec(),
        wrong_magic,
        accepted_too_long,
        invalid_accepted,
        invalid_recovery,
    ] {
        std::fs::write(versioned_path(&base, VERSION), bytes).unwrap();
        assert!(
            load_persistence_snapshot(&config(&base)).is_err(),
            "malformed v2 must not fall back to v1"
        );
    }
}

#[test]
fn persistence_loader_rejects_oversized_file_and_unrepresentable_read_bound() {
    let (_dir, base) = temp_base();
    let cfg = config(&base);
    let max_bytes = persistence_read_bound(&cfg).expect("fixture read bound is representable");
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(versioned_path(&base, VERSION))
        .unwrap();
    file.set_len(u64::try_from(max_bytes).unwrap().saturating_add(1))
        .unwrap();
    assert!(load_persistence_snapshot(&cfg).is_err());

    let mut overflow_cfg = cfg;
    overflow_cfg.max_tx_pool_size = usize::MAX;
    assert!(load_persistence_snapshot(&overflow_cfg).is_err());
}

#[test]
fn successful_v2_write_retires_legacy_migration_input() {
    let (_dir, base) = temp_base();
    let legacy = versioned_path(&base, LEGACY_VERSION);
    let tx = transaction(1);
    write_v1(&base, std::slice::from_ref(&tx));
    let loaded = load_persistence_snapshot(&config(&base)).unwrap();
    assert_eq!(loaded.accepted.len(), 1);
    assert_eq!(loaded.accepted[0].witness_hash(), tx.witness_hash());
    assert!(loaded.recovery.is_empty());

    write_snapshot(&base, PersistenceSnapshot::default()).unwrap();
    assert!(!legacy.exists());
    std::fs::remove_file(versioned_path(&base, VERSION)).unwrap();
    assert!(
        load_persistence_snapshot(&config(&base))
            .unwrap()
            .accepted
            .is_empty()
    );
}

#[test]
fn accepted_partition_wins_a_defensive_recovery_duplicate() {
    let accepted = transaction(5);
    let other_witness = accepted
        .as_advanced_builder()
        .witness(Bytes::from_static(b"other witness").pack())
        .build();
    assert_eq!(accepted.hash(), other_witness.hash());
    assert_ne!(accepted.witness_hash(), other_witness.witness_hash());
    let recovery_only = transaction(6);
    let txs: Vec<_> = PersistenceSnapshot::new(
        vec![accepted.clone()],
        vec![other_witness, recovery_only.clone()],
    )
    .prepare_replay()
    .unwrap()
    .into_iter()
    .collect();
    assert_eq!(txs, vec![accepted, recovery_only]);
}

#[test]
fn persistence_orders_legacy_and_recovery_bodies_without_reordering_accepted() {
    let (_dir, base) = temp_base();
    let parent = transaction(7)
        .as_advanced_builder()
        .output(CellOutput::default())
        .output_data(Bytes::new().pack())
        .build();
    let child = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::new(parent.hash(), 0), 0))
        .build();
    let independent = transaction(8);
    let expected = vec![parent.hash(), child.hash()];

    for legacy in [
        vec![child.clone(), parent.clone()],
        vec![parent.clone(), child.clone(), independent.clone()],
    ] {
        write_v1(&base, &legacy);
        assert_eq!(load_replay_hashes(&base)[..2], expected);
    }
    for snapshot in [
        PersistenceSnapshot::new(
            vec![parent.clone(), child.clone(), independent.clone()],
            Vec::new(),
        ),
        PersistenceSnapshot::new(Vec::new(), vec![child, parent, independent]),
    ] {
        write_snapshot(&base, snapshot).unwrap();
        assert_eq!(load_replay_hashes(&base)[..2], expected);
    }
}

#[test]
fn persistence_replay_orders_dep_group_members_for_all_v1_and_v2_permutations() {
    let (_dir, base) = temp_base();
    let cell_tx = |seed: u8, data: Bytes| {
        transaction(seed)
            .as_advanced_builder()
            .output(
                CellOutput::new_builder()
                    .capacity(Capacity::bytes(100).unwrap())
                    .build(),
            )
            .output_data(data.pack())
            .build()
    };
    let dep_group_reader = |seed: u8, group: &Byte32, indices: &[u32]| {
        let mut b = transaction(seed).as_advanced_builder();
        for &idx in indices {
            b = b.cell_dep(
                CellDep::new_builder()
                    .out_point(OutPoint::new(group.clone(), idx))
                    .dep_type(DepType::DepGroup)
                    .build(),
            );
        }
        b.build()
    };

    let member_m = cell_tx(10, Bytes::new());
    let group_data = OutPointVec::new_builder()
        .push(OutPoint::new(member_m.hash(), 0))
        .build()
        .as_bytes();
    let group_g = cell_tx(11, group_data.clone());
    let reader_r = dep_group_reader(12, &group_g.hash(), &[0]);

    let assert_order = |ordered: &[Byte32], label: &str| {
        assert_eq!(ordered.len(), 3, "{label}");
        let pos = |h: Byte32| ordered.iter().position(|x| *x == h).unwrap();
        let (pg, pm, pr) = (
            pos(group_g.hash()),
            pos(member_m.hash()),
            pos(reader_r.hash()),
        );
        assert!(pg < pr && pm < pr, "{label}: {ordered:?}");
    };

    for perm in [
        [&group_g, &reader_r, &member_m],
        [&reader_r, &group_g, &member_m],
        [&group_g, &member_m, &reader_r],
        [&member_m, &group_g, &reader_r],
        [&member_m, &reader_r, &group_g],
        [&reader_r, &member_m, &group_g],
    ] {
        let items: Vec<_> = perm.into_iter().cloned().collect();
        write_snapshot(&base, PersistenceSnapshot::new(Vec::new(), items.clone())).unwrap();
        assert_order(&load_replay_hashes(&base), "v2");

        let _ = std::fs::remove_file(versioned_path(&base, VERSION));
        write_v1(&base, &items);
        assert_order(&load_replay_hashes(&base), "v1");
    }

    // Confirmed on-chain DepGroup supplied via external_cell_data (both orders).
    let reader_r2 = dep_group_reader(13, &group_g.hash(), &[0]);
    let confirmed_group_point = OutPoint::new(group_g.hash(), 0);
    for recovery in [
        vec![reader_r.clone(), reader_r2.clone(), member_m.clone()],
        vec![member_m.clone(), reader_r.clone(), reader_r2],
    ] {
        let ordered: Vec<_> = PersistenceSnapshot::new(Vec::new(), recovery)
            .prepare_replay_with_cell_data(|p| {
                (*p == confirmed_group_point).then(|| group_data.clone())
            })
            .unwrap()
            .into_iter()
            .map(|tx| tx.hash())
            .collect();
        assert_eq!(ordered.len(), 3);
        assert_eq!(ordered[0], member_m.hash());
    }

    // Corrupt dep-group bytes, out-of-bounds index, and cross-partition duplicates never error.
    let corrupt_group = cell_tx(14, Bytes::from_static(&[0xff, 0x00, 0x01]));
    let bad_reader = dep_group_reader(15, &corrupt_group.hash(), &[0, 99]);
    let prepared: Vec<_> = PersistenceSnapshot::new(
        vec![group_g.clone()],
        vec![
            group_g.clone(),
            bad_reader,
            corrupt_group,
            reader_r,
            member_m,
        ],
    )
    .prepare_replay()
    .unwrap()
    .into_iter()
    .collect();
    assert_eq!(prepared.len(), 5);
    assert_eq!(prepared[0].hash(), group_g.hash());
}
