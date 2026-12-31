use crate::relayer::block_transactions_verifier::BlockTransactionsVerifier;
use crate::relayer::block_uncles_verifier::BlockUnclesVerifier;
use crate::relayer::{ReconstructionResult, Relayer};
use crate::utils::async_send_message_to;
use crate::{Status, StatusCode, attempt};
use ckb_network::{CKBProtocolContext, PeerIndex};
use ckb_types::{core, packed, prelude::*};
use std::sync::Arc;

// Keeping in mind that short_ids are expected to occasionally collide.
// On receiving block-transactions message,
// while the reconstructed the block has a different transactions_root,
// 1. If the BlockTransactions includes all the transactions matched short_ids in the compact block,
// In this situation, the peer sends all the transactions by either prefilled or block-transactions,
// no one transaction from the tx-pool or store,
// the node should ban the peer but not mark the block invalid
// because of the block hash may be wrong.
// 2. If not all the transactions comes from the peer,
// there may be short_id collision in transaction pool.
// the node retreat to request all the short_ids from the peer.
pub struct BlockTransactionsProcess<'a> {
    message: packed::BlockTransactionsReader<'a>,
    relayer: &'a Relayer,
    nc: Arc<dyn CKBProtocolContext + Sync>,
    peer: PeerIndex,
}

impl<'a> BlockTransactionsProcess<'a> {
    pub fn new(
        message: packed::BlockTransactionsReader<'a>,
        relayer: &'a Relayer,
        nc: Arc<dyn CKBProtocolContext + Sync>,
        peer: PeerIndex,
    ) -> Self {
        BlockTransactionsProcess {
            message,
            relayer,
            nc,
            peer,
        }
    }

    pub async fn execute(self) -> Status {
        let shared = self.relayer.shared();
        let active_chain = shared.active_chain();
        let block_transactions = self.message.to_entity();
        let block_hash = block_transactions.block_hash();
        let request = {
            let mut pending = shared.state().pending_compact_blocks().await;
            if !shared.needs_block_body(&block_hash) {
                pending.remove(&block_hash);
                return Status::ignored();
            }
            let Some(current) = pending
                .get(&block_hash)
                .and_then(|(peers, _)| peers.get(&self.peer))
            else {
                return Status::ignored();
            };
            // Each peer has one outstanding request. A second reply cannot advance it
            // while the first reply is reconstructing the same layout.
            if Arc::strong_count(current) != 1 {
                return Status::ignored();
            }
            Arc::clone(current)
        };

        let received_transactions: Vec<core::TransactionView> = block_transactions
            .transactions()
            .into_iter()
            .map(|tx| tx.into_view())
            .collect();
        let received_uncles: Vec<core::UncleBlockView> = block_transactions
            .uncles()
            .into_iter()
            .map(|uncle| uncle.into_view())
            .collect();

        ckb_logger::info!(
            "relayer receive BLOCKTXN of {}, peer: {}",
            block_hash,
            self.peer
        );
        attempt!(BlockTransactionsVerifier::verify(
            &request.compact_block,
            &request.missing_transactions,
            &received_transactions,
        ));
        attempt!(BlockUnclesVerifier::verify(
            &request.compact_block,
            &request.missing_uncles,
            &received_uncles,
        ));

        let result = self
            .relayer
            .reconstruct_block(
                &active_chain,
                &request.compact_block,
                received_transactions,
                &request.missing_uncles,
                &received_uncles,
            )
            .await;

        let mut pending = shared.state().pending_compact_blocks().await;
        if !shared.needs_block_body(&block_hash) {
            pending.remove(&block_hash);
            return Status::ignored();
        }
        let Some(current) = pending
            .get_mut(&block_hash)
            .and_then(|(peers, _)| peers.get_mut(&self.peer))
        else {
            return Status::ignored();
        };
        // The request could have expired or been replaced during the tx-pool lookup.
        if !Arc::ptr_eq(current, &request) {
            return Status::ignored();
        }
        drop(request);
        let Some(current) = Arc::get_mut(current) else {
            return Status::ignored();
        };

        let status = match result {
            ReconstructionResult::Block(block) => {
                let block_number = current.compact_block.header().into_view().number();
                pending.remove(&block_hash);
                drop(pending);
                let proposals = received_uncles
                    .into_iter()
                    .flat_map(|u| u.data().proposals().into_iter())
                    .collect();
                self.relayer.request_proposal_txs(
                    &self.nc,
                    self.peer,
                    (block_number, block_hash).into(),
                    proposals,
                );
                self.relayer
                    .accept_block(self.nc, self.peer, block, "BlockTransactions");
                return Status::ok();
            }
            ReconstructionResult::Missing(transactions, uncles) => {
                // A reorg can remove transactions used by the first reconstruction.
                // The next reply must include both the old and newly missing indexes.
                fn merge(old: &[u32], new: Vec<usize>) -> Box<[u32]> {
                    let mut indexes: Vec<_> = old
                        .iter()
                        .copied()
                        .chain(new.into_iter().map(|i| i as u32))
                        .collect();
                    indexes.sort_unstable();
                    indexes.dedup();
                    indexes.into_boxed_slice()
                }
                current.missing_transactions = merge(&current.missing_transactions, transactions);
                current.missing_uncles = merge(&current.missing_uncles, uncles);
                StatusCode::CompactBlockRequiresFreshTransactions
            }
            ReconstructionResult::Collided => {
                current.missing_transactions = current
                    .compact_block
                    .short_id_indexes()
                    .into_iter()
                    .map(|i| i as u32)
                    .collect();
                current.missing_uncles = Box::default();
                StatusCode::CompactBlockMeetsShortIdsCollision
            }
            ReconstructionResult::Error(status) => return status,
        };
        current.requested_at = ckb_systemtime::unix_time_as_millis();
        let message = current.request(block_hash.clone());
        drop(pending);
        let _ignore = async_send_message_to(&self.nc, self.peer, &message).await;
        status.with_context(block_hash)
    }
}
