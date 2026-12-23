//! Package selection: fees, dependency ordering and block limits.
use super::TemplatePackingLimits;
use crate::authority::store::Captured;
use crate::authority::{
    model::{Entry, Status},
    packing::Selection,
    store::Store,
    tests::common::{self, accept},
};
use ckb_snapshot::Snapshot;
use ckb_types::{
    bytes::Bytes,
    core::TransactionBuilder,
    packed::{Byte32, CellDep, CellInput, OutPoint},
    prelude::*,
};
use std::{collections::BTreeSet, sync::Arc};

impl Selection<'_> {
    pub(in crate::authority::packing) fn proposal_short_ids(
        &self,
        limit: u64,
    ) -> Vec<ckb_types::packed::ProposalShortId> {
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        self.proposals(limit)
            .into_iter()
            .map(|owner| owner.transaction.proposal_short_id_reader().to_entity())
            .collect()
    }

    pub(in crate::authority::packing) fn pack_transactions_with_failure_bound(
        &self,
        limits: TemplatePackingLimits,
        max_consecutive_failures: usize,
    ) -> Result<Vec<crate::TxEntry>, super::PackingError> {
        let candidates = self.candidates();
        let packed = self.pack_indices_bounded(limits, max_consecutive_failures)?;
        Ok(packed
            .selected
            .into_iter()
            .filter_map(|index| candidates.get(index))
            .map(|candidate| {
                let accepted = candidate.accepted;
                crate::TxEntry::new_with_timestamp(
                    Arc::new(
                        accepted
                            .resolution
                            .to_resolved_transaction(&candidate.owner().transaction),
                    ),
                    accepted.scripts.cycles(),
                    accepted.fee,
                    accepted.size,
                    accepted.timestamp,
                )
            })
            .collect())
    }
}

fn packed_hashes(packed: &[crate::TxEntry]) -> Vec<Byte32> {
    packed
        .iter()
        .map(|entry| entry.transaction().hash())
        .collect()
}

fn bytes(packed: &[crate::TxEntry]) -> usize {
    packed.iter().map(|entry| entry.size).sum()
}

fn cycles(packed: &[crate::TxEntry]) -> u64 {
    packed.iter().map(|entry| entry.cycles).sum()
}

fn capture(store: &Store) -> (Arc<Snapshot>, Vec<Arc<Entry>>) {
    let Captured {
        snapshot, owners, ..
    } = store.capture_accepted();
    (snapshot, owners)
}

fn selection<'a>(owners: &'a [Arc<Entry>], snapshot: &Snapshot) -> Selection<'a> {
    Selection::new(owners, snapshot, common::config().max_ancestors_count).unwrap()
}

#[test]
fn uak_template_packer_selects_an_exact_fit_cpfp_package_parent_first() {
    let authority = common::store();
    let parent_tx = common::output_tx(2_001);
    let parent = accept(&authority, parent_tx.clone(), 1, 10, Status::Proposed);
    let child_tx = common::spend(2_002, &[OutPoint::new(parent_tx.hash(), 0)], &[]);
    let child = accept(
        &authority,
        child_tx.clone(),
        1_000_000_000,
        20,
        Status::Proposed,
    );
    let rival_tx = TransactionBuilder::default().version(2_003u32).build();
    let rival_bytes = rival_tx.data().serialized_size_in_block();
    let rival = accept(&authority, rival_tx, 1_000, 30, Status::Proposed);
    let package_bytes = parent_tx
        .data()
        .serialized_size_in_block()
        .checked_add(child_tx.data().serialized_size_in_block())
        .expect("fixture bytes fit");
    let (snapshot, owners) = capture(&authority);
    let receipt = selection(&owners, &snapshot);

    let exact = receipt
        .pack_transactions(TemplatePackingLimits::new(package_bytes, 30))
        .expect("the exact parent-child package fits");
    let exact_hashes = packed_hashes(&exact);
    assert_eq!(exact_hashes, vec![parent.clone(), child.clone()]);
    assert_eq!(bytes(&exact), package_bytes);
    assert_eq!(cycles(&exact), 30);
    assert_eq!(exact[0].timestamp, 0);
    assert_eq!(exact[1].cycles, 20);
    assert_eq!(exact[1].proposal_short_id(), child_tx.proposal_short_id());
    assert_eq!(exact[1].transaction().hash(), child);
    assert!(
        !exact
            .iter()
            .any(|entry| entry.transaction().hash() == rival)
    );

    let one_byte_limit = package_bytes - 1;
    let one_byte_short = receipt
        .pack_transactions(TemplatePackingLimits::new(one_byte_limit, u64::MAX))
        .expect("a one-byte-short limit is an ordinary packing result");
    let one_byte_hashes = packed_hashes(&one_byte_short);
    assert_eq!(
        one_byte_hashes,
        vec![rival.clone(), parent.clone()],
        "one byte below the CPFP package must retain the independently fitting rival and parent"
    );
    assert_eq!(
        bytes(&one_byte_short),
        rival_bytes + parent_tx.data().serialized_size_in_block()
    );
    assert_eq!(cycles(&one_byte_short), 40);
    assert!(bytes(&one_byte_short) <= one_byte_limit);
    assert!(
        !one_byte_short
            .iter()
            .any(|entry| entry.transaction().hash() == child)
    );

    let one_cycle_short = receipt
        .pack_transactions(TemplatePackingLimits::new(usize::MAX, 29))
        .expect("a one-cycle-short limit is an ordinary packing result");
    let one_cycle_hashes = packed_hashes(&one_cycle_short);
    assert_eq!(one_cycle_hashes, vec![parent]);
    assert_eq!(
        bytes(&one_cycle_short),
        parent_tx.data().serialized_size_in_block()
    );
    assert_eq!(cycles(&one_cycle_short), 10);
    assert!(cycles(&one_cycle_short) <= 29);
    assert!(
        !one_cycle_short
            .iter()
            .any(|entry| entry.transaction().hash() == child)
    );
    assert!(
        !one_cycle_short
            .iter()
            .any(|entry| entry.transaction().hash() == rival)
    );
}

#[test]
fn readers_order_shared_block_without_pinning_or_consuming_spender_budget() {
    // 1. Reader phase vs cycle limit: only Proposed reader enters when both fit.
    for phase in [Status::Pending, Status::Gap, Status::Proposed] {
        let authority = common::store();
        let shared = OutPoint::new(Byte32::new([203; 32]), 0);
        let reader = authority.accept_status(
            common::spend(2_034, &[], std::slice::from_ref(&shared)),
            phase,
        );
        let spender = authority.accept_fee(
            common::spend(2_035, &[shared], &[]),
            1_000_000,
            Status::Proposed,
        );
        let (snapshot, owners) = capture(&authority);
        let receipt = selection(&owners, &snapshot);
        for limit in [1, 2] {
            let packed = receipt
                .pack_transactions(TemplatePackingLimits::new(usize::MAX, limit))
                .unwrap();
            let expected = match (phase, limit) {
                (Status::Proposed, 2) => vec![reader.clone(), spender.clone()],
                _ => vec![spender.clone()],
            };
            assert_eq!(
                packed_hashes(&packed),
                expected,
                "{phase:?}, {limit} cycles"
            );
        }
    }
    // 2. More than a block of readers never pins the spender.
    let authority = common::store();
    let shared = OutPoint::new(Byte32::new([204; 32]), 0);
    let readers: BTreeSet<_> = (0..130)
        .map(|i| {
            authority.accept_proposed(common::spend(2_200 + i, &[], std::slice::from_ref(&shared)))
        })
        .collect();
    let spender = authority.accept_fee(
        common::spend(2_330, &[shared], &[]),
        1_000_000,
        Status::Proposed,
    );
    let (snapshot, owners) = capture(&authority);
    let receipt = selection(&owners, &snapshot);
    for capacity in [1, 64, 131] {
        let hashes = packed_hashes(
            &receipt
                .pack_transactions(TemplatePackingLimits::new(usize::MAX, capacity))
                .unwrap(),
        );
        assert_eq!(hashes.len(), capacity as usize);
        assert_eq!(hashes.last(), Some(&spender));
        let selected: BTreeSet<_> = hashes[..hashes.len() - 1].iter().cloned().collect();
        assert_eq!(selected.len(), capacity as usize - 1);
        assert!(selected.is_subset(&readers));
    }
    // 3. Oversized reader never consumes spender's bytes or cycles.
    let authority = common::store();
    let shared = OutPoint::new(Byte32::new([205; 32]), 0);
    let reader = common::spend(2_340, &[], std::slice::from_ref(&shared))
        .as_advanced_builder()
        .witness(Bytes::from(vec![0; 512]).pack())
        .build();
    accept(&authority, reader, 1, 3, Status::Proposed);
    let spend = common::spend(2_341, &[shared], &[]);
    let size = spend.data().serialized_size_in_block();
    let spender = authority.accept_fee(spend, 1_000_000, Status::Proposed);
    let (snapshot, owners) = capture(&authority);
    for limits in [
        TemplatePackingLimits::new(size, u64::MAX),
        TemplatePackingLimits::new(usize::MAX, 1),
    ] {
        let packed = selection(&owners, &snapshot)
            .pack_transactions_with_failure_bound(limits, 0)
            .unwrap();
        assert_eq!(packed_hashes(&packed), vec![spender.clone()]);
    }
}

#[test]
fn uak_template_packer_bounds_long_conditional_scc_fallback() {
    const CYCLE_MEMBERS: usize = 66;
    let points = (0..CYCLE_MEMBERS)
        .map(|seed| {
            let mut hash = [0u8; 32];
            hash[..size_of::<usize>()].copy_from_slice(&seed.to_le_bytes());
            OutPoint::new(Byte32::new(hash), 0)
        })
        .collect::<Vec<_>>();
    let authority = common::store();
    let mut preferred = None;
    for (index, input) in points.iter().enumerate() {
        let mut builder = TransactionBuilder::default()
            .version(u32::try_from(2_100 + index).expect("fixture version fits"))
            .input(CellInput::new(input.clone(), 0));
        // Bidirectional adjacent edges form one SCC without causal parents.
        // Each round removes its least preferred owner. The last two force
        // the bounded fallback; the highest-fee singleton remains valid.
        for dependency_index in [
            (index + points.len() - 1) % points.len(),
            (index + 1) % points.len(),
        ] {
            builder = builder.cell_dep(
                CellDep::new_builder()
                    .out_point(points[dependency_index].clone())
                    .build(),
            );
        }
        let transaction = builder.build();
        preferred =
            Some(authority.accept_fee(transaction, ((index + 1) * 100) as u64, Status::Proposed));
    }

    let (snapshot, owners) = capture(&authority);
    let packed = selection(&owners, &snapshot)
        .pack_transactions(TemplatePackingLimits::new(usize::MAX, u64::MAX))
        .expect("the long conditional SCC uses the bounded deterministic fallback");
    assert_eq!(packed.len(), 1);
    assert_eq!(
        packed[0].transaction().hash(),
        preferred.expect("the highest-fee independent owner is retained")
    );
}

fn owner_totals(owners: &[Arc<Entry>]) -> (usize, u64, u64) {
    owners
        .iter()
        .fold((0usize, 0u64, 0u64), |(b, c, f), owner| {
            let acc = owner.accepted().unwrap();
            (b + acc.size, c + acc.scripts.cycles(), f + acc.fee.as_u64())
        })
}

fn assert_same_packing(warm: &[Arc<Entry>], cold: &[Arc<Entry>], label: &str) {
    let hashes = |xs: &[Arc<Entry>]| xs.iter().map(|e| e.hash()).collect::<Vec<_>>();
    assert_eq!(hashes(warm), hashes(cold), "{label}: hashes");
    assert_eq!(owner_totals(warm), owner_totals(cold), "{label}: totals");
}

fn pack_via_production_session(
    cache: &mut super::Cache,
    captured: &Captured,
    max_ancestors: usize,
    limits: TemplatePackingLimits,
) -> (Vec<Arc<Entry>>, usize) {
    let mut dao_calls = 0usize;
    let mut session = cache.begin(captured, max_ancestors).unwrap();
    let (owners, _) = session
        .pack_with_dao(
            limits,
            [0u8; 32],
            |_| -> Result<Byte32, crate::authority::model::Error> {
                dao_calls += 1;
                Ok(Byte32::zero())
            },
        )
        .unwrap();
    (owners, dao_calls)
}

fn pack_fresh(
    captured: &Captured,
    max_ancestors: usize,
    limits: TemplatePackingLimits,
) -> Vec<Arc<Entry>> {
    // Independent uncached oracle: construct a fresh Selection directly from
    // captured owners without touching Cache::packed.
    let sel = Selection::new(&captured.owners, &captured.snapshot, max_ancestors).unwrap();
    let outcome = sel.pack_indices(limits).unwrap();
    outcome
        .selected
        .into_iter()
        .map(|idx| Arc::clone(sel.candidates()[idx].owner()))
        .collect()
}

#[test]
fn cached_packed_matches_fresh_across_failure_bound_counterexample_and_control() {
    use super::Cache;
    use crate::authority::tests::common::{commit_admission, config, entry, store_with_config};

    let large_cfg = ckb_app_config::TxPoolConfig {
        max_tx_pool_size: 180_000_000,
        max_ancestors_count: 1_000,
        ..config()
    };
    let accept_large =
        |store: &Store, tx: ckb_types::core::TransactionView, fee: u64, cycles: u64| {
            let cand = entry(store, tx, crate::authority::model::Source::Local);
            let (_, reject) =
                commit_admission(store, &cand, fee, cycles, Status::Proposed, &large_cfg).unwrap();
            assert!(reject.is_none(), "large fixture rejected: {reject:?}");
            cand.hash()
        };

    fn padded_tx(
        nonce: u32,
        payload_bytes: usize,
        deps: &[OutPoint],
    ) -> ckb_types::core::TransactionView {
        let mut builder = TransactionBuilder::default()
            .version(nonce)
            .output(ckb_types::packed::CellOutput::default())
            .output_data(Bytes::from(vec![0u8; payload_bytes]).pack());
        for dep in deps {
            builder = builder.cell_dep(CellDep::new_builder().out_point(dep.clone()).build());
        }
        builder.build()
    }

    // 1. Audit counterexample (41 groups -> 4,018 children > 4,000 failure bound)
    //    and control (40 groups -> 3,920 children < 4,000 failure bound).
    for (groups, expect_initial_len) in [(41usize, 1usize), (40usize, 3usize)] {
        let authority = store_with_config(&large_cfg);
        let high_hash = accept_large(&authority, padded_tx(1, 8_000, &[]), 5_000_000, 1_000);
        let mut nonce = 10u32;
        for _ in 0..groups {
            let p1 = accept_large(&authority, padded_tx(nonce, 295_000, &[]), 600_000, 1_000);
            let p2 = accept_large(
                &authority,
                padded_tx(nonce + 1, 295_000, &[]),
                600_000,
                1_000,
            );
            nonce += 2;
            let deps = [OutPoint::new(p1, 0), OutPoint::new(p2, 0)];
            for _ in 0..98 {
                accept_large(&authority, padded_tx(nonce, 0, &deps), 6_000_000, 1_000);
                nonce += 1;
            }
        }
        let low_hash = accept_large(&authority, padded_tx(nonce, 190_000, &[]), 800_000, 1_000);

        let captured = authority.capture_accepted();
        assert!(!captured.dependencies.no_pool_parents);
        let big = TemplatePackingLimits::new(596_000, 3_500_000_000);
        let small = TemplatePackingLimits::new(586_000, 3_500_000_000);
        let mut warm_cache = Cache::default();
        let (initial, dao_calls_init) =
            pack_via_production_session(&mut warm_cache, &captured, 1_000, big);
        assert_eq!(
            dao_calls_init, 1,
            "groups={groups} cold pack invokes DAO once"
        );
        assert_eq!(initial.len(), expect_initial_len, "groups={groups} initial");
        assert_eq!(initial[0].hash(), high_hash);

        let (warm, dao_calls_small) =
            pack_via_production_session(&mut warm_cache, &captured, 1_000, small);
        assert_eq!(
            dao_calls_small, 1,
            "groups={groups} partial big pack must miss cache on smaller limit"
        );
        let cold = pack_fresh(&captured, 1_000, small);
        assert_eq!(
            cold.len(),
            3,
            "groups={groups} cold should pack high + low + parent"
        );
        assert!(cold.iter().any(|e| e.hash() == low_hash));
        assert_same_packing(&warm, &cold, &format!("shared-ancestor groups={groups}"));
    }

    // 2. Independent fast path around exact 3,999 / 4,000 / 4,001 failure-bound crossings.
    for medium_count in [3_999usize, 4_000, 4_001] {
        let authority = store_with_config(&large_cfg);
        let high = padded_tx(1, 2_000, &[]);
        let high_size = high.data().serialized_size_in_block();
        accept_large(&authority, high, 5_000_000, 1_000);
        let med_size = padded_tx(2, 9_000, &[]).data().serialized_size_in_block();
        for i in 0..medium_count {
            accept_large(
                &authority,
                padded_tx(10 + i as u32, 9_000, &[]),
                1_000_000,
                1_000,
            );
        }
        accept_large(&authority, padded_tx(100_000, 2_000, &[]), 50_000, 1_000);

        let captured = authority.capture_accepted();
        assert!(captured.dependencies.no_pool_parents);
        let big = TemplatePackingLimits::new(med_size + high_size - 1, u64::MAX);
        let small = TemplatePackingLimits::new(med_size - 1, u64::MAX);
        let max_ancestors = config().max_ancestors_count;

        let mut warm_cache = Cache::default();
        let (initial, dao_calls_init) =
            pack_via_production_session(&mut warm_cache, &captured, max_ancestors, big);
        assert_eq!(dao_calls_init, 1);
        assert_eq!(
            initial.len(),
            if medium_count > 4_000 { 1 } else { 2 },
            "medium_count={medium_count}"
        );
        let (warm, dao_calls_small) =
            pack_via_production_session(&mut warm_cache, &captured, max_ancestors, small);
        assert_eq!(dao_calls_small, 1);
        let cold = pack_fresh(&captured, max_ancestors, small);
        assert_eq!(
            cold.len(),
            2,
            "medium_count={medium_count} small fits high+low"
        );
        assert_same_packing(
            &warm,
            &cold,
            &format!("independent medium_count={medium_count}"),
        );
    }
}

/// Independently verify causal closure (every pool-internal parent of a
/// selected transaction — including expanded `DepGroup` members — is selected
/// and appears strictly earlier) and read-before-spend order (every selected
/// reader of a direct or expanded `DepGroup` target precedes a selected spender).
fn assert_valid_packed_order(
    captured_owners: &[Arc<crate::authority::model::Entry>],
    selected: &[Arc<crate::authority::model::Entry>],
    dep_group_members: &std::collections::BTreeMap<OutPoint, Vec<OutPoint>>,
    label: &str,
) {
    let pool_producers: BTreeSet<Byte32> = captured_owners.iter().map(|e| e.hash()).collect();
    let pos: std::collections::BTreeMap<Byte32, usize> = selected
        .iter()
        .enumerate()
        .map(|(idx, e)| (e.hash(), idx))
        .collect();
    let mut spender_of = std::collections::BTreeMap::new();
    for e in selected {
        for pt in e.transaction.input_pts_iter() {
            assert!(
                spender_of.insert(pt, e.hash()).is_none(),
                "{label}: duplicate input spend in packed selection"
            );
        }
    }
    let check_dep = |idx: usize, reader: &Byte32, target: &OutPoint, kind: &str| {
        let parent = target.tx_hash();
        if pool_producers.contains(&parent) {
            let Some(&parent_pos) = pos.get(&parent) else {
                panic!("{label}: causal {kind} parent {parent:#x} omitted from packed selection");
            };
            assert!(
                parent_pos < idx,
                "{label}: causal {kind} parent must precede child"
            );
        }
        if let Some(spender) = spender_of.get(target)
            && spender != reader
        {
            let spender_pos = pos[spender];
            assert!(
                idx < spender_pos,
                "{label}: read-before-spend {kind} reader must precede spender"
            );
        }
    };
    for (idx, e) in selected.iter().enumerate() {
        let reader = e.hash();
        for pt in e.transaction.input_pts_iter() {
            let parent = pt.tx_hash();
            if pool_producers.contains(&parent) {
                let Some(&parent_pos) = pos.get(&parent) else {
                    panic!(
                        "{label}: causal input parent {parent:#x} omitted from packed selection"
                    );
                };
                assert!(
                    parent_pos < idx,
                    "{label}: causal input parent must precede child"
                );
            }
        }
        for dep in e.transaction.cell_deps_iter() {
            let target = dep.out_point();
            check_dep(idx, &reader, &target, "cell_dep");
            if let Some(members) = dep_group_members.get(&target) {
                for member in members {
                    check_dep(idx, &reader, member, "dep_group member");
                }
            }
        }
    }
}

#[test]
fn cached_packed_differential_oracle_matches_fresh_across_graphs_and_limit_sequences() {
    use super::Cache;
    use crate::authority::tests::common::{config, delete, store};

    let mut seed = 0x517c_c1b7_2722_0a95u64;
    let mut next_u64 = || -> u64 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };

    for scenario in ["independent", "dag_shared", "rbs_and_cycles"] {
        let authority = store();
        let mut cache = Cache::default();
        let max_ancestors = config().max_ancestors_count;
        let mut produced: Vec<OutPoint> = Vec::new();
        let mut accepted_hashes: Vec<Byte32> = Vec::new();
        let mut nonce = 70_000u32;

        // Seed 28 transactions covering independent, shared-ancestor DAG, or RBS/cycles.
        for i in 0..28usize {
            nonce += 1;
            let payload_len = (next_u64() as usize % 600) + 16;
            let fee = (next_u64() % 50_000) + 1_000;
            let cycles = (next_u64() % 4_000) + 500;
            let status = if i % 6 == 0 {
                Status::Pending
            } else {
                Status::Proposed
            };
            let mut builder = TransactionBuilder::default()
                .version(nonce)
                .output(ckb_types::packed::CellOutput::default())
                .output_data(Bytes::from(vec![i as u8; payload_len]).pack());
            match scenario {
                "independent" => {}
                "dag_shared" => {
                    if !produced.is_empty() && i % 3 != 0 {
                        let p1 = &produced[(next_u64() as usize) % produced.len()];
                        builder =
                            builder.cell_dep(CellDep::new_builder().out_point(p1.clone()).build());
                        if produced.len() > 1 && i % 2 == 0 {
                            let p2 = &produced[(next_u64() as usize) % produced.len()];
                            if p2 != p1 {
                                builder = builder
                                    .cell_dep(CellDep::new_builder().out_point(p2.clone()).build());
                            }
                        }
                    }
                }
                "rbs_and_cycles" => {
                    // Pair transactions on disjoint external cells so inputs never
                    // double-spend while creating genuine mutual read-before-spend
                    // cycles (`a <-> b`) and one-way read-before-spend links.
                    let pair = (i / 4) as u8;
                    let cell_a = OutPoint::new(Byte32::new([0xa0 + pair; 32]), 0);
                    let cell_b = OutPoint::new(Byte32::new([0xb0 + pair; 32]), 0);
                    if i % 4 == 0 {
                        builder = builder
                            .input(CellInput::new(cell_a, 0))
                            .cell_dep(CellDep::new_builder().out_point(cell_b).build());
                    } else if i % 4 == 1 {
                        builder = builder
                            .input(CellInput::new(cell_b, 0))
                            .cell_dep(CellDep::new_builder().out_point(cell_a).build());
                    } else if i % 4 == 2 {
                        builder =
                            builder.cell_dep(CellDep::new_builder().out_point(cell_a).build());
                        if !produced.is_empty() {
                            let p = &produced[(next_u64() as usize) % produced.len()];
                            builder = builder
                                .cell_dep(CellDep::new_builder().out_point(p.clone()).build());
                        }
                    } else if !produced.is_empty() {
                        let p = &produced[(next_u64() as usize) % produced.len()];
                        builder =
                            builder.cell_dep(CellDep::new_builder().out_point(p.clone()).build());
                    }
                }
                _ => unreachable!(),
            }
            let tx = builder.build();
            let hash = accept(&authority, tx, fee, cycles, status);
            if status == Status::Proposed {
                produced.push(OutPoint::new(hash.clone(), 0));
            }
            accepted_hashes.push(hash);
        }
        if scenario == "rbs_and_cycles" {
            assert!(
                !authority.capture_accepted().dependencies.no_spent_deps,
                "rbs_and_cycles scenario must contain real spent cell_dep edges"
            );
        }

        // Sweep mixed byte/cycle limit trajectories, Pending churn, Proposed mutation,
        // and same-hash exit + re-entry.
        let limits_seq = [
            TemplatePackingLimits::new(100_000, 1_000_000), // AllEligiblePacked
            TemplatePackingLimits::new(90_000, 900_000),    // shrink both while still AllEligible
            TemplatePackingLimits::new(120_000, 800_000),   // bytes grow, cycles shrink
            TemplatePackingLimits::new(2_500, 20_000),      // partial pack (ExactLimitsOnly)
            TemplatePackingLimits::new(2_000, 20_000),      // bytes shrink
            TemplatePackingLimits::new(2_000, 30_000),      // bytes same, cycles grow
            TemplatePackingLimits::new(3_500, 12_000),      // bytes grow, cycles shrink
            TemplatePackingLimits::new(1_500, 50_000),      // bytes shrink, cycles grow
            TemplatePackingLimits::new(1_500, 50_000),      // exact repeat (must hit)
            TemplatePackingLimits::new(0, 0),               // empty limits
            TemplatePackingLimits::new(usize::MAX, u64::MAX),
        ];

        for (step, &limits) in limits_seq.iter().enumerate() {
            if step == 2 {
                // Verify AllEligiblePacked reuses across shrinking/expanding limits above used.
                let captured = authority.capture_accepted();
                assert!(
                    cache
                        .cached_packed(
                            captured.view,
                            captured.proposed_revision,
                            max_ancestors,
                            limits,
                        )
                        .is_some(),
                    "{scenario}: AllEligiblePacked must hit across different limits above used"
                );
            }
            if step == 4 {
                // Partial pack must NOT hit on different limits.
                let captured = authority.capture_accepted();
                assert!(
                    cache
                        .cached_packed(
                            captured.view,
                            captured.proposed_revision,
                            max_ancestors,
                            limits,
                        )
                        .is_none(),
                    "{scenario}: ExactLimitsOnly must miss when limits change"
                );
            }
            if step == 8 {
                // Pure Pending churn preserves ExactLimitsOnly hit when limits match exactly.
                let pending = accept(
                    &authority,
                    TransactionBuilder::default()
                        .version(99_000 + step as u32)
                        .build(),
                    500,
                    500,
                    Status::Pending,
                );
                let captured = authority.capture_accepted();
                assert!(
                    cache
                        .cached_packed(
                            captured.view,
                            captured.proposed_revision,
                            max_ancestors,
                            limits,
                        )
                        .is_some(),
                    "{scenario}: ExactLimitsOnly must still hit on identical limits after Pending churn"
                );
                delete(&authority, authority.must_owner(&pending)).unwrap();
            }
            if step == 9 {
                // Same-hash exit and re-entry with different fee invalidates cached owners.
                let target_hash = accepted_hashes.last().unwrap().clone();
                let old_owner = authority.must_owner(&target_hash);
                let body = old_owner.transaction.as_ref().clone();
                delete(&authority, old_owner).unwrap();
                accept(&authority, body, 999_999, 500, Status::Proposed);
            }

            let captured = authority.capture_accepted();
            let (warm, dao_calls) =
                pack_via_production_session(&mut cache, &captured, max_ancestors, limits);
            if scenario == "independent" && step == 0 {
                assert!(
                    cache.graph.is_none(),
                    "independent capture skips CachedGraph"
                );
            }
            // Verify production PackingSession hit/miss behavior directly via DAO callback count:
            // steps 1..=2 reuse AllEligiblePacked + ValidatedDao across different limits;
            // step 8 reuses ExactLimitsOnly + ValidatedDao after Pending churn on identical limits;
            // steps 0, 3, 4, 9 must rebuild and re-run calc_dao.
            if matches!(step, 1 | 2 | 8) {
                assert_eq!(
                    dao_calls, 0,
                    "{scenario} step {step}: production PackingSession must hit cached packed+DAO"
                );
            } else if matches!(step, 0 | 3 | 4 | 9) {
                assert_eq!(
                    dao_calls, 1,
                    "{scenario} step {step}: production PackingSession must rebuild on miss/invalidation"
                );
            }
            let (used_bytes, used_cycles, _) = owner_totals(&warm);
            let cold = pack_fresh(&captured, max_ancestors, limits);
            let step_label = format!("{scenario} step {step} limits={limits:?}");
            assert_same_packing(&warm, &cold, &step_label);
            assert_valid_packed_order(
                &captured.owners,
                &warm,
                &std::collections::BTreeMap::new(),
                &step_label,
            );
            if scenario == "rbs_and_cycles" && step == 0 {
                // Independently verify real mutual Proposed RBS pairs exist and
                // cycle breaking drops members.
                let proposed: Vec<_> = captured
                    .owners
                    .iter()
                    .filter(|e| {
                        e.accepted().is_some_and(|a| {
                            a.status(&e.transaction, &captured.snapshot) == Status::Proposed
                        })
                    })
                    .collect();
                let mut spender_of = std::collections::BTreeMap::new();
                for e in &proposed {
                    for pt in e.transaction.input_pts_iter() {
                        spender_of.insert(pt, e.hash());
                    }
                }
                let mut rbs_edges = std::collections::BTreeSet::new();
                for e in &proposed {
                    for dep in e.transaction.cell_deps_iter() {
                        if let Some(spender) = spender_of.get(&dep.out_point())
                            && *spender != e.hash()
                        {
                            rbs_edges.insert((e.hash(), spender.clone()));
                        }
                    }
                }
                let mutual_pairs = rbs_edges
                    .iter()
                    .filter(|(a, b)| a < b && rbs_edges.contains(&(b.clone(), a.clone())))
                    .count();
                assert!(
                    mutual_pairs >= 4,
                    "rbs_and_cycles must construct real mutual Proposed RBS cycles, got {mutual_pairs}"
                );
                assert!(
                    warm.len() < proposed.len(),
                    "cycle breaking must drop at least one Proposed cycle member"
                );
            }
            if step == 0 && used_bytes > 0 && used_cycles > 0 {
                assert!(
                    cache
                        .cached_packed(
                            captured.view,
                            captured.proposed_revision,
                            max_ancestors,
                            TemplatePackingLimits::new(used_bytes - 1, used_cycles)
                        )
                        .is_none()
                );
                assert!(
                    cache
                        .cached_packed(
                            captured.view,
                            captured.proposed_revision,
                            max_ancestors,
                            TemplatePackingLimits::new(used_bytes, used_cycles - 1)
                        )
                        .is_none()
                );
            }
        }
    }
}

#[test]
fn cached_packed_validated_dao_tracks_cellbase_and_resets_on_invalidation() {
    use super::Cache;
    use crate::authority::model::Error;
    use crate::authority::tests::common::{config, delete, install_snapshot, store, tx};

    let authority = store();
    let max_ancestors = config().max_ancestors_count;
    let limits = TemplatePackingLimits::new(usize::MAX, u64::MAX);
    let mut cache = Cache::default();

    let p1 = accept(&authority, tx(62_001), 500, 10, Status::Proposed);
    let cb_a = [0x11; 32];
    let cb_b = [0x22; 32];
    let dao_a = Byte32::new([0xaa; 32]);
    let dao_b = Byte32::new([0xbb; 32]);
    let dao_c = Byte32::new([0xcc; 32]);
    let dao_d = Byte32::new([0xdd; 32]);

    // Cold pack runs `calc_dao` once and caches the DAO when all owners pass;
    // a second call with the same cellbase hits without re-invoking `calc_dao`.
    let c1 = authority.capture_accepted();
    let mut calls = 0usize;
    {
        let mut session = cache.begin(&c1, max_ancestors).unwrap();
        let (_, dao) = session
            .pack_with_dao(limits, cb_a, |_| -> Result<Byte32, Error> {
                calls += 1;
                Ok(dao_a.clone())
            })
            .unwrap();
        assert_eq!((calls, dao), (1, dao_a.clone()));

        let (_, dao) = session
            .pack_with_dao(limits, cb_a, |_| -> Result<Byte32, Error> {
                calls += 1;
                Ok(Byte32::zero())
            })
            .unwrap();
        assert_eq!((calls, dao), (1, dao_a));

        // Different cellbase hash misses DAO while still reusing packed owners.
        let (_, dao) = session
            .pack_with_dao(limits, cb_b, |_| -> Result<Byte32, Error> {
                calls += 1;
                Ok(dao_b.clone())
            })
            .unwrap();
        assert_eq!((calls, dao), (2, dao_b.clone()));
    }

    // Pure Pending churn preserves both CachedPacked and ValidatedDao.
    let pending = accept(&authority, tx(62_002), 800, 10, Status::Pending);
    let c2 = authority.capture_accepted();
    {
        let mut session = cache.begin(&c2, max_ancestors).unwrap();
        let (_, dao) = session
            .pack_with_dao(limits, cb_b, |_| -> Result<Byte32, Error> {
                calls += 1;
                Ok(Byte32::zero())
            })
            .unwrap();
        assert_eq!((calls, dao), (2, dao_b));
    }
    delete(&authority, authority.must_owner(&pending)).unwrap();

    // Removing and re-adding Proposed tx invalidates CachedPacked and clears ValidatedDao.
    let old = authority.must_owner(&p1);
    let body = old.transaction.as_ref().clone();
    delete(&authority, old).unwrap();
    accept(&authority, body, 500, 10, Status::Proposed);
    let c3 = authority.capture_accepted();
    {
        let mut session = cache.begin(&c3, max_ancestors).unwrap();
        let (_, dao) = session
            .pack_with_dao(limits, cb_b, |_| -> Result<Byte32, Error> {
                calls += 1;
                Ok(dao_c.clone())
            })
            .unwrap();
        assert_eq!((calls, dao), (3, dao_c));
    }

    // Advancing chain view invalidates ValidatedDao; filtering out an owner in
    // `calc_dao` must NOT cache the partial DAO result.
    let next_snap = authority.snapshot().1;
    install_snapshot(&authority, next_snap, Vec::new()).unwrap();
    let c4 = authority.capture_accepted();
    {
        let mut session = cache.begin(&c4, max_ancestors).unwrap();
        let (filtered_owners, dao) = session
            .pack_with_dao(limits, cb_b, |owners| -> Result<Byte32, Error> {
                calls += 1;
                owners.clear();
                Ok(dao_d.clone())
            })
            .unwrap();
        assert!(filtered_owners.is_empty());
        assert_eq!((calls, dao), (4, dao_d.clone()));

        // Because the previous call filtered owners, the next call must re-run `calc_dao`.
        let (_, dao) = session
            .pack_with_dao(limits, cb_b, |_| -> Result<Byte32, Error> {
                calls += 1;
                Ok(dao_d.clone())
            })
            .unwrap();
        assert_eq!((calls, dao), (5, dao_d));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reachable_mixed_scc_cycle_breaks_and_cascades_causal_descendants() {
    use crate::authority::{
        store::Store,
        tests::common::{
            chain_store, config, funded_test_genesis, funded_tx, install_proposals,
            pool_with_store, shutdown_pool, start_bg,
        },
    };
    use crate::callback::Callbacks;
    use ckb_proposal_table::ProposalView;

    // Real on-chain cells X and Y feed four transactions admitted through the
    // real resolution + VM + membership pipeline:
    //   A: spends X
    //   B: spends A.out(0), reads Y   (causal A -> B, RBS B -> C)
    //   C: spends Y, reads X          (RBS C -> A)
    //   D: spends B.out(0)            (causal B -> D)
    // Combined execution graph has SCC (A -> B -> C -> A) with causal child D.
    let build_tx = |input: OutPoint, dep: Option<OutPoint>, capacity: u64| {
        let base = funded_tx(input, capacity);
        match dep {
            Some(dep) => base
                .as_advanced_builder()
                .cell_dep(CellDep::new_builder().out_point(dep).build())
                .build(),
            None => base,
        }
    };

    // Run two fee schedules so both outcomes are verified through real admission:
    // 1. C outranks B -> cycle breaker drops B, which must cascade-drop causal child D.
    // 2. B/D outrank C -> cycle breaker drops C, keeping the full causal chain A -> B -> D.
    for drop_b_and_cascade_d in [true, false] {
        let (consensus, funding_hash) = funded_test_genesis(2, 20_000_000_000);
        let (_chain, snapshot) = chain_store(consensus);
        let cfg = config();
        let store = Store::new(snapshot, &cfg).unwrap();
        let (pool, sink, _drain, handle) = pool_with_store(cfg.clone(), Arc::clone(&store));
        let (tasks, publisher, _chain_ctl) = start_bg(&pool, &handle, sink, Callbacks::new());

        let cell_x = OutPoint::new(funding_hash.clone(), 0);
        let cell_y = OutPoint::new(funding_hash, 1);
        let (a_out, b_out, c_out, d_out) = if drop_b_and_cascade_d {
            // High fee on C (100k), high fee on A (80k), low fees on B (1k) & D (1k)
            // -> packed selection order places C ahead of B, so B is the highest-index
            // SCC member dropped and D must exit via causal closure.
            (
                19_999_920_000,
                19_999_919_000,
                19_999_900_000,
                19_999_918_000,
            )
        } else {
            // High fees on A (90k), B (80k), D (70k), low fee on C (1k)
            // -> C is the highest-index SCC member dropped, leaving A -> B -> D intact.
            (
                19_999_910_000,
                19_999_830_000,
                19_999_999_000,
                19_999_760_000,
            )
        };
        let tx_a = build_tx(cell_x.clone(), None, a_out);
        let tx_b = build_tx(OutPoint::new(tx_a.hash(), 0), Some(cell_y.clone()), b_out);
        let tx_c = build_tx(cell_y, Some(cell_x), c_out);
        let tx_d = build_tx(OutPoint::new(tx_b.hash(), 0), None, d_out);

        for tx in [&tx_a, &tx_b, &tx_c, &tx_d] {
            pool.local_ok(tx.clone()).await;
        }
        assert_eq!(store.capture_accepted().owners.len(), 4);

        let proposed = [
            tx_a.proposal_short_id(),
            tx_b.proposal_short_id(),
            tx_c.proposal_short_id(),
            tx_d.proposal_short_id(),
        ];
        install_proposals(&store, ProposalView::new(std::iter::empty(), proposed));

        let captured = store.capture_accepted();
        let limits = TemplatePackingLimits::new(usize::MAX, u64::MAX);
        let packed = pack_fresh(&captured, cfg.max_ancestors_count, limits);
        assert_valid_packed_order(
            &captured.owners,
            &packed,
            &std::collections::BTreeMap::new(),
            "reachable_mixed_scc",
        );

        let packed_hashes: Vec<Byte32> = packed.iter().map(|e| e.hash()).collect();
        if drop_b_and_cascade_d {
            assert_eq!(
                packed_hashes,
                vec![tx_c.hash(), tx_a.hash()],
                "dropping B from SCC A->B->C->A must cascade-drop causal child D and order C before A"
            );
        } else {
            assert_eq!(
                packed_hashes,
                vec![tx_a.hash(), tx_b.hash(), tx_d.hash()],
                "dropping C from SCC A->B->C->A must keep A->B->D in causal order"
            );
        }
        shutdown_pool(&pool, tasks, publisher).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_dep_group_packing_orders_producers_and_expanded_member_readers_before_spenders() {
    use crate::authority::{
        store::Store,
        tests::common::{
            chain_store, config, funded_test_genesis, funded_tx, install_proposals,
            pool_with_store, shutdown_pool, start_bg,
        },
    };
    use crate::callback::Callbacks;
    use ckb_proposal_table::ProposalView;
    use ckb_types::{core::DepType, packed::OutPointVec};
    use std::collections::BTreeMap;

    // Real on-chain cells feed five transactions admitted through the full
    // resolution + VM + membership pipeline:
    //   P:   produces X
    //   G:   produces DepGroup container whose data expands to [X]
    //   R:   reads G via DepType::DepGroup (low fee)
    //   S_x: spends X (high fee -> naive fee order puts S_x ahead of R!)
    //   S_g: spends G (high fee -> naive fee order puts S_g ahead of R!)
    let (consensus, funding_hash) = funded_test_genesis(3, 20_000_000_000);
    let (_chain, snapshot) = chain_store(consensus);
    let cfg = config();
    let store = Store::new(snapshot, &cfg).unwrap();
    let (pool, sink, _drain, handle) = pool_with_store(cfg.clone(), Arc::clone(&store));
    let (tasks, publisher, _chain_ctl) = start_bg(&pool, &handle, sink, Callbacks::new());

    let tx_p = funded_tx(OutPoint::new(funding_hash.clone(), 0), 19_999_990_000);
    let cell_x = OutPoint::new(tx_p.hash(), 0);

    let group_data = OutPointVec::new_builder().push(cell_x.clone()).build();
    let tx_g = funded_tx(OutPoint::new(funding_hash.clone(), 1), 19_999_990_000)
        .as_advanced_builder()
        .set_outputs_data(vec![group_data.as_bytes().pack()])
        .build();
    let cell_g = OutPoint::new(tx_g.hash(), 0);

    let tx_r = funded_tx(OutPoint::new(funding_hash, 2), 19_999_990_000)
        .as_advanced_builder()
        .cell_dep(
            CellDep::new_builder()
                .out_point(cell_g.clone())
                .dep_type(DepType::DepGroup)
                .build(),
        )
        .build();
    let tx_sx = funded_tx(cell_x.clone(), 19_999_800_000);
    let tx_sg = funded_tx(cell_g.clone(), 19_999_800_000);

    for tx in [&tx_p, &tx_g, &tx_r, &tx_sx, &tx_sg] {
        pool.local_ok(tx.clone()).await;
    }
    let proposed = [
        tx_p.proposal_short_id(),
        tx_g.proposal_short_id(),
        tx_r.proposal_short_id(),
        tx_sx.proposal_short_id(),
        tx_sg.proposal_short_id(),
    ];
    install_proposals(&store, ProposalView::new(std::iter::empty(), proposed));

    let captured = store.capture_accepted();
    let dep_group_members = BTreeMap::from([(cell_g, vec![cell_x])]);
    let packed = pack_fresh(
        &captured,
        cfg.max_ancestors_count,
        TemplatePackingLimits::new(usize::MAX, u64::MAX),
    );
    assert_valid_packed_order(
        &captured.owners,
        &packed,
        &dep_group_members,
        "real_dep_group_packing",
    );
    let pos: BTreeMap<Byte32, usize> = packed
        .iter()
        .enumerate()
        .map(|(i, e)| (e.hash(), i))
        .collect();
    assert_eq!(pos.len(), 5, "all five transactions must pack");
    assert!(pos[&tx_p.hash()] < pos[&tx_r.hash()]);
    assert!(pos[&tx_g.hash()] < pos[&tx_r.hash()]);
    assert!(pos[&tx_p.hash()] < pos[&tx_sx.hash()]);
    assert!(pos[&tx_g.hash()] < pos[&tx_sg.hash()]);
    assert!(
        pos[&tx_r.hash()] < pos[&tx_sx.hash()],
        "DepGroup reader R must precede expanded-member spender S_x"
    );
    assert!(
        pos[&tx_r.hash()] < pos[&tx_sg.hash()],
        "DepGroup reader R must precede container spender S_g"
    );

    // Prove the upgraded oracle itself catches both missing expanded causal
    // parent ([G, R]) and expanded-member spend-before-read ([P, G, S_x, R]).
    let owner_by_hash = |hash: &Byte32| {
        Arc::clone(
            captured
                .owners
                .iter()
                .find(|e| e.hash() == *hash)
                .expect("captured owner"),
        )
    };
    let missing_parent = vec![owner_by_hash(&tx_g.hash()), owner_by_hash(&tx_r.hash())];
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert_valid_packed_order(
                &captured.owners,
                &missing_parent,
                &dep_group_members,
                "missing_dep_group_member_parent",
            );
        }))
        .is_err()
    );
    let spend_before_read = vec![
        owner_by_hash(&tx_p.hash()),
        owner_by_hash(&tx_g.hash()),
        owner_by_hash(&tx_sx.hash()),
        owner_by_hash(&tx_r.hash()),
    ];
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert_valid_packed_order(
                &captured.owners,
                &spend_before_read,
                &dep_group_members,
                "spend_before_dep_group_read",
            );
        }))
        .is_err()
    );

    shutdown_pool(&pool, tasks, publisher).await;
}
