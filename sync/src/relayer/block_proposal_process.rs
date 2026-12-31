use crate::relayer::Relayer;
use crate::{Status, StatusCode};
use ckb_logger::warn_target;
use ckb_network::PeerIndex;
use ckb_types::{core, packed, prelude::*};

pub struct BlockProposalProcess<'a> {
    message: packed::BlockProposalReader<'a>,
    relayer: &'a Relayer,
    peer: PeerIndex,
}

impl<'a> BlockProposalProcess<'a> {
    pub fn new(
        message: packed::BlockProposalReader<'a>,
        relayer: &'a Relayer,
        peer: PeerIndex,
    ) -> Self {
        BlockProposalProcess {
            message,
            relayer,
            peer,
        }
    }

    pub async fn execute(self) -> Status {
        let shared = self.relayer.shared();
        let sync_state = shared.state();
        sync_state.clear_expired_inflight_proposals(
            shared
                .active_chain()
                .tip_number()
                .saturating_sub(shared.consensus().tx_proposal_window().farthest()),
        );
        {
            let block_proposals = self.message;
            let max_block_proposals_limit = shared.consensus().max_block_proposals_limit();
            let max_uncles_num = shared.consensus().max_uncles_num() as u64;
            let Some(limit) = max_block_proposals_limit.checked_mul(max_uncles_num) else {
                return StatusCode::ProtocolMessageIsMalformed.with_context(format!(
                    "consensus max_block_proposals_limit({max_block_proposals_limit}) * max_uncles_num({max_uncles_num}) overflows"
                ));
            };
            if (block_proposals.transactions().len() as u64) > limit {
                return StatusCode::ProtocolMessageIsMalformed.with_context(format!(
                    "Transactions count({}) > consensus max_block_proposals_limit({}) * max_uncles_num({})",
                    block_proposals.transactions().len(),
                    max_block_proposals_limit,
                    max_uncles_num,
                ));
            }
        }
        if !self.message.check_data() {
            return StatusCode::ProtocolMessageIsMalformed.with_context("BlockProposal is invalid");
        }

        let unknown_txs: Vec<core::TransactionView> = self
            .message
            .transactions()
            .iter()
            .map(|x| x.to_entity().into_view())
            .filter(|tx| !sync_state.already_known_tx(&tx.hash()))
            .collect();

        if unknown_txs.is_empty() {
            return Status::ignored();
        }

        let proposals: Vec<packed::ProposalShortId> = unknown_txs
            .iter()
            .map(|tx| packed::ProposalShortId::from_tx_hash(&tx.hash()))
            .collect();
        let removes = sync_state.remove_inflight_proposals(&proposals);
        let mut asked_txs = Vec::new();
        for (previously_in, tx) in removes.into_iter().zip(unknown_txs) {
            if !previously_in {
                continue;
            }
            let hash = tx.hash();
            let witness_hash = tx.witness_hash();
            if sync_state.is_rejected_tx_variant(&hash, &witness_hash) {
                let peers = sync_state
                    .unknown_tx_hashes()
                    .get_priority(&hash)
                    .map(|priority| priority.other_peers(self.peer))
                    .unwrap_or_default();
                sync_state.mark_as_known_tx(hash.clone());
                sync_state.add_tx_fallback_peers(hash.clone(), peers);
                sync_state.reject_tx_variant(hash, witness_hash, self.peer);
            } else {
                asked_txs.push(tx);
            }
        }

        if asked_txs.is_empty() {
            return Status::ignored();
        }

        let tx_pool = self.relayer.shared.shared().tx_pool_controller();
        // Serialize non-blocking admission and the known update with relay and pool rejections.
        let mut pending = sync_state.unknown_tx_hashes();
        let mut known = sync_state.tx_filter();
        asked_txs.retain(|tx| !known.contains(&tx.hash()));
        if asked_txs.is_empty() {
            return Status::ignored();
        }
        let hashes: Vec<_> = asked_txs.iter().map(core::TransactionView::hash).collect();
        // Verification may complete as soon as the pool receives the message.
        for hash in &hashes {
            let peers = pending
                .get_priority(hash)
                .map(|priority| priority.other_peers(self.peer))
                .unwrap_or_default();
            sync_state.add_tx_fallback_peers(hash.clone(), peers);
        }
        match tx_pool.try_notify_remote_txs(asked_txs, self.peer) {
            Ok(()) => {
                for hash in hashes {
                    pending.remove(&hash);
                    known.insert(hash);
                }
            }
            Err(err) => {
                // Keep the original announcers available for a fresh request.
                for hash in hashes {
                    sync_state.remove_tx_fallback_peers(&hash);
                }
                drop(known);
                drop(pending);
                warn_target!(
                    crate::LOG_TARGET_RELAY,
                    "BlockProposal notify_txs error: {:?}",
                    err,
                );
            }
        }
        Status::ok()
    }
}
