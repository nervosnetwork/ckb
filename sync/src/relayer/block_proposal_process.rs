use crate::relayer::{MAX_RELAY_TXS_BYTES_PER_BATCH, Relayer};
use crate::{Status, StatusCode};
use ckb_logger::warn_target;
use ckb_network::PeerIndex;
use ckb_types::{
    core::{self, tx_pool::TRANSACTION_SIZE_LIMIT},
    packed,
    prelude::*,
};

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
        {
            let block_proposals = self.message;
            let limit = match self.relayer.proposal_limit() {
                Ok(limit) => limit,
                Err(status) => return status,
            };
            if block_proposals.transactions().len() as u64 > limit {
                return StatusCode::ProtocolMessageIsMalformed.with_context(format!(
                    "Transactions count({}) > consensus proposal limit({limit})",
                    block_proposals.transactions().len(),
                ));
            }

            let mut transaction_bytes = 0usize;
            for transaction in block_proposals.transactions().iter() {
                transaction_bytes = match transaction_bytes.checked_add(transaction.total_size()) {
                    Some(bytes) if bytes <= MAX_RELAY_TXS_BYTES_PER_BATCH => bytes,
                    _ => {
                        return StatusCode::ProtocolMessageIsMalformed.with_context(format!(
                            "BlockProposal transactions exceed relay batch limit({MAX_RELAY_TXS_BYTES_PER_BATCH})"
                        ));
                    }
                };
            }
        }

        // Hostile protocol input is fully validated before this message can
        // mutate either maintenance or message-derived relay state.
        sync_state.clear_expired_inflight_proposals(
            shared
                .active_chain()
                .tip_number()
                .saturating_sub(shared.consensus().tx_proposal_window().farthest()),
        );

        // A network response consumes only its own request, exactly once.
        // Only a committed acceptance can mark the body known.
        // Isolate per-transaction `TRANSACTION_SIZE_LIMIT` violations so one
        // oversized proposal cannot poison valid sibling proposals in the same
        // network batch.
        let mut asked_any = false;
        let asked_txs: Vec<core::TransactionView> = self
            .message
            .transactions()
            .iter()
            .map(|tx| tx.to_entity().into_view())
            .filter(|tx| {
                if sync_state.already_known_tx(&tx.hash())
                    || !sync_state.take_proposal_response(&tx.proposal_short_id(), self.peer)
                {
                    return false;
                }
                asked_any = true;
                let tx_size = tx.data().serialized_size_in_block() as u64;
                if tx_size > TRANSACTION_SIZE_LIMIT {
                    warn_target!(
                        crate::LOG_TARGET_RELAY,
                        "BlockProposal skipping oversized transaction {:x}: {} > {}",
                        tx.hash(),
                        tx_size,
                        TRANSACTION_SIZE_LIMIT,
                    );
                    return false;
                }
                true
            })
            .collect();

        if asked_txs.is_empty() {
            return if asked_any {
                Status::ok()
            } else {
                Status::ignored()
            };
        }

        let tx_pool = self.relayer.shared.shared().tx_pool_controller();
        if let Err(err) = tx_pool.notify_txs_async(asked_txs).await {
            warn_target!(
                crate::LOG_TARGET_RELAY,
                "BlockProposal notify_txs error: {:?}",
                err,
            );
        }
        Status::ok()
    }
}
