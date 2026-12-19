use crate::tests::{RpcTestRequest, always_success_transaction, setup::setup_rpc_test_suite};
use ckb_store::ChainStore;
use ckb_test_chain_utils::{always_success_cell, always_success_consensus};
use ckb_types::{
    core::{Capacity, TransactionBuilder, capacity_bytes},
    packed::{self, CellDep, CellInput, CellOutputBuilder, OutPoint},
    prelude::*,
};
use serde_json::json;
use std::sync::Arc;

#[test]
#[ignore]
fn test_get_block_template_cache() {
    // The shared fork fixture can populate uncles before the first template read.
    let suite = setup_rpc_test_suite(20, Some(always_success_consensus()), false);
    // block template cache will expire when new uncle block is added to the chain
    {
        let response_old = suite.rpc(&RpcTestRequest {
            id: 42,
            jsonrpc: "2.0".to_string(),
            method: "get_block_template".to_string(),
            params: vec![],
        });

        assert_eq!(response_old.result["uncles"], json!([]));
        let store = suite.shared.store();
        let tip = store.get_tip_header().unwrap();
        let parent = store.get_block(&tip.parent_hash()).unwrap();
        let fork_block = parent
            .as_advanced_builder()
            .header(
                parent
                    .header()
                    .as_advanced_builder()
                    .timestamp(parent.header().timestamp() + 1)
                    .build(),
            )
            .build();
        suite
            .chain_controller
            .blocking_process_block(Arc::new(fork_block))
            .expect("processing new block should be ok");

        suite.wait_block_template_array_ge("uncles", 1);
    }

    // block template cache will expire when new transaction is added to the pool
    {
        let response_old = suite.rpc(&RpcTestRequest {
            id: 42,
            jsonrpc: "2.0".to_string(),
            method: "get_block_template".to_string(),
            params: vec![],
        });

        assert_eq!(response_old.result["proposals"], json!([]));
        let store = suite.shared.store();
        let tip = store.get_tip_header().unwrap();
        let tip_block = store.get_block(&tip.hash()).unwrap();
        let previous_output = OutPoint::new(tip_block.transactions().first().unwrap().hash(), 0);

        let input = CellInput::new(previous_output, 0);
        let output = CellOutputBuilder::default()
            .capacity(capacity_bytes!(100))
            .lock(always_success_cell().2.clone())
            .build();
        let cell_dep = CellDep::new_builder()
            .out_point(OutPoint::new(always_success_transaction().hash(), 0))
            .build();
        let tx = TransactionBuilder::default()
            .input(input)
            .output(output)
            .output_data(packed::Bytes::default())
            .cell_dep(cell_dep)
            .build();

        let new_tx: ckb_jsonrpc_types::Transaction = tx.data().into();
        suite.rpc(&RpcTestRequest {
            id: 42,
            jsonrpc: "2.0".to_string(),
            method: "send_transaction".to_string(),
            params: vec![json!(new_tx), json!("passthrough")],
        });

        suite.wait_block_template_array_ge("proposals", 1);
    }
}
