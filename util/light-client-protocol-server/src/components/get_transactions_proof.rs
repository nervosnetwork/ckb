use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use ckb_merkle_mountain_range::leaf_index_to_pos;
use ckb_network::{CKBProtocolContext, PeerIndex};
use ckb_store::ChainStore;
use ckb_types::{packed, prelude::*, utilities::CBMT};

use crate::{LightClientProtocol, Status, StatusCode, VerifiableHeaderParts, constant};

pub(crate) struct GetTransactionsProofProcess<'a> {
    message: packed::GetTransactionsProofReader<'a>,
    protocol: &'a LightClientProtocol,
    peer: PeerIndex,
    nc: &'a Arc<dyn CKBProtocolContext + Sync>,
}

impl<'a> GetTransactionsProofProcess<'a> {
    pub(crate) fn new(
        message: packed::GetTransactionsProofReader<'a>,
        protocol: &'a LightClientProtocol,
        peer: PeerIndex,
        nc: &'a Arc<dyn CKBProtocolContext + Sync>,
    ) -> Self {
        Self {
            message,
            protocol,
            peer,
            nc,
        }
    }

    pub(crate) async fn execute(self) -> Status {
        if self.message.tx_hashes().is_empty() {
            return StatusCode::MalformedProtocolMessage.with_context("no transaction");
        }

        if self.message.tx_hashes().len() > constant::GET_TRANSACTIONS_PROOF_LIMIT {
            return StatusCode::MalformedProtocolMessage.with_context("too many transactions");
        }

        let tx_count = self.message.tx_hashes().len();

        // Reject duplicate tx hashes to prevent response amplification.
        // Collecting into a HashSet naturally deduplicates — if the set is
        // smaller than the original list, at least one hash was repeated.
        let tx_hashes: HashSet<_> = self.message.tx_hashes().to_entity().into_iter().collect();

        if tx_hashes.len() < tx_count {
            return StatusCode::MalformedProtocolMessage.with_context("duplicate tx hash exists");
        }

        let snapshot = self.protocol.shared.snapshot();

        let last_block_hash = self.message.last_hash().to_entity();
        if !snapshot.is_main_chain(&last_block_hash) {
            return self
                .protocol
                .reply_tip_state::<packed::SendTransactionsProof>(self.peer, self.nc)
                .await;
        }
        let last_header_parts = VerifiableHeaderParts::load(&snapshot, &last_block_hash)
            .expect("block should be in store");

        let last_number = last_header_parts.header.number();
        let (found, missing): (Vec<_>, Vec<_>) = tx_hashes.into_iter().partition(|tx_hash| {
            snapshot
                .get_transaction_info(tx_hash)
                .is_some_and(|tx_info| {
                    tx_info.block_number < last_number
                        && snapshot.is_main_chain(&tx_info.block_hash)
                })
        });

        let mut txs_in_blocks = HashMap::new();
        // Bound the work and memory a single request can trigger: accumulate
        // the size of the response while building it, and give up as soon as
        // it can no longer be delivered, before reading the remaining
        // transactions, loading their blocks, or building any further proof.
        // Whether a response under this budget actually fits in one frame is
        // checked on the encoded message in `reply_proof`.
        let mut response_size: usize = 0;
        for tx_hash in found {
            let (tx, tx_info) = snapshot
                .get_transaction_with_info(&tx_hash)
                .expect("tx exists");
            response_size += tx.data().as_slice().len();
            if response_size > constant::GET_TRANSACTIONS_PROOF_RESPONSE_SIZE_LIMIT {
                return oversized_response();
            }
            txs_in_blocks
                .entry(tx_info.block_hash)
                .or_insert_with(Vec::new)
                .push((tx, tx_info.index));
        }

        let mut positions = Vec::with_capacity(txs_in_blocks.len());
        let mut filtered_blocks = Vec::with_capacity(txs_in_blocks.len());
        let mut uncles_hash = Vec::with_capacity(txs_in_blocks.len());
        let mut extensions = Vec::with_capacity(txs_in_blocks.len());

        let min_block_overhead = packed::Header::TOTAL_SIZE + 2 * packed::Byte32::TOTAL_SIZE;
        if response_size.saturating_add(txs_in_blocks.len().saturating_mul(min_block_overhead))
            > constant::GET_TRANSACTIONS_PROOF_RESPONSE_SIZE_LIMIT
        {
            return oversized_response();
        }

        for (block_hash, txs_and_tx_indices) in txs_in_blocks.into_iter() {
            let (header, block_uncles_hash, block_extension, tx_hashes, witnesses_root) = snapshot
                .get_block_tx_proof_parts(&block_hash)
                .expect("block should be in store");
            let merkle_proof = CBMT::build_merkle_proof(
                &tx_hashes,
                &txs_and_tx_indices
                    .iter()
                    .map(|(_, index)| *index as u32)
                    .collect::<Vec<_>>(),
            )
            .expect("build proof with verified inputs should be OK");

            let txs: Vec<_> = txs_and_tx_indices
                .into_iter()
                .map(|(tx, _)| tx.data())
                .collect();
            let counted_txs_size: usize = txs.iter().map(|tx| tx.as_slice().len()).sum();

            let filtered_block = packed::FilteredBlock::new_builder()
                .header(header.data())
                .witnesses_root(witnesses_root)
                .transactions(txs)
                .proof(
                    packed::MerkleProof::new_builder()
                        .indices(merkle_proof.indices().as_ref())
                        .lemmas(merkle_proof.lemmas().to_owned())
                        .build(),
                )
                .build();

            let extension = packed::BytesOpt::new_builder().set(block_extension).build();
            // The transactions themselves were already counted above, add the
            // rest of the block: header, the transactions vector header, proof,
            // uncles hash and extension.
            response_size += filtered_block.as_slice().len() - counted_txs_size
                + packed::Byte32::TOTAL_SIZE
                + extension.as_slice().len();
            if response_size > constant::GET_TRANSACTIONS_PROOF_RESPONSE_SIZE_LIMIT {
                return oversized_response();
            }

            positions.push(leaf_index_to_pos(header.number()));
            filtered_blocks.push(filtered_block);

            uncles_hash.push(block_uncles_hash);
            extensions.push(extension);
        }

        let proved_items = (
            packed::FilteredBlockVec::new_builder()
                .set(filtered_blocks)
                .build(),
            uncles_hash.into(),
            packed::BytesOptVec::new_builder().set(extensions).build(),
        );
        let missing_items = missing.into();

        self.protocol
            .reply_proof::<packed::SendTransactionsProofV1>(
                self.peer,
                self.nc,
                &last_header_parts,
                positions,
                proved_items,
                missing_items,
            )
            .await
    }
}

// Refuse to build a response that can never be delivered, without banning: the
// peer is not necessarily malicious (an honest client just has to request fewer
// transactions at once), and this matches how other proof-generation failures
// in `reply_proof` are reported.
fn oversized_response() -> Status {
    StatusCode::InternalError
        .with_context("the proof for the requested transactions exceeds the response size limit")
}
