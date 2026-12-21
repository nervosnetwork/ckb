use crate::relayer::{MAX_RELAY_TXS_BYTES_PER_BATCH, MAX_RELAY_TXS_NUM_PER_BATCH, Relayer};
use crate::types::KnownRemoteBatch;
use crate::{Status, StatusCode};
use ckb_logger::error;
use ckb_network::{CKBProtocolContext, PeerIndex};
use ckb_types::{core::tx_pool::TRANSACTION_SIZE_LIMIT, packed, prelude::*};
use itertools::Itertools;
use std::sync::Arc;
use std::time::Duration;

const DEFAULT_BAN_TIME: Duration = Duration::from_secs(3600 * 24 * 3);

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
        let txs = shared_state.requested_transactions(
            self.peer,
            self.message
                .transactions()
                .iter()
                .map(|tx| (tx.transaction().to_entity().into_view(), tx.cycles().into())),
        );

        if txs.is_empty() {
            return Status::ok();
        }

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

        // One requested raw hash must not become multiple pool inputs.
        if !txs.iter().map(|(tx, _)| tx.hash()).all_unique() {
            return StatusCode::Ignored
                .with_context("duplicate transaction hashes in relay response");
        }

        // Isolate individual oversized transactions and bound batch bytes so
        // one oversized payload cannot reject valid sibling transactions in the
        // same relay message.
        let mut admissible = Vec::with_capacity(txs.len());
        let mut permanently_oversized = Vec::new();
        let mut batch_bytes = 0usize;
        for (tx, cycles) in txs {
            if tx.data().serialized_size_in_block() as u64 > TRANSACTION_SIZE_LIMIT {
                // If `raw` alone exceeds the pool limit, no witness can ever
                // make this hash admissible; mark it known to stop re-asking.
                // Witness-only bloat skips this peer's copy without poisoning
                // the hash for other peers.
                if tx.data().raw().total_size() as u64 > TRANSACTION_SIZE_LIMIT {
                    permanently_oversized.push(tx.hash());
                }
                continue;
            }
            if admissible.len() >= MAX_RELAY_TXS_NUM_PER_BATCH {
                break;
            }
            let Some(next_bytes) = batch_bytes.checked_add(tx.data().total_size()) else {
                break;
            };
            if next_bytes > MAX_RELAY_TXS_BYTES_PER_BATCH {
                break;
            }
            batch_bytes = next_bytes;
            admissible.push((tx, cycles));
        }
        if !permanently_oversized.is_empty() {
            shared_state.mark_as_known_txs(permanently_oversized.into_iter());
        }
        if admissible.is_empty() {
            return Status::ok();
        }

        let mut known = KnownRemoteBatch::mark(
            Arc::clone(self.relayer.shared()),
            admissible.iter().map(|(tx, _)| tx.hash()),
        );
        let tx_pool = self.relayer.shared.shared().tx_pool_controller().clone();
        let peer = self.peer;
        let admission = match Arc::clone(&self.relayer.remote_batch_admission).try_acquire_owned() {
            Ok(admission) => admission,
            Err(_) => {
                error!("remote transaction batch admission is at capacity");
                return Status::ok();
            }
        };
        let response = match tx_pool.submit_remote_txs(admissible, peer) {
            Ok(response) => response,
            Err(error) => {
                error!("submit remote transaction batch error {error}");
                return Status::ok();
            }
        };
        self.relayer
            .shared
            .shared()
            .async_handle()
            .spawn(async move {
                let _admission = admission;
                let (completed, error) = match response.await {
                    Ok(outcome) => {
                        let (_, completed, error) = outcome.into_parts();
                        (completed, error)
                    }
                    Err(error) => (0, Some(error)),
                };
                known.complete_prefix(completed);
                if let Some(error) = error {
                    error!("submit remote transaction batch error {error}");
                }
            });

        Status::ok()
    }
}
