use crate::specs::tx_pool::utils::prepare_tx_family;
use crate::utils::blank;
use crate::utils::propose;
use crate::{Node, Spec};
use ckb_jsonrpc_types::TxStatus;
use ckb_logger::info;
use ckb_types::core::FeeRate;
use ckb_types::{
    packed::{CellInput, OutPoint},
    prelude::*,
};

pub struct SendTxChain;

const MAX_CHAIN_COUNT: usize = 100;

impl Spec for SendTxChain {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &nodes[0];

        node0.mine_until_out_bootstrap_period();
        // Build a linear chain exceeding the 100-tx single-mutation removable-family budget.
        let mut txs = vec![node0.new_transaction_spend_tip_cellbase()];
        while txs.len() < MAX_CHAIN_COUNT + 1 {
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
        assert_eq!(txs.len(), MAX_CHAIN_COUNT + 1);
        // send tx chain
        info!("submit fresh txs chain to node0");
        for tx in txs[..MAX_CHAIN_COUNT].iter() {
            let ret = node0.rpc_client().send_transaction_result(tx.data().into());
            assert!(ret.is_ok());
        }
        // The 101st transaction in the chain exceeds the removable-family budget (100).
        let ret = node0
            .rpc_client()
            .send_transaction_result(txs[MAX_CHAIN_COUNT].data().into());
        assert!(ret.is_err());
        let err = ret.err().unwrap().to_string();
        assert!(
            err.contains("PoolIsFull") && err.contains("per-transition limit of 100"),
            "unexpected rejection: {err}"
        );
        assert_eq!(
            node0.get_tip_tx_pool_info().pending.value(),
            MAX_CHAIN_COUNT as u64
        );

        // Once the root confirms on-chain, the surviving unconfirmed chain
        // shrinks to 99 and resubmitting the 101st transaction succeeds.
        let template = node0.new_block(None, None, None);
        let root_proposal = template
            .as_advanced_builder()
            .set_proposals(vec![txs[0].proposal_short_id()])
            .set_transactions(vec![template.transaction(0).unwrap()])
            .build();
        node0.submit_block(&root_proposal);
        for _ in 1..node0.consensus().tx_proposal_window().closest() {
            node0.submit_block(&blank(node0));
        }
        let template = node0.new_block(None, None, None);
        let commit_root = template
            .as_advanced_builder()
            .set_proposals(vec![])
            .set_transactions(vec![template.transaction(0).unwrap(), txs[0].clone()])
            .build();
        node0.submit_block(&commit_root);
        let ret = node0
            .rpc_client()
            .send_transaction_result(txs[MAX_CHAIN_COUNT].data().into());
        assert!(
            ret.is_ok(),
            "resubmitting tail after root confirmation should succeed: {ret:?}"
        );

        node0.mine(3);

        // build txs chain
        let mut txs = vec![node0.new_transaction_spend_tip_cellbase()];
        while txs.len() < MAX_CHAIN_COUNT + 1 {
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
        assert_eq!(txs.len(), MAX_CHAIN_COUNT + 1);

        let template = node0.new_block(None, None, None);
        let block_with_proposals = template
            .as_advanced_builder()
            .set_proposals(txs.iter().map(|tx| tx.proposal_short_id()).collect())
            .set_transactions(vec![template.transaction(0).unwrap()])
            .build();
        node0.submit_block(&block_with_proposals);
        node0.mine(node0.consensus().tx_proposal_window().closest());

        info!("submit proposed txs chain to node0");
        // send tx chain
        for tx in txs[..MAX_CHAIN_COUNT].iter() {
            let ret = node0.rpc_client().send_transaction_result(tx.data().into());
            assert!(ret.is_ok());
        }
        let ret = node0
            .rpc_client()
            .send_transaction_result(txs.last().unwrap().data().into());
        assert!(ret.is_err());
        let err = ret.err().unwrap().to_string();
        assert!(
            err.contains("PoolIsFull") && err.contains("per-transition limit of 100"),
            "unexpected rejection: {err}"
        );
    }

    fn modify_app_config(&self, config: &mut ckb_app_config::CKBAppConfig) {
        config.tx_pool.min_fee_rate = FeeRate::from_u64(0);
    }
}

pub struct SendTxChainRevOrder;

impl Spec for SendTxChainRevOrder {
    crate::setup!(num_nodes: 1);

    // A proposed child stays in the pool while its parent still needs a proposal.
    fn run(&self, nodes: &mut Vec<Node>) {
        let node_a = &nodes[0];
        let window = node_a.consensus().tx_proposal_window();

        node_a.mine_until_out_bootstrap_period();
        let family = prepare_tx_family(node_a);

        node_a.submit_transaction(family.a());
        node_a.submit_transaction(family.b());

        let tx_pool_info = node_a.rpc_client().tx_pool_info();
        assert_eq!(tx_pool_info.pending.value(), 2);

        // send the child tx firstly
        node_a.submit_block(&propose(node_a, &[family.b()]));

        assert!(node_a.get_transaction(family.a().hash()) == TxStatus::pending());
        assert!(node_a.get_transaction(family.b().hash()) == TxStatus::pending());
        (0..window.closest()).for_each(|_| {
            node_a.submit_block(&blank(node_a));
        });

        assert!(node_a.get_transaction(family.a().hash()) == TxStatus::pending());
        assert_eq!(
            node_a.get_transaction(family.b().hash()),
            TxStatus::proposed()
        );
        let tx_pool_info = node_a.rpc_client().tx_pool_info();
        assert_eq!(tx_pool_info.pending.value(), 1);
        assert_eq!(tx_pool_info.proposed.value(), 1);
        assert_eq!(node_a.new_block(None, None, None).transactions().len(), 1);
    }
}
