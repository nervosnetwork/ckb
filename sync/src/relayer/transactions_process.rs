use crate::Status;
use crate::relayer::Relayer;
use ckb_logger::error;
use ckb_network::{CKBProtocolContext, PeerIndex};
use ckb_types::{
    core::{Cycle, TransactionView},
    packed,
    prelude::*,
};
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
        let txs: Vec<(TransactionView, Cycle)> = {
            // ignore the tx if it's already known or it has never been requested before
            let unknown_tx_hashes = shared_state.unknown_tx_hashes();
            let mut tx_filter = shared_state.tx_filter();
            tx_filter.remove_expired();

            self.message
                .transactions()
                .iter()
                .map(|tx| (tx.transaction().to_entity().into_view(), tx.cycles().into()))
                .filter(|(tx, _)| {
                    !tx_filter.contains(&tx.hash())
                        && unknown_tx_hashes
                            .get_priority(&tx.hash())
                            .map(|priority| priority.requesting_peer() == Some(self.peer))
                            .unwrap_or_default()
                })
                .collect()
        };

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

        let shared = Arc::clone(&self.relayer.shared);
        let peer = self.peer;
        self.relayer
            .shared
            .shared()
            .async_handle()
            .spawn(async move {
                for (tx, declared_cycles) in txs {
                    let hash = tx.hash();
                    let receipt = {
                        let state = shared.state();
                        let mut pending = state.unknown_tx_hashes();
                        let mut known = state.tx_filter();
                        if known.contains(&hash)
                            || pending
                                .get_priority(&hash)
                                .and_then(|p| p.requesting_peer())
                                != Some(peer)
                        {
                            continue;
                        }
                        // Consume the request even on admission failure so a new announcement
                        // can immediately register it again.
                        pending.remove(&hash);
                        match shared.shared().tx_pool_controller().try_enqueue_remote_tx(
                            tx,
                            declared_cycles,
                            peer,
                        ) {
                            Ok(receipt) => {
                                known.insert(hash);
                                receipt
                            }
                            Err(error) => {
                                error!("submit_tx error {}", error);
                                continue;
                            }
                        }
                    };
                    if let Err(error) = receipt.await {
                        error!("submit_tx acknowledgement error {}", error);
                    }
                }
            });

        Status::ok()
    }
}
