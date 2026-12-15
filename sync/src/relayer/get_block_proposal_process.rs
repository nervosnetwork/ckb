use crate::relayer::Relayer;
use crate::{Status, StatusCode};
use ckb_logger::debug_target;
use ckb_network::{CKBProtocolContext, PeerIndex};
use ckb_types::{packed, prelude::*};
use std::collections::HashSet;
use std::sync::Arc;

pub struct GetBlockProposalProcess<'a> {
    message: packed::GetBlockProposalReader<'a>,
    relayer: &'a Relayer,
    nc: Arc<dyn CKBProtocolContext + Sync>,
    peer: PeerIndex,
}

impl<'a> GetBlockProposalProcess<'a> {
    pub fn new(
        message: packed::GetBlockProposalReader<'a>,
        relayer: &'a Relayer,
        nc: Arc<dyn CKBProtocolContext + Sync>,
        peer: PeerIndex,
    ) -> Self {
        GetBlockProposalProcess {
            message,
            nc,
            relayer,
            peer,
        }
    }

    pub async fn execute(self) -> Status {
        let message_len = self.message.proposals().len();
        let limit = match self.relayer.proposal_limit() {
            Ok(limit) => limit,
            Err(status) => return status,
        };
        if message_len as u64 > limit {
            return StatusCode::ProtocolMessageIsMalformed.with_context(format!(
                "GetBlockProposal proposals count({message_len}) > consensus max_block_proposals_limit({limit})"
            ));
        }

        let proposals: HashSet<packed::ProposalShortId> =
            self.message.proposals().to_entity().into_iter().collect();

        if proposals.len() != message_len {
            return StatusCode::RequestDuplicate.with_context("Request duplicate proposal");
        }

        let tx_pool = self.relayer.shared.shared().tx_pool_controller();
        let fetched_transactions = match tx_pool.fetch_txs(proposals.clone()).await {
            Ok(txs) => txs,
            Err(err) => {
                debug_target!(crate::LOG_TARGET_RELAY, "proposal lookup failed: {err:?}");
                return Status::ok();
            }
        };
        // Transactions that do not exist on this node
        let not_exist_proposals: Vec<packed::ProposalShortId> = proposals
            .into_iter()
            .filter(|short_id| !fetched_transactions.contains_key(short_id))
            .collect();

        // Cache request, try process on timer
        self.relayer
            .shared()
            .state()
            .insert_get_block_proposals(self.peer, not_exist_proposals);

        Relayer::send_proposals(
            &self.nc,
            self.peer,
            fetched_transactions.into_values(),
            limit,
        )
        .await
    }
}
