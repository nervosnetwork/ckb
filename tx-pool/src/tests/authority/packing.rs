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
        .for_block()
        .unwrap()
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
        .for_block()
        .unwrap()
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
        .for_block()
        .unwrap()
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
fn readers_order_a_shared_block_without_reserving_space_or_delaying_a_spend() {
    for phase in [Status::Pending, Status::Gap, Status::Proposed] {
        let authority = common::store();
        let shared = OutPoint::new(Byte32::new([203; 32]), 0);
        let reader = accept(
            &authority,
            common::spend(2_034, &[], std::slice::from_ref(&shared)),
            1,
            1,
            phase,
        );
        let spender = accept(
            &authority,
            common::spend(2_035, &[shared], &[]),
            1_000_000,
            1,
            Status::Proposed,
        );
        let (snapshot, owners) = capture(&authority);
        let receipt = selection(&owners, &snapshot);
        for limit in [1, 2] {
            let packed = receipt
                .for_block()
                .unwrap()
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
}

#[test]
fn dependency_readers_larger_than_one_block_do_not_pin_the_spender() {
    let authority = common::store();
    let shared = OutPoint::new(Byte32::new([204; 32]), 0);
    let readers: BTreeSet<_> = (0..130)
        .map(|index| {
            accept(
                &authority,
                common::spend(2_200 + index, &[], std::slice::from_ref(&shared)),
                1,
                1,
                Status::Proposed,
            )
        })
        .collect();
    let spender = accept(
        &authority,
        common::spend(2_330, &[shared], &[]),
        1_000_000,
        1,
        Status::Proposed,
    );
    let (snapshot, owners) = capture(&authority);
    let receipt = selection(&owners, &snapshot);
    for capacity in [1, 64, 131] {
        let packed = receipt
            .for_block()
            .unwrap()
            .pack_transactions(TemplatePackingLimits::new(usize::MAX, capacity))
            .unwrap();
        let hashes = packed_hashes(&packed);
        assert_eq!(hashes.len(), capacity as usize);
        assert_eq!(hashes.last(), Some(&spender));
        let selected: BTreeSet<_> = hashes[..hashes.len() - 1].iter().cloned().collect();
        assert_eq!(selected.len(), capacity as usize - 1);
        assert!(selected.is_subset(&readers));
    }
}

#[test]
fn an_oversized_reader_never_consumes_the_spenders_bytes_or_cycles() {
    let authority = common::store();
    let shared = OutPoint::new(Byte32::new([205; 32]), 0);
    let reader = common::spend(2_340, &[], std::slice::from_ref(&shared))
        .as_advanced_builder()
        .witness(Bytes::from(vec![0; 512]).pack())
        .build();
    accept(&authority, reader, 1, 3, Status::Proposed);
    let spend = common::spend(2_341, &[shared], &[]);
    let size = spend.data().serialized_size_in_block();
    let spender = accept(&authority, spend, 1_000_000, 1, Status::Proposed);
    let (snapshot, owners) = capture(&authority);
    for limits in [
        TemplatePackingLimits::new(size, u64::MAX),
        TemplatePackingLimits::new(usize::MAX, 1),
    ] {
        let packed = selection(&owners, &snapshot)
            .for_block()
            .unwrap()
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
        preferred = Some(accept(
            &authority,
            transaction,
            ((index + 1) * 100) as u64,
            1,
            Status::Proposed,
        ));
    }

    let (snapshot, owners) = capture(&authority);
    let packed = selection(&owners, &snapshot)
        .for_block()
        .unwrap()
        .pack_transactions(TemplatePackingLimits::new(usize::MAX, u64::MAX))
        .expect("the long conditional SCC uses the bounded deterministic fallback");
    assert_eq!(packed.len(), 1);
    assert_eq!(
        packed[0].transaction().hash(),
        preferred.expect("the highest-fee independent owner is retained")
    );
}

#[test]
fn cached_packed_reuses_across_pending_churn_and_invalidates_on_proposed_changes() {
    use super::Cache;
    use crate::authority::tests::common::{config, delete, install_snapshot, store, tx};

    let authority = store();
    let max_ancestors = config().max_ancestors_count;
    let limits = TemplatePackingLimits::new(usize::MAX, u64::MAX);
    let mut cache = Cache::default();

    let proposed_a = accept(&authority, tx(61_001), 500, 10, Status::Proposed);
    let proposed_b = accept(&authority, tx(61_002), 300, 10, Status::Proposed);

    // Cold build populates the cache.
    let c1 = authority.capture_accepted();
    let sel1 = cache.selection_captured(&c1, max_ancestors).unwrap();
    assert!(
        cache
            .cached_packed(c1.view, c1.proposed_revision, max_ancestors, limits)
            .is_none()
    );
    let (packed1, _, owners1) = cache
        .pack_transactions(&sel1, &c1, max_ancestors, limits)
        .unwrap();
    let packed1_len = packed1.len();
    let owners1_len = owners1.iter().count();
    assert_eq!(
        packed1
            .iter()
            .map(|e| e.transaction().hash())
            .collect::<Vec<_>>(),
        vec![proposed_a, proposed_b]
    );

    // Pure Pending churn (insert + remove) must NOT bump proposed_revision and MUST hit cache.
    let pending = accept(&authority, tx(61_003), 900, 10, Status::Pending);
    let c2 = authority.capture_accepted();
    assert_eq!(c2.proposed_revision, c1.proposed_revision);
    let _sel2 = cache.selection_captured(&c2, max_ancestors).unwrap();
    let (hit_txs, hit_owners) = cache
        .cached_packed(c2.view, c2.proposed_revision, max_ancestors, limits)
        .expect("pure Pending insert must reuse CachedPacked");
    assert_eq!(hit_txs.len(), packed1_len);
    assert_eq!(hit_owners.len(), owners1_len);
    delete(&authority, authority.point(&pending).1.unwrap()).unwrap();
    let c3 = authority.capture_accepted();
    assert_eq!(c3.proposed_revision, c1.proposed_revision);
    let _sel3 = cache.selection_captured(&c3, max_ancestors).unwrap();
    assert!(
        cache
            .cached_packed(c3.view, c3.proposed_revision, max_ancestors, limits)
            .is_some(),
        "pure Pending removal must reuse CachedPacked"
    );

    // Different limits miss cleanly without corrupting the key.
    let tight = TemplatePackingLimits::new(100, u64::MAX);
    assert!(
        cache
            .cached_packed(c3.view, c3.proposed_revision, max_ancestors, tight)
            .is_none()
    );

    // Adding a Proposed tx bumps proposed_revision and invalidates CachedPacked.
    let _proposed_c = accept(&authority, tx(61_004), 800, 10, Status::Proposed);
    let c4 = authority.capture_accepted();
    assert_ne!(c4.proposed_revision, c1.proposed_revision);
    let _sel4 = cache.selection_captured(&c4, max_ancestors).unwrap();
    assert!(
        cache
            .cached_packed(c4.view, c4.proposed_revision, max_ancestors, limits)
            .is_none(),
        "Proposed insertion must invalidate CachedPacked"
    );

    // Lifecycle view advance also bumps view and proposed_revision.
    let next_snap = authority.snapshot().1;
    install_snapshot(&authority, next_snap, Vec::new()).unwrap();
    let c5 = authority.capture_accepted();
    assert_ne!(c5.view, c4.view);
    assert_ne!(c5.proposed_revision, c4.proposed_revision);
    assert!(
        cache
            .cached_packed(c5.view, c5.proposed_revision, max_ancestors, limits)
            .is_none(),
        "lifecycle view advance must invalidate CachedPacked"
    );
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

    fn assert_same_packing(warm: &[crate::TxEntry], cold: &[crate::TxEntry], label: &str) {
        let hashes = |xs: &[crate::TxEntry]| {
            xs.iter()
                .map(|e| e.transaction().hash())
                .collect::<Vec<_>>()
        };
        let totals = |xs: &[crate::TxEntry]| {
            (
                xs.iter().map(|e| e.size).sum::<usize>(),
                xs.iter().map(|e| e.cycles).sum::<u64>(),
                xs.iter().map(|e| e.fee.as_u64()).sum::<u64>(),
            )
        };
        assert_eq!(
            hashes(warm),
            hashes(cold),
            "{label}: ordered hashes diverged"
        );
        assert_eq!(
            totals(warm),
            totals(cold),
            "{label}: resource/fee totals diverged"
        );
    }

    // 1. Audit counterexample (41 groups -> 4,018 children > 4,000 failure bound)
    //    and control (40 groups -> 3,920 children < 4,000 failure bound).
    for (groups, expect_initial_len) in [(41usize, 1usize), (40usize, 3usize)] {
        let authority = store_with_config(&large_cfg);
        let high = padded_tx(1, 8_000, &[]);
        let high_hash = accept_large(&authority, high, 5_000_000, 1_000);
        let mut nonce = 10u32;
        for _ in 0..groups {
            let p1 = accept_large(&authority, padded_tx(nonce, 295_000, &[]), 600_000, 1_000);
            nonce += 1;
            let p2 = accept_large(&authority, padded_tx(nonce, 295_000, &[]), 600_000, 1_000);
            nonce += 1;
            let deps = [OutPoint::new(p1, 0), OutPoint::new(p2, 0)];
            for _ in 0..98 {
                accept_large(&authority, padded_tx(nonce, 0, &deps), 6_000_000, 1_000);
                nonce += 1;
            }
        }
        let low = padded_tx(nonce, 190_000, &[]);
        let low_hash = accept_large(&authority, low, 800_000, 1_000);

        let captured = authority.capture_accepted();
        assert!(!captured.dependencies.no_pool_parents);
        let max_ancestors = 1_000;
        let big = TemplatePackingLimits::new(596_000, 3_500_000_000);
        let small = TemplatePackingLimits::new(586_000, 3_500_000_000);

        let mut warm_cache = Cache::default();
        let sel = warm_cache
            .selection_captured(&captured, max_ancestors)
            .unwrap();
        let (initial, _, _) = warm_cache
            .pack_transactions(&sel, &captured, max_ancestors, big)
            .unwrap();
        assert_eq!(initial.len(), expect_initial_len, "groups={groups} initial");
        assert_eq!(initial[0].transaction().hash(), high_hash);

        let (warm, _, _) = warm_cache
            .pack_transactions(&sel, &captured, max_ancestors, small)
            .unwrap();
        let mut cold_cache = Cache::default();
        let cold_sel = cold_cache
            .selection_captured(&captured, max_ancestors)
            .unwrap();
        let (cold, _, _) = cold_cache
            .pack_transactions(&cold_sel, &captured, max_ancestors, small)
            .unwrap();

        assert_eq!(
            cold.len(),
            3,
            "groups={groups} cold should pack high + low + parent"
        );
        assert!(cold.iter().any(|e| e.transaction().hash() == low_hash));
        assert_same_packing(warm, cold, &format!("shared-ancestor groups={groups}"));
    }

    // 2. Independent fast path around exact 3,999 / 4,000 / 4,001 failure-bound crossings.
    for medium_count in [3_999usize, 4_000, 4_001] {
        let authority = store_with_config(&large_cfg);
        let high = padded_tx(1, 2_000, &[]);
        let high_size = high.data().serialized_size_in_block();
        accept_large(&authority, high, 5_000_000, 1_000);
        let med_template = padded_tx(2, 9_000, &[]);
        let med_size = med_template.data().serialized_size_in_block();
        for i in 0..medium_count {
            accept_large(
                &authority,
                padded_tx(10 + i as u32, 9_000, &[]),
                1_000_000,
                1_000,
            );
        }
        let low = padded_tx(100_000, 2_000, &[]);
        accept_large(&authority, low, 50_000, 1_000);

        let captured = authority.capture_accepted();
        assert!(captured.dependencies.no_pool_parents);
        let big = TemplatePackingLimits::new(med_size + high_size - 1, u64::MAX);
        let small = TemplatePackingLimits::new(med_size - 1, u64::MAX);
        let max_ancestors = config().max_ancestors_count;

        let mut warm_cache = Cache::default();
        let sel = warm_cache
            .selection_captured(&captured, max_ancestors)
            .unwrap();
        let (initial, _, _) = warm_cache
            .pack_transactions(&sel, &captured, max_ancestors, big)
            .unwrap();
        // `>` check triggers break on the 4,001st consecutive failure.
        assert_eq!(
            initial.len(),
            if medium_count > 4_000 { 1 } else { 2 },
            "medium_count={medium_count} initial"
        );
        let (warm, _, _) = warm_cache
            .pack_transactions(&sel, &captured, max_ancestors, small)
            .unwrap();
        let mut cold_cache = Cache::default();
        let cold_sel = cold_cache
            .selection_captured(&captured, max_ancestors)
            .unwrap();
        let (cold, _, _) = cold_cache
            .pack_transactions(&cold_sel, &captured, max_ancestors, small)
            .unwrap();
        assert_eq!(
            cold.len(),
            2,
            "medium_count={medium_count} small fits high+low"
        );
        assert_same_packing(
            warm,
            cold,
            &format!("independent medium_count={medium_count}"),
        );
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
                    // Pair transactions on external cells to create read-before-spend
                    // edges and occasional mutual read/spend cycles.
                    let cell_a = OutPoint::new(Byte32::new([(i % 5 + 1) as u8; 32]), 0);
                    let cell_b = OutPoint::new(Byte32::new([((i + 1) % 5 + 1) as u8; 32]), 0);
                    if i % 4 == 0 {
                        builder = builder
                            .input(CellInput::new(
                                OutPoint::new(Byte32::new([0xa0 + i as u8; 32]), 0),
                                0,
                            ))
                            .cell_dep(CellDep::new_builder().out_point(cell_a).build());
                    } else if i % 4 == 1 {
                        builder = builder
                            .input(CellInput::new(
                                OutPoint::new(Byte32::new([0xb0 + i as u8; 32]), 0),
                                0,
                            ))
                            .cell_dep(CellDep::new_builder().out_point(cell_b).build());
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
                delete(&authority, authority.point(&pending).1.unwrap()).unwrap();
            }
            if step == 9 {
                // Same-hash exit and re-entry with different fee invalidates cached owners.
                let target_hash = accepted_hashes.last().unwrap().clone();
                let old_owner = authority.point(&target_hash).1.unwrap();
                let body = old_owner.transaction.as_ref().clone();
                delete(&authority, old_owner).unwrap();
                accept(&authority, body, 999_999, 500, Status::Proposed);
            }

            let captured = authority.capture_accepted();
            let warm_sel = cache.selection_captured(&captured, max_ancestors).unwrap();
            let (warm, _, _) = cache
                .pack_transactions(&warm_sel, &captured, max_ancestors, limits)
                .unwrap();

            let mut fresh = Cache::default();
            let fresh_sel = fresh.selection_captured(&captured, max_ancestors).unwrap();
            let (cold, _, _) = fresh
                .pack_transactions(&fresh_sel, &captured, max_ancestors, limits)
                .unwrap();

            let warm_hashes: Vec<_> = warm.iter().map(|e| e.transaction().hash()).collect();
            let cold_hashes: Vec<_> = cold.iter().map(|e| e.transaction().hash()).collect();
            assert_eq!(
                warm_hashes, cold_hashes,
                "{scenario} step {step} limits={limits:?}"
            );
            assert_eq!(
                (
                    warm.iter().map(|e| e.size).sum::<usize>(),
                    warm.iter().map(|e| e.cycles).sum::<u64>(),
                    warm.iter().map(|e| e.fee.as_u64()).sum::<u64>(),
                ),
                (
                    cold.iter().map(|e| e.size).sum::<usize>(),
                    cold.iter().map(|e| e.cycles).sum::<u64>(),
                    cold.iter().map(|e| e.fee.as_u64()).sum::<u64>(),
                ),
                "{scenario} step {step} totals mismatch"
            );
        }
    }
}

#[test]
fn cached_packed_validated_dao_tracks_cellbase_and_resets_on_invalidation() {
    use super::{Cache, ValidatedDao};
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

    // Cold pack starts with no cached DAO; recording directly in the returned
    // slot enables warm hits for the matching cellbase.
    let c1 = authority.capture_accepted();
    let sel1 = cache.selection_captured(&c1, max_ancestors).unwrap();
    let (_, dao_slot, _) = cache
        .pack_transactions(&sel1, &c1, max_ancestors, limits)
        .unwrap();
    assert!(dao_slot.is_none());
    *dao_slot = Some(ValidatedDao::new(cb_a, dao_a.clone()));

    let (_, hit_a, _) = cache
        .pack_transactions(&sel1, &c1, max_ancestors, limits)
        .unwrap();
    assert_eq!(hit_a.as_ref().and_then(|d| d.dao_for(cb_a)), Some(dao_a));

    // Different cellbase hash misses DAO while still reusing packed transactions.
    let (_, slot_b, _) = cache
        .pack_transactions(&sel1, &c1, max_ancestors, limits)
        .unwrap();
    assert!(slot_b.as_ref().and_then(|d| d.dao_for(cb_b)).is_none());
    *slot_b = Some(ValidatedDao::new(cb_b, dao_b.clone()));

    // Pure Pending churn preserves both CachedPacked and ValidatedDao.
    let pending = accept(&authority, tx(62_002), 800, 10, Status::Pending);
    let c2 = authority.capture_accepted();
    let sel2 = cache.selection_captured(&c2, max_ancestors).unwrap();
    let (_, hit_b, _) = cache
        .pack_transactions(&sel2, &c2, max_ancestors, limits)
        .unwrap();
    assert_eq!(hit_b.as_ref().and_then(|d| d.dao_for(cb_b)), Some(dao_b));
    delete(&authority, authority.point(&pending).1.unwrap()).unwrap();

    // Removing and re-adding Proposed tx invalidates CachedPacked and clears ValidatedDao.
    let old = authority.point(&p1).1.unwrap();
    let body = old.transaction.as_ref().clone();
    delete(&authority, old).unwrap();
    accept(&authority, body, 500, 10, Status::Proposed);
    let c3 = authority.capture_accepted();
    let sel3 = cache.selection_captured(&c3, max_ancestors).unwrap();
    let (_, after_readd, _) = cache
        .pack_transactions(&sel3, &c3, max_ancestors, limits)
        .unwrap();
    assert!(after_readd.is_none());
    *after_readd = Some(ValidatedDao::new(cb_b, Byte32::new([0xcc; 32])));

    // Advancing chain view invalidates ValidatedDao.
    let next_snap = authority.snapshot().1;
    install_snapshot(&authority, next_snap, Vec::new()).unwrap();
    let c4 = authority.capture_accepted();
    let sel4 = cache.selection_captured(&c4, max_ancestors).unwrap();
    let (_, after_view, _) = cache
        .pack_transactions(&sel4, &c4, max_ancestors, limits)
        .unwrap();
    assert!(after_view.is_none());
}
