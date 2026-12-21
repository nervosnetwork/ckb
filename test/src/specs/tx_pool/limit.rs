use super::utils::get_pool_entries;
use crate::{
    Node, Spec,
    util::{
        cell::gen_spendable, check::is_transaction_committed,
        transaction::always_success_transaction,
    },
};
use ckb_jsonrpc_types::Status;
use ckb_logger::info;
use ckb_types::{
    core::{DepType, FeeRate, cell::CellMetaBuilder},
    packed::CellDepBuilder,
};

use ckb_types::{packed::OutPoint, prelude::*};

pub struct SizeLimit;

const MAX_MEM_SIZE_FOR_SIZE_LIMIT: usize = 2000;

impl Spec for SizeLimit {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node = &nodes[0];

        info!("Generate DEFAULT_TX_PROPOSAL_WINDOW block on node");
        node.mine_until_out_bootstrap_period();

        info!("Generate 1 tx on node");
        let mut txs_hash = Vec::new();
        let tx = node.new_transaction_spend_tip_cellbase();
        let mut hash = node.submit_transaction(&tx);
        txs_hash.push(hash.clone());

        let tx_pool_info = node.get_tip_tx_pool_info();
        let one_tx_size = tx_pool_info.total_tx_size.value();
        let one_tx_cycles = tx_pool_info.total_tx_cycles.value();

        info!(
            "one_tx_cycles: {}, one_tx_size: {}",
            one_tx_cycles, one_tx_size
        );

        assert!(MAX_MEM_SIZE_FOR_SIZE_LIMIT as u64 > one_tx_size * 2);

        let max_tx_num = (MAX_MEM_SIZE_FOR_SIZE_LIMIT as u64) / one_tx_size;

        info!("Generate as much as possible txs on : {}", max_tx_num);
        (0..(max_tx_num - 1)).for_each(|_| {
            let tx = node.new_transaction(hash.clone());
            hash = node.rpc_client().send_transaction(tx.data().into());
            txs_hash.push(hash.clone());
        });

        info!("The next tx reach size limit");
        let overflow = node.new_transaction(hash);
        let before = get_pool_entries(node);
        let error = node
            .rpc_client()
            .send_transaction_result(overflow.data().into())
            .expect_err("the dependent beyond the serialized limit must be rejected");
        assert!(
            error.to_string().contains("PoolIsFull"),
            "unexpected capacity rejection: {error}"
        );
        assert_eq!(
            get_pool_entries(node),
            before,
            "rejected admission must preserve every incumbent"
        );
        node.assert_tx_pool_serialized_size((max_tx_num) * one_tx_size);
        let last =
            node.mine_with_blocking(|template| template.proposals.len() != max_tx_num as usize);
        node.assert_tx_pool_serialized_size(max_tx_num * one_tx_size);
        node.mine_with_blocking(|template| template.number.value() != (last + 1));
        node.mine_with_blocking(|template| template.transactions.len() != max_tx_num as usize);
        node.assert_tx_pool_serialized_size(0);
        node.submit_transaction(&overflow);
        node.assert_tx_pool_serialized_size(one_tx_size);
    }

    fn modify_app_config(&self, config: &mut ckb_app_config::CKBAppConfig) {
        config.tx_pool.max_tx_pool_size = MAX_MEM_SIZE_FOR_SIZE_LIMIT;
        config.tx_pool.min_fee_rate = FeeRate::zero();
    }
}

pub struct TxPoolLimitAncestorCount;
impl Spec for TxPoolLimitAncestorCount {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &nodes[0];

        let initial_inputs = gen_spendable(node0, 3100);
        let input_a = &initial_inputs[0];

        // Commit transaction root on-chain so its output is a live confirmed cell.
        let tx_a = {
            let tx_a = always_success_transaction(node0, input_a);
            node0.submit_transaction(&tx_a);
            node0.mine_until_bool(|| is_transaction_committed(node0, &tx_a));
            tx_a
        };

        let cell_dep = CellDepBuilder::default()
            .dep_type(DepType::Code)
            .out_point(OutPoint::new(tx_a.hash(), 0))
            .build();

        // Create 2,000 transactions that read confirmed tx_a's output as a cell dep.
        // Relation-3 conditional readers are not causal ancestors of a later spender,
        // so this fanout must never consume the spender's ancestor or family budget.
        let mut cell_ref_txs = vec![];
        for i in 1..=2000 {
            let cur = always_success_transaction(node0, initial_inputs.get(i).unwrap());
            let cur = cur.as_advanced_builder().cell_dep(cell_dep.clone()).build();
            let res = node0
                .rpc_client()
                .send_transaction_result(cur.data().into());
            assert!(res.is_ok());
            cell_ref_txs.push(cur.clone());
        }

        // Create a new transaction that consumes the shared confirmed cell dep.
        let input = CellMetaBuilder::from_cell_output(tx_a.output(0).unwrap(), Default::default())
            .out_point(OutPoint::new(tx_a.hash(), 0))
            .build();
        let last = always_success_transaction(node0, &input);

        // The spender has zero unconfirmed causal ancestors. The 2,000 readers
        // coexist and are ordered before the spender only if selected into
        // the same block template.
        let before = node0.get_tip_tx_pool_info();
        let res = node0
            .rpc_client()
            .send_transaction_result(last.data().into());
        assert!(
            res.is_ok(),
            "conditional readers are not ancestors: {res:?}"
        );
        let after = node0.get_tip_tx_pool_info();
        assert_eq!(after.pending.value(), before.pending.value() + 1);
        assert_eq!(before.proposed, after.proposed);
        assert_eq!(before.orphan, after.orphan);
        assert!(after.total_tx_size > before.total_tx_size);
        assert!(after.total_tx_cycles > before.total_tx_cycles);
        for tx in &cell_ref_txs {
            let result = node0
                .rpc_client()
                .get_transaction_with_verbosity(tx.hash(), 2);
            assert!(matches!(result.tx_status.status, Status::Pending));
        }

        // create a transaction chain
        let input_c = &initial_inputs[2001];
        // Commit transaction root
        let tx_c = {
            let tx_c = always_success_transaction(node0, input_c);
            node0.submit_transaction(&tx_c);
            tx_c
        };

        let mut prev = tx_c;
        // Create an unconfirmed causal chain up to the single-mutation removable
        // family budget (100 txs including tx_c).
        for i in 0..100 {
            let input =
                CellMetaBuilder::from_cell_output(prev.output(0).unwrap(), Default::default())
                    .out_point(OutPoint::new(prev.hash(), 0))
                    .build();
            let cur = always_success_transaction(node0, &input);
            let res = node0
                .rpc_client()
                .send_transaction_result(cur.data().into());
            prev = cur.clone();
            if i >= 99 {
                assert!(res.is_err());
                let msg = res.err().unwrap().to_string();
                assert!(msg.contains("PoolIsFull"), "unexpected rejection: {msg}");
            } else {
                assert!(
                    res.is_ok(),
                    "tx #{i} should fit within removable family: {res:?}"
                );
            }
        }

        // Independently exercise `max_ancestors_count = 1000` (-1105) via a
        // multi-root merging DAG: 11 independent chains of 91 txs each keep
        // every root's surviving family <= 92 <= 100, while a merge spending
        // all 11 chain tips has 1001 strict ancestors (+ self = 1002 > 1000).
        let mut chain_tips = Vec::with_capacity(11);
        for root_idx in 0..11usize {
            let root_input = &initial_inputs[2002 + root_idx];
            let mut prev = always_success_transaction(node0, root_input);
            node0.submit_transaction(&prev);
            for _ in 1..91 {
                let input =
                    CellMetaBuilder::from_cell_output(prev.output(0).unwrap(), Default::default())
                        .out_point(OutPoint::new(prev.hash(), 0))
                        .build();
                let cur = always_success_transaction(node0, &input);
                node0.submit_transaction(&cur);
                prev = cur;
            }
            chain_tips.push(prev);
        }
        let merge_tx = {
            let base = always_success_transaction(node0, &initial_inputs[2013]);
            let mut builder = base.as_advanced_builder();
            for tip_tx in &chain_tips {
                builder = builder.cell_dep(
                    CellDepBuilder::default()
                        .dep_type(DepType::Code)
                        .out_point(OutPoint::new(tip_tx.hash(), 0))
                        .build(),
                );
            }
            builder.build()
        };
        let merge_res = node0
            .rpc_client()
            .send_transaction_result(merge_tx.data().into());
        assert!(merge_res.is_err());
        let merge_msg = merge_res.err().unwrap().to_string();
        assert!(
            merge_msg.contains("PoolRejectedTransactionByMaxAncestorsCountLimit"),
            "expected max_ancestors_count rejection, got: {merge_msg}"
        );
    }
}
