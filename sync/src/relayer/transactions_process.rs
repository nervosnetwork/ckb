use crate::Status;
use crate::relayer::{MAX_RELAY_TXS_NUM_PER_BATCH, Relayer};
use ckb_logger::error;
use ckb_network::{CKBProtocolContext, PeerIndex};
use ckb_types::{
    core::{Cycle, TransactionView},
    packed,
    prelude::*,
};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

const DEFAULT_BAN_TIME: Duration = Duration::from_secs(3600 * 24 * 3);

/// Keep the first body per hash and drop the rest.
pub(crate) fn dedup_transactions<'r>(
    txs: packed::RelayTransactionVecReader<'r>,
) -> Vec<(packed::Byte32, packed::TransactionReader<'r>, Cycle)> {
    let mut seen = HashSet::with_capacity(txs.len());
    (0..txs.len())
        .filter_map(|i| {
            let tx = txs.get(i)?;
            let tx_reader = tx.transaction();
            let tx_hash = tx_reader.calc_tx_hash();
            seen.insert(tx_hash.clone())
                .then_some((tx_hash, tx_reader, tx.cycles().into()))
        })
        .collect()
}

pub struct TransactionsProcess<'a> {
    message: packed::RelayTransactionsReader<'a>,
    relayer: &'a Relayer,
    nc: Arc<dyn CKBProtocolContext + Sync>,
    peer: PeerIndex,
}

impl<'a> TransactionsProcess<'a> {
    pub fn new(
        message: packed::RelayTransactionsReader<'a>,
        relayer: &'a Relayer,
        nc: Arc<dyn CKBProtocolContext + Sync>,
        peer: PeerIndex,
    ) -> Self {
        TransactionsProcess {
            message,
            relayer,
            nc,
            peer,
        }
    }

    pub fn execute(self) -> Status {
        let shared_state = self.relayer.shared().state();

        // A response is bounded by the relay batch size; reject an oversized
        // body list before doing any per-body work. A compliant responder
        // cannot exceed this because it batches by `MAX_RELAY_TXS_BYTES_PER_BATCH`
        // and every relaid transaction is a real in-pool transaction.
        let response_len = self.message.transactions().len();
        if response_len > MAX_RELAY_TXS_NUM_PER_BATCH {
            return crate::StatusCode::ProtocolMessageIsMalformed.with_context(format!(
                "Transactions count({response_len}) > MAX_RELAY_TXS_NUM_PER_BATCH({MAX_RELAY_TXS_NUM_PER_BATCH})",
            ));
        }
        if !self.message.check_data() {
            return crate::StatusCode::ProtocolMessageIsMalformed
                .with_context("RelayTransactions is invalid");
        }

        // Hash and deduplicate before taking the relayer locks, and convert only
        // matched entries to owned `TransactionView`s after releasing them.
        let unique = dedup_transactions(self.message.transactions());

        let mut fallback_peers = Vec::new();
        let matched: Vec<_> = {
            // ignore the tx if it's already known or it has never been requested before
            let mut tx_filter = shared_state.tx_filter();
            tx_filter.remove_expired();
            let unknown_tx_hashes = shared_state.unknown_tx_hashes();

            unique
                .into_iter()
                .filter_map(|(tx_hash, tx_reader, cycles)| {
                    if tx_filter.contains(&tx_hash) {
                        return None;
                    }
                    match unknown_tx_hashes.get_priority(&tx_hash) {
                        Some(priority) if priority.requesting_peer() == Some(self.peer) => {
                            fallback_peers.push((tx_hash, priority.fallback_peers()));
                            Some((tx_reader, cycles))
                        }
                        _ => None,
                    }
                })
                .collect()
        };

        let txs: Vec<(TransactionView, Cycle)> = matched
            .into_iter()
            .map(|(tx, cycles)| (tx.to_entity().into_view(), cycles))
            .collect();

        if txs.is_empty() {
            return Status::ok();
        }

        // A witness variant that was already rejected is rejected again without submitting it,
        // and the tx is asked from the other announcers, as when the tx-pool rejects it.
        let (rejected, txs): (Vec<_>, Vec<_>) = txs.into_iter().partition(|(tx, _)| {
            shared_state.is_rejected_tx_variant(&tx.hash(), &tx.witness_hash())
        });

        let max_block_cycles = self.relayer.shared().consensus().max_block_cycles();
        if txs
            .iter()
            .any(|(_, declared_cycles)| declared_cycles > &max_block_cycles)
        {
            self.nc.ban_peer(
                self.peer,
                DEFAULT_BAN_TIME,
                String::from("relay declared cycles greater than max_block_cycles"),
            );
            return Status::ok();
        }

        shared_state.mark_as_known_txs(txs.iter().chain(rejected.iter()).map(|(tx, _)| tx.hash()));
        for (tx_hash, peers) in fallback_peers {
            shared_state.add_tx_fallback_peers(tx_hash, peers);
        }
        for (tx, _) in rejected {
            shared_state.reject_tx_variant(tx.hash(), tx.witness_hash(), self.peer);
        }
        if txs.is_empty() {
            return Status::ok();
        }

        let tx_pool = self.relayer.shared.shared().tx_pool_controller();
        if let Err((unsent, e)) = tx_pool.submit_remote_txs(txs, self.peer) {
            for (tx, _) in unsent {
                shared_state.refetch_tx(&tx.hash());
            }
            error!("submit_tx error {}", e);
        }

        Status::ok()
    }
}
