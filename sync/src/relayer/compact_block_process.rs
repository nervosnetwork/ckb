#[cfg(test)]
mod tests;

use crate::SyncShared;
use crate::relayer::compact_block_verifier::CompactBlockVerifier;
use crate::relayer::{ReconstructionResult, Relayer};
use crate::types::{ActiveChain, PendingCompactBlockMap};
use crate::utils::async_send_message_to;
use crate::{Status, StatusCode, attempt};
use ckb_chain_spec::consensus::Consensus;
use ckb_logger::{self, debug_target};
use ckb_network::{CKBProtocolContext, PeerIndex};
use ckb_shared::block_status::BlockStatus;
use ckb_shared::types::{HeaderIndex, HeaderIndexView};
use ckb_store::ChainStore;
use ckb_traits::{HeaderFields, HeaderFieldsProvider};
use ckb_types::{
    core::{EpochNumberWithFraction, HeaderView},
    packed::{self, Byte32, CompactBlock},
    prelude::*,
};
use ckb_util::shrink_to_fit;
use ckb_verification::{BlockError, BlockErrorKind, HeaderError, HeaderVerifier};
use ckb_verification_traits::Verifier;
use std::sync::Arc;
use std::time::Instant;

// Keeping in mind that short_ids are expected to occasionally collide.
// On receiving compact-block message,
// while the reconstructed the block has a different transactions_root,
// 1. if all the transactions are prefilled,
// the node should ban the peer but not mark the block invalid
// because of the block hash may be wrong.
// 2. otherwise, there may be short_id collision in transaction pool,
// the node retreat to request all the short_ids from the peer.
pub struct CompactBlockProcess<'a> {
    message: packed::CompactBlockReader<'a>,
    relayer: &'a Relayer,
    nc: Arc<dyn CKBProtocolContext + Sync>,
    peer: PeerIndex,
}

impl<'a> CompactBlockProcess<'a> {
    pub fn new(
        message: packed::CompactBlockReader<'a>,
        relayer: &'a Relayer,
        nc: Arc<dyn CKBProtocolContext + Sync>,
        peer: PeerIndex,
    ) -> Self {
        CompactBlockProcess {
            message,
            nc,
            relayer,
            peer,
        }
    }

    pub async fn execute(self) -> Status {
        let instant = Instant::now();
        let shared = self.relayer.shared();
        let active_chain = shared.active_chain();
        let compact_block = self.message.to_entity();
        let header = compact_block.header().into_view();
        let block_hash = header.hash();

        let status =
            non_contextual_check(&compact_block, &header, shared.consensus(), &active_chain);
        if !status.is_ok() {
            return status;
        }

        let status = contextual_check(&header, shared, &active_chain, &self.nc, self.peer).await;
        if !status.is_ok() {
            return status;
        }

        // The new arrived has greater difficulty than local best known chain
        attempt!(CompactBlockVerifier::verify(&compact_block));
        // Header has been verified ok, update state
        if shared.insert_valid_header(self.peer, &header).is_none() {
            // The parent header was removed concurrently, ask the peer for
            // headers again instead of panicking.
            debug_target!(
                crate::LOG_TARGET_RELAY,
                "UnknownParent: {}, send_getheaders_to_peer({})",
                block_hash,
                self.peer,
            );
            active_chain.send_getheaders_to_peer(
                &self.nc,
                self.peer,
                (&active_chain.tip_header()).into(),
            );
            return StatusCode::CompactBlockRequiresParent
                .with_context(format!("{} parent header is missing", block_hash,));
        }

        // Request proposal
        let proposals: Vec<_> = compact_block.proposals().into_iter().collect();
        self.relayer.request_proposal_txs(
            &self.nc,
            self.peer,
            (header.number(), block_hash.clone()).into(),
            proposals,
        );

        // Reconstruct block
        let ret = self
            .relayer
            .reconstruct_block(&active_chain, &compact_block, vec![], &[], &[])
            .await;

        // Accept block
        // `relayer.accept_block` will make sure the validity of block before persisting
        // into database
        let (transactions, uncles, status) = match ret {
            ReconstructionResult::Block(block) => {
                if let Some(metrics) = ckb_metrics::handle() {
                    metrics
                        .ckb_relay_cb_transaction_count
                        .inc_by(block.transactions().len() as u64);
                    metrics.ckb_relay_cb_reconstruct_ok.inc();
                }
                let mut pending_compact_blocks = shared.state().pending_compact_blocks().await;
                pending_compact_blocks.remove(&block_hash);
                // remove all pending request below this block epoch
                //
                // use epoch as the judgment condition because we accept
                // all block in current epoch as uncle block
                pending_compact_blocks.retain(|_, (peers_map, _)| {
                    peers_map.values().any(|pending| {
                        Into::<EpochNumberWithFraction>::into(
                            pending.compact_block.header().as_reader().raw().epoch(),
                        )
                        .number()
                            >= block.epoch().number()
                    })
                });
                shrink_to_fit!(pending_compact_blocks, 20);
                drop(pending_compact_blocks);
                self.relayer
                    .accept_block(Arc::clone(&self.nc), self.peer, block, "CompactBlock");

                if let Some(metrics) = ckb_metrics::handle() {
                    metrics
                        .ckb_relay_cb_verify_duration
                        .observe(instant.elapsed().as_secs_f64());
                }
                return Status::ok();
            }
            ReconstructionResult::Missing(transactions, uncles) => {
                if let Some(metrics) = ckb_metrics::handle() {
                    metrics
                        .ckb_relay_cb_fresh_tx_cnt
                        .inc_by(transactions.len() as u64);
                    metrics.ckb_relay_cb_reconstruct_fail.inc();
                }
                (
                    transactions,
                    uncles,
                    StatusCode::CompactBlockRequiresFreshTransactions,
                )
            }
            ReconstructionResult::Collided => (
                compact_block.short_id_indexes(),
                Vec::new(),
                StatusCode::CompactBlockMeetsShortIdsCollision,
            ),
            ReconstructionResult::Error(status) => return status,
        };

        let Some(message) = shared
            .track_pending_compact_block(
                &block_hash,
                self.peer,
                compact_block,
                transactions.into_iter().map(|i| i as u32).collect(),
                uncles.into_iter().map(|i| i as u32).collect(),
            )
            .await
        else {
            return Status::ignored();
        };
        let nc = self.nc;
        let peer = self.peer;
        shared.shared().async_handle().spawn(async move {
            let sending = async_send_message_to(&nc, peer, &message).await;
            if !sending.is_ok() {
                ckb_logger::warn_target!(
                    crate::LOG_TARGET_RELAY,
                    "failed to request compact block data: {}",
                    sending
                );
            }
        });
        status.with_context(block_hash)
    }
}

struct CompactBlockMedianTimeView<'a> {
    parent: &'a HeaderIndexView,
    pending: &'a PendingCompactBlockMap,
    shared: &'a SyncShared,
}

impl HeaderFieldsProvider for CompactBlockMedianTimeView<'_> {
    fn get_header_fields(&self, hash: &Byte32) -> Option<HeaderFields> {
        if hash == &self.parent.hash() {
            return Some(HeaderFields {
                hash: self.parent.hash(),
                number: self.parent.number(),
                epoch: self.parent.epoch(),
                timestamp: self.parent.timestamp(),
                parent_hash: self.parent.parent_hash(),
            });
        }
        self.pending
            .get(hash)
            .and_then(|(peers, _)| peers.values().next())
            .map(|entry| {
                let header = entry.compact_block.header().into_view();
                HeaderFields {
                    hash: header.hash(),
                    number: header.number(),
                    epoch: header.epoch(),
                    timestamp: header.timestamp(),
                    parent_hash: header.parent_hash(),
                }
            })
            .or_else(|| self.shared.get_header_fields(hash))
    }
}

/// * check compact block's uncles and proposals length
/// * check compact block height
fn non_contextual_check(
    compact_block: &CompactBlock,
    header: &HeaderView,
    consensus: &Consensus,
    active_chain: &ActiveChain,
) -> Status {
    if compact_block.uncles().len() > consensus.max_uncles_num() {
        return StatusCode::ProtocolMessageIsMalformed.with_context(format!(
            "CompactBlock uncles count({}) > consensus max_uncles_num({})",
            compact_block.uncles().len(),
            consensus.max_uncles_num()
        ));
    }
    if (compact_block.proposals().len() as u64) > consensus.max_block_proposals_limit() {
        return StatusCode::ProtocolMessageIsMalformed.with_context(format!(
            "CompactBlock proposals count({}) > consensus max_block_proposals_limit({})",
            compact_block.proposals().len(),
            consensus.max_block_proposals_limit(),
        ));
    }

    // Only accept blocks with a height greater than tip - N
    // where N is the current epoch length
    let block_hash = header.hash();
    let tip = active_chain.tip_header();
    let epoch_length = active_chain.epoch_ext().length();
    let lowest_number = tip.number().saturating_sub(epoch_length);

    if lowest_number > header.number() {
        return StatusCode::CompactBlockIsStaled.with_context(block_hash);
    }

    Status::ok()
}

/// * check compact block if already stored in db
/// * check compact block extension validation
/// * check compact block's parent block is not stored in db
/// * check compact block is in pending
/// * check compact header verification
async fn contextual_check(
    compact_block_header: &HeaderView,
    shared: &Arc<SyncShared>,
    active_chain: &ActiveChain,
    nc: &Arc<dyn CKBProtocolContext + Sync>,
    peer: PeerIndex,
) -> Status {
    let block_hash = compact_block_header.hash();
    let tip = active_chain.tip_header();

    let status = active_chain.get_block_status(&block_hash);
    if status.contains(BlockStatus::BLOCK_STORED) {
        // update last common header and best known
        match shared.get_header_index_view(&compact_block_header.data().raw().parent_hash(), true) {
            Some(parent) => {
                let header_index = HeaderIndex::new(
                    compact_block_header.number(),
                    block_hash.clone(),
                    parent.total_difficulty() + compact_block_header.difficulty(),
                );
                let state = shared.state().peers();
                state.may_set_best_known_header(peer, header_index);
            }
            None => {
                // The parent header may be removed by a concurrent orphan
                // cleanup; the block is already stored, so skip updating the
                // best known header instead of panicking.
                debug_target!(
                    crate::LOG_TARGET_RELAY,
                    "stored block {}, but its parent header is missing, skip updating best known header",
                    block_hash,
                );
            }
        }

        return StatusCode::CompactBlockAlreadyStored.with_context(block_hash);
    } else if status.contains(BlockStatus::BLOCK_RECEIVED) {
        // block already in orphan pool
        return Status::ignored();
    } else if status.contains(BlockStatus::BLOCK_INVALID) {
        return StatusCode::BlockIsInvalid.with_context(block_hash);
    }

    let store_first = tip.number() + 1 >= compact_block_header.number();
    let parent = shared.get_header_index_view(
        &compact_block_header.data().raw().parent_hash(),
        store_first,
    );
    let Some(parent) = parent else {
        debug_target!(
            crate::LOG_TARGET_RELAY,
            "UnknownParent: {}, send_getheaders_to_peer({})",
            block_hash,
            peer
        );
        active_chain.send_getheaders_to_peer(nc, peer, (&tip).into());
        return StatusCode::CompactBlockRequiresParent.with_context(format!(
            "{} parent: {}",
            block_hash,
            compact_block_header.data().raw().parent_hash(),
        ));
    };

    // compact block is in pending
    let pending_compact_blocks = shared.state().pending_compact_blocks().await;
    if pending_compact_blocks
        .get(&block_hash)
        .map(|(peers_map, _)| peers_map.contains_key(&peer))
        .unwrap_or(false)
    {
        return StatusCode::CompactBlockIsAlreadyPending.with_context(block_hash);
    }

    // compact header verification
    let median_time_context = CompactBlockMedianTimeView {
        parent: &parent,
        pending: &pending_compact_blocks,
        shared,
    };
    let header_verifier = HeaderVerifier::new(&median_time_context, shared.consensus());
    if let Err(err) = header_verifier.verify(compact_block_header) {
        // A missing ancestor (the parent is known, an earlier header in the median-time window is
        // not) says nothing about this compact block: the data can arrive later, so keep the block
        // recoverable instead of marking it invalid and banning the sender for 402.
        if err
            .downcast_ref::<BlockError>()
            .is_some_and(|e| e.kind() == BlockErrorKind::UnknownParent)
        {
            debug_target!(
                crate::LOG_TARGET_RELAY,
                "UnknownParent: {}, send_getheaders_to_peer({}): {}",
                block_hash,
                peer,
                err,
            );
            active_chain.send_getheaders_to_peer_for_missing_ancestor(nc, peer, (&tip).into());
            return StatusCode::CompactBlockRequiresParent
                .with_context(format!("{block_hash} ancestor header is missing: {err}"));
        }
        if err
            .downcast_ref::<HeaderError>()
            .map(|e| e.is_too_new())
            .unwrap_or(false)
        {
            return Status::ignored();
        } else {
            shared
                .shared()
                .insert_block_status(block_hash.clone(), BlockStatus::BLOCK_INVALID);
            return StatusCode::CompactBlockHasInvalidHeader
                .with_context(format!("{block_hash} {err}"));
        }
    }

    drop(pending_compact_blocks);
    let parent_hash = compact_block_header.parent_hash();
    let (maybe_epoch, epoch_context_is_complete) =
        if let Some(parent_header) = shared.store().get_block_header(&parent_hash) {
            (
                shared
                    .consensus()
                    .next_epoch_ext(&parent_header, &shared.store().borrow_as_data_loader())
                    .map(|next_epoch| next_epoch.epoch()),
                true,
            )
        } else {
            let parent_epoch = parent.epoch();
            let epoch = if parent_epoch.index() + 1 < parent_epoch.length() {
                shared
                    .store()
                    .get_epoch_index(parent_epoch.number())
                    .and_then(|index| shared.store().get_epoch_ext(&index))
            } else {
                None
            };
            (epoch, false)
        };

    let Some(epoch) = maybe_epoch else {
        return StatusCode::CompactBlockRequiresParent.with_context(format!(
            "{block_hash} failed to derive expected epoch from parent {parent_hash}"
        ));
    };

    let expected_epoch = epoch.checked_number_with_fraction(compact_block_header.number());
    let actual_epoch = compact_block_header.epoch();
    let expected_compact_target = epoch.compact_target();
    let actual_compact_target = compact_block_header.compact_target();
    if Some(actual_epoch) != expected_epoch || actual_compact_target != expected_compact_target {
        // An epoch obtained by number alone is canonical-chain data, while the
        // header-only parent may belong to another fork. Without the parent body
        // this mismatch is not proof that the compact block is invalid.
        if !epoch_context_is_complete {
            return StatusCode::CompactBlockRequiresParent.with_context(format!(
                "{block_hash} requires parent {parent_hash} to verify epoch"
            ));
        }
        shared
            .shared()
            .insert_block_status(block_hash.clone(), BlockStatus::BLOCK_INVALID);
        return StatusCode::CompactBlockHasInvalidHeader.with_context(format!(
            "{block_hash} invalid epoch, expected epoch {expected_epoch:?}, actual epoch {actual_epoch:#}, expected compact target {expected_compact_target:#x}, actual compact target {actual_compact_target:#x}"
        ));
    }

    Status::ok()
}
