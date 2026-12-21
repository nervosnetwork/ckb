use super::*;
use crate::authority::{
    model::{FullReason, Status},
    tests::common::*,
};
use ckb_types::{
    bytes::Bytes,
    packed::{CellDep, CellOutput},
    prelude::*,
};

#[test]
fn pool_cell_detaches_all_backing_within_its_materialization_limit() {
    for data in [Bytes::new(), Bytes::from_static(b"pool cell data")] {
        let store = store();
        let parent = ckb_types::core::TransactionBuilder::default()
            .output(CellOutput::default())
            .output_data(data.pack())
            .output(CellOutput::default())
            .output_data(Bytes::from(vec![0x7a; 65_536]).pack())
            .build();
        accept(&store, parent.clone(), 1, 1, Status::Pending);
        let usage = store.owner_usage();
        let point = OutPoint::new(parent.hash(), 0);
        let mut backing = vec![0; 4096];
        backing.extend_from_slice(point.as_slice());
        let backing = Bytes::from(backing);
        let point = OutPoint::new_unchecked(backing.slice(4096..));
        let mut premises = Premises::default();
        let limit = CellOutput::default().total_size() + data.len() + 256;
        assert!(matches!(
            store.resolve_pool_cell(&point, limit - 1, &mut premises),
            Err(Error::Full(FullReason::Other("pool cell materialization")))
        ));
        let cell = store
            .resolve_pool_cell(&point, limit, &mut premises)
            .unwrap()
            .unwrap();
        assert_eq!(cell.cell_output, CellOutput::default());
        assert_eq!(cell.out_point, point);
        assert_eq!(cell.transaction_info, None);
        assert_eq!(cell.data_bytes, data.len() as u64);
        assert_eq!(cell.mem_cell_data.as_ref(), Some(&data));
        assert_eq!(
            cell.mem_cell_data_hash,
            Some(CellOutput::calc_data_hash(&data))
        );
        let producer = parent.data();
        for source in [producer.as_slice(), backing.as_ref()] {
            let start = source.as_ptr() as usize;
            let range = start..start + source.len();
            for address in [
                cell.cell_output.as_slice().as_ptr(),
                cell.out_point.as_slice().as_ptr(),
                cell.mem_cell_data.as_ref().unwrap().as_ptr(),
                cell.mem_cell_data_hash
                    .as_ref()
                    .unwrap()
                    .as_slice()
                    .as_ptr(),
            ] {
                assert!(!range.contains(&(address as usize)));
            }
        }
        assert_eq!(store.owner_usage(), usage);
        assert!(store.budget.active_is_empty_for_test());
        store.check_premises(store.snapshot().0, &premises).unwrap();
    }
}

#[test]
fn repeated_materialization_shares_one_precharged_detached_cell() {
    let store = store();
    let parent = ckb_types::core::TransactionBuilder::default()
        .version(1002u32)
        .output(CellOutput::default())
        .output_data(Bytes::from(vec![0x7a; 4096]).pack())
        .build();
    accept(&store, parent.clone(), 1, 1, Status::Pending);
    let (_, snapshot) = store.snapshot();
    let mut provider = Provider {
        store: &store,
        snapshot: &snapshot,
        prefetched: OutPointMap::default(),
        observed: RefCell::new(Observed::default()),
        max_bytes: 100_000,
        max_edges: 4,
    };
    let point = OutPoint::new(parent.hash(), 0);
    let first = provider.materialize(&point, false).unwrap();
    provider.max_bytes = provider.observed.borrow().bytes;
    let second = provider.materialize(&point, true).unwrap();
    let (CellStatus::Live(first), CellStatus::Live(second)) = (first, second) else {
        panic!("accepted output is live")
    };
    assert_eq!(
        first.mem_cell_data.as_ref().unwrap().as_ptr(),
        second.mem_cell_data.as_ref().unwrap().as_ptr()
    );
    assert_eq!(provider.observed.borrow().cells.len(), 1);
    assert_eq!(provider.observed.borrow().bytes, provider.max_bytes);
}

#[test]
fn chain_cell_upgrade_preserves_lazy_cache_until_its_data_fits() {
    let snapshot = chain_snapshot();
    let store = store_with_pipeline_limit(Arc::clone(&snapshot), &config(), 64_000_000);
    let point = ckb_test_chain_utils::create_always_success_out_point();
    let mut provider = Provider::new(&store, &snapshot);
    let CellStatus::Live(lazy) = provider.materialize(&point, false).unwrap() else {
        panic!("genesis cell is live")
    };
    assert!(lazy.mem_cell_data.is_none());
    assert!(lazy.data_bytes > 0);
    let lazy_bytes = provider.observed.borrow().bytes;
    let eager_bytes =
        lazy_bytes + usize::try_from(lazy.data_bytes).unwrap() * MATERIALIZATION_COPY_FACTOR;
    provider.max_bytes = eager_bytes - 1;
    assert!(matches!(
        provider.materialize(&point, true),
        Err(Error::Full(FullReason::Other("active resolved cell bytes")))
    ));
    assert_eq!(provider.observed.borrow().bytes, lazy_bytes);
    assert!(
        provider.observed.borrow().cells[&OutPointKey::from_out_point(&point)]
            .0
            .mem_cell_data
            .is_none()
    );

    provider.max_bytes = eager_bytes;
    let CellStatus::Live(loaded) = provider.materialize(&point, true).unwrap() else {
        panic!("genesis data fits the exact budget")
    };
    let data = loaded.mem_cell_data.as_ref().unwrap();
    assert_eq!(data, &ckb_test_chain_utils::always_success_cell().1);
    for (before, after) in [
        (lazy.cell_output.as_slice(), loaded.cell_output.as_slice()),
        (lazy.out_point.as_slice(), loaded.out_point.as_slice()),
        (
            lazy.transaction_info
                .as_ref()
                .unwrap()
                .block_hash
                .as_slice(),
            loaded
                .transaction_info
                .as_ref()
                .unwrap()
                .block_hash
                .as_slice(),
        ),
    ] {
        assert_eq!(before.as_ptr(), after.as_ptr());
    }
    assert_eq!(provider.observed.borrow().bytes, eager_bytes);
    assert!(provider.observed.borrow().pool.is_empty());
    for eager in [false, true] {
        let CellStatus::Live(cached) = provider.materialize(&point, eager).unwrap() else {
            panic!("cached chain cell remains live")
        };
        assert_eq!(
            cached.mem_cell_data.as_ref().unwrap().as_ptr(),
            data.as_ptr()
        );
    }
    assert_eq!(provider.observed.borrow().bytes, eager_bytes);
    assert_eq!(provider.observed.borrow().cells.len(), 1);
}

#[test]
fn chain_materialization_detaches_input_and_cached_payload_backing() {
    let snapshot = chain_snapshot();
    let store = store_with_pipeline_limit(Arc::clone(&snapshot), &config(), 64_000_000);
    let point = ckb_test_chain_utils::create_always_success_out_point();
    let (data, hash) = snapshot.get_cell_data(&point).unwrap();
    let expected = snapshot.cell(&point, true);
    let mut backing = vec![0; 65_536];
    let point_start = backing.len();
    backing.extend_from_slice(point.as_slice());
    let data_start = backing.len();
    backing.extend_from_slice(&data);
    let hash_start = backing.len();
    backing.extend_from_slice(hash.as_slice());
    let backing = Bytes::from(backing);
    let point = OutPoint::new_unchecked(backing.slice(point_start..data_start));
    snapshot.cache().unwrap().cell_data.lock().put(
        point.to_cell_key(),
        (
            backing.slice(data_start..hash_start),
            ckb_types::packed::Byte32::new_unchecked(backing.slice(hash_start..)),
        ),
    );

    let provider = Provider::new(&store, &snapshot);
    let CellStatus::Live(cell) = provider.materialize(&point, true).unwrap() else {
        panic!("chain cell with cached data is live")
    };
    assert_eq!(CellStatus::live_cell(cell.clone()), expected);
    let start = backing.as_ptr() as usize;
    let range = start..start + backing.len();
    for retained in [
        cell.out_point.as_slice(),
        cell.mem_cell_data.as_ref().unwrap().as_ref(),
        cell.mem_cell_data_hash.as_ref().unwrap().as_slice(),
    ] {
        assert!(!range.contains(&(retained.as_ptr() as usize)));
    }
    let observed = provider.observed.borrow();
    let key = OutPointKey::from_out_point(&point);
    assert!(observed.cells.contains_key(&key));
    assert_eq!(
        observed.cells[&key].0.out_point.as_slice(),
        cell.out_point.as_slice()
    );
    store
        .check_premises(store.snapshot().0, &observed.premises)
        .unwrap();
}

#[test]
fn chain_cell_upgrade_rejects_a_late_pool_producer() {
    let (chain, snapshot) = chain_store(Arc::new(ckb_test_chain_utils::always_success_consensus()));
    let parent = output_tx(1912);
    let point = OutPoint::new(parent.hash(), 0);
    let cell = ckb_types::packed::CellEntry::new_builder()
        .output(parent.output(0).unwrap())
        .data_size(0u64)
        .build();
    let transaction = chain.store().begin_transaction();
    transaction
        .insert_cells(std::iter::once((point.clone(), cell, None)))
        .unwrap();
    transaction.commit().unwrap();
    let snapshot = Arc::new(snapshot.refresh(chain.store().get_snapshot()));
    let store = store_with_pipeline_limit(Arc::clone(&snapshot), &config(), 64_000_000);
    let provider = Provider::new(&store, &snapshot);
    let lazy = provider.materialize(&point, false).unwrap();
    let bytes = provider.observed.borrow().bytes;

    // A cached snapshot cell does not authorize changing the original
    // absent-producer observation during its lazy-to-eager upgrade.
    accept(&store, parent, 1, 1, Status::Pending);
    assert!(matches!(
        provider.materialize(&point, true),
        Err(Error::Stale)
    ));
    let observed = provider.observed.borrow();
    assert_eq!(observed.bytes, bytes);
    assert_eq!(observed.cells.len(), 1);
    assert_eq!(
        CellStatus::live_cell(
            observed.cells[&OutPointKey::from_out_point(&point)]
                .0
                .clone()
        ),
        lazy
    );
}

#[test]
fn chain_data_cannot_exceed_the_metadata_used_for_its_charge() {
    let (chain, snapshot) = chain_store(Arc::new(ckb_test_chain_utils::always_success_consensus()));
    let point = ckb_test_chain_utils::create_always_success_out_point();
    let (output, data, _) = ckb_test_chain_utils::always_success_cell();
    assert!(data.len() > 1);
    // Chain metadata and data come from separate columns; unlike pool
    // cells, their consistency is not established by one in-memory builder.
    let cell = ckb_types::packed::CellEntry::new_builder()
        .output(output.clone())
        .data_size(1u64)
        .build();
    let payload = ckb_types::packed::CellDataEntry::new_builder()
        .output_data(data.pack())
        .output_data_hash(CellOutput::calc_data_hash(data))
        .build();
    let transaction = chain.store().begin_transaction();
    transaction
        .insert_cells(std::iter::once((point.clone(), cell, Some(payload))))
        .unwrap();
    transaction.commit().unwrap();
    let snapshot = Arc::new(snapshot.refresh(chain.store().get_snapshot()));
    let store = store_with_pipeline_limit(Arc::clone(&snapshot), &config(), 64_000_000);
    let provider = Provider::new(&store, &snapshot);
    assert_eq!(provider.cell(&point, true), CellStatus::Unknown);
    assert!(matches!(
        provider.error(),
        Some(Error::Full(FullReason::Other(
            "cell data exceeds materialization metadata"
        )))
    ));
    assert!(provider.observed.borrow().cells.is_empty());
    assert!(provider.observed.borrow().bytes > 0);
}

#[test]
fn chain_eager_loading_preserves_empty_data_and_its_hash() {
    let (chain, snapshot) = chain_store(Arc::new(ckb_test_chain_utils::always_success_consensus()));
    let point = OutPoint::new(tx(1910).hash(), 0);
    let cell = ckb_types::packed::CellEntry::new_builder()
        .output(CellOutput::default())
        .data_size(0u64)
        .build();
    let transaction = chain.store().begin_transaction();
    // None writes an empty data record, distinct from a missing record.
    transaction
        .insert_cells(std::iter::once((point.clone(), cell, None)))
        .unwrap();
    transaction.commit().unwrap();
    let snapshot = Arc::new(snapshot.refresh(chain.store().get_snapshot()));
    let store = store_with_pipeline_limit(Arc::clone(&snapshot), &config(), 64_000_000);
    let provider = Provider::new(&store, &snapshot);
    let CellStatus::Live(loaded) = provider.cell(&point, true) else {
        panic!("empty chain cell is live")
    };
    assert_eq!(loaded.mem_cell_data, Some(Bytes::new()));
    assert_eq!(
        loaded.mem_cell_data_hash,
        Some(ckb_types::packed::Byte32::zero())
    );
    assert!(provider.error().is_none());
    assert_eq!(provider.cell(&point, false), CellStatus::live_cell(loaded));
}

#[test]
fn chain_cell_upgrade_uses_its_original_snapshot_after_deletion() {
    let (chain, snapshot) = chain_store(Arc::new(ckb_test_chain_utils::always_success_consensus()));
    let point = ckb_test_chain_utils::create_always_success_out_point();
    let store = store_with_pipeline_limit(Arc::clone(&snapshot), &config(), 64_000_000);
    let provider = Provider::new(&store, &snapshot);
    let CellStatus::Live(mut expected) = provider.cell(&point, false) else {
        panic!("genesis cell is live")
    };
    assert!(expected.mem_cell_data.is_none());

    let transaction = chain.store().begin_transaction();
    transaction
        .delete_cells(std::iter::once(point.clone()))
        .unwrap();
    transaction.commit().unwrap();
    let current = snapshot.refresh(chain.store().get_snapshot());
    assert_eq!(current.cell(&point, true), CellStatus::Unknown);

    let data = ckb_test_chain_utils::always_success_cell().1.clone();
    expected.mem_cell_data_hash = Some(CellOutput::calc_data_hash(&data));
    expected.mem_cell_data = Some(data);
    assert_eq!(provider.cell(&point, true), CellStatus::live_cell(expected));
    assert!(provider.error().is_none());
    assert_eq!(provider.observed.borrow().cells.len(), 1);
}

#[test]
fn empty_chain_input_used_as_dep_group_is_rejected_without_panicking() {
    let (chain, snapshot) = chain_store(Arc::new(ckb_test_chain_utils::always_success_consensus()));
    let point = OutPoint::new(tx(1911).hash(), 0);
    let cell = ckb_types::packed::CellEntry::new_builder()
        .output(CellOutput::default())
        .data_size(0u64)
        .build();
    let transaction = chain.store().begin_transaction();
    transaction
        .insert_cells(std::iter::once((point.clone(), cell, None)))
        .unwrap();
    transaction.commit().unwrap();
    let snapshot = Arc::new(snapshot.refresh(chain.store().get_snapshot()));
    let store = store_with_pipeline_limit(Arc::clone(&snapshot), &config(), 64_000_000);
    let provider = Provider::new(&store, &snapshot);
    let transaction = ckb_types::core::TransactionBuilder::default()
        .input(ckb_types::packed::CellInput::new(point.clone(), 0))
        .output(CellOutput::default())
        .output_data(Bytes::new().pack())
        .cell_dep(
            CellDep::new_builder()
                .out_point(point.clone())
                .dep_type(DepType::DepGroup)
                .build(),
        )
        .build();

    crate::verification::non_contextual_verify(snapshot.consensus(), &transaction).unwrap();
    assert_eq!(
        provider
            .resolve_transaction(&transaction)
            .unwrap()
            .unwrap_err(),
        OutPointError::InvalidDepGroup(point)
    );
}

#[test]
fn materialization_keeps_current_spender_in_original_reads() {
    let store = store();
    let parent = output_tx(1010);
    let point = OutPoint::new(parent.hash(), 0);
    accept(&store, parent, 1, 1, Status::Pending);
    let consumer = accept(
        &store,
        spend(1011, std::slice::from_ref(&point), &[]),
        1,
        1,
        Status::Pending,
    );
    let (view, snapshot) = store.snapshot();
    let provider = Provider {
        store: &store,
        snapshot: &snapshot,
        prefetched: OutPointMap::default(),
        observed: RefCell::new(Observed::default()),
        max_bytes: 100_000,
        max_edges: 4,
    };
    assert!(provider.materialize(&point, true).unwrap().is_live());
    let premises = provider.observed.into_inner().premises;
    assert_eq!(
        premises.spenders.get(&OutPointKey::from_out_point(&point)),
        Some(&Some(consumer.unpack()))
    );
    let before = store.point(&consumer).1.unwrap();
    delete(&store, before).unwrap();
    assert!(matches!(
        store.check_premises(view, &premises),
        Err(Error::Stale)
    ));
}

#[test]
fn canonical_unknown_cannot_hide_materialization_capacity() {
    let store = store();
    let (_, snapshot) = store.snapshot();
    let mut provider = Provider::new(&store, &snapshot);
    provider.max_edges = 0;
    let transaction = spend(1900, &[OutPoint::new(tx(1901).hash(), 0)], &[]);
    assert!(matches!(
        provider.resolve_transaction(&transaction),
        Err(Error::Full(_))
    ));
}

#[test]
fn successful_system_cache_resolution_checks_its_added_observations() {
    let store = store();
    let (_, snapshot) = store.snapshot();
    let cached = SYSTEM_CELL.get_or_init(|| {
        let point = OutPoint::new(tx(1905).hash(), 0);
        let dep = CellDep::new_builder().out_point(point.clone()).build();
        std::collections::HashMap::from([(
            dep,
            ResolvedDep::Cell(CellMeta {
                out_point: point,
                ..CellMeta::default()
            }),
        )])
    });
    let transaction = ckb_types::core::TransactionBuilder::default()
        .cell_dep(cached.keys().next().unwrap().clone())
        .build();
    let mut provider = Provider::new(&store, &snapshot);
    provider.max_edges = 0;
    let canonical = resolve_transaction(
        transaction.clone(),
        &mut HashSet::<OutPoint>::new(),
        &provider,
        snapshot.as_ref(),
    )
    .unwrap();
    assert!(!canonical.resolved_cell_deps.is_empty());
    assert!(
        provider.error().is_none(),
        "canonical cache bypassed the provider"
    );
    assert!(matches!(
        provider.resolve_transaction(&transaction),
        Err(Error::Full(_))
    ));
}

#[test]
fn missing_frontier_cannot_hide_materialization_capacity_behind_a_header_error() {
    let store = store();
    let (_, snapshot) = store.snapshot();
    let mut provider = Provider::new(&store, &snapshot);
    provider.max_edges = 0;
    let transaction = spend(1902, &[OutPoint::new(tx(1903).hash(), 0)], &[])
        .as_advanced_builder()
        .header_dep(tx(1904).hash())
        .build();
    assert!(matches!(
        provider.finish_missing(&transaction),
        Err(Error::Full(_))
    ));
}
