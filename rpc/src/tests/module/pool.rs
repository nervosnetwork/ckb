use ckb_store::ChainStore;
use ckb_test_chain_utils::{always_success_cell, always_success_consensus, ckb_testnet_consensus};
use ckb_types::{
    core::{self, Capacity, TransactionBuilder},
    packed::{self, CellDep, CellInput, CellOutputBuilder, OutPoint},
    prelude::*,
};
use serde_json::json;

use crate::{
    module::pool::WellKnownScriptsOnlyValidator,
    tests::{RpcTestRequest, always_success_transaction},
};

#[test]
fn test_default_outputs_validator() {
    let consensus = ckb_testnet_consensus();
    let validator = WellKnownScriptsOnlyValidator::new(&consensus, &[], &[]);

    {
        let type_hash = consensus
            .secp256k1_blake160_sighash_all_type_hash()
            .unwrap();
        // valid output lock
        let tx = build_tx(&type_hash, core::ScriptHashType::Type, vec![1; 20]);
        assert!(validator.validate(&tx).is_ok());

        // invalid args len
        let tx = build_tx(&type_hash, core::ScriptHashType::Type, vec![1; 19]);
        assert!(validator.validate(&tx).is_err());

        // invalid hash type
        let tx = build_tx(&type_hash, core::ScriptHashType::Data, vec![1; 20]);
        assert!(validator.validate(&tx).is_err());

        // invalid code hash
        let tx = build_tx(
            &consensus.dao_type_hash(),
            core::ScriptHashType::Type,
            vec![1; 20],
        );
        assert!(validator.validate(&tx).is_err());
    }

    {
        let type_hash = consensus
            .secp256k1_blake160_multisig_all_type_hash()
            .unwrap();
        // valid output lock
        let tx = build_tx(&type_hash, core::ScriptHashType::Type, vec![1; 20]);
        assert!(validator.validate(&tx).is_ok());

        // valid output lock
        let since: u64 = (0b1100_0000 << 56) | 42; // relative timestamp 42 seconds
        let mut args = vec![1; 20];
        args.extend_from_slice(&since.to_le_bytes());
        let tx = build_tx(&type_hash, core::ScriptHashType::Type, args);
        assert!(validator.validate(&tx).is_ok());

        // invalid args len
        let tx = build_tx(&type_hash, core::ScriptHashType::Type, vec![1; 19]);
        assert!(validator.validate(&tx).is_err());

        // invalid hash type
        let tx = build_tx(&type_hash, core::ScriptHashType::Data, vec![1; 20]);
        assert!(validator.validate(&tx).is_err());

        // invalid since args format
        let tx = build_tx(&type_hash, core::ScriptHashType::Type, vec![1; 28]);
        assert!(validator.validate(&tx).is_err());
    }

    {
        let lock_type_hash = consensus
            .secp256k1_blake160_multisig_all_type_hash()
            .unwrap();
        let type_type_hash = consensus.dao_type_hash();
        // valid output lock
        let tx = build_tx_with_type(
            &lock_type_hash,
            core::ScriptHashType::Type,
            vec![1; 20],
            &type_type_hash,
            core::ScriptHashType::Type,
        );
        assert!(validator.validate(&tx).is_ok());

        // valid output lock
        let since: u64 = (0b0010_0000 << 56) | 42; // absolute epoch
        let mut args = vec![1; 20];
        args.extend_from_slice(&since.to_le_bytes());
        let tx = build_tx_with_type(
            &lock_type_hash,
            core::ScriptHashType::Type,
            args,
            &type_type_hash,
            core::ScriptHashType::Type,
        );
        assert!(validator.validate(&tx).is_ok());

        // invalid since arg lock
        let since: u64 = (0b1100_0000 << 56) | 42; // relative timestamp 42 seconds
        let mut args = vec![1; 20];
        args.extend_from_slice(&since.to_le_bytes());
        let tx = build_tx_with_type(
            &lock_type_hash,
            core::ScriptHashType::Type,
            args,
            &type_type_hash,
            core::ScriptHashType::Type,
        );
        assert!(validator.validate(&tx).is_err());

        // invalid since args type
        let tx = build_tx_with_type(
            &lock_type_hash,
            core::ScriptHashType::Type,
            vec![1; 20],
            &type_type_hash,
            core::ScriptHashType::Data,
        );
        assert!(validator.validate(&tx).is_err());

        // invalid code hash
        let tx = build_tx_with_type(
            &lock_type_hash,
            core::ScriptHashType::Type,
            vec![1; 20],
            &lock_type_hash,
            core::ScriptHashType::Type,
        );
        assert!(validator.validate(&tx).is_err());
    }
}

#[test]
fn timed_out_submission_still_completes_after_verification_resumes() {
    use std::time::{Duration, Instant};

    let suite = crate::tests::setup::setup_rpc_test_suite(20, None);
    let tip = suite.shared.store().get_tip_header().unwrap();
    let block = suite.shared.store().get_block(&tip.hash()).unwrap();
    let transaction = TransactionBuilder::default()
        .input(CellInput::new(
            OutPoint::new(block.transactions()[0].hash(), 0),
            0,
        ))
        .output(
            CellOutputBuilder::default()
                .capacity(Capacity::bytes(100).unwrap())
                .lock(always_success_cell().2.clone())
                .build(),
        )
        .output_data(packed::Bytes::default())
        .cell_dep(
            CellDep::new_builder()
                .out_point(OutPoint::new(always_success_transaction().hash(), 0))
                .build(),
        )
        .build();
    let request = RpcTestRequest {
        id: 42,
        jsonrpc: "2.0".to_owned(),
        method: "send_transaction".to_owned(),
        params: vec![
            json!(ckb_jsonrpc_types::Transaction::from(transaction.data())),
            json!("passthrough"),
        ],
    };
    let controller = suite.shared.tx_pool_controller();
    let preview = controller.test_accept_tx(transaction.clone()).unwrap();
    assert!(
        preview.is_ok(),
        "submission fixture must be valid: {preview:?}"
    );
    controller.suspend_chunk_process().unwrap();
    // The existing HTTP deadline must run while submission awaits the pool.
    // Bound the client as well so a blocking-handler regression cannot hang.
    let response = suite
        .rpc_client
        .post(&suite.rpc_uri)
        .timeout(Duration::from_secs(35))
        .json(&request)
        .send();
    controller.continue_chunk_process().unwrap();
    assert_eq!(
        response.unwrap().status(),
        reqwest::StatusCode::REQUEST_TIMEOUT
    );

    // A timeout abandons the reply, not the service-owned transaction. Observe
    // accepted membership after Resume instead of assuming a completion delay.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (status, _) = controller
            .get_tx_status(transaction.hash())
            .unwrap()
            .unwrap();
        if status == core::tx_pool::TxStatus::Pending {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed-out submission did not complete: {status:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let duplicate = suite.rpc(&request);
    assert_eq!(duplicate.error["code"], -1107);
}

#[test]
fn timed_out_submission_during_active_verification_completes_once_and_reclaims_capacity() {
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::{Duration, Instant};

    let suite = crate::tests::setup::setup_rpc_test_suite(20, None);
    let tip = suite.shared.store().get_tip_header().unwrap();
    let block = suite.shared.store().get_block(&tip.hash()).unwrap();
    let transaction = TransactionBuilder::default()
        .input(CellInput::new(
            OutPoint::new(block.transactions()[0].hash(), 0),
            0,
        ))
        .output(
            CellOutputBuilder::default()
                .capacity(Capacity::bytes(100).unwrap())
                .lock(always_success_cell().2.clone())
                .build(),
        )
        .output_data(packed::Bytes::default())
        .cell_dep(
            CellDep::new_builder()
                .out_point(OutPoint::new(always_success_transaction().hash(), 0))
                .build(),
        )
        .build();
    let request = RpcTestRequest {
        id: 43,
        jsonrpc: "2.0".to_owned(),
        method: "send_transaction".to_owned(),
        params: vec![
            json!(ckb_jsonrpc_types::Transaction::from(transaction.data())),
            json!("passthrough"),
        ],
    };
    let controller = suite.shared.tx_pool_controller();
    let mut new_tx_rx = suite.shared.async_handle().block_on(
        suite
            .shared
            .notify_controller()
            .subscribe_new_transaction("http_408_active_verify_regression".to_owned()),
    );

    let target_hash = transaction.hash();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Arc::new(Mutex::new(release_rx));
    controller
        .set_verify_observer(Some(Arc::new(move |hash| {
            if hash == &target_hash {
                let thread_name = std::thread::current()
                    .name()
                    .unwrap_or("unnamed")
                    .to_owned();
                let _ = entered_tx.send(thread_name);
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(45));
            }
        })))
        .expect("install verify observer");

    let client = suite.rpc_client.clone();
    let uri = suite.rpc_uri.clone();
    let req_clone = request.clone();
    let (resp_tx, resp_rx) = mpsc::channel();
    let caller = std::thread::spawn(move || {
        let response = client
            .post(uri)
            .timeout(Duration::from_secs(40))
            .json(&req_clone)
            .send()
            .unwrap();
        let _ = resp_tx.send(response.status());
    });

    // 1. Observe that active verification has started off the HTTP thread.
    let worker_name = entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("target transaction must reach active verification");
    assert!(
        worker_name.starts_with("TxPoolCpu-"),
        "local verification must run on a dedicated compute worker, got {worker_name}"
    );
    assert_eq!(controller.inflight_requests(), 1);

    // 2. HTTP deadline must return 408 independently before verification is released.
    let status = resp_rx
        .recv_timeout(Duration::from_secs(32))
        .expect("HTTP timeout must return 408 before verification finishes");
    assert_eq!(status, reqwest::StatusCode::REQUEST_TIMEOUT);
    caller.join().unwrap();
    assert_eq!(
        controller.inflight_requests(),
        1,
        "admitted work must retain its ordinary capacity permit until completion"
    );

    // 3. Release verification and confirm single admission, single notification,
    //    and complete capacity reclamation.
    release_tx.send(()).unwrap();
    controller
        .set_verify_observer(None)
        .expect("clear verify observer");

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (tx_status, _) = controller
            .get_tx_status(transaction.hash())
            .unwrap()
            .unwrap();
        if tx_status == core::tx_pool::TxStatus::Pending && controller.inflight_requests() == 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed-out submission did not settle or reclaim capacity: status={tx_status:?}, inflight={}",
            controller.inflight_requests()
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let mut target_notifications = 0usize;
    let notify_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < notify_deadline {
        let entry = suite.shared.async_handle().block_on(async {
            tokio::time::timeout(Duration::from_millis(100), new_tx_rx.recv()).await
        });
        match entry {
            Ok(Some(entry)) if entry.transaction.hash() == transaction.hash() => {
                target_notifications += 1;
                break;
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => {}
        }
    }
    // Confirm no duplicate notification arrives.
    let extra = suite.shared.async_handle().block_on(async {
        tokio::time::timeout(Duration::from_millis(200), new_tx_rx.recv()).await
    });
    if let Ok(Some(entry)) = extra
        && entry.transaction.hash() == transaction.hash()
    {
        target_notifications += 1;
    }
    assert_eq!(
        target_notifications, 1,
        "admitted transaction must notify exactly once"
    );

    assert_eq!(controller.get_tx_pool_info().unwrap().pending_size, 1);
    assert_eq!(controller.inflight_requests(), 0);
    let duplicate = suite.rpc(&request);
    assert_eq!(duplicate.error["code"], -1107);
}

#[test]
#[ignore]
fn test_send_transaction_exceeded_maximum_ancestors_count() {
    const MAX_FAMILY_COUNT: usize = 100;
    const MAX_ANCESTORS_COUNT: usize = 1000;

    let recent_dir = tempfile::tempdir().unwrap();
    let tx_pool_config = ckb_app_config::TxPoolConfig {
        recent_reject: recent_dir.path().join("recent_reject"),
        ..Default::default()
    };
    let suite = crate::tests::setup::setup_rpc_test_suite_with_tx_pool_config(
        25,
        Some(always_success_consensus()),
        Some(tx_pool_config),
    );
    let store = suite.shared.store();
    let tip = store.get_tip_header().unwrap();
    let tip_block = store.get_block(&tip.hash()).unwrap();
    let cell_dep = CellDep::new_builder()
        .out_point(OutPoint::new(always_success_transaction().hash(), 0))
        .build();
    let send_tx = |tx: &core::TransactionView| {
        let new_tx: ckb_jsonrpc_types::Transaction = tx.data().into();
        suite.rpc(&RpcTestRequest {
            id: 42,
            jsonrpc: "2.0".to_string(),
            method: "send_transaction".to_string(),
            params: vec![json!(new_tx), json!("passthrough")],
        })
    };

    // 1. Single-root linear chain enforces the 100-tx per-transition removable
    //    family cap (-1106 PoolIsFull) and leaves the first 100 txs intact.
    let mut parent_tx_hash = tip_block.transactions().first().unwrap().hash();
    for i in 0..=MAX_FAMILY_COUNT {
        let input = CellInput::new(OutPoint::new(parent_tx_hash.clone(), 0), 0);
        let output = CellOutputBuilder::default()
            .capacity(
                Capacity::bytes(1000)
                    .unwrap()
                    .safe_sub(Capacity::shannons((i as u64) * 41 * 1000))
                    .unwrap(),
            )
            .lock(always_success_cell().2.clone())
            .build();
        let tx = TransactionBuilder::default()
            .input(input)
            .output(output)
            .output_data(packed::Bytes::default())
            .cell_dep(cell_dep.clone())
            .build();
        let response = send_tx(&tx);
        if i < MAX_FAMILY_COUNT {
            assert_eq!(response.error.to_string(), "null");
        } else {
            assert_eq!(response.error["code"], -1106);
            assert!(
                response
                    .error
                    .to_string()
                    .contains("per-transition limit of 100"),
                "unexpected error: {}",
                response.error
            );
        }
        parent_tx_hash = tx.hash();
    }
    let info = suite.rpc(&RpcTestRequest {
        id: 42,
        jsonrpc: "2.0".to_string(),
        method: "tx_pool_info".to_string(),
        params: vec![],
    });
    assert_eq!(info.result["pending"], format!("0x{MAX_FAMILY_COUNT:x}"));

    // 2. Multi-root merging DAG enforces `max_ancestors_count = 1000` (-1105)
    //    independently while every root's surviving family stays <= 92 <= 100.
    //    10 roots * 91 + 1 root * 89 = 999 strict ancestors (+ self = 1000, allowed);
    //    extending the 11th chain to 90 gives 1000 strict ancestors (+ self = 1001, rejected).
    let mut chain_tips = Vec::with_capacity(11);
    for root_idx in 0..11usize {
        let block_hash = store
            .get_block_hash((root_idx + 12) as u64)
            .expect("setup builds 25 blocks");
        let block = store.get_block(&block_hash).unwrap();
        let mut parent = block.transactions().first().unwrap().hash();
        let chain_len = if root_idx < 10 { 91 } else { 89 };
        let mut last_capacity = Capacity::bytes(1000).unwrap();
        for step in 0..chain_len {
            last_capacity = last_capacity
                .safe_sub(Capacity::shannons(41 * 1000))
                .unwrap();
            let tx = TransactionBuilder::default()
                .input(CellInput::new(OutPoint::new(parent.clone(), 0), 0))
                .output(
                    CellOutputBuilder::default()
                        .capacity(last_capacity)
                        .lock(always_success_cell().2.clone())
                        .build(),
                )
                .output_data(packed::Bytes::default())
                .cell_dep(cell_dep.clone())
                .build();
            let response = send_tx(&tx);
            assert_eq!(
                response.error.to_string(),
                "null",
                "root {root_idx} step {step} failed: {}",
                response.error
            );
            parent = tx.hash();
        }
        chain_tips.push((parent, last_capacity));
    }
    assert_eq!(10 * 91 + 89 + 1, MAX_ANCESTORS_COUNT);

    let build_merge = |tips: &[(packed::Byte32, Capacity)]| {
        let total_input = tips
            .iter()
            .try_fold(Capacity::zero(), |acc, (_, cap)| acc.safe_add(*cap))
            .unwrap();
        let mut builder = TransactionBuilder::default().cell_dep(cell_dep.clone());
        for (hash, _) in tips {
            builder = builder.input(CellInput::new(OutPoint::new(hash.clone(), 0), 0));
        }
        builder
            .output(
                CellOutputBuilder::default()
                    .capacity(
                        total_input
                            .safe_sub(Capacity::shannons(500 * 1000))
                            .unwrap(),
                    )
                    .lock(always_success_cell().2.clone())
                    .build(),
            )
            .output_data(packed::Bytes::default())
            .build()
    };

    // Exact boundary: 999 strict ancestors (+ self = 1000) succeeds in dry run.
    let merge_at_limit = build_merge(&chain_tips);
    let accept_response = suite.rpc(&RpcTestRequest {
        id: 42,
        jsonrpc: "2.0".to_string(),
        method: "test_tx_pool_accept".to_string(),
        params: vec![
            json!(ckb_jsonrpc_types::Transaction::from(merge_at_limit.data())),
            json!("passthrough"),
        ],
    });
    assert_eq!(
        accept_response.error.to_string(),
        "null",
        "999 strict ancestors (+ self = 1000) should pass: {}",
        accept_response.error
    );

    // One more ancestor on chain 10 -> 1000 strict ancestors (+ self = 1001 > 1000)
    // hits -1105 ExceededMaximumAncestorsCount (each root's family is still <= 92 <= 100).
    let (last_parent, last_cap) = chain_tips.pop().unwrap();
    let next_cap = last_cap.safe_sub(Capacity::shannons(41 * 1000)).unwrap();
    let tx_90 = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::new(last_parent, 0), 0))
        .output(
            CellOutputBuilder::default()
                .capacity(next_cap)
                .lock(always_success_cell().2.clone())
                .build(),
        )
        .output_data(packed::Bytes::default())
        .cell_dep(cell_dep.clone())
        .build();
    assert_eq!(send_tx(&tx_90).error.to_string(), "null");
    chain_tips.push((tx_90.hash(), next_cap));

    let merge_over_limit = build_merge(&chain_tips);
    let response = send_tx(&merge_over_limit);
    assert_eq!(response.error["code"], -1105);
    assert!(
        response
            .error
            .to_string()
            .contains("ExceededMaximumAncestorsCount"),
        "unexpected error: {}",
        response.error
    );

    // 3. `send_test_transaction` queues a distinct 1,001-ancestor transaction
    //    synchronously (returning its tx hash) and records the -1105 rejection
    //    asynchronously, observable via `get_transaction`.
    let orig_output = merge_over_limit.outputs().get(0).unwrap();
    let orig_cap: Capacity = orig_output.capacity().unpack();
    let async_over_limit = merge_over_limit
        .as_advanced_builder()
        .set_outputs(vec![
            orig_output
                .as_builder()
                .capacity(orig_cap.safe_sub(Capacity::shannons(1)).unwrap().pack())
                .build(),
        ])
        .build();
    assert_ne!(async_over_limit.hash(), merge_over_limit.hash());
    let async_tx_json: ckb_jsonrpc_types::Transaction = async_over_limit.data().into();
    let queued = suite.rpc(&RpcTestRequest {
        id: 42,
        jsonrpc: "2.0".to_string(),
        method: "send_test_transaction".to_string(),
        params: vec![json!(async_tx_json), json!("passthrough")],
    });
    assert_eq!(
        queued.error.to_string(),
        "null",
        "send_test_transaction must enqueue synchronously: {}",
        queued.error
    );
    let expected_hash: ckb_types::H256 = async_over_limit.hash().unpack();
    assert_eq!(queued.result, json!(expected_hash));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let lookup = suite.rpc(&RpcTestRequest {
            id: 42,
            jsonrpc: "2.0".to_string(),
            method: "get_transaction".to_string(),
            params: vec![json!(expected_hash)],
        });
        assert_eq!(lookup.error.to_string(), "null");
        if lookup.result["tx_status"]["status"] == "rejected" {
            let reason = lookup.result["tx_status"]["reason"]
                .as_str()
                .unwrap_or_default();
            assert!(
                reason.contains("ExceededMaximumAncestorsCount"),
                "expected ExceededMaximumAncestorsCount async reason, got {reason:?}"
            );
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for async -1105 rejection: {}",
            lookup.result
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn test_get_transaction_min_replace_fee_quote_and_heavier_replacement() {
    let suite = crate::tests::setup_rpc_test_suite(20, Some(always_success_consensus()));
    let store = suite.shared.store();
    let tip = store.get_tip_header().unwrap();
    let tip_block = store.get_block(&tip.hash()).unwrap();
    let input = CellInput::new(
        OutPoint::new(tip_block.transactions().first().unwrap().hash(), 0),
        0,
    );
    let cell_dep = CellDep::new_builder()
        .out_point(OutPoint::new(always_success_transaction().hash(), 0))
        .build();
    let input_cap: Capacity = tip_block
        .transactions()
        .first()
        .unwrap()
        .outputs()
        .get(0)
        .unwrap()
        .capacity()
        .unpack();

    let build_spending = |fee_shannons: u64, witness_bytes: usize| {
        let mut builder = TransactionBuilder::default()
            .input(input.clone())
            .output(
                CellOutputBuilder::default()
                    .capacity(
                        input_cap
                            .safe_sub(Capacity::shannons(fee_shannons))
                            .unwrap(),
                    )
                    .lock(always_success_cell().2.clone())
                    .build(),
            )
            .output_data(packed::Bytes::default())
            .cell_dep(cell_dep.clone());
        if witness_bytes > 0 {
            builder = builder.witness(vec![0u8; witness_bytes].pack());
        }
        builder.build()
    };

    let original = build_spending(100_000, 0);
    let orig_json: ckb_jsonrpc_types::Transaction = original.data().into();
    let submitted = suite.rpc(&RpcTestRequest {
        id: 42,
        jsonrpc: "2.0".to_string(),
        method: "send_transaction".to_string(),
        params: vec![json!(orig_json), json!("passthrough")],
    });
    assert_eq!(submitted.error.to_string(), "null");

    let orig_hash: ckb_types::H256 = original.hash().unpack();
    let fetched = suite.rpc(&RpcTestRequest {
        id: 42,
        jsonrpc: "2.0".to_string(),
        method: "get_transaction".to_string(),
        params: vec![json!(orig_hash)],
    });
    assert_eq!(fetched.error.to_string(), "null");
    assert_eq!(fetched.result["tx_status"]["status"], "pending");
    let quoted_hex = fetched.result["min_replace_fee"]
        .as_str()
        .expect("pending tx must report min_replace_fee when min_rbf_rate > min_fee_rate");
    let quoted = u64::from_str_radix(quoted_hex.trim_start_matches("0x"), 16).unwrap();
    assert!(quoted > 100_000);

    // 1. Same-weight replacement succeeds in `test_tx_pool_accept` at exact quoted fee.
    let same_weight = build_spending(quoted, 0);
    assert_eq!(
        same_weight.data().serialized_size_in_block(),
        original.data().serialized_size_in_block()
    );
    let same_ok = suite.rpc(&RpcTestRequest {
        id: 42,
        jsonrpc: "2.0".to_string(),
        method: "test_tx_pool_accept".to_string(),
        params: vec![
            json!(ckb_jsonrpc_types::Transaction::from(same_weight.data())),
            json!("passthrough"),
        ],
    });
    assert_eq!(
        same_ok.error.to_string(),
        "null",
        "equal-weight replacement at exact quoted min_replace_fee must pass: {}",
        same_ok.error
    );

    // 2. Heavier replacement (extra witness bytes) fails RBF (-1111) at the
    //    incumbent-weight quote, and succeeds once fee covers its own weight.
    let heavy_at_quote = build_spending(quoted, 4_096);
    let heavy_rejected = suite.rpc(&RpcTestRequest {
        id: 42,
        jsonrpc: "2.0".to_string(),
        method: "test_tx_pool_accept".to_string(),
        params: vec![
            json!(ckb_jsonrpc_types::Transaction::from(heavy_at_quote.data())),
            json!("passthrough"),
        ],
    });
    assert_eq!(
        heavy_rejected.error["code"], -1111,
        "heavier candidate at incumbent quote must fail RBF: {}",
        heavy_rejected.error
    );

    let heavy_weight =
        core::tx_pool::get_transaction_weight(heavy_at_quote.data().serialized_size_in_block(), 0);
    let required = 100_000 + core::FeeRate::from_u64(1_500).fee(heavy_weight).as_u64() + 1_000;
    let heavy_valid = build_spending(required, 4_096);
    let heavy_ok = suite.rpc(&RpcTestRequest {
        id: 42,
        jsonrpc: "2.0".to_string(),
        method: "send_transaction".to_string(),
        params: vec![
            json!(ckb_jsonrpc_types::Transaction::from(heavy_valid.data())),
            json!("passthrough"),
        ],
    });
    assert_eq!(
        heavy_ok.error.to_string(),
        "null",
        "heavier replacement with weight-scaled fee must succeed: {}",
        heavy_ok.error
    );
}

fn build_tx(
    code_hash: &packed::Byte32,
    hash_type: core::ScriptHashType,
    args: Vec<u8>,
) -> core::TransactionView {
    let lock = packed::ScriptBuilder::default()
        .code_hash(code_hash.clone())
        .hash_type(hash_type)
        .args(args)
        .build();
    core::TransactionBuilder::default()
        .output(packed::CellOutput::new_builder().lock(lock).build())
        .build()
}

fn build_tx_with_type(
    lock_code_hash: &packed::Byte32,
    lock_hash_type: core::ScriptHashType,
    lock_args: Vec<u8>,
    type_code_hash: &packed::Byte32,
    type_hash_type: core::ScriptHashType,
) -> core::TransactionView {
    let lock = packed::ScriptBuilder::default()
        .code_hash(lock_code_hash.clone())
        .hash_type(lock_hash_type)
        .args(lock_args)
        .build();
    let type_ = packed::ScriptBuilder::default()
        .code_hash(type_code_hash.clone())
        .hash_type(type_hash_type)
        .build();
    core::TransactionBuilder::default()
        .output(
            packed::CellOutput::new_builder()
                .lock(lock)
                .type_(Some(type_))
                .build(),
        )
        .build()
}
