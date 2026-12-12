use crate::DEFAULT_TX_PROPOSAL_WINDOW;
use crate::Node;
use crate::util::chain::forward_main_blocks;
use crate::utils::{adaptive_poll_interval, tweaked_duration};
use ckb_jsonrpc_types::{BlockTemplate, ProposalShortId};
use ckb_types::{
    core::{BlockBuilder, BlockView, EpochNumberWithFraction, HeaderView},
    packed,
    prelude::*,
};
use std::{thread::sleep, time::Instant};

fn mining_block_builder(template: BlockTemplate) -> BlockBuilder {
    // A fresh template after truncate can share the previous timestamp floor.
    // Its work ID distinguishes the new block from stored history.
    let nonce = u128::from(template.work_id.value());
    packed::Block::from(template)
        .as_advanced_builder()
        .nonce(nonce)
}

pub fn out_bootstrap_period(nodes: &[Node]) {
    if let Some(node0) = nodes.first() {
        node0.mine_until_out_bootstrap_period();
        if nodes.len() <= 1 {
            return;
        }

        let tip_number = node0.get_tip_block_number();
        let range = 1..tip_number + 1;
        for node in nodes.iter().skip(1) {
            forward_main_blocks(node0, node, range.clone());
        }
    }
}

pub fn out_ibd_mode(nodes: &[Node]) {
    if let Some(node0) = nodes.first() {
        node0.mine_until_out_ibd_mode();
        if nodes.len() <= 1 {
            return;
        }

        let tip_number = node0.get_tip_block_number();
        let range = 1..tip_number + 1;
        for node in nodes.iter().skip(1) {
            forward_main_blocks(node0, node, range.clone());
        }
    }
}

impl Node {
    pub fn mine_until_out_ibd_mode(&self) {
        self.mine_until_bool(|| self.get_tip_block_number() > 0)
    }

    /// The `[1, PROPOSAL_WINDOW.farthest()]` of chain is called as bootstrap period. Cellbases w
    /// this period are zero capacity.
    ///
    /// This function will generate blank blocks until node.tip_block_number > PROPOSAL_WINDOW.fa
    ///
    /// Typically involve this function at the beginning of test.
    pub fn mine_until_out_bootstrap_period(&self) {
        // TODO predicate by output.is_some() is more realistic. But keeps original behaviours,
        // update it later.
        // let predicate = || {
        //     node.get_tip_block()
        //         .transaction(0)
        //         .map(|tx| tx.output(0).is_some())
        //         .unwrap_or(false)
        // };

        let farthest = self.consensus().tx_proposal_window().farthest();
        let out_bootstrap_period = farthest + 2;
        let predicate = || self.get_tip_block_number() >= out_bootstrap_period;
        self.mine_until_bool(predicate)
    }

    pub fn mine_until_epoch(&self, number: u64, index: u64, length: u64) {
        let target_epoch = EpochNumberWithFraction::new(number, index, length);
        self.mine_until_bool(|| {
            let tip_header: HeaderView = self.rpc_client().get_tip_header().into();
            let tip_epoch = tip_header.epoch();
            if tip_epoch > target_epoch {
                panic!("expect mine until epoch {target_epoch} but already be epoch {tip_epoch}");
            }
            tip_epoch == target_epoch
        });
    }

    pub fn mine(&self, count: u64) {
        let with = |builder: BlockBuilder| builder.build();
        self.mine_with(count, with)
    }

    pub fn mine_include_uncles_with_blocking<B>(&self, blocking: B) -> u64
    where
        B: Fn(&mut BlockTemplate) -> bool,
    {
        let deadline = Instant::now() + tweaked_duration(30);
        let mut attempt = 0u32;
        let mut template = self.rpc_client().get_block_template(None, None, None);
        while blocking(&mut template) {
            let now = Instant::now();
            if now >= deadline {
                panic!(
                    "mine_include_uncles_with_blocking timeout (tip={}, template_number={}, proposals={}, txs={}, uncles={})",
                    self.get_tip_block_number(),
                    template.number.value(),
                    template.proposals.len(),
                    template.transactions.len(),
                    template.uncles.len()
                );
            }
            sleep(adaptive_poll_interval(attempt, 2, 50).min(deadline - now));
            template = self.rpc_client().get_block_template(None, None, None);
            attempt = attempt.saturating_add(1);
        }
        let block = mining_block_builder(template).build();
        let number = block.number();
        self.rpc_client()
            .submit_block("".to_owned(), block.data().into())
            .unwrap();
        number
    }

    pub fn mine_with_blocking<B>(&self, blocking: B) -> u64
    where
        B: Fn(&mut BlockTemplate) -> bool,
    {
        let deadline = Instant::now() + tweaked_duration(90);
        let mut attempt = 0u32;
        let mut template = self.rpc_client().get_block_template(None, None, None);

        while blocking(&mut template) {
            let now = Instant::now();
            if now >= deadline {
                panic!(
                    "mine_with_blocking timeout (tip={}, template_number={}, proposals={}, txs={}, uncles={})",
                    self.get_tip_block_number(),
                    template.number.value(),
                    template.proposals.len(),
                    template.transactions.len(),
                    template.uncles.len()
                );
            }
            sleep(adaptive_poll_interval(attempt, 2, 50).min(deadline - now));
            template = self.rpc_client().get_block_template(None, None, None);
            attempt = attempt.saturating_add(1);
        }
        // uncles are not included by default,
        // because uncles' proposals can have an impact on the assertions of some tests
        let block = mining_block_builder(template).set_uncles(vec![]).build();
        let number = block.number();
        self.rpc_client()
            .submit_block("".to_owned(), block.data().into())
            .unwrap();
        number
    }

    pub fn mine_until_transaction_confirm_with_windows(
        &self,
        tx_hash: &packed::Byte32,
        closest: u64,
    ) {
        let target: ProposalShortId = packed::ProposalShortId::from_tx_hash(tx_hash).into();
        let last =
            self.mine_with_blocking(|template| !template.proposals.iter().any(|id| id == &target));
        self.mine_with_blocking(|template| template.number.value() != (last + closest - 1));
        self.mine_with_blocking(|template| {
            !template
                .transactions
                .iter()
                .any(|tx| tx.hash == tx_hash.into())
        });
    }

    pub fn mine_until_transaction_confirm(&self, tx_hash: &packed::Byte32) {
        self.mine_until_transaction_confirm_with_windows(tx_hash, DEFAULT_TX_PROPOSAL_WINDOW.0)
    }

    pub fn mine_until_transactions_confirm_with_windows(&self, closest: u64) {
        let last = self.mine_with_blocking(|template| template.proposals.is_empty());
        self.mine_with_blocking(|template| template.number.value() != (last + closest - 1));
        self.mine_with_blocking(|template| template.transactions.is_empty());
    }

    pub fn mine_until_transactions_confirm(&self) {
        self.mine_until_transactions_confirm_with_windows(DEFAULT_TX_PROPOSAL_WINDOW.0)
    }

    pub fn mine_with<W>(&self, count: u64, with: W)
    where
        W: Fn(BlockBuilder) -> BlockView,
    {
        if count == 0 {
            return;
        }
        let mut template = self.rpc_client().get_block_template(None, None, None);
        for _ in 0..count {
            let builder = mining_block_builder(template);
            let block = with(builder);
            self.rpc_client()
                .submit_block("".to_owned(), block.data().into())
                .unwrap();
            let next_number = block.number() + 1;
            template = self.wait_block_template_with_blocking(|t| t.number.value() != next_number);
        }
    }

    pub fn mine_until_bool<P>(&self, predicate: P)
    where
        P: Fn() -> bool,
    {
        let until = || if predicate() { Some(()) } else { None };
        self.mine_until(until)
    }

    pub fn mine_until<T, U>(&self, until: U) -> T
    where
        U: Fn() -> Option<T>,
    {
        let with = |builder: BlockBuilder| builder.build();
        self.mine_until_with(until, with)
    }

    pub fn mine_until_with<W, T, U>(&self, until: U, with: W) -> T
    where
        U: Fn() -> Option<T>,
        W: Fn(BlockBuilder) -> BlockView,
    {
        let mut cached_template = None;
        loop {
            if let Some(t) = until() {
                return t;
            }

            let template = cached_template
                .take()
                .unwrap_or_else(|| self.rpc_client().get_block_template(None, None, None));
            let builder = mining_block_builder(template);
            let block = with(builder);
            self.rpc_client()
                .submit_block("".to_owned(), block.data().into())
                .unwrap();
            let next_number = block.number() + 1;
            cached_template =
                Some(self.wait_block_template_with_blocking(|t| t.number.value() != next_number));
        }
    }
}
