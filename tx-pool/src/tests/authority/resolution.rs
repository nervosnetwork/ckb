use super::*;
use crate::{
    core::entry::{FullReason, Phase, Resolution, Status},
    policy::{ingress, query},
    tests::common::{policy::*, store::*, txs::*},
};

impl<'a> Provider<'a> {
    fn new(store: &'a Store, snapshot: &'a Snapshot) -> Self {
        Self::with_prefetched(store, snapshot, Premises::default(), None)
    }
}
use ckb_types::{
    bytes::Bytes,
    packed::{CellDep, CellEntry, CellOutput},
    prelude::*,
};

fn store_with_chain_cell(
    point: OutPoint,
    cell: CellEntry,
    payload: Option<ckb_types::packed::CellDataEntry>,
) -> (Arc<Store>, Arc<Snapshot>) {
    let (chain, snapshot) = chain_store(Arc::new(ckb_test_chain_utils::always_success_consensus()));
    let write = chain.store().begin_transaction();
    write
        .insert_cells(std::iter::once((point, cell, payload)))
        .unwrap();
    write.commit().unwrap();
    let snapshot = Arc::new(snapshot.refresh(chain.store().get_snapshot()));
    let store = store_with_pipeline_limit(Arc::clone(&snapshot), &config(), 64_000_000);
    (store, snapshot)
}

#[test]
fn pool_cell_materialization_detaches_backing_reuses_cache_and_tracks_spender() {
    // 1. Detaches both empty & non-empty pool cells within exact materialization budget.
    for data in [Bytes::new(), Bytes::from_static(b"pool cell data")] {
        let store = store();
        let parent = ckb_types::core::TransactionBuilder::default()
            .output(CellOutput::default())
            .output_data(data.pack())
            .output(CellOutput::default())
            .output_data(Bytes::from(vec![0x7a; 65_536]).pack())
            .build();
        store.accept_pending(parent.clone());
        let usage = store.owner_usage();
        let point = out(&parent.hash());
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
        assert_eq!(
            (
                &cell.cell_output,
                &cell.out_point,
                cell.transaction_info.is_none(),
                cell.data_bytes
            ),
            (&CellOutput::default(), &point, true, data.len() as u64)
        );
        assert_eq!(
            (
                cell.mem_cell_data.as_ref(),
                cell.mem_cell_data_hash.as_ref()
            ),
            (Some(&data), Some(&CellOutput::calc_data_hash(&data)))
        );
        let producer = parent.data();
        for source in [producer.as_slice(), backing.as_ref()] {
            let range = source.as_ptr() as usize..source.as_ptr() as usize + source.len();
            for ptr in [
                cell.cell_output.as_slice().as_ptr(),
                cell.out_point.as_slice().as_ptr(),
                cell.mem_cell_data.as_ref().unwrap().as_ptr(),
                cell.mem_cell_data_hash
                    .as_ref()
                    .unwrap()
                    .as_slice()
                    .as_ptr(),
            ] {
                assert!(!range.contains(&(ptr as usize)));
            }
        }
        assert!(store.owner_usage() == usage && store.budget.active_is_empty_for_test());
        store.check_premises(store.snapshot().0, &premises).unwrap();
    }

    // 2. Repeated materialization shares one precharged detached cell without extra charge.
    let store = crate::tests::common::store::store();
    let parent = ckb_types::core::TransactionBuilder::default()
        .version(1002u32)
        .output(CellOutput::default())
        .output_data(Bytes::from(vec![0x7a; 4096]).pack())
        .build();
    store.accept_pending(parent.clone());
    let (_, snapshot) = store.snapshot();
    let mut provider = Provider {
        store: &store,
        snapshot: &snapshot,
        prefetched: None,
        observed: RefCell::new(Observed::default()),
        max_bytes: 100_000,
        max_edges: 4,
    };
    let point = out(&parent.hash());
    let CellStatus::Live(first) = provider.materialize(&point, false).unwrap() else {
        panic!()
    };
    provider.max_bytes = provider.observed.borrow().bytes;
    let CellStatus::Live(second) = provider.materialize(&point, true).unwrap() else {
        panic!()
    };
    assert_eq!(
        first.mem_cell_data.as_ref().unwrap().as_ptr(),
        second.mem_cell_data.as_ref().unwrap().as_ptr()
    );
    assert_eq!(
        (
            provider.observed.borrow().cells.len(),
            provider.observed.borrow().bytes
        ),
        (1, provider.max_bytes)
    );

    // 3. Materialization records the current pool spender in premises so deletion invalidates it.
    let store = crate::tests::common::store::store();
    let parent = output_tx(1010);
    let point = out(&parent.hash());
    store.accept_pending(parent);
    let consumer = store.accept_pending(spend(1011, std::slice::from_ref(&point), &[]));
    let (view, snapshot) = store.snapshot();
    let provider = Provider::new(&store, &snapshot);
    assert!(provider.materialize(&point, true).unwrap().is_live());
    let premises = provider.observed.into_inner().premises;
    assert_eq!(
        premises.observed_spender(&OutPointKey::from_out_point(&point)),
        Some(Some(consumer.unpack()))
    );
    delete(&store, store.must_owner(&consumer)).unwrap();
    assert!(matches!(
        store.check_premises(view, &premises),
        Err(Error::Stale)
    ));
}

#[test]
fn chain_cell_upgrade_preserves_lazy_cache_detaches_backing_and_pins_original_snapshot() {
    // 1. Lazy-to-eager upgrade checks exact byte budget and reuses output/header slices.
    let snapshot = chain_snapshot();
    let store = store_with_pipeline_limit(Arc::clone(&snapshot), &config(), 64_000_000);
    let point = ckb_test_chain_utils::create_always_success_out_point();
    let mut provider = Provider::new(&store, &snapshot);
    let CellStatus::Live(lazy) = provider.materialize(&point, false).unwrap() else {
        panic!()
    };
    assert!(lazy.mem_cell_data.is_none() && lazy.data_bytes > 0);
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
            .as_ref()
            .unwrap()
            .mem_cell_data
            .is_none()
    );

    provider.max_bytes = eager_bytes;
    let CellStatus::Live(loaded) = provider.materialize(&point, true).unwrap() else {
        panic!()
    };
    let data = loaded.mem_cell_data.as_ref().unwrap();
    assert_eq!(data, &ckb_test_chain_utils::always_success_cell().1);
    assert_eq!(
        lazy.cell_output.as_slice().as_ptr(),
        loaded.cell_output.as_slice().as_ptr()
    );
    assert_eq!(
        lazy.out_point.as_slice().as_ptr(),
        loaded.out_point.as_slice().as_ptr()
    );
    assert_eq!(
        lazy.transaction_info
            .as_ref()
            .unwrap()
            .block_hash
            .as_slice()
            .as_ptr(),
        loaded
            .transaction_info
            .as_ref()
            .unwrap()
            .block_hash
            .as_slice()
            .as_ptr()
    );
    assert!(
        provider.observed.borrow().bytes == eager_bytes
            && provider.observed.borrow().pool.is_empty()
    );
    for eager in [false, true] {
        let CellStatus::Live(cached) = provider.materialize(&point, eager).unwrap() else {
            panic!()
        };
        assert_eq!(
            cached.mem_cell_data.as_ref().unwrap().as_ptr(),
            data.as_ptr()
        );
    }
    assert_eq!(
        (
            provider.observed.borrow().bytes,
            provider.observed.borrow().cells.len()
        ),
        (eager_bytes, 1)
    );

    // 2. Detaches input & cached snapshot payload backing buffers.
    let (raw_data, raw_hash) = snapshot.get_cell_data(&point).unwrap();
    let expected = snapshot.cell(&point, true);
    let mut backing = vec![0; 65_536];
    let p0 = backing.len();
    backing.extend_from_slice(point.as_slice());
    let d0 = backing.len();
    backing.extend_from_slice(&raw_data);
    let h0 = backing.len();
    backing.extend_from_slice(raw_hash.as_slice());
    let backing = Bytes::from(backing);
    let sliced = OutPoint::new_unchecked(backing.slice(p0..d0));
    snapshot.cache().unwrap().cell_data.lock().put(
        sliced.to_cell_key(),
        (
            backing.slice(d0..h0),
            ckb_types::packed::Byte32::new_unchecked(backing.slice(h0..)),
        ),
    );
    let provider = Provider::new(&store, &snapshot);
    let CellStatus::Live(cell) = provider.materialize(&sliced, true).unwrap() else {
        panic!()
    };
    assert_eq!(CellStatus::live_cell(cell.clone()), expected);
    let range = backing.as_ptr() as usize..backing.as_ptr() as usize + backing.len();
    for buf in [
        cell.out_point.as_slice(),
        cell.mem_cell_data.as_ref().unwrap().as_ref(),
        cell.mem_cell_data_hash.as_ref().unwrap().as_slice(),
    ] {
        assert!(!range.contains(&(buf.as_ptr() as usize)));
    }
    let observed = provider.observed.borrow();
    assert_eq!(
        observed.cells[&OutPointKey::from_out_point(&sliced)]
            .0
            .as_ref()
            .unwrap()
            .out_point
            .as_slice(),
        cell.out_point.as_slice()
    );
    store
        .check_premises(store.snapshot().0, &observed.premises)
        .unwrap();

    // 3. Upgrade uses its original snapshot even after chain deletion.
    let (chain, snapshot) = chain_store(Arc::new(ckb_test_chain_utils::always_success_consensus()));
    let store = store_with_pipeline_limit(Arc::clone(&snapshot), &config(), 64_000_000);
    let provider = Provider::new(&store, &snapshot);
    let CellStatus::Live(mut expected) = provider.cell(&point, false) else {
        panic!()
    };
    assert!(expected.mem_cell_data.is_none());
    let write = chain.store().begin_transaction();
    write.delete_cells(std::iter::once(point.clone())).unwrap();
    write.commit().unwrap();
    assert_eq!(
        snapshot
            .refresh(chain.store().get_snapshot())
            .cell(&point, true),
        CellStatus::Unknown
    );
    let data = ckb_test_chain_utils::always_success_cell().1.clone();
    expected.mem_cell_data_hash = Some(CellOutput::calc_data_hash(&data));
    expected.mem_cell_data = Some(data);
    assert_eq!(provider.cell(&point, true), CellStatus::live_cell(expected));
    assert!(provider.error().is_none() && provider.observed.borrow().cells.len() == 1);
}

#[test]
fn chain_cell_edge_cases_handle_late_producer_metadata_overflow_empty_data_and_dep_group() {
    // 1. Late pool producer invalidates lazy-to-eager chain upgrade as Stale.
    let parent = output_tx(1912);
    let point = out(&parent.hash());
    let cell = CellEntry::new_builder()
        .output(parent.output(0).unwrap())
        .data_size(0u64)
        .build();
    let (store, snapshot) = store_with_chain_cell(point.clone(), cell, None);
    let provider = Provider::new(&store, &snapshot);
    let lazy = provider.materialize(&point, false).unwrap();
    let bytes = provider.observed.borrow().bytes;
    store.accept_pending(parent);
    assert!(matches!(
        provider.materialize(&point, true),
        Err(Error::Stale)
    ));
    let obs = provider.observed.borrow();
    assert_eq!((obs.bytes, obs.cells.len()), (bytes, 1));
    assert_eq!(
        CellStatus::live_cell(
            obs.cells[&OutPointKey::from_out_point(&point)]
                .0
                .as_ref()
                .unwrap()
                .clone()
        ),
        lazy
    );

    // 2. Chain data exceeding metadata data_size fails with Full.
    let point = ckb_test_chain_utils::create_always_success_out_point();
    let (output, data, _) = ckb_test_chain_utils::always_success_cell();
    assert!(data.len() > 1);
    let cell = CellEntry::new_builder()
        .output(output.clone())
        .data_size(1u64)
        .build();
    let payload = ckb_types::packed::CellDataEntry::new_builder()
        .output_data(data.pack())
        .output_data_hash(CellOutput::calc_data_hash(data))
        .build();
    let (store, snapshot) = store_with_chain_cell(point.clone(), cell, Some(payload));
    let provider = Provider::new(&store, &snapshot);
    assert_eq!(provider.cell(&point, true), CellStatus::Unknown);
    assert!(matches!(
        provider.error(),
        Some(Error::Full(FullReason::Other(
            "cell data exceeds materialization metadata"
        )))
    ));
    assert!(provider.observed.borrow().cells.is_empty() && provider.observed.borrow().bytes > 0);

    // 3. Empty chain cell preserves empty data & zero hash and rejects invalid dep_group cleanly.
    let point = out(&tx(1910).hash());
    let cell = CellEntry::new_builder()
        .output(CellOutput::default())
        .data_size(0u64)
        .build();
    let (store, snapshot) = store_with_chain_cell(point.clone(), cell, None);
    let provider = Provider::new(&store, &snapshot);
    let CellStatus::Live(loaded) = provider.cell(&point, true) else {
        panic!()
    };
    assert_eq!(
        (
            loaded.mem_cell_data.as_ref(),
            loaded.mem_cell_data_hash.as_ref()
        ),
        (
            Some(&Bytes::new()),
            Some(&ckb_types::packed::Byte32::zero())
        )
    );
    assert!(
        provider.error().is_none() && provider.cell(&point, false) == CellStatus::live_cell(loaded)
    );

    let dep_tx = ckb_types::core::TransactionBuilder::default()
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
    crate::policy::ingress::non_contextual_verify(snapshot.consensus(), &dep_tx).unwrap();
    let provider = Provider::new(&store, &snapshot);
    assert_eq!(
        provider.resolve_transaction(&dep_tx).unwrap().unwrap_err(),
        OutPointError::InvalidDepGroup(point)
    );
}

#[test]
fn materialization_edge_budget_is_not_hidden_by_unknown_system_cache_or_missing_header() {
    let store = store();
    let (_, snapshot) = store.snapshot();

    // 1. Unknown outpoint cannot mask edge budget exhaustion.
    let mut provider = Provider::new(&store, &snapshot);
    provider.max_edges = 0;
    let unknown = spend_in(1900, &[&tx(1901).hash()]);
    assert!(matches!(
        provider.resolve_transaction(&unknown),
        Err(Error::Full(_))
    ));

    // 2. SYSTEM_CELL cache hit still charges observations and rejects when over edge budget.
    let cached = SYSTEM_CELL.get_or_init(|| {
        let point = out(&tx(1905).hash());
        let dep = CellDep::new_builder().out_point(point.clone()).build();
        std::collections::HashMap::from([(
            dep,
            ResolvedDep::Cell(CellMeta {
                out_point: point,
                ..CellMeta::default()
            }),
        )])
    });
    let sys_tx = ckb_types::core::TransactionBuilder::default()
        .cell_dep(cached.keys().next().unwrap().clone())
        .build();
    let mut provider = Provider::new(&store, &snapshot);
    provider.max_edges = 0;
    let canonical = resolve_transaction(
        sys_tx.clone(),
        &mut HashSet::new(),
        &provider,
        snapshot.as_ref(),
    )
    .unwrap();
    assert!(!canonical.resolved_cell_deps.is_empty() && provider.error().is_none());
    assert!(matches!(
        provider.resolve_transaction(&sys_tx),
        Err(Error::Full(_))
    ));

    // 3. Missing frontier checks edge budget before reporting a header error.
    let mut provider = Provider::new(&store, &snapshot);
    provider.max_edges = 0;
    let header_tx = spend_in(1902, &[&tx(1903).hash()])
        .as_advanced_builder()
        .header_dep(tx(1904).hash())
        .build();
    assert!(matches!(
        provider.finish_missing(&header_tx),
        Err(Error::Full(_))
    ));
}

#[test]
fn observe_resolution_dedupes_pool_owners_and_skips_system_cell_meta_clone() {
    let store = store();
    let absent_tx = spend_in(1920, &[&tx(1921).hash()]);
    let absent_points = prefetch_points(&absent_tx, store.budget.limits.per_job.edges);
    let mut premises = Premises::default();
    assert!(
        store
            .observe_resolution(None, &absent_points, &mut premises)
            .unwrap()
            .pool_owners
            .is_empty()
    );

    let parent = ckb_types::core::TransactionBuilder::default()
        .version(1922u32)
        .output(CellOutput::default())
        .output_data(Bytes::new().pack())
        .output(CellOutput::default())
        .output_data(Bytes::new().pack())
        .build();
    let parent_hash = accept(&store, parent, 100, 10, Status::Pending);
    let child = spend(
        1923,
        &[out(&parent_hash), OutPoint::new(parent_hash.clone(), 1)],
        &[],
    );
    let child_points = prefetch_points(&child, store.budget.limits.per_job.edges);
    let mut child_premises = Premises::default();
    let obs = store
        .observe_resolution(None, &child_points, &mut child_premises)
        .unwrap();
    assert_eq!(obs.pool_owners.len(), 1);
    assert!(
        obs.pool_owners
            .contains_key(&crate::core::entry::hash_key(&parent_hash))
    );

    let (_, snapshot) = store.snapshot();
    let provider = Provider::new(&store, &snapshot);
    let sys_point = out(&tx(1924).hash());
    let sys_cell = CellMeta {
        out_point: sys_point.clone(),
        ..CellMeta::default()
    };
    provider.observe_cached_cell(&sys_cell).unwrap();
    let observed = provider.observed.into_inner();
    let key = OutPointKey::from_out_point(&sys_point);
    assert!(
        observed
            .cells
            .get(&key)
            .is_some_and(|(cell, bytes)| cell.is_none() && *bytes > 0)
    );
    assert!(observed.premises.observed_spender(&key).is_some());
}

#[test]
fn waiting_resolution_remains_rpc_orphan_across_all_proposal_windows() {
    use ckb_proposal_table::ProposalView;

    let (_, base) = chain_store(Arc::new(ckb_test_chain_utils::always_success_consensus()));
    let t = funded_tx(out(&tx(6012).hash()), 19_999_999_000);
    let prop = t.proposal_short_id();
    for props in [
        ProposalView::default(),
        ProposalView::new([prop.clone()], []),
        ProposalView::new([], [prop]),
    ] {
        let s = Store::new(
            snapshot_with(&base, base.tip_header().clone(), props),
            &config(),
        )
        .unwrap();
        let cand = entry(&s, t.clone(), ingress::remote_source(5.into(), 42).unwrap());
        let (_, Resolution::Waiting(keys, premises)) = resolve(&s, &cand, &config(), None).unwrap()
        else {
            panic!()
        };
        s.check_premises(s.snapshot().0, &premises).unwrap();
        insert(&s, cand.with_phase(Phase::Waiting(keys)));
        let info = query::summary(&s, &config()).unwrap();
        assert_eq!(
            (info.pending_size, info.proposed_size, info.orphan_size),
            (0, 0, 1)
        );
        assert!(
            query::detail(&s, &cand.hash(), &config())
                .unwrap()
                .entry_status
                == "unknown"
                && query::transaction_status(&s, &cand.hash()).is_none()
                && query::ids(&s).pending.is_empty()
                && query::ids(&s).proposed.is_empty()
        );
    }
}
