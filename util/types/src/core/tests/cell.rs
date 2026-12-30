use ckb_error::assert_error_eq;
use std::collections::{HashMap, HashSet};

use crate::{
    bytes::Bytes,
    core::{
        BlockBuilder, BlockView, Capacity, DepType, EpochNumberWithFraction, TransactionBuilder,
        TransactionInfo, TransactionView, capacity_bytes,
        cell::{
            BlockCellProvider, CellMeta, CellProvider, CellStatus, HeaderChecker,
            resolve_block_transactions, resolve_transaction,
        },
        error::OutPointError,
    },
    h256,
    packed::{self, Byte32, CellDep, CellInput, CellOutput, OutPoint},
    prelude::*,
};

#[derive(Default)]
pub struct BlockHeadersChecker {
    attached_indices: HashSet<Byte32>,
    detached_indices: HashSet<Byte32>,
}

impl BlockHeadersChecker {
    pub fn push_attached(&mut self, block_hash: Byte32) {
        self.attached_indices.insert(block_hash);
    }
}

impl HeaderChecker for BlockHeadersChecker {
    fn check_valid(&self, block_hash: &Byte32) -> Result<(), OutPointError> {
        if !self.detached_indices.contains(block_hash) && self.attached_indices.contains(block_hash)
        {
            Ok(())
        } else {
            Err(OutPointError::InvalidHeader(block_hash.clone()))
        }
    }
}

#[derive(Default)]
struct CellMemoryDb {
    cells: HashMap<OutPoint, Option<CellMeta>>,
}
impl CellProvider for CellMemoryDb {
    fn cell(&self, o: &OutPoint, _eager_load: bool) -> CellStatus {
        match self.cells.get(o) {
            Some(Some(cell_meta)) => CellStatus::live_cell(cell_meta.clone()),
            Some(&None) => CellStatus::Dead,
            None => CellStatus::Unknown,
        }
    }
}

fn generate_dummy_cell_meta_with_info(out_point: OutPoint, data: Bytes) -> CellMeta {
    let cell_output = CellOutput::new_builder()
        .capacity(capacity_bytes!(2))
        .build();
    let data_hash = CellOutput::calc_data_hash(&data);
    CellMeta {
        transaction_info: Some(TransactionInfo {
            block_number: 1,
            block_epoch: EpochNumberWithFraction::new(1, 1, 10),
            block_hash: Byte32::zero(),
            index: 1,
        }),
        cell_output,
        out_point,
        data_bytes: data.len() as u64,
        mem_cell_data: Some(data),
        mem_cell_data_hash: Some(data_hash),
    }
}

fn generate_dummy_cell_meta_with_out_point(out_point: OutPoint) -> CellMeta {
    generate_dummy_cell_meta_with_info(out_point, Bytes::default())
}

fn generate_dummy_cell_meta_with_data(data: Bytes) -> CellMeta {
    generate_dummy_cell_meta_with_info(OutPoint::new(Default::default(), 0), data)
}

fn generate_dummy_cell_meta() -> CellMeta {
    generate_dummy_cell_meta_with_data(Bytes::default())
}

fn generate_block(txs: Vec<TransactionView>) -> BlockView {
    BlockBuilder::default().transactions(txs).build()
}

#[test]
fn cell_provider_trait_works() {
    let mut db = CellMemoryDb::default();

    let p1 = OutPoint::new(Byte32::zero(), 1);
    let p2 = OutPoint::new(Byte32::zero(), 2);
    let p3 = OutPoint::new(Byte32::zero(), 3);
    let o = generate_dummy_cell_meta();

    db.cells.insert(p1.clone(), Some(o.clone()));
    db.cells.insert(p2.clone(), None);

    assert_eq!(CellStatus::Live(o), db.cell(&p1, false));
    assert_eq!(CellStatus::Dead, db.cell(&p2, false));
    assert_eq!(CellStatus::Unknown, db.cell(&p3, false));
}

#[test]
fn resolve_transaction_should_resolve_dep_group() {
    let mut cell_provider = CellMemoryDb::default();
    let header_checker = BlockHeadersChecker::default();

    let op_dep = OutPoint::new(Byte32::zero(), 72);
    let op_1 = OutPoint::new(h256!("0x13").into(), 1);
    let op_2 = OutPoint::new(h256!("0x23").into(), 2);
    let op_3 = OutPoint::new(h256!("0x33").into(), 3);

    for op in &[&op_1, &op_2, &op_3] {
        cell_provider.cells.insert(
            (*op).clone(),
            Some(generate_dummy_cell_meta_with_out_point((*op).clone())),
        );
    }
    let cell_data =
        Into::<packed::OutPointVec>::into(vec![op_1.clone(), op_2.clone(), op_3.clone()])
            .as_bytes();
    let dep_group_cell = generate_dummy_cell_meta_with_data(cell_data);
    cell_provider
        .cells
        .insert(op_dep.clone(), Some(dep_group_cell));

    let dep = CellDep::new_builder()
        .out_point(op_dep)
        .dep_type(DepType::DepGroup)
        .build();

    let transaction = TransactionBuilder::default().cell_dep(dep).build();
    let mut seen_inputs = HashSet::new();
    let result = resolve_transaction(
        transaction,
        &mut seen_inputs,
        &cell_provider,
        &header_checker,
    )
    .unwrap();

    assert_eq!(result.resolved_cell_deps.len(), 3);
    assert_eq!(result.resolved_cell_deps[0].out_point, op_1);
    assert_eq!(result.resolved_cell_deps[1].out_point, op_2);
    assert_eq!(result.resolved_cell_deps[2].out_point, op_3);
}

#[test]
fn resolve_transaction_resolve_dep_group_failed_because_invalid_data() {
    let mut cell_provider = CellMemoryDb::default();
    let header_checker = BlockHeadersChecker::default();

    let op_dep = OutPoint::new(Byte32::zero(), 72);
    let cell_data = Bytes::from("this is invalid data");
    let dep_group_cell = generate_dummy_cell_meta_with_data(cell_data);
    cell_provider
        .cells
        .insert(op_dep.clone(), Some(dep_group_cell));

    let dep = CellDep::new_builder()
        .out_point(op_dep.clone())
        .dep_type(DepType::DepGroup)
        .build();

    let transaction = TransactionBuilder::default().cell_dep(dep).build();
    let mut seen_inputs = HashSet::new();
    let result = resolve_transaction(
        transaction,
        &mut seen_inputs,
        &cell_provider,
        &header_checker,
    );
    assert_error_eq!(result.unwrap_err(), OutPointError::InvalidDepGroup(op_dep));
}

#[test]
fn resolve_transaction_resolve_dep_group_failed_because_unknown_sub_cell() {
    let mut cell_provider = CellMemoryDb::default();
    let header_checker = BlockHeadersChecker::default();

    let op_unknown = OutPoint::new(h256!("0x45").into(), 5);
    let op_dep = OutPoint::new(Byte32::zero(), 72);
    let cell_data = Into::<packed::OutPointVec>::into(vec![op_unknown.clone()]).as_bytes();
    let dep_group_cell = generate_dummy_cell_meta_with_data(cell_data);
    cell_provider
        .cells
        .insert(op_dep.clone(), Some(dep_group_cell));

    let dep = CellDep::new_builder()
        .out_point(op_dep)
        .dep_type(DepType::DepGroup)
        .build();

    let transaction = TransactionBuilder::default().cell_dep(dep).build();
    let mut seen_inputs = HashSet::new();
    let result = resolve_transaction(
        transaction,
        &mut seen_inputs,
        &cell_provider,
        &header_checker,
    );
    assert_error_eq!(result.unwrap_err(), OutPointError::Unknown(op_unknown),);
}

#[test]
fn resolve_transaction_test_header_deps_all_ok() {
    let cell_provider = CellMemoryDb::default();
    let mut header_checker = BlockHeadersChecker::default();

    let block_hash1 = h256!("0x1111");
    let block_hash2 = h256!("0x2222");

    header_checker.push_attached((&block_hash1).into());
    header_checker.push_attached((&block_hash2).into());

    let transaction = TransactionBuilder::default()
        .header_dep(block_hash1)
        .header_dep(block_hash2)
        .build();

    let mut seen_inputs = HashSet::new();
    let result = resolve_transaction(
        transaction,
        &mut seen_inputs,
        &cell_provider,
        &header_checker,
    );

    assert!(result.is_ok());
}

#[test]
fn resolve_transaction_should_test_have_invalid_header_dep() {
    let cell_provider = CellMemoryDb::default();
    let mut header_checker = BlockHeadersChecker::default();

    let main_chain_block_hash: Byte32 = h256!("0xaabbcc").into();
    let invalid_block_hash: Byte32 = h256!("0x3344").into();

    header_checker.push_attached(main_chain_block_hash.clone());

    let transaction = TransactionBuilder::default()
        .header_dep(main_chain_block_hash)
        .header_dep(invalid_block_hash.clone())
        .build();

    let mut seen_inputs = HashSet::new();
    let result = resolve_transaction(
        transaction,
        &mut seen_inputs,
        &cell_provider,
        &header_checker,
    );

    assert_error_eq!(
        result.unwrap_err(),
        OutPointError::InvalidHeader(invalid_block_hash),
    );
}

#[test]
fn resolve_transaction_should_reject_incorrect_order_txs() {
    let out_point = OutPoint::new(h256!("0x2").into(), 3);

    let tx1 = TransactionBuilder::default()
        .input(CellInput::new(out_point, 0))
        .output(
            CellOutput::new_builder()
                .capacity(capacity_bytes!(2))
                .build(),
        )
        .output_data(packed::Bytes::default())
        .build();

    let tx2 = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::new(tx1.hash(), 0), 0))
        .build();

    let dep = CellDep::new_builder()
        .out_point(OutPoint::new(tx1.hash(), 0))
        .build();
    let tx3 = TransactionBuilder::default().cell_dep(dep).build();

    // tx1 <- tx2
    // ok
    {
        let block = generate_block(vec![tx1.clone(), tx2.clone()]);
        let provider = BlockCellProvider::new(&block);
        assert!(provider.is_ok());
    }

    // tx1 -> tx2
    // resolve err
    {
        let block = generate_block(vec![tx2, tx1.clone()]);
        let provider = BlockCellProvider::new(&block);

        assert_error_eq!(
            provider.err().unwrap(),
            OutPointError::OutOfOrder(OutPoint::new(tx1.hash(), 0)),
        );
    }

    // tx1 <- tx3
    // ok
    {
        let block = generate_block(vec![tx1.clone(), tx3.clone()]);
        let provider = BlockCellProvider::new(&block);

        assert!(provider.is_ok());
    }

    // tx1 -> tx3
    // resolve err
    {
        let block = generate_block(vec![tx3, tx1.clone()]);
        let provider = BlockCellProvider::new(&block);

        assert_error_eq!(
            provider.err().unwrap(),
            OutPointError::OutOfOrder(OutPoint::new(tx1.hash(), 0)),
        );
    }
}

#[test]
fn block_cell_provider_reports_the_first_forward_dep_before_an_input() {
    let producer = TransactionBuilder::default().build();
    let dep = OutPoint::new(producer.hash(), 7);
    let consumer = TransactionBuilder::default()
        .cell_dep(CellDep::new_builder().out_point(dep.clone()).build())
        .input(CellInput::new(OutPoint::new(producer.hash(), 2), 0))
        .build();
    let block = generate_block(vec![consumer, producer]);
    assert_error_eq!(
        BlockCellProvider::new(&block).err().unwrap(),
        OutPointError::OutOfOrder(dep),
    );
}

#[test]
fn block_cell_provider_only_indexes_transactions_with_both_cached_hashes() {
    let producer = TransactionBuilder::default()
        .output(CellOutput::default())
        .output_data(Bytes::new())
        .build();
    let point = OutPoint::new(producer.hash(), 0);
    let consumer = TransactionBuilder::default()
        .input(CellInput::new(point.clone(), 0))
        .build();
    let block = generate_block(vec![consumer, producer]);
    let short = packed::Block::block_into_view_internal(
        block.data(),
        block.tx_hashes().to_vec(),
        block.tx_witness_hashes()[..1].to_vec(),
    );
    assert_eq!(short.transactions_iter().len(), 1);
    let provider = BlockCellProvider::new(&short).unwrap();
    assert!(matches!(provider.cell(&point, false), CellStatus::Unknown));
}

#[test]
fn block_resolution_shares_reads_but_rechecks_spends_and_headers() {
    struct Parent {
        cell: CellMeta,
        reads: std::cell::Cell<usize>,
    }

    impl CellProvider for Parent {
        fn cell(&self, point: &OutPoint, eager: bool) -> CellStatus {
            assert_eq!(point, &self.cell.out_point);
            assert!(!eager);
            self.reads.set(self.reads.get() + 1);
            CellStatus::Live(self.cell.clone())
        }
    }

    let point = OutPoint::new(h256!("0x42").into(), 0);
    let parent = Parent {
        cell: generate_dummy_cell_meta_with_out_point(point.clone()),
        reads: Default::default(),
    };
    let dep = CellDep::new_builder().out_point(point.clone()).build();
    let read = TransactionBuilder::default().cell_dep(dep);
    let spend = read.clone().input(CellInput::new(point.clone(), 0)).build();
    let headers = BlockHeadersChecker::default();
    let block = generate_block(vec![read.clone().build(), spend.clone()]);
    let resolved = resolve_block_transactions(&block, &parent, &headers).unwrap();
    assert_eq!(parent.reads.get(), 1);
    let expected = std::slice::from_ref(&parent.cell);
    assert_eq!(resolved[0].resolved_cell_deps, expected);
    assert_eq!(resolved[1].resolved_inputs, expected);
    assert_eq!(resolved[1].resolved_cell_deps, expected);

    // An input can also be this transaction's first use of a dependency.
    let block = generate_block(vec![spend.clone()]);
    let resolved = resolve_block_transactions(&block, &parent, &headers).unwrap();
    assert_eq!(resolved[0].resolved_inputs, expected);
    assert_eq!(resolved[0].resolved_cell_deps, expected);
    assert_eq!(parent.reads.get(), 2);

    let missing = Byte32::zero();
    let invalid = read.clone().header_dep(missing.clone()).build();
    let block = generate_block(vec![read.clone().build(), invalid.clone()]);
    assert_error_eq!(
        resolve_block_transactions(&block, &parent, &headers).unwrap_err(),
        OutPointError::InvalidHeader(missing),
    );
    let block = generate_block(vec![read.build(), spend, invalid]);
    assert_error_eq!(
        resolve_block_transactions(&block, &parent, &headers).unwrap_err(),
        OutPointError::Dead(point),
    );
    assert_eq!(parent.reads.get(), 4);
}

#[test]
fn block_resolution_keeps_shared_dependencies_across_many_inputs() {
    struct Parent {
        shared: OutPoint,
        reads: std::cell::Cell<usize>,
    }

    impl CellProvider for Parent {
        fn cell(&self, point: &OutPoint, _: bool) -> CellStatus {
            if point == &self.shared {
                self.reads.set(self.reads.get() + 1);
            }
            CellStatus::Live(generate_dummy_cell_meta_with_out_point(point.clone()))
        }
    }

    let parent = Parent {
        shared: OutPoint::new(h256!("0x42").into(), 0),
        reads: Default::default(),
    };
    let dep = CellDep::new_builder()
        .out_point(parent.shared.clone())
        .build();
    let txs = (0..1500).map(|i| {
        let inputs = (0..3).map(|j| {
            let point = OutPoint::new(h256!("0x43").into(), i * 3 + j);
            CellInput::new(point, 0)
        });
        TransactionBuilder::default()
            .inputs(inputs)
            .cell_dep(dep.clone())
            .build()
    });
    let block = BlockBuilder::default().transactions(txs).build();
    let resolved =
        resolve_block_transactions(&block, &parent, &BlockHeadersChecker::default()).unwrap();
    assert_eq!(resolved.len(), 1500);
    assert!(
        resolved.iter().all(|tx| tx.resolved_inputs.len() == 3
            && tx.resolved_cell_deps[0].out_point == parent.shared)
    );
    assert_eq!(parent.reads.get(), 1);
}

#[test]
fn block_resolution_remembers_spends_beyond_the_lookup_cache() {
    let mut parent = CellMemoryDb::default();
    let point = |index| OutPoint::new(h256!("0x42").into(), index);
    let inputs = (0..4096).map(|index| {
        let out_point = point(index);
        let cell = generate_dummy_cell_meta_with_out_point(out_point.clone());
        parent.cells.insert(out_point.clone(), Some(cell));
        CellInput::new(out_point, 0)
    });
    let spend = TransactionBuilder::default().inputs(inputs).build();
    let repeat = TransactionBuilder::default()
        .input(CellInput::new(point(0), 0))
        .build();
    // Fill the cache with actual dependencies, independently of the inputs.
    let dependencies = (0..3).map(|i| {
        let deps = (0..1024).map(|j| {
            let point = OutPoint::new(h256!("0x43").into(), i * 1024 + j);
            let cell = generate_dummy_cell_meta_with_out_point(point.clone());
            parent.cells.insert(point.clone(), Some(cell));
            CellDep::new_builder().out_point(point).build()
        });
        TransactionBuilder::default().cell_deps(deps).build()
    });
    let block = BlockBuilder::default()
        .transaction(spend)
        .transactions(dependencies)
        .transaction(repeat)
        .build();
    assert_error_eq!(
        resolve_block_transactions(&block, &parent, &BlockHeadersChecker::default()).unwrap_err(),
        OutPointError::Dead(point(0)),
    );
}

#[test]
fn block_resolution_distinguishes_code_and_group_reads_of_the_same_cell() {
    let group = OutPoint::new(h256!("0x42").into(), 0);
    let member = OutPoint::new(h256!("0x43").into(), 0);
    let mut db = CellMemoryDb::default();
    let data = packed::OutPointVec::from(vec![member.clone()]).as_bytes();
    db.cells.insert(
        group.clone(),
        Some(generate_dummy_cell_meta_with_info(group.clone(), data)),
    );
    db.cells.insert(
        member.clone(),
        Some(generate_dummy_cell_meta_with_out_point(member.clone())),
    );

    struct Parent<'a>(&'a CellMemoryDb);
    impl CellProvider for Parent<'_> {
        fn cell(&self, point: &OutPoint, eager: bool) -> CellStatus {
            let mut status = self.0.cell(point, eager);
            if !eager && let CellStatus::Live(meta) = &mut status {
                meta.mem_cell_data = None;
                meta.mem_cell_data_hash = None;
            }
            status
        }
    }

    let tx = |kind: DepType| {
        TransactionBuilder::default()
            .cell_dep(
                CellDep::new_builder()
                    .out_point(group.clone())
                    .dep_type(kind)
                    .build(),
            )
            .build()
    };
    let block = generate_block(vec![tx(DepType::Code), tx(DepType::DepGroup)]);
    let headers = BlockHeadersChecker::default();
    let resolved = resolve_block_transactions(&block, &Parent(&db), &headers).unwrap();
    assert_eq!(resolved[0].resolved_cell_deps[0].out_point, group);
    assert!(resolved[0].resolved_cell_deps[0].mem_cell_data.is_none());
    assert_eq!(resolved[1].resolved_dep_groups[0].out_point, group);
    assert_eq!(resolved[1].resolved_cell_deps[0].out_point, member);

    let spend = tx(DepType::DepGroup)
        .as_advanced_builder()
        .input(CellInput::new(group.clone(), 0))
        .build();
    let spending_block = generate_block(vec![spend.clone()]);
    let resolved = resolve_block_transactions(&spending_block, &Parent(&db), &headers).unwrap();
    assert!(resolved[0].resolved_inputs[0].mem_cell_data.is_none());
    assert!(resolved[0].resolved_dep_groups[0].mem_cell_data.is_some());
    assert_eq!(resolved[0].resolved_cell_deps[0].out_point, member);
    let reuse = generate_block(vec![spend, tx(DepType::DepGroup)]);
    assert_error_eq!(
        resolve_block_transactions(&reuse, &Parent(&db), &headers).unwrap_err(),
        OutPointError::Dead(group),
    );

    db.cells.insert(member.clone(), None);
    assert_error_eq!(
        resolve_block_transactions(&block, &Parent(&db), &headers).unwrap_err(),
        OutPointError::Dead(member),
    );
}

#[test]
fn resolve_transaction_should_allow_dep_cell_in_current_tx_input() {
    let mut cell_provider = CellMemoryDb::default();
    let header_checker = BlockHeadersChecker::default();

    let out_point = OutPoint::new(h256!("0x2").into(), 3);

    let dummy_cell_meta = generate_dummy_cell_meta();
    cell_provider
        .cells
        .insert(out_point.clone(), Some(dummy_cell_meta.clone()));

    let dep = CellDep::new_builder().out_point(out_point.clone()).build();
    let tx = TransactionBuilder::default()
        .input(CellInput::new(out_point, 0))
        .cell_dep(dep)
        .build();

    let mut seen_inputs = HashSet::new();
    let rtx = resolve_transaction(tx, &mut seen_inputs, &cell_provider, &header_checker).unwrap();

    assert_eq!(rtx.resolved_cell_deps[0], dummy_cell_meta,);
}

#[test]
fn resolve_transaction_should_reject_dep_cell_consumed_by_previous_input() {
    let mut cell_provider = CellMemoryDb::default();
    let header_checker = BlockHeadersChecker::default();

    let out_point = OutPoint::new(h256!("0x2").into(), 3);

    cell_provider
        .cells
        .insert(out_point.clone(), Some(generate_dummy_cell_meta()));

    // tx1 dep
    // tx2 input consumed
    // ok
    {
        let dep = CellDep::new_builder().out_point(out_point.clone()).build();
        let tx1 = TransactionBuilder::default().cell_dep(dep).build();
        let tx2 = TransactionBuilder::default()
            .input(CellInput::new(out_point.clone(), 0))
            .build();

        let mut seen_inputs = HashSet::new();
        let result1 = resolve_transaction(tx1, &mut seen_inputs, &cell_provider, &header_checker);
        assert!(result1.is_ok());

        let result2 = resolve_transaction(tx2, &mut seen_inputs, &cell_provider, &header_checker);
        assert!(result2.is_ok());
    }

    // tx1 input consumed
    // tx2 dep
    // tx2 resolve err
    {
        let tx1 = TransactionBuilder::default()
            .input(CellInput::new(out_point.clone(), 0))
            .build();

        let dep = CellDep::new_builder().out_point(out_point.clone()).build();
        let tx2 = TransactionBuilder::default().cell_dep(dep).build();

        let mut seen_inputs = HashSet::new();
        let result1 = resolve_transaction(tx1, &mut seen_inputs, &cell_provider, &header_checker);

        assert!(result1.is_ok());

        let result2 = resolve_transaction(tx2, &mut seen_inputs, &cell_provider, &header_checker);

        assert_error_eq!(result2.unwrap_err(), OutPointError::Dead(out_point));
    }
}

#[test]
fn resolve_block_and_single_tx_handle_inline_and_large_input_fan_in() {
    let mut db = CellMemoryDb::default();
    let header_checker = BlockHeadersChecker::default();
    let mut points = Vec::new();
    for index in 0..12u32 {
        let point = OutPoint::new(h256!("0x42").into(), index);
        db.cells.insert(
            point.clone(),
            Some(generate_dummy_cell_meta_with_info(
                point.clone(),
                Bytes::new(),
            )),
        );
        points.push(point);
    }

    // Large fan-in (> 8 inputs) succeeds and allows an input to be referenced
    // as a cell_dep in the same transaction.
    let large_tx = TransactionBuilder::default()
        .inputs(points[..10].iter().cloned().map(|p| CellInput::new(p, 0)))
        .cell_dep(
            CellDep::new_builder()
                .out_point(points[9].clone())
                .dep_type(DepType::Code)
                .build(),
        )
        .build();
    let mut seen = HashSet::new();
    let rtx = resolve_transaction(large_tx.clone(), &mut seen, &db, &header_checker).unwrap();
    assert_eq!(rtx.resolved_inputs.len(), 10);
    assert_eq!(rtx.resolved_cell_deps[0].out_point, points[9]);
    assert_eq!(seen.len(), 10);

    // Intra-transaction duplicate input is rejected on both inline (<= 8) and
    // map (> 8) paths.
    let dup_inline = TransactionBuilder::default()
        .input(CellInput::new(points[0].clone(), 0))
        .input(CellInput::new(points[0].clone(), 0))
        .build();
    assert_error_eq!(
        resolve_transaction(dup_inline, &mut HashSet::new(), &db, &header_checker).unwrap_err(),
        OutPointError::Dead(points[0].clone()),
    );

    let dup_large = TransactionBuilder::default()
        .inputs(points[..9].iter().cloned().map(|p| CellInput::new(p, 0)))
        .input(CellInput::new(points[8].clone(), 0))
        .build();
    assert_error_eq!(
        resolve_transaction(dup_large, &mut HashSet::new(), &db, &header_checker).unwrap_err(),
        OutPointError::Dead(points[8].clone()),
    );

    // Reusing input_indices across transactions in a block preserves isolation
    // between a large-input tx followed by a small-input tx.
    let small_tx = TransactionBuilder::default()
        .input(CellInput::new(points[10].clone(), 0))
        .input(CellInput::new(points[11].clone(), 0))
        .cell_dep(
            CellDep::new_builder()
                .out_point(points[11].clone())
                .dep_type(DepType::Code)
                .build(),
        )
        .build();
    let block = generate_block(vec![large_tx, small_tx]);
    let resolved = resolve_block_transactions(&block, &db, &header_checker).unwrap();
    assert_eq!(resolved[0].resolved_inputs.len(), 10);
    assert_eq!(resolved[1].resolved_inputs.len(), 2);
    assert_eq!(resolved[1].resolved_cell_deps[0].out_point, points[11]);
}

#[test]
fn resolve_block_cached_dep_group_reuses_parsed_members_and_invalidates_on_member_spend() {
    let mut db = CellMemoryDb::default();
    let member_a = OutPoint::new(h256!("0x71").into(), 0);
    let member_b = OutPoint::new(h256!("0x71").into(), 1);
    let group = OutPoint::new(h256!("0x72").into(), 0);
    db.cells.insert(
        member_a.clone(),
        Some(generate_dummy_cell_meta_with_info(
            member_a.clone(),
            Bytes::new(),
        )),
    );
    db.cells.insert(
        member_b.clone(),
        Some(generate_dummy_cell_meta_with_info(
            member_b.clone(),
            Bytes::new(),
        )),
    );
    let members = packed::OutPointVec::new_builder()
        .push(member_a.clone())
        .push(member_b.clone())
        .build();
    db.cells.insert(
        group.clone(),
        Some(generate_dummy_cell_meta_with_info(
            group.clone(),
            members.as_bytes(),
        )),
    );

    let dep = CellDep::new_builder()
        .out_point(group)
        .dep_type(DepType::DepGroup)
        .build();
    let tx1 = TransactionBuilder::default().cell_dep(dep.clone()).build();
    let tx2 = TransactionBuilder::default().cell_dep(dep.clone()).build();
    let spend_member = TransactionBuilder::default()
        .input(CellInput::new(member_a.clone(), 0))
        .build();
    let tx_after_spend = TransactionBuilder::default().cell_dep(dep).build();

    let headers = BlockHeadersChecker::default();
    // tx1 populates the cached dep group; tx2 hits the cached parsed members.
    let ok_block = generate_block(vec![tx1.clone(), tx2]);
    let resolved = resolve_block_transactions(&ok_block, &db, &headers).unwrap();
    assert_eq!(resolved[0].resolved_cell_deps.len(), 2);
    assert_eq!(resolved[1].resolved_cell_deps.len(), 2);
    assert_eq!(resolved[1].resolved_cell_deps[0].out_point, member_a);
    assert_eq!(resolved[1].resolved_cell_deps[1].out_point, member_b);

    // After spend_member consumes member_a, a later tx hitting the cached
    // dep group must still fail with Dead(member_a).
    let fail_block = generate_block(vec![tx1, spend_member, tx_after_spend]);
    assert_error_eq!(
        resolve_block_transactions(&fail_block, &db, &headers).unwrap_err(),
        OutPointError::Dead(member_a),
    );
}

#[test]
fn resolve_block_two_tier_dep_cache_preserves_2048_members_and_enforces_limit() {
    use std::cell::Cell;

    struct CountingParent<'a> {
        db: &'a CellMemoryDb,
        lookups: Cell<usize>,
    }
    impl CellProvider for CountingParent<'_> {
        fn cell(&self, o: &OutPoint, eager_load: bool) -> CellStatus {
            self.lookups.set(self.lookups.get() + 1);
            self.db.cell(o, eager_load)
        }
    }

    let run_shared_group = |member_count: usize| -> Result<usize, ckb_error::Error> {
        let mut db = CellMemoryDb::default();
        let mut builder = packed::OutPointVec::new_builder();
        for idx in 0..member_count as u32 {
            let member = OutPoint::new(h256!("0x91").into(), idx);
            db.cells.insert(
                member.clone(),
                Some(generate_dummy_cell_meta_with_info(member, Bytes::new())),
            );
            builder = builder.push(OutPoint::new(h256!("0x91").into(), idx));
        }
        let group = OutPoint::new(h256!("0x92").into(), 0);
        db.cells.insert(
            group.clone(),
            Some(generate_dummy_cell_meta_with_info(
                group.clone(),
                builder.build().as_bytes(),
            )),
        );
        let dep = CellDep::new_builder()
            .out_point(group)
            .dep_type(DepType::DepGroup)
            .build();
        let mut txs = Vec::with_capacity(8);
        for i in 0..8u32 {
            let input = OutPoint::new(h256!("0x93").into(), i);
            db.cells.insert(
                input.clone(),
                Some(generate_dummy_cell_meta_with_info(
                    input.clone(),
                    Bytes::new(),
                )),
            );
            txs.push(
                TransactionBuilder::default()
                    .input(CellInput::new(input, 0))
                    .cell_dep(dep.clone())
                    .build(),
            );
        }
        let block = generate_block(txs);
        let parent = CountingParent {
            db: &db,
            lookups: Cell::new(0),
        };
        let resolved =
            resolve_block_transactions(&block, &parent, &BlockHeadersChecker::default())?;
        assert_eq!(resolved.len(), 8);
        for rtx in &resolved {
            assert_eq!(rtx.resolved_cell_deps.len(), member_count);
        }
        Ok(parent.lookups.get())
    };

    // 2047 members + 1 group = 2048 (fits within limit; both group and members stay cached):
    // 8 unique inputs + 1 group + 2047 members = 2056 lookups.
    assert_eq!(run_shared_group(2047).unwrap(), 2056);

    // 2048 members + 1 group = 2049 > 2048: two-tier eviction drops only `groups`
    // while retaining all 2048 hot members in `cells`:
    // 8 unique inputs + 8 group reloads + 2048 members = 2064 lookups (vs 16,400 cliff).
    assert_eq!(run_shared_group(2048).unwrap(), 2064);

    // 2049 members exceeds MAX_DEP_EXPANSION_LIMIT and must still be rejected.
    assert_error_eq!(
        run_shared_group(2049).unwrap_err(),
        OutPointError::OverMaxDepExpansionLimit,
    );

    // Multi-group shared members + high-cardinality churn clears `cells` cleanly once
    // distinct member cells exceed MAX_DEP_EXPANSION_LIMIT.
    let mut db = CellMemoryDb::default();
    let mut all_members = Vec::with_capacity(2200);
    for idx in 0..2200u32 {
        let m = OutPoint::new(h256!("0x94").into(), idx);
        db.cells.insert(
            m.clone(),
            Some(generate_dummy_cell_meta_with_info(m.clone(), Bytes::new())),
        );
        all_members.push(m);
    }
    let make_group = |db: &mut CellMemoryDb, hash_byte: u8, slice: &[OutPoint]| {
        let mut b = packed::OutPointVec::new_builder();
        for op in slice {
            b = b.push(op.clone());
        }
        let op = OutPoint::new(Byte32::new([hash_byte; 32]), 0);
        db.cells.insert(
            op.clone(),
            Some(generate_dummy_cell_meta_with_info(
                op.clone(),
                b.build().as_bytes(),
            )),
        );
        CellDep::new_builder()
            .out_point(op)
            .dep_type(DepType::DepGroup)
            .build()
    };
    let g1 = make_group(&mut db, 0xa1, &all_members[0..1500]);
    let g2 = make_group(&mut db, 0xa2, &all_members[1000..2200]); // 500 shared + 700 new -> 2200 > 2048
    let tx_a = TransactionBuilder::default().cell_dep(g1.clone()).build();
    let tx_b = TransactionBuilder::default().cell_dep(g2).build();
    let tx_c = TransactionBuilder::default().cell_dep(g1).build();
    let block = generate_block(vec![tx_a, tx_b, tx_c]);
    let parent = CountingParent {
        db: &db,
        lookups: Cell::new(0),
    };
    let resolved =
        resolve_block_transactions(&block, &parent, &BlockHeadersChecker::default()).unwrap();
    assert_eq!(resolved[0].resolved_cell_deps.len(), 1500);
    assert_eq!(resolved[1].resolved_cell_deps.len(), 1200);
    assert_eq!(resolved[2].resolved_cell_deps.len(), 1500);
    // tx_a loads g1 + 1500 = 1501; tx_b hits 500 shared + loads g2 + 700 = 701 -> cells=2200 > 2048 -> full reset;
    // tx_c reloads g1 + 1500 = 1501 -> total = 3703.
    assert_eq!(parent.lookups.get(), 3703);
}
