use crate::{
    Node, Spec,
    node::{wait_relay_protocols_connected, waiting_for_sync},
    rpc::RpcClient,
    util::{
        cell::gen_spendable,
        transaction::{
            always_success_transaction, always_success_transactions, get_tx_pool_conflicts,
        },
    },
    utils::wait_until,
};
use ckb_jsonrpc_types::Status;
use ckb_logger::info;
use ckb_types::{
    core::{Capacity, DepType, TransactionView, capacity_bytes, cell::CellMetaBuilder},
    packed::{Byte32, CellDep, CellDepBuilder, CellInput, CellOutputBuilder, OutPoint},
    prelude::*,
};
use std::sync::{Arc, Barrier};

pub struct RbfEnable;
impl Spec for RbfEnable {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &nodes[0];

        node0.mine_until_out_bootstrap_period();
        node0.new_block_with_blocking(|template| template.number.value() != 13);
        let tx_hash_0 = node0.generate_transaction();
        let tx1 = node0.new_transaction(tx_hash_0);

        let output = CellOutputBuilder::default()
            .capacity(capacity_bytes!(70))
            .build();

        let tx1 = tx1.as_advanced_builder().set_outputs(vec![output]).build();

        node0.rpc_client().send_transaction(tx1.data().into());
        let ret = node0
            .rpc_client()
            .get_transaction_with_verbosity(tx1.hash(), 2);

        assert_eq!(ret.min_replace_fee, None);
    }

    fn modify_app_config(&self, config: &mut ckb_app_config::CKBAppConfig) {
        config.tx_pool.min_rbf_rate = ckb_types::core::FeeRate(100);
        config.tx_pool.min_fee_rate = ckb_types::core::FeeRate(100);
    }
}

pub struct RbfBasic;
impl Spec for RbfBasic {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &nodes[0];

        node0.mine_until_out_bootstrap_period();
        node0.new_block_with_blocking(|template| template.number.value() != 13);
        let tx_hash_0 = node0.generate_transaction();
        info!("Generate 2 txs with same input");
        let tx1 = node0.new_transaction(tx_hash_0.clone());
        let tx2_temp = node0.new_transaction(tx_hash_0);
        let output = CellOutputBuilder::default()
            .capacity(capacity_bytes!(99))
            .build();

        let tx1 = tx1.as_advanced_builder().set_outputs(vec![output]).build();
        // assume tx1's replace fee is ok
        node0.rpc_client().send_transaction(tx1.data().into());
        let ret = node0
            .rpc_client()
            .get_transaction_with_verbosity(tx1.hash(), 2);
        // min_replace_fee is 363
        // fee is 100000000
        assert_eq!(ret.fee.unwrap().to_string(), "0x5f5e100");
        // replace fee is 100000363
        assert_eq!(ret.min_replace_fee.unwrap().to_string(), "0x5f5e26b");

        // Set tx2 fee to a higher value, tx1 capacity is 99, set tx2 capacity to 95 for +4 fee.
        let output = CellOutputBuilder::default()
            .capacity(capacity_bytes!(95))
            .build();

        let tx2 = tx2_temp
            .as_advanced_builder()
            .set_outputs(vec![output])
            .build();

        let res = node0
            .rpc_client()
            .send_transaction_result(tx2.data().into());
        assert!(res.is_ok(), "tx2 should replace with old tx");
        assert_eq!(get_tx_pool_conflicts(node0), vec![tx1.hash().into()]);

        let ret = node0
            .rpc_client()
            .get_transaction_with_verbosity(tx2.hash(), 2);
        // fee is 500000000
        assert!(ret.fee.unwrap().to_string() == "0x1dcd6500");
        // replace fee is 500000363
        assert!(ret.min_replace_fee.unwrap().to_string() == "0x1dcd666b");

        node0.mine_with_blocking(|template| template.proposals.len() != 2);
        node0.mine_with_blocking(|template| template.number.value() != 14);
        node0.mine_with_blocking(|template| template.transactions.len() != 2);

        let tip_block = node0.get_tip_block();
        let commit_txs_hash: Vec<_> = tip_block
            .transactions()
            .iter()
            .map(TransactionView::hash)
            .collect();

        // RBF (Replace-By-Fees) is enabled
        assert!(!commit_txs_hash.contains(&tx1.hash()));
        assert!(commit_txs_hash.contains(&tx2.hash()));

        // when tx2 should be committed
        let ret = node0.rpc_client().get_transaction(tx2.hash());
        assert!(
            matches!(ret.tx_status.status, Status::Committed),
            "tx2 should be committed"
        );

        // verbosity = 1
        let ret = node0
            .rpc_client()
            .get_transaction_with_verbosity(tx1.hash(), 1);
        assert!(ret.transaction.is_none());
        assert!(matches!(ret.tx_status.status, Status::Rejected));
        assert!(ret.tx_status.reason.unwrap().contains("RBFRejected"));

        // verbosity = 2
        let ret = node0
            .rpc_client()
            .get_transaction_with_verbosity(tx2.hash(), 2);
        assert!(ret.transaction.is_some());
        assert!(matches!(ret.tx_status.status, Status::Committed));

        let ret = node0
            .rpc_client()
            .get_transaction_with_verbosity(tx1.hash(), 2);
        assert!(ret.transaction.is_none());
        assert!(matches!(ret.tx_status.status, Status::Rejected));
        assert!(ret.tx_status.reason.unwrap().contains("RBFRejected"));
        assert_eq!(get_tx_pool_conflicts(node0), vec![tx1.hash().into()]);
    }

    fn modify_app_config(&self, config: &mut ckb_app_config::CKBAppConfig) {
        config.tx_pool.min_fee_rate = ckb_types::core::FeeRate(1000);
        config.tx_pool.min_rbf_rate = ckb_types::core::FeeRate(1500);
    }
}

pub struct RbfSameInput;
impl Spec for RbfSameInput {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &nodes[0];

        node0.mine_until_out_bootstrap_period();
        node0.new_block_with_blocking(|template| template.number.value() != 13);
        let tx_hash_0 = node0.generate_transaction();
        info!("Generate 2 txs with same input");
        let tx1 = node0.new_transaction(tx_hash_0.clone());
        let tx2_temp = node0.new_transaction(tx_hash_0);

        let tx2 = tx2_temp.as_advanced_builder().build();

        node0.rpc_client().send_transaction(tx1.data().into());
        let res = node0
            .rpc_client()
            .send_transaction_result(tx2.data().into());
        assert!(res.is_err(), "tx2 should be rejected");
        let message = res.err().unwrap().to_string();
        assert!(message.contains("PoolRejectedDuplicatedTransaction"));
        assert_eq!(get_tx_pool_conflicts(node0), vec![]);
    }

    fn modify_app_config(&self, config: &mut ckb_app_config::CKBAppConfig) {
        config.tx_pool.min_rbf_rate = ckb_types::core::FeeRate(1500);
    }
}

pub struct RbfOnlyForResolveDead;
impl Spec for RbfOnlyForResolveDead {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &nodes[0];

        node0.mine_until_out_bootstrap_period();
        node0.new_block_with_blocking(|template| template.number.value() != 13);

        let tx_hash_0 = node0.generate_transaction();

        let tx1 = node0.new_transaction(tx_hash_0);

        // This is an unknown input
        let tx_hash_1 = Byte32::zero();
        let tx2 = tx1
            .as_advanced_builder()
            .set_inputs(vec![{
                CellInput::new_builder()
                    .previous_output(OutPoint::new(tx_hash_1, 0))
                    .build()
            }])
            .build();

        let res = node0
            .rpc_client()
            .send_transaction_result(tx2.data().into());
        let message = res.err().unwrap().to_string();
        assert!(message.contains("TransactionFailedToResolve: Resolve failed Unknown"));
        assert_eq!(get_tx_pool_conflicts(node0), vec![]);
    }

    fn modify_app_config(&self, config: &mut ckb_app_config::CKBAppConfig) {
        config.tx_pool.min_rbf_rate = ckb_types::core::FeeRate(1500);
    }
}

pub struct RbfSameInputwithLessFee;

// RBF Rule #3, #4
impl Spec for RbfSameInputwithLessFee {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &nodes[0];

        node0.mine_until_out_bootstrap_period();
        node0.new_block_with_blocking(|template| template.number.value() != 13);
        let tx_hash_0 = node0.generate_transaction();
        info!("Generate 2 txs with same input");
        let tx1 = node0.new_transaction(tx_hash_0.clone());
        let tx2_temp = node0.new_transaction(tx_hash_0);

        let output1 = CellOutputBuilder::default()
            .capacity(capacity_bytes!(80))
            .build();

        let tx1 = tx1.as_advanced_builder().set_outputs(vec![output1]).build();

        // Set tx2 fee to a lower value
        let output2 = CellOutputBuilder::default()
            .capacity(capacity_bytes!(90))
            .build();

        let tx2 = tx2_temp
            .as_advanced_builder()
            .set_outputs(vec![output2])
            .build();

        node0.rpc_client().send_transaction(tx1.data().into());
        let res = node0
            .rpc_client()
            .send_transaction_result(tx2.data().into());
        assert!(res.is_err(), "tx2 should be rejected");
        let message = res.err().unwrap().to_string();
        assert!(message.contains(
            "Tx's current fee is 1000000000, expect it to >= 2000000363 to replace old txs"
        ));

        // A rejected candidate is terminal recent-reject evidence, not retained
        // replacement history. Only successfully displaced Accepted victims
        // appear on the legacy `conflicted` projection.
        assert!(get_tx_pool_conflicts(node0).is_empty());
    }

    fn modify_app_config(&self, config: &mut ckb_app_config::CKBAppConfig) {
        config.tx_pool.min_rbf_rate = ckb_types::core::FeeRate(1500);
    }
}

pub struct RbfTooManyDescendants;

// RBF Rule #5
impl Spec for RbfTooManyDescendants {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &nodes[0];

        node0.mine_until_out_bootstrap_period();

        // Build two independent 51-tx causal chains (each within the 100-tx
        // removable-family cap; 102 total conflicts > MAX_POOL_MUTATION_CANDIDATES = 100).
        let tx0_a = node0.new_transaction_spend_tip_cellbase();
        node0.mine(1);
        let tx0_b = node0.new_transaction_spend_tip_cellbase();
        let build_chain = |root: TransactionView, len: usize| {
            let mut chain = vec![root];
            while chain.len() < len {
                let parent = chain.last().unwrap();
                let child = parent
                    .as_advanced_builder()
                    .set_inputs(vec![{
                        CellInput::new_builder()
                            .previous_output(OutPoint::new(parent.hash(), 0))
                            .build()
                    }])
                    .set_outputs(vec![parent.output(0).unwrap()])
                    .build();
                chain.push(child);
            }
            chain
        };
        let chain_a = build_chain(tx0_a.clone(), 51);
        let chain_b = build_chain(tx0_b.clone(), 51);
        for tx in chain_a.iter().chain(chain_b.iter()) {
            let ret = node0.rpc_client().send_transaction_result(tx.data().into());
            assert!(ret.is_ok());
        }

        // Single replacement conflicting with both roots triggers RBF Rule #5 (> 100 evicted txs).
        let output2 = CellOutputBuilder::default()
            .capacity(capacity_bytes!(70))
            .build();

        let tx2 = tx0_a
            .as_advanced_builder()
            .set_inputs(vec![
                tx0_a.inputs().get(0).unwrap(),
                tx0_b.inputs().get(0).unwrap(),
            ])
            .set_outputs(vec![output2])
            .build();

        let res = node0
            .rpc_client()
            .send_transaction_result(tx2.data().into());
        assert!(res.is_err(), "tx2 should be rejected");
        assert!(
            res.err()
                .unwrap()
                .to_string()
                .contains("Tx conflict with too many txs")
        );

        // Component-limit rejection cannot create uncharged conflict history.
        assert!(get_tx_pool_conflicts(node0).is_empty());
    }

    fn modify_app_config(&self, config: &mut ckb_app_config::CKBAppConfig) {
        config.tx_pool.min_rbf_rate = ckb_types::core::FeeRate(1500);
    }
}

pub struct RbfContainNewTx;

// RBF Rule #2
impl Spec for RbfContainNewTx {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &nodes[0];

        node0.mine_until_out_bootstrap_period();

        // build txs chain
        let tx0 = node0.new_transaction_spend_tip_cellbase();
        let mut txs = vec![tx0];
        let max_count = 5;
        while txs.len() <= max_count {
            let parent = txs.last().unwrap();
            let child = parent
                .as_advanced_builder()
                .set_inputs(vec![{
                    CellInput::new_builder()
                        .previous_output(OutPoint::new(parent.hash(), 0))
                        .build()
                }])
                .set_outputs(vec![parent.output(0).unwrap()])
                .build();
            txs.push(child);
        }
        assert_eq!(txs.len(), max_count + 1);
        // send tx chain
        for tx in txs[..=max_count - 1].iter() {
            let ret = node0.rpc_client().send_transaction_result(tx.data().into());
            assert!(ret.is_ok());
        }

        let clone_tx = txs[2].clone();
        // Set tx2 fee to a higher value
        let output2 = CellOutputBuilder::default()
            .capacity(capacity_bytes!(70))
            .build();

        let tx2 = clone_tx
            .as_advanced_builder()
            .set_inputs(vec![
                {
                    CellInput::new_builder()
                        .previous_output(OutPoint::new(txs[1].hash(), 0))
                        .build()
                },
                {
                    CellInput::new_builder()
                        .previous_output(OutPoint::new(txs[4].hash(), 0))
                        .build()
                },
            ])
            .set_outputs(vec![output2])
            .build();

        let res = node0
            .rpc_client()
            .send_transaction_result(tx2.data().into());
        assert!(res.is_err(), "tx2 should be rejected");
        assert!(
            res.err()
                .unwrap()
                .to_string()
                .contains("new Tx contains unconfirmed inputs")
        );

        // A failed candidate is rejected terminally rather than retained as a
        // second owner waiting for the accepted chain to change.
        assert!(get_tx_pool_conflicts(node0).is_empty());
    }

    fn modify_app_config(&self, config: &mut ckb_app_config::CKBAppConfig) {
        config.tx_pool.min_rbf_rate = ckb_types::core::FeeRate(1500);
    }
}

pub struct RbfContainInvalidInput;

// RBF Rule #2
impl Spec for RbfContainInvalidInput {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &nodes[0];

        node0.mine_until_out_bootstrap_period();

        // build txs chain
        let tx0 = node0.new_transaction_spend_tip_cellbase();
        let mut txs = vec![tx0];
        let max_count = 5;
        while txs.len() <= max_count {
            let parent = txs.last().unwrap();
            let child = parent
                .as_advanced_builder()
                .set_inputs(vec![{
                    CellInput::new_builder()
                        .previous_output(OutPoint::new(parent.hash(), 0))
                        .build()
                }])
                .set_outputs(vec![parent.output(0).unwrap()])
                .build();
            txs.push(child);
        }
        assert_eq!(txs.len(), max_count + 1);
        // send Tx chain
        for tx in txs[..=max_count - 1].iter() {
            let ret = node0.rpc_client().send_transaction_result(tx.data().into());
            assert!(ret.is_ok());
        }

        let clone_tx = txs[2].clone();
        // Set tx2 fee to a higher value
        let output2 = CellOutputBuilder::default()
            .capacity(capacity_bytes!(70))
            .build();

        let tx2 = clone_tx
            .as_advanced_builder()
            .set_inputs(vec![
                {
                    CellInput::new_builder()
                        .previous_output(OutPoint::new(txs[1].hash(), 0))
                        .build()
                },
                {
                    CellInput::new_builder()
                        .previous_output(OutPoint::new(txs[3].hash(), 0))
                        .build()
                },
            ])
            .set_outputs(vec![output2])
            .build();

        let res = node0
            .rpc_client()
            .send_transaction_result(tx2.data().into());
        assert!(res.is_err(), "tx2 should be rejected");
        assert!(
            res.err()
                .unwrap()
                .to_string()
                .contains("new Tx contains inputs in descendants of to be replaced Tx")
        );

        let rejected = node0.rpc_client().get_transaction(tx2.hash());
        assert_eq!(rejected.tx_status.status, Status::Rejected);
        for original in &txs[..max_count] {
            assert_eq!(
                node0
                    .rpc_client()
                    .get_transaction(original.hash())
                    .tx_status
                    .status,
                Status::Pending,
                "failed RBF must preserve every accepted owner"
            );
        }
        assert!(get_tx_pool_conflicts(node0).is_empty());
    }

    fn modify_app_config(&self, config: &mut ckb_app_config::CKBAppConfig) {
        config.tx_pool.min_rbf_rate = ckb_types::core::FeeRate(1500);
    }
}

pub struct RbfChildPayForParent;

// RBF Rule #2
impl Spec for RbfChildPayForParent {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &nodes[0];

        node0.mine_until_out_bootstrap_period();

        // build txs chain
        let tx0 = node0.new_transaction_spend_tip_cellbase();
        let mut txs = vec![tx0];
        let max_count = 5;

        let output5 = CellOutputBuilder::default()
            .capacity(capacity_bytes!(50))
            .build();

        while txs.len() <= max_count {
            let parent = txs.last().unwrap();
            // we set tx5's fee to higher, so tx5 will pay for tx1
            let output = if txs.len() == max_count - 1 {
                output5.clone()
            } else {
                parent.output(0).unwrap()
            };
            let child = parent
                .as_advanced_builder()
                .set_inputs(vec![{
                    CellInput::new_builder()
                        .previous_output(OutPoint::new(parent.hash(), 0))
                        .build()
                }])
                .set_outputs(vec![output])
                .build();
            txs.push(child);
        }
        assert_eq!(txs.len(), max_count + 1);
        // send Tx chain
        for tx in txs[..=max_count - 1].iter() {
            let ret = node0.rpc_client().send_transaction_result(tx.data().into());
            assert!(ret.is_ok());
        }

        let clone_tx = txs[2].clone();
        // Set tx2 fee to a higher value, but not enough to pay for tx4
        let output2 = CellOutputBuilder::default()
            .capacity(capacity_bytes!(70))
            .build();

        let new_tx = clone_tx
            .as_advanced_builder()
            .set_inputs(vec![{
                CellInput::new_builder()
                    .previous_output(OutPoint::new(txs[1].hash(), 0))
                    .build()
            }])
            .set_outputs(vec![output2])
            .build();

        let res = node0
            .rpc_client()
            .send_transaction_result(new_tx.data().into());
        assert!(res.is_err(), "tx2 should be rejected");
        assert!(res
            .err()
            .unwrap()
            .to_string()
            .contains("RBF rejected: Tx's current fee is 3000000000, expect it to >= 5000000363 to replace old txs"));

        // The under-fee candidate is a terminal rejection, not optional
        // replacement history.
        assert!(get_tx_pool_conflicts(node0).is_empty());

        // let's try a new transaction with new higher fee
        let output2 = CellOutputBuilder::default()
            .capacity(capacity_bytes!(45))
            .build();
        let new_tx_ok = clone_tx
            .as_advanced_builder()
            .set_inputs(vec![{
                CellInput::new_builder()
                    .previous_output(OutPoint::new(txs[1].hash(), 0))
                    .build()
            }])
            .set_outputs(vec![output2])
            .build();
        let res = node0
            .rpc_client()
            .send_transaction_result(new_tx_ok.data().into());
        assert!(res.is_ok());

        // replaced txs are in conflicts pool
        // tx2 tx3 tx4 is replaced
        let mut expected: Vec<ckb_types::H256> = txs[2..=max_count - 1]
            .iter()
            .map(|tx| tx.hash().into())
            .collect::<Vec<_>>();
        expected.sort_unstable();
        let conflicts = get_tx_pool_conflicts(node0);
        assert_eq!(conflicts, expected);
    }

    fn modify_app_config(&self, config: &mut ckb_app_config::CKBAppConfig) {
        config.tx_pool.min_rbf_rate = ckb_types::core::FeeRate(1500);
    }
}

pub struct RbfContainInvalidCells;

// RBF Rule, contains cell from conflicts txs
impl Spec for RbfContainInvalidCells {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &nodes[0];

        node0.mine_until_out_bootstrap_period();

        let cells = gen_spendable(node0, 3);
        let txs = always_success_transactions(node0, &cells);
        for tx in txs.iter() {
            let ret = node0.rpc_client().send_transaction_result(tx.data().into());
            assert!(ret.is_ok());
        }

        let clone_tx = txs[2].clone();

        let cell = CellDep::new_builder()
            .out_point(OutPoint::new(txs[1].hash(), 0))
            .build();

        // Set tx2 fee to a higher value
        let output2 = CellOutputBuilder::default()
            .capacity(capacity_bytes!(70))
            .build();
        let tx2 = clone_tx
            .as_advanced_builder()
            .set_inputs(vec![{
                CellInput::new_builder()
                    .previous_output(OutPoint::new(txs[1].hash(), 0))
                    .build()
            }])
            .set_cell_deps(vec![cell])
            .set_outputs(vec![output2])
            .build();

        let res = node0
            .rpc_client()
            .send_transaction_result(tx2.data().into());
        assert!(res.is_err(), "tx2 should be rejected");
        // script verification failed because of invalid cell dep, will not in conflicts pool
        assert_eq!(get_tx_pool_conflicts(node0), vec![]);
    }

    fn modify_app_config(&self, config: &mut ckb_app_config::CKBAppConfig) {
        config.tx_pool.min_rbf_rate = ckb_types::core::FeeRate(1500);
    }
}

pub struct RbfRejectReplaceProposed;

// RBF Rule #6
// We removed rule #6, so even a tx in `Gap` or `Proposed` can be replaced.
// The historical spec name is retained for compatibility with focused test
// invocations. The current assembler contract refreshes both the removed
// Proposed set and the replacement's Pending proposal set at the pool commit
// linearization point; it must not deliberately mine the rejected victim from
// a stale local template.
impl Spec for RbfRejectReplaceProposed {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &nodes[0];

        node0.mine_until_out_bootstrap_period();

        // build txs chain
        let tx0 = node0.new_transaction_spend_tip_cellbase();
        let mut txs = vec![tx0];
        let max_count = 5;
        while txs.len() <= max_count {
            let parent = txs.last().unwrap();
            let child = parent
                .as_advanced_builder()
                .set_inputs(vec![{
                    CellInput::new_builder()
                        .previous_output(OutPoint::new(parent.hash(), 0))
                        .build()
                }])
                .set_outputs(vec![parent.output(0).unwrap()])
                .build();
            txs.push(child);
        }
        assert_eq!(txs.len(), max_count + 1);
        // send Tx chain
        for tx in txs[..=max_count - 1].iter() {
            let ret = node0.rpc_client().send_transaction_result(tx.data().into());
            assert!(ret.is_ok());
        }

        let proposed = node0.mine_with_blocking(|template| template.proposals.len() != max_count);
        let ret = node0.rpc_client().get_transaction(txs[2].hash());
        assert!(
            matches!(ret.tx_status.status, Status::Pending),
            "tx1 should be pending"
        );

        node0.mine_with_blocking(|template| template.number.value() != (proposed + 1));

        let rpc_client0 = node0.rpc_client();
        let ret = wait_until(20, || {
            let res = rpc_client0.get_transaction(txs[2].hash());
            res.tx_status.status == Status::Proposed
        });
        assert!(ret, "tx1 should be proposed");

        let clone_tx = txs[2].clone();
        // Set tx2 fee to a higher value
        let output2 = CellOutputBuilder::default()
            .capacity(capacity_bytes!(70))
            .build();

        let tx1_hash = txs[2].hash();
        let tx2 = clone_tx
            .as_advanced_builder()
            .set_outputs(vec![output2])
            .build();

        // begin to RBF
        let res = node0
            .rpc_client()
            .send_transaction_result(tx2.data().into());
        assert!(res.is_ok());

        let old_tx_status = node0.rpc_client().get_transaction(tx1_hash).tx_status;
        assert_eq!(old_tx_status.status, Status::Rejected);
        assert!(old_tx_status.reason.unwrap().contains("RBFRejected"));

        let tx2_status = node0.rpc_client().get_transaction(tx2.hash()).tx_status;
        assert_eq!(tx2_status.status, Status::Pending);

        let window_count = node0.consensus().tx_proposal_window().closest();
        node0.mine(window_count);

        // The replacement gets a fresh proposal while the removed Proposed
        // victim stays rejected. This distinguishes the current level-triggered
        // assembler reconciliation from develop's best-effort partial update,
        // which could leave the victim in the local cached template.
        let ret = wait_until(20, || {
            let res = rpc_client0.get_transaction(tx2.hash());
            res.tx_status.status == Status::Proposed
        });
        assert!(ret, "replacement should be proposed");
        let tx1_status = node0.rpc_client().get_transaction(txs[2].hash()).tx_status;
        assert_eq!(tx1_status.status, Status::Rejected);

        node0.mine(window_count);
        let ret = wait_until(20, || {
            let res = rpc_client0.get_transaction(tx2.hash());
            res.tx_status.status == Status::Committed
        });
        assert!(ret, "replacement should be committed");

        // A committed replacement cannot be submitted again.
        let res = node0
            .rpc_client()
            .send_transaction_result(tx2.data().into());
        assert!(res.is_err(), "tx2 should be rejected");
    }

    fn modify_app_config(&self, config: &mut ckb_app_config::CKBAppConfig) {
        config.tx_pool.min_rbf_rate = ckb_types::core::FeeRate(1500);
    }
}

pub struct RbfReplaceProposedSuccess;

// RBF Rule #6
// We removed rule #6, this spec testing that we can replace tx in `Gap` and `Proposed` successfully.
impl Spec for RbfReplaceProposedSuccess {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &nodes[0];

        node0.mine_until_out_bootstrap_period();

        // build txs chain
        let tx0 = node0.new_transaction_spend_tip_cellbase();
        let mut txs = vec![tx0];
        let max_count = 5;
        while txs.len() <= max_count {
            let parent = txs.last().unwrap();
            let child = parent
                .as_advanced_builder()
                .set_inputs(vec![{
                    CellInput::new_builder()
                        .previous_output(OutPoint::new(parent.hash(), 0))
                        .build()
                }])
                .set_outputs(vec![parent.output(0).unwrap()])
                .build();
            txs.push(child);
        }
        assert_eq!(txs.len(), max_count + 1);
        // send Tx chain
        for tx in txs[..=max_count - 1].iter() {
            let ret = node0.rpc_client().send_transaction_result(tx.data().into());
            assert!(ret.is_ok());
        }

        let proposed = node0.mine_with_blocking(|template| template.proposals.len() != max_count);
        let ret = node0.rpc_client().get_transaction(txs[2].hash());
        assert!(
            matches!(ret.tx_status.status, Status::Pending),
            "tx1 should be pending"
        );

        node0.mine_with_blocking(|template| template.number.value() != (proposed + 1));

        let rpc_client0 = node0.rpc_client();
        let ret = wait_until(20, || {
            let res = rpc_client0.get_transaction(txs[2].hash());
            res.tx_status.status == Status::Proposed
        });
        assert!(ret, "tx1 should be proposed");

        let clone_tx = txs[2].clone();
        // Set tx2 fee to a higher value
        let output2 = CellOutputBuilder::default()
            .capacity(capacity_bytes!(70))
            .build();

        let tx1_hash = txs[2].hash();
        let tx2 = clone_tx
            .as_advanced_builder()
            .set_outputs(vec![output2])
            .build();

        // begin to RBF
        let res = node0
            .rpc_client()
            .send_transaction_result(tx2.data().into());
        assert!(res.is_ok());

        let old_tx_status = node0.rpc_client().get_transaction(tx1_hash).tx_status;
        assert_eq!(old_tx_status.status, Status::Rejected);
        assert!(old_tx_status.reason.unwrap().contains("RBFRejected"));

        let tx2_status = node0.rpc_client().get_transaction(tx2.hash()).tx_status;
        assert_eq!(tx2_status.status, Status::Pending);

        // submit a blank block
        let example = node0.new_block(None, None, None);
        let blank_block = example
            .as_advanced_builder()
            .set_proposals(vec![])
            .set_transactions(vec![example.transaction(0).unwrap()])
            .build();
        node0.submit_block(&blank_block);

        assert!(
            wait_until(10, move || node0.get_tip_block() == blank_block),
            "node0 should update tip to blank_block"
        );

        let window_count = node0.consensus().tx_proposal_window().closest();
        node0.mine(window_count);

        let ret = wait_until(20, || {
            let res = rpc_client0.get_transaction(tx2.hash());
            res.tx_status.status == Status::Proposed
        });
        assert!(ret, "tx2 should be proposed");
        let tx1_status = node0.rpc_client().get_transaction(txs[2].hash()).tx_status;
        assert_eq!(tx1_status.status, Status::Rejected);

        let mut expected = [
            txs[2].hash().into(),
            txs[3].hash().into(),
            txs[4].hash().into(),
        ];
        expected.sort_unstable();
        assert_eq!(get_tx_pool_conflicts(node0), expected);

        let window_count = node0.consensus().tx_proposal_window().closest();
        node0.mine(window_count);
        // The level-triggered assembler must discard the displaced victim,
        // freshly propose the replacement, and commit that replacement.
        let ret = wait_until(20, || {
            let res = rpc_client0.get_transaction(tx2.hash());
            res.tx_status.status == Status::Committed
        });
        assert!(ret, "tx2 should be committed");

        // the same tx2 can not be sent again
        let res = node0
            .rpc_client()
            .send_transaction_result(tx2.data().into());
        assert!(res.is_err(), "tx2 should be rejected");
    }

    fn modify_app_config(&self, config: &mut ckb_app_config::CKBAppConfig) {
        config.tx_pool.min_rbf_rate = ckb_types::core::FeeRate(1500);
    }
}

pub struct RbfConcurrency;
impl Spec for RbfConcurrency {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &nodes[0];

        node0.mine_until_out_bootstrap_period();
        node0.new_block_with_blocking(|template| template.number.value() != 13);
        let tx_hash_0 = node0.generate_transaction();
        info!("Generate 4 txs with same input");
        let tx1 = node0.new_transaction(tx_hash_0.clone());

        let mut conflicts = vec![tx1];
        // tx1 capacity is 100, set other txs to higher fee
        let fees = [
            capacity_bytes!(83),
            capacity_bytes!(82),
            capacity_bytes!(81),
            capacity_bytes!(80),
        ];
        for fee in fees.iter() {
            let tx2_temp = node0.new_transaction(tx_hash_0.clone());
            let output = CellOutputBuilder::default().capacity(fee).build();

            let tx2 = tx2_temp
                .as_advanced_builder()
                .set_outputs(vec![output])
                .build();
            conflicts.push(tx2);
        }

        // Start conflicting replacements together through independent RPC handlers.
        let start = Arc::new(Barrier::new(conflicts.len()));
        let mut handles = Vec::with_capacity(conflicts.len());
        for tx in &conflicts {
            let tx = tx.clone();
            let rpc_address = node0.rpc_listen();
            let start = Arc::clone(&start);
            handles.push(std::thread::spawn(move || {
                let rpc_client = RpcClient::new(&rpc_address);
                start.wait();
                rpc_client.send_transaction_result(tx.data().into())
            }));
        }
        let responses: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().expect("RBF submitter must not panic"))
            .collect();

        // Local submission returns after admission and required publication.
        // Joining every caller establishes completion before these observations.
        let statuses: Vec<_> = conflicts
            .iter()
            .map(|tx| node0.rpc_client().get_transaction(tx.hash()).tx_status)
            .collect();

        // the last tx should be in Pending(with the highest fee), others should be in Rejected
        assert_eq!(statuses[4].status, Status::Pending, "{responses:?}");
        for status in statuses.iter().take(4) {
            assert_eq!(status.status, Status::Rejected, "{responses:?}");
        }

        // Concurrent arrival does not define how many lower-fee candidates
        // become Accepted before the final winner. Only candidates actually
        // displaced from Accepted carry the committed `replaced by tx` fact
        // and enter charged replacement history; direct policy losers remain
        // terminal recent rejects and must not recreate the old uncharged
        // conflict-cache residency.
        let mut expected: Vec<ckb_types::H256> = conflicts
            .iter()
            .zip(&statuses)
            .take(4)
            .filter(|(_, status)| {
                status
                    .reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains("replaced by tx"))
            })
            .map(|(tx, _)| tx.hash().into())
            .collect();
        expected.sort_unstable();
        assert_eq!(get_tx_pool_conflicts(node0), expected);
    }

    fn modify_app_config(&self, config: &mut ckb_app_config::CKBAppConfig) {
        config.tx_pool.min_rbf_rate = ckb_types::core::FeeRate(1500);
    }
}

pub struct RbfCellDepsCheck;
impl Spec for RbfCellDepsCheck {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &nodes[0];

        let initial_inputs = gen_spendable(node0, 2);
        let input_a = &initial_inputs[0];
        let input_c = &initial_inputs[1];

        // Commit transaction root
        let tx_a = {
            let tx_a = always_success_transaction(node0, input_a);
            node0.submit_transaction(&tx_a);
            tx_a
        };

        #[allow(clippy::redundant_clone)]
        let mut prev = tx_a.clone();
        // Create transaction chain
        for _i in 0..2 {
            let input =
                CellMetaBuilder::from_cell_output(prev.output(0).unwrap(), Default::default())
                    .out_point(OutPoint::new(prev.hash(), 0))
                    .build();
            let cur = always_success_transaction(node0, &input);
            let _ = node0.rpc_client().send_transaction(cur.data().into());
            prev = cur.clone();
        }

        // Create a child transaction with celldep
        let tx = always_success_transaction(node0, input_c);
        let cell_dep_to_last = CellDepBuilder::default()
            .dep_type(DepType::Code)
            .out_point(OutPoint::new(prev.hash(), 0))
            .build();
        let tx_c = tx
            .as_advanced_builder()
            .cell_dep(cell_dep_to_last.clone())
            .build();
        let res = node0
            .rpc_client()
            .send_transaction_result(tx_c.data().into());
        assert!(res.is_ok());

        // Create a new transaction for cell dep with high fee
        let output = CellOutputBuilder::default()
            .capacity(capacity_bytes!(80))
            .build();
        let new_tx = tx_a
            .as_advanced_builder()
            .set_outputs(vec![output])
            .cell_dep(cell_dep_to_last)
            .build();

        let res = node0.submit_transaction_with_result(&new_tx);
        assert!(
            res.err()
                .unwrap()
                .to_string()
                .contains("new Tx contains cell deps from conflicts")
        );
        assert!(get_tx_pool_conflicts(node0).is_empty());
    }

    fn modify_app_config(&self, config: &mut ckb_app_config::CKBAppConfig) {
        config.tx_pool.min_rbf_rate = ckb_types::core::FeeRate(1500);
    }
}

pub struct RbfCyclingAttack;
impl Spec for RbfCyclingAttack {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &nodes[0];

        let initial_inputs = gen_spendable(node0, 3);
        let input_a = &initial_inputs[0];
        let input_b = &initial_inputs[1];
        let input_c = &initial_inputs[2];

        let input_c: CellInput = CellInput::new_builder()
            .previous_output(input_c.out_point.clone())
            .build();

        // Commit transaction root
        let tx_a = {
            let tx_a = always_success_transaction(node0, input_a);
            node0.submit_transaction(&tx_a);
            tx_a
        };

        let tx_b = {
            let tx_b = always_success_transaction(node0, input_b);
            node0.submit_transaction(&tx_b);
            tx_b
        };

        let mut prev = tx_a.clone();
        // Create transaction chain,  A0 -> A1 -> A2
        let mut txs_chain_a = vec![tx_a];
        for _i in 0..2 {
            let input =
                CellMetaBuilder::from_cell_output(prev.output(0).unwrap(), Default::default())
                    .out_point(OutPoint::new(prev.hash(), 0))
                    .build();
            let cur = always_success_transaction(node0, &input);
            txs_chain_a.push(cur.clone());
            let _ = node0.rpc_client().send_transaction(cur.data().into());
            prev = cur.clone();
        }

        // Create transaction chain,  B0 -> B1
        let mut txs_chain_b = vec![tx_b.clone()];
        let mut prev = tx_b;
        for _i in 0..1 {
            let input =
                CellMetaBuilder::from_cell_output(prev.output(0).unwrap(), Default::default())
                    .out_point(OutPoint::new(prev.hash(), 0))
                    .build();
            let cur = always_success_transaction(node0, &input);
            txs_chain_b.push(cur.clone());
            let _ = node0.rpc_client().send_transaction(cur.data().into());
            prev = cur.clone();
        }
        let tx_b1 = txs_chain_b[1].clone();
        ckb_logger::debug!("tx_b1 {:?}", tx_b1.proposal_short_id());

        // Create a child transaction consume B0 and A1
        // A0 ---> A1 ---> A2
        //         |
        //   ----------> B2
        //  |
        // B0 ---> B1
        let tx_a1 = &txs_chain_a[1];
        let tx_b0 = &txs_chain_b[0];

        let input_a1: CellInput = CellInput::new_builder()
            .previous_output(OutPoint::new(tx_a1.hash(), 0))
            .build();
        let input_b0 = CellInput::new_builder()
            .previous_output(OutPoint::new(tx_b0.hash(), 0))
            .build();

        let tx_b2_output = CellOutputBuilder::default()
            .capacity(capacity_bytes!(200))
            .build();
        let tx_b2 = tx_a1
            .as_advanced_builder()
            .set_inputs(vec![input_a1, input_b0])
            .set_outputs(vec![tx_b2_output])
            .build();
        let res = node0.rpc_client().send_transaction(tx_b2.data().into());
        ckb_logger::debug!("tx_b2 {:?}", res);

        // after A2 and B1 is replaced by B2
        // A0 ---> A1
        //         |
        //   ----------> B2
        //  |
        // B0
        let res = node0.rpc_client().get_transaction(tx_b2.hash());
        assert_eq!(res.tx_status.status, Status::Pending);
        let res = node0.rpc_client().get_transaction(txs_chain_a[2].hash());
        assert_eq!(res.tx_status.status, Status::Rejected);
        let res = node0.rpc_client().get_transaction(txs_chain_b[1].hash());
        assert_eq!(res.tx_status.status, Status::Rejected);

        // tx_b1 is still rejected
        let res = node0.rpc_client().get_transaction(tx_b1.hash());
        assert_eq!(res.tx_status.status, Status::Rejected);

        // Create a new transaction A3 consume A1, it will replace B2
        let input_a1 = CellInput::new_builder()
            .previous_output(OutPoint::new(tx_a1.hash(), 0))
            .build();
        let tx_a3_output = CellOutputBuilder::default()
            .capacity(capacity_bytes!(100))
            .build();
        let tx_a3 = tx_a1
            .as_advanced_builder()
            .set_inputs(vec![input_a1, input_c])
            .set_outputs(vec![tx_a3_output])
            .build();
        let _res = node0.rpc_client().send_transaction(tx_a3.data().into());

        // now result is:
        // A0 ---> A1 -> A3
        //
        // B0 -> B1  (B1 is recovered back)
        //
        let res = node0.rpc_client().get_transaction(tx_a3.hash());
        assert_eq!(res.tx_status.status, Status::Pending);
        let res = node0.rpc_client().get_transaction(tx_b2.hash());
        assert_eq!(res.tx_status.status, Status::Rejected);
        ckb_logger::debug!("tx_b1 {:?}", tx_b1.proposal_short_id());

        // Releasing B2's input schedules B1's recovery asynchronously.
        assert!(wait_until(30, || {
            [
                (tx_a3.hash(), Status::Pending),
                (tx_b2.hash(), Status::Rejected),
                (tx_b1.hash(), Status::Pending),
            ]
            .into_iter()
            .all(|(hash, status)| {
                node0.rpc_client().get_transaction(hash).tx_status.status == status
            })
        }));
    }

    fn modify_app_config(&self, config: &mut ckb_app_config::CKBAppConfig) {
        config.tx_pool.min_rbf_rate = ckb_types::core::FeeRate(1500);
    }
}

fn run_spec_send_conflict_relay(nodes: &mut [Node]) {
    let node0 = &nodes[0];
    let node1 = &nodes[1];

    node1.mine_until_out_bootstrap_period();
    node0.connect(node1);
    waiting_for_sync(nodes);
    wait_relay_protocols_connected(nodes);

    let tx_hash_0 = node0.generate_transaction();
    assert!(
        wait_until(60, || {
            node1
                .rpc_client()
                .get_transaction(tx_hash_0.clone())
                .transaction
                .is_some()
        }),
        "node1 should receive parent tx before conflicting children are sent",
    );
    info!("Generate 2 txs with same input");
    let tx1 = node0.new_transaction(tx_hash_0.clone());

    let output = CellOutputBuilder::default()
        .capacity(capacity_bytes!(90))
        .build();

    let tx1 = tx1.as_advanced_builder().set_outputs(vec![output]).build();
    node0.rpc_client().send_transaction(tx1.data().into());

    let result = wait_until(60, || {
        node1
            .rpc_client()
            .get_transaction(tx1.hash())
            .transaction
            .is_some()
    });
    assert!(result, "node1 should accept tx1");
    // node0 remove tx1 from tx_pool
    node0.remove_transaction(tx1.hash());

    // a new tx with same input and lower fee
    // node0 will accept it and node1 will reject it and put it in conflicts pool
    let tx2_temp = node0.new_transaction(tx_hash_0);
    let output = CellOutputBuilder::default()
        .capacity(capacity_bytes!(95))
        .build();

    let tx2 = tx2_temp
        .as_advanced_builder()
        .set_outputs(vec![output])
        .build();
    let res = node0
        .rpc_client()
        .send_transaction_result(tx2.data().into());
    assert!(res.is_ok(), "tx2 should be accepted by node0");

    let rejected = wait_until(60, || {
        node1.get_transaction(tx2.hash()).status == Status::Rejected
    });
    assert!(rejected, "node1 should publish the terminal rejection");

    let res = node1.get_transaction(tx2.hash());
    assert_eq!(res.status, Status::Rejected);
    let res = node1.get_transaction(tx1.hash());
    assert_eq!(res.status, Status::Pending);
    assert!(get_tx_pool_conflicts(node1).is_empty());
}

pub struct SendConflictTxToRelay;
impl Spec for SendConflictTxToRelay {
    crate::setup!(num_nodes: 2);

    fn run(&self, nodes: &mut Vec<Node>) {
        run_spec_send_conflict_relay(nodes);
    }

    fn modify_app_config(&self, config: &mut ckb_app_config::CKBAppConfig) {
        config.network.connect_outbound_interval_secs = 0;
        config.tx_pool.min_fee_rate = ckb_types::core::FeeRate(1500);
    }
}

pub struct SendConflictTxToRelayRBF;
impl Spec for SendConflictTxToRelayRBF {
    crate::setup!(num_nodes: 2);

    fn run(&self, nodes: &mut Vec<Node>) {
        run_spec_send_conflict_relay(nodes);
    }

    fn modify_app_config(&self, config: &mut ckb_app_config::CKBAppConfig) {
        config.network.connect_outbound_interval_secs = 0;
        config.tx_pool.min_fee_rate = ckb_types::core::FeeRate(1000);
        config.tx_pool.min_rbf_rate = ckb_types::core::FeeRate(1500);
    }
}
