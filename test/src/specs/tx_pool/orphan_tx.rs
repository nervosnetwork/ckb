use crate::util::transaction::{relay_tx, send_tx};
use crate::util::{cell::gen_spendable, transaction::always_success_transaction};
use crate::utils::wait_until;
use crate::{Net, Node, Spec};
use ckb_jsonrpc_types::{Status, TxPoolInfo};
use ckb_network::SupportProtocols;
use ckb_types::packed::{Byte32, CellOutputBuilder};
use ckb_types::{
    bytes::Bytes,
    core::{Capacity, TransactionBuilder, TransactionView, capacity_bytes},
    packed,
};
use ckb_types::{
    packed::{CellInput, OutPoint},
    prelude::*,
};
use std::collections::BTreeSet;

const ALWAYS_SUCCESS_SCRIPT_CYCLE: u64 = 537;
// always_failure, as the name implies, so it doesn't matter what the cycles are
const ALWAYS_FAILURE_SCRIPT_CYCLE: u64 = 1000;
const TX_POOL_COUNT_TIMEOUT_SECS: u64 = 30;

pub struct OrphanTxAccepted;

impl Spec for OrphanTxAccepted {
    crate::setup!(num_nodes: 1);

    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &mut nodes[0];
        node0.mine_until_out_bootstrap_period();

        let mut net = Net::new(
            self.name(),
            node0.consensus(),
            vec![SupportProtocols::RelayV3],
        );
        net.connect(node0);

        let parent_tx = node0.new_transaction_spend_tip_cellbase();
        let child_tx = node0.new_transaction(parent_tx.hash());

        relay_tx(&net, node0, child_tx, ALWAYS_SUCCESS_SCRIPT_CYCLE);
        assert_tx_pool_counts(
            node0,
            1,
            0,
            "Send child tx first, it will be added to orphan tx pool",
        );

        relay_tx(&net, node0, parent_tx, ALWAYS_SUCCESS_SCRIPT_CYCLE);
        assert_tx_pool_counts(
            node0,
            0,
            2,
            "Send parent tx, the child tx will be moved from orphan tx pool to pending tx pool",
        );
    }
}

/// Proposal age and dependency readiness remain independent throughout receipt,
/// the gap block, dependency recovery and final block commitment.
pub struct RpcMissingDependencyAndNetworkWaiting;

impl Spec for RpcMissingDependencyAndNetworkWaiting {
    crate::setup!(num_nodes: 1);

    fn run(&self, nodes: &mut Vec<Node>) {
        let node = &mut nodes[0];
        let cells = gen_spendable(node, 3);
        let parent = always_success_transaction(node, &cells[0]);
        let child = always_success_transaction(node, &cells[1])
            .as_advanced_builder()
            .cell_dep(
                packed::CellDep::new_builder()
                    .out_point(OutPoint::new(parent.hash(), 0))
                    .build(),
            )
            .build();
        for result in [
            node.rpc_client()
                .send_transaction_result(child.data().into()),
            node.rpc_client()
                .inner()
                .send_test_transaction(child.data().into(), None),
        ] {
            let error =
                result.expect_err("RPC cannot retain a transaction with a missing cell dep");
            assert!(error.to_string().contains("TransactionFailedToResolve"));
        }
        assert_tx_pool_counts(node, 0, 0, "RPC rejection leaves no waiter");

        let mut net = Net::new(
            self.name(),
            node.consensus(),
            vec![SupportProtocols::RelayV3],
        );
        net.connect(node);
        relay_tx(&net, node, child.clone(), ALWAYS_SUCCESS_SCRIPT_CYCLE);
        assert_tx_pool_counts(node, 1, 0, "network receipt retains the missing dependency");

        let ready = always_success_transaction(node, &cells[2]);
        node.submit_transaction(&ready);
        let proposal_id = ready.proposal_short_id().into();
        let proposal = node
            .new_block_builder_with_blocking(|template| !template.proposals.contains(&proposal_id))
            .proposal(child.proposal_short_id())
            .build();
        node.submit_block(&proposal);
        // Even after the proposal reaches commit age, missing cells keep this
        // transaction outside accepted membership. Neither age is an orphan state.
        for offset in 0..node.consensus().tx_proposal_window().closest() {
            if offset != 0 {
                node.mine(1);
            }
            let info = node.get_tip_tx_pool_info();
            assert_eq!(info.orphan.value(), 1);
            assert_eq!(info.pending.value() + info.proposed.value(), 1);
            node.assert_pool_entry_status(
                ready.hash(),
                if offset + 1 < node.consensus().tx_proposal_window().closest() {
                    "gap"
                } else {
                    "proposed"
                },
            );
            assert_eq!(
                node.rpc_client()
                    .get_pool_tx_detail_info(child.hash())
                    .entry_status,
                "unknown"
            );
        }
        relay_tx(&net, node, parent.clone(), ALWAYS_SUCCESS_SCRIPT_CYCLE);
        assert!(
            wait_until(30, || {
                let info = node.get_tip_tx_pool_info();
                info.orphan.value() == 0 && info.pending.value() + info.proposed.value() == 3
            }),
            "both transactions must complete verification after the dependency arrives"
        );
        node.assert_pool_entry_status(child.hash(), "proposed");
        node.mine_until_bool(|| {
            [&parent, &child, &ready].iter().all(|tx| {
                node.rpc_client()
                    .get_transaction(tx.hash())
                    .tx_status
                    .status
                    == Status::Committed
            })
        });
    }
}

pub struct OrphanTxRejected;

impl Spec for OrphanTxRejected {
    crate::setup!(num_nodes: 1);

    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &mut nodes[0];
        node0.mine_until_out_bootstrap_period();

        let mut net = Net::new(
            self.name(),
            node0.consensus(),
            vec![SupportProtocols::RelayV3],
        );
        net.connect(node0);

        let parent_tx = {
            let tx = node0.new_transaction_spend_tip_cellbase();
            let output = tx
                .output(0)
                .unwrap()
                .as_builder()
                .lock(node0.always_failure_script())
                .build();
            tx.as_advanced_builder().set_outputs(vec![output]).build()
        };
        let child_tx = node0.new_always_failure_transaction(parent_tx.hash());
        let child_hash = child_tx.hash();

        relay_tx(&net, node0, child_tx, ALWAYS_FAILURE_SCRIPT_CYCLE);
        assert_tx_pool_counts(
            node0,
            1,
            0,
            "Send child tx first, it will be added to orphan tx pool",
        );

        relay_tx(&net, node0, parent_tx, ALWAYS_SUCCESS_SCRIPT_CYCLE);
        assert_tx_pool_counts(
            node0,
            0,
            1,
            "Send parent tx, the child tx will be moved from orphan tx pool because of always_failure",
        );
        assert!(
            wait_until(20, || node0.rpc_client().get_banned_addresses().len() == 1),
            "Net should be banned after orphan child tx fails always_failure script"
        );

        let ret = node0
            .rpc_client()
            .get_transaction_with_verbosity(child_hash, 2);
        assert!(ret.transaction.is_none());
        assert!(matches!(ret.tx_status.status, Status::Rejected));
        assert!(
            ret.tx_status
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("ValidationFailure")),
            "child tx should be rejected by always_failure ValidationFailure, got: {:?}",
            ret.tx_status.reason
        );
    }
}

// construct a tx chain with such structure:
//
//               parent
//                 |
//                tx1
//              /  |  \
//           tx11 tx12 tx13
//             \   |   /
//              final_tx
//
fn build_tx_chain(
    node0: &Node,
) -> (
    Net,
    (
        TransactionView,
        TransactionView,
        TransactionView,
        TransactionView,
        TransactionView,
        TransactionView,
    ),
) {
    node0.mine_until_out_bootstrap_period();
    let parent = node0.new_transaction_with_capacity(capacity_bytes!(800));

    let script = node0.always_success_script();
    let new_output1 = CellOutputBuilder::default()
        .capacity(capacity_bytes!(200))
        .lock(script.clone())
        .build();
    let new_output2 = new_output1.clone();
    let new_output3 = new_output1.clone();

    let tx1 = parent
        .as_advanced_builder()
        .set_inputs(vec![CellInput::new(OutPoint::new(parent.hash(), 0), 0)])
        .set_outputs(vec![new_output1, new_output2, new_output3])
        .set_outputs_data(vec![Default::default(); 3])
        .build();

    let tx11 =
        node0.new_transaction_with_capacity_and_index(tx1.hash(), capacity_bytes!(100), 0, 0);
    let tx12 =
        node0.new_transaction_with_capacity_and_index(tx1.hash(), capacity_bytes!(100), 1, 0);
    let tx13 =
        node0.new_transaction_with_capacity_and_index(tx1.hash(), capacity_bytes!(100), 2, 0);

    let cell_dep = node0.always_success_cell_dep();
    let final_output = CellOutputBuilder::default()
        .capacity(capacity_bytes!(80))
        .lock(script)
        .build();
    let final_tx = TransactionBuilder::default()
        .cell_dep(cell_dep)
        .set_inputs(vec![
            CellInput::new(OutPoint::new(tx11.hash(), 0), 0),
            CellInput::new(OutPoint::new(tx12.hash(), 0), 0),
            CellInput::new(OutPoint::new(tx13.hash(), 0), 0),
        ])
        .set_outputs(vec![final_output])
        .set_outputs_data(vec![Default::default(); 1])
        .build();

    let mut net = Net::new(
        "orphan_tx_test",
        node0.consensus(),
        vec![SupportProtocols::RelayV3],
    );
    net.connect(node0);

    (net, (parent, tx1, tx11, tx12, tx13, final_tx))
}

fn run_replay_tx(
    net: &Net,
    node0: &Node,
    tx: TransactionView,
    orphan_tx_cnt: u64,
    pending_cnt: u64,
) -> bool {
    let tx_hash = tx.hash();
    relay_tx(net, node0, tx, ALWAYS_SUCCESS_SCRIPT_CYCLE);

    assert_tx_pool_counts(
        node0,
        orphan_tx_cnt,
        pending_cnt,
        &format!("after relaying tx {tx_hash}"),
    );
    true
}

fn run_send_tx(
    net: &Net,
    node0: &Node,
    tx: TransactionView,
    orphan_tx_cnt: u64,
    pending_cnt: u64,
) -> bool {
    let tx_hash = tx.hash();
    send_tx(net, node0, tx, ALWAYS_SUCCESS_SCRIPT_CYCLE);

    assert_tx_pool_counts(
        node0,
        orphan_tx_cnt,
        pending_cnt,
        &format!("after sending tx {tx_hash}"),
    );
    true
}

fn assert_tx_pool_counts(node0: &Node, orphan_tx_cnt: u64, pending_cnt: u64, assert_message: &str) {
    let mut last = TxPoolInfo::default();
    let result = wait_until(TX_POOL_COUNT_TIMEOUT_SECS, || {
        last = node0.get_tip_tx_pool_info();
        last.orphan.value() == orphan_tx_cnt && last.pending.value() == pending_cnt
    });
    assert!(
        result,
        "{}: expected orphan={}, pending={} within {}s, got orphan={}, pending={}, proposed={}, verify_queue_size={}",
        assert_message,
        orphan_tx_cnt,
        pending_cnt,
        TX_POOL_COUNT_TIMEOUT_SECS,
        last.orphan.value(),
        last.pending.value(),
        last.proposed.value(),
        last.verify_queue_size.value(),
    );
}

fn should_receive_get_relay_transactions(net: &Net, node0: &Node, hashes: &[Byte32]) {
    let mut missing: BTreeSet<_> = hashes.iter().cloned().collect();
    // A parent request may be split across messages. Do not satisfy the wait
    // with an unrelated or repeated GetRelayTransactions message.
    let received = net.should_receive(
        node0,
        |data: &Bytes| match packed::RelayMessage::from_slice(data).map(|message| message.to_enum())
        {
            Ok(packed::RelayMessageUnion::GetRelayTransactions(request)) => {
                for hash in request.tx_hashes() {
                    missing.remove(&hash);
                }
                missing.is_empty()
            }
            _ => false,
        },
    );
    assert!(received, "node did not request parents {missing:?}");
}

pub struct TxPoolOrphanNormal;
impl Spec for TxPoolOrphanNormal {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &nodes[0];
        let (net, (parent, tx1, tx11, tx12, tx13, final_tx)) = build_tx_chain(node0);

        assert!(
            run_replay_tx(&net, node0, parent, 0, 1),
            "parent sended expect nothing in orphan pool"
        );
        assert!(
            run_replay_tx(&net, node0, tx1, 0, 2),
            "tx1 is sent expect nothing in orphan pool"
        );
        assert!(
            run_replay_tx(&net, node0, tx11, 0, 3),
            "tx11 is sent expect nothing in orphan pool"
        );
        assert!(
            run_replay_tx(&net, node0, tx12, 0, 4),
            "tx12 is sent expect nothing in orphan pool"
        );
        assert!(
            run_replay_tx(&net, node0, tx13, 0, 5),
            "tx13 is sent expect nothing in orphan pool"
        );
        assert!(
            run_replay_tx(&net, node0, final_tx, 0, 6),
            "final_tx is sent expect nothing in orphan pool"
        );
    }
}

pub struct TxPoolOrphanReverse;
impl Spec for TxPoolOrphanReverse {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &nodes[0];
        let (net, (parent, tx1, tx11, tx12, tx13, final_tx)) = build_tx_chain(node0);

        assert!(
            run_replay_tx(&net, node0, final_tx, 1, 0),
            "expect final_tx is in orphan pool"
        );
        should_receive_get_relay_transactions(
            &net,
            node0,
            &[tx11.hash(), tx12.hash(), tx13.hash()],
        );

        assert!(run_send_tx(&net, node0, tx13, 2, 0), "tx13 in orphan pool");
        should_receive_get_relay_transactions(&net, node0, &[tx1.hash()]);

        assert!(
            run_send_tx(&net, node0, tx12, 3, 0),
            "tx12 is in orphan pool"
        );
        assert!(run_send_tx(&net, node0, tx11, 4, 0), "tx11 is in orphan");
        assert!(run_send_tx(&net, node0, tx1, 5, 0), "tx1 is in orphan");

        should_receive_get_relay_transactions(&net, node0, &[parent.hash()]);
        assert!(run_send_tx(&net, node0, parent, 0, 6), "all is in pending");
    }
}

pub struct TxPoolOrphanUnordered;
impl Spec for TxPoolOrphanUnordered {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &nodes[0];
        let (net, (parent, tx1, tx11, tx12, tx13, final_tx)) = build_tx_chain(node0);

        assert!(
            run_replay_tx(&net, node0, final_tx, 1, 0),
            "expect final_tx is in orphan pool"
        );

        should_receive_get_relay_transactions(
            &net,
            node0,
            &[tx11.hash(), tx12.hash(), tx13.hash()],
        );

        assert!(run_send_tx(&net, node0, tx11, 2, 0), "tx11 in orphan pool");
        should_receive_get_relay_transactions(&net, node0, &[tx1.hash()]);

        let tx12_clone = tx12.clone();
        assert!(
            run_send_tx(&net, node0, tx12, 3, 0),
            "tx12 is in orphan pool"
        );

        // Local RPC is synchronous by design even when the same transaction
        // has a remote orphan owner. It runs against the current snapshot and
        // reports the still-missing parent; it must not create a second owner
        // or disturb the remote wait registered above.
        let ret = node0
            .rpc_client()
            .send_transaction_result(tx12_clone.data().into());
        let error = ret.expect_err("the local retry still has an unresolved parent");
        assert!(
            error.to_string().contains("TransactionFailedToResolve"),
            "unexpected local retry result: {error}"
        );

        assert!(
            run_replay_tx(&net, node0, parent, 3, 1),
            "parent is sent, should be in pending without change orphan pool"
        );
        assert!(
            run_send_tx(&net, node0, tx1, 1, 4),
            "tx1 is sent, orphan pool only contains final_tx"
        );

        assert!(
            run_send_tx(&net, node0, tx13, 0, 6),
            "tx13 is sent, orphan pool is empty"
        );
    }
}

pub struct TxPoolOrphanPartialInputUnknown;
impl Spec for TxPoolOrphanPartialInputUnknown {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &nodes[0];
        let (net, (parent, tx1, tx11, tx12, tx13, final_tx)) = build_tx_chain(node0);

        assert!(
            run_replay_tx(&net, node0, parent, 0, 1),
            "parent sended expect nothing in orphan pool"
        );
        assert!(
            run_replay_tx(&net, node0, tx1, 0, 2),
            "tx1 is sent expect nothing in orphan pool"
        );
        assert!(
            run_replay_tx(&net, node0, tx11, 0, 3),
            "tx11 is sent expect nothing in orphan pool"
        );
        assert!(
            run_replay_tx(&net, node0, tx12, 0, 4),
            "tx12 is sent expect nothing in orphan pool"
        );
        assert!(
            run_replay_tx(&net, node0, final_tx, 1, 4),
            "expect final_tx is in orphan pool"
        );

        should_receive_get_relay_transactions(&net, node0, &[tx13.hash()]);
        assert!(
            run_send_tx(&net, node0, tx13, 0, 6),
            "tx13 is sent, orphan pool is empty"
        );
    }
}

pub struct TxPoolOrphanDoubleSpend;
impl Spec for TxPoolOrphanDoubleSpend {
    fn run(&self, nodes: &mut Vec<Node>) {
        let node0 = &nodes[0];
        node0.mine_until_out_bootstrap_period();
        let parent = node0.new_transaction_with_capacity(capacity_bytes!(800));

        let script = node0.always_success_script();
        let new_output1 = CellOutputBuilder::default()
            .capacity(capacity_bytes!(200))
            .lock(script)
            .build();
        let new_output2 = new_output1.clone();
        let new_output3 = new_output1.clone();

        let tx1 = parent
            .as_advanced_builder()
            .set_inputs(vec![CellInput::new(OutPoint::new(parent.hash(), 0), 0)])
            .set_outputs(vec![new_output1, new_output2, new_output3])
            .set_outputs_data(vec![Default::default(); 3])
            .build();

        let tx11 =
            node0.new_transaction_with_capacity_and_index(tx1.hash(), capacity_bytes!(100), 0, 0);
        let tx12 =
            node0.new_transaction_with_capacity_and_index(tx1.hash(), capacity_bytes!(120), 0, 0);

        let mut net = Net::new(
            "orphan_tx_test",
            node0.consensus(),
            vec![SupportProtocols::RelayV3],
        );
        net.connect(node0);

        assert!(
            run_replay_tx(&net, node0, tx11, 1, 0),
            "tx11 in orphan pool"
        );

        assert!(
            run_replay_tx(&net, node0, tx12, 2, 0),
            "tx12 in orphan pool"
        );
    }
}
