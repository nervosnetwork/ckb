mod block_proposal_process;
mod block_transactions_process;
mod block_transactions_verifier;
mod block_uncles_verifier;
mod compact_block_process;
mod compact_block_verifier;
mod get_block_proposal_process;
mod get_block_transactions_process;
mod get_transactions_process;
#[cfg(test)]
pub(crate) mod tests;
mod transaction_hashes_process;
mod transactions_process;

use self::block_proposal_process::BlockProposalProcess;
use self::block_transactions_process::BlockTransactionsProcess;
pub(crate) use self::compact_block_process::CompactBlockProcess;
use self::get_block_proposal_process::GetBlockProposalProcess;
use self::get_block_transactions_process::GetBlockTransactionsProcess;
use self::get_transactions_process::GetTransactionsProcess;
use self::transaction_hashes_process::TransactionHashesProcess;
use self::transactions_process::TransactionsProcess;
use crate::types::{ActiveChain, SyncShared, post_sync_process};
use crate::utils::{
    MetricDirection, async_quick_send_message_to, async_send_message_to, metric_ckb_message_bytes,
};
use crate::{Status, StatusCode};
use ckb_chain::VerifyResult;
use ckb_chain::{ChainController, RemoteBlock};
use ckb_constant::sync::BAD_MESSAGE_BAN_TIME;
pub use ckb_constant::sync::{MAX_RELAY_TXS_BYTES_PER_BATCH, MAX_RELAY_TXS_NUM_PER_BATCH};
use ckb_error::is_internal_db_error;
use ckb_logger::{
    debug, debug_target, error, error_target, info_target, trace_target, warn_target,
};
use ckb_network::{
    CKBProtocolContext, CKBProtocolHandler, PeerIndex, SupportProtocols, TargetSession,
    async_trait, bytes::Bytes,
};
use ckb_shared::Shared;
use ckb_shared::block_status::BlockStatus;
use ckb_systemtime::unix_time_as_millis;
use ckb_tx_pool::service::TxVerificationResult;
use ckb_types::BlockNumberAndHash;
use ckb_types::{
    core::{self, BlockView},
    packed::{self, Byte32, ProposalShortId},
    prelude::*,
};
use itertools::Itertools;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

pub const TX_PROPOSAL_TOKEN: u64 = 0;
pub const ASK_FOR_TXS_TOKEN: u64 = 1;
pub const TX_HASHES_TOKEN: u64 = 2;

pub const MAX_RELAY_PEERS: usize = 128;
type RateLimiter<T> = governor::RateLimiter<
    T,
    governor::state::keyed::HashMapStateStore<T>,
    governor::clock::DefaultClock,
>;

#[derive(Debug, Eq, PartialEq)]
pub enum ReconstructionResult {
    Block(BlockView),
    Missing(Vec<usize>, Vec<usize>),
    Collided,
    Error(Status),
}

/// Relayer protocol handle
pub struct Relayer {
    chain: ChainController,
    pub(crate) shared: Arc<SyncShared>,
    rate_limiter: RateLimiter<(PeerIndex, u32)>,
    // Each permit is moved into exactly one spawned remote-batch settlement
    // task. Exhaustion fails before spawn, so task and known-hash residency are
    // bounded independently of arrival rate and authority response time.
    remote_batch_admission: Arc<Semaphore>,
}

impl Relayer {
    /// Init relay protocol handle
    ///
    /// This is a runtime relay protocol shared state, and any relay messages will be processed and forwarded by it
    pub fn new(chain: ChainController, shared: Arc<SyncShared>) -> Self {
        // setup a rate limiter keyed by peer and message type that lets through 30 requests per second
        // current max rps is 10 (ASK_FOR_TXS_TOKEN / TX_PROPOSAL_TOKEN), 30 is a flexible hard cap with buffer
        let quota = governor::Quota::per_second(std::num::NonZeroU32::new(30).unwrap());
        let rate_limiter = RateLimiter::hashmap(quota);

        Relayer {
            chain,
            shared,
            rate_limiter,
            remote_batch_admission: Arc::new(Semaphore::new(MAX_RELAY_PEERS)),
        }
    }

    /// Get shared state
    pub fn shared(&self) -> &Arc<SyncShared> {
        &self.shared
    }

    async fn try_process(
        &mut self,
        nc: Arc<dyn CKBProtocolContext + Sync>,
        peer: PeerIndex,
        message: packed::RelayMessageUnionReader<'_>,
    ) -> Status {
        // CompactBlock will be verified by POW, it's OK to skip rate limit checking.
        let should_check_rate =
            !matches!(message, packed::RelayMessageUnionReader::CompactBlock(_));

        if should_check_rate
            && self
                .rate_limiter
                .check_key(&(peer, message.item_id()))
                .is_err()
        {
            return StatusCode::TooManyRequests.with_context(message.item_name());
        }

        match message {
            packed::RelayMessageUnionReader::CompactBlock(reader) => {
                if reader.check_data() {
                    CompactBlockProcess::new(reader, self, nc, peer)
                        .execute()
                        .await
                } else {
                    StatusCode::ProtocolMessageIsMalformed.with_context("CompactBlock is invalid")
                }
            }
            packed::RelayMessageUnionReader::RelayTransactions(reader) => {
                if reader.check_data() {
                    TransactionsProcess::new(reader, self, nc, peer).execute()
                } else {
                    StatusCode::ProtocolMessageIsMalformed
                        .with_context("RelayTransactions is invalid")
                }
            }
            packed::RelayMessageUnionReader::RelayTransactionHashes(reader) => {
                TransactionHashesProcess::new(reader, self, peer).execute()
            }
            packed::RelayMessageUnionReader::GetRelayTransactions(reader) => {
                GetTransactionsProcess::new(reader, self, nc, peer)
                    .execute()
                    .await
            }
            packed::RelayMessageUnionReader::GetBlockTransactions(reader) => {
                GetBlockTransactionsProcess::new(reader, self, nc, peer)
                    .execute()
                    .await
            }
            packed::RelayMessageUnionReader::BlockTransactions(reader) => {
                if reader.check_data() {
                    BlockTransactionsProcess::new(reader, self, nc, peer)
                        .execute()
                        .await
                } else {
                    StatusCode::ProtocolMessageIsMalformed
                        .with_context("BlockTransactions is invalid")
                }
            }
            packed::RelayMessageUnionReader::GetBlockProposal(reader) => {
                GetBlockProposalProcess::new(reader, self, nc, peer)
                    .execute()
                    .await
            }
            packed::RelayMessageUnionReader::BlockProposal(reader) => {
                BlockProposalProcess::new(reader, self, peer)
                    .execute()
                    .await
            }
        }
    }

    async fn process(
        &mut self,
        nc: Arc<dyn CKBProtocolContext + Sync>,
        peer: PeerIndex,
        message: packed::RelayMessageUnionReader<'_>,
    ) {
        let item_name = message.item_name();
        let item_bytes = message.as_slice().len() as u64;
        let status = self.try_process(Arc::clone(&nc), peer, message).await;

        metric_ckb_message_bytes(
            MetricDirection::In,
            &SupportProtocols::RelayV3.name(),
            message.item_name(),
            Some(status.code()),
            item_bytes,
        );

        if let Some(ban_time) = status.should_ban() {
            error_target!(
                crate::LOG_TARGET_RELAY,
                "receive {} from {}, ban {:?} for {}",
                item_name,
                peer,
                ban_time,
                status
            );
            nc.ban_peer(peer, ban_time, status.to_string());
        } else if status.should_warn() {
            warn_target!(
                crate::LOG_TARGET_RELAY,
                "receive {} from {}, {}",
                item_name,
                peer,
                status
            );
        } else if !status.is_ok() {
            debug_target!(
                crate::LOG_TARGET_RELAY,
                "receive {} from {}, {}",
                item_name,
                peer,
                status
            );
        }
    }

    /// Request the transaction corresponding to the proposal id from the specified node
    pub fn request_proposal_txs(
        &self,
        nc: &Arc<dyn CKBProtocolContext + Sync>,
        peer: PeerIndex,
        block_hash_and_number: BlockNumberAndHash,
        proposals: Vec<packed::ProposalShortId>,
    ) {
        let tx_pool = self.shared.shared().tx_pool_controller().clone();
        let shared = Arc::clone(&self.shared);
        let nc = Arc::clone(nc);
        self.shared().shared().async_handle().spawn(async move {
            let fresh_proposals: Vec<ProposalShortId> =
                match tx_pool.fresh_proposals_filter(proposals).await {
                    Err(err) => {
                        debug_target!(
                            crate::LOG_TARGET_RELAY,
                            "tx_pool fresh_proposals_filter error: {:?}",
                            err,
                        );
                        return;
                    }
                    Ok(fresh_proposals) => fresh_proposals.into_iter().unique().collect(),
                };

            let to_ask_proposals: Vec<ProposalShortId> = shared
                .state()
                .request_proposals(
                    fresh_proposals.clone(),
                    block_hash_and_number.number,
                    Some(peer),
                )
                .into_iter()
                .zip(fresh_proposals)
                .filter_map(|(firstly_in, id)| if firstly_in { Some(id) } else { None })
                .collect();
            if !to_ask_proposals.is_empty() {
                let content = packed::GetBlockProposal::new_builder()
                    .block_hash(block_hash_and_number.hash)
                    .proposals(to_ask_proposals.clone())
                    .build();
                let message = packed::RelayMessage::new_builder().set(content).build();
                if !async_quick_send_message_to(&nc, peer, &message)
                    .await
                    .is_ok()
                {
                    shared.state().cancel_proposal_request(
                        &to_ask_proposals,
                        block_hash_and_number.number,
                        peer,
                    );
                }
            }
        });
    }

    /// Accept a new block from network
    #[allow(clippy::needless_collect)]
    pub fn accept_block(
        &self,
        nc: Arc<dyn CKBProtocolContext + Sync>,
        peer_id: PeerIndex,
        block: core::BlockView,
        msg_name: &str,
    ) {
        if self
            .shared()
            .active_chain()
            .contains_block_status(&block.hash(), BlockStatus::BLOCK_STORED)
        {
            return;
        }

        let block = Arc::new(block);

        let verify_callback = {
            let nc: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&nc);
            let block = Arc::clone(&block);
            let shared = Arc::clone(self.shared());
            let msg_name = msg_name.to_owned();
            Box::new(move |result: VerifyResult| match result {
                Ok(verified) => {
                    if !verified {
                        debug!(
                            "block {}-{} has verified already, won't build compact block and broadcast it",
                            block.number(),
                            block.hash()
                        );
                        return;
                    }

                    build_and_broadcast_compact_block(nc.as_ref(), shared.shared(), peer_id, block);
                }
                Err(err) => {
                    error!(
                        "verify block {}-{} failed: {:?}, won't build compact block and broadcast it",
                        block.number(),
                        block.hash(),
                        err
                    );

                    let is_internal_db_error = is_internal_db_error(&err);
                    if is_internal_db_error {
                        return;
                    }

                    // punish the malicious peer
                    post_sync_process(
                        nc.as_ref(),
                        peer_id,
                        &msg_name,
                        StatusCode::BlockIsInvalid.with_context(format!(
                            "block {} is invalid, reason: {}",
                            block.hash(),
                            err
                        )),
                    );
                }
            })
        };

        let remote_block = RemoteBlock {
            block,
            verify_callback,
        };

        self.shared.accept_remote_block(&self.chain, remote_block);
    }

    /// Reorganize the full block according to the compact block/txs/uncles
    // nodes should attempt to reconstruct the full block by taking the prefilledtxn transactions
    // from the original CompactBlock message and placing them in the marked positions,
    // then for each short transaction ID from the original compact_block message, in order,
    // find the corresponding transaction either from the BlockTransactions message or
    // from other sources and place it in the first available position in the block
    // then once the block has been reconstructed, it shall be processed as normal,
    // keeping in mind that short_ids are expected to occasionally collide,
    // and that nodes must not be penalized for such collisions, wherever they appear.
    pub async fn reconstruct_block(
        &self,
        active_chain: &ActiveChain,
        compact_block: &packed::CompactBlock,
        received_transactions: Vec<core::TransactionView>,
        uncles_index: &[u32],
        received_uncles: &[core::UncleBlockView],
    ) -> ReconstructionResult {
        let block_txs_len = received_transactions.len();
        let compact_block_hash = compact_block.calc_header_hash();
        debug_target!(
            crate::LOG_TARGET_RELAY,
            "start block reconstruction, block hash: {}, received transactions len: {}",
            compact_block_hash,
            block_txs_len,
        );

        let mut short_ids_set: HashSet<ProposalShortId> =
            compact_block.short_ids().into_iter().collect();

        let mut txs_map: HashMap<ProposalShortId, core::TransactionView> = received_transactions
            .into_iter()
            .filter_map(|tx| {
                let short_id = tx.proposal_short_id();
                if short_ids_set.remove(&short_id) {
                    Some((short_id, tx))
                } else {
                    None
                }
            })
            .collect();

        if !short_ids_set.is_empty() {
            let tx_pool = self.shared.shared().tx_pool_controller();
            let fetch_txs = tx_pool.fetch_txs(short_ids_set).await;
            if let Err(e) = fetch_txs {
                return ReconstructionResult::Error(StatusCode::TxPool.with_context(e));
            }
            txs_map.extend(fetch_txs.unwrap());
        }

        let txs_len = compact_block.txs_len();
        let mut block_transactions: Vec<Option<core::TransactionView>> =
            Vec::with_capacity(txs_len);

        let short_ids_iter = &mut compact_block.short_ids().into_iter();
        // fill transactions gap
        compact_block
            .prefilled_transactions()
            .into_iter()
            .for_each(|pt| {
                let index: usize = pt.index().into();
                let gap = index - block_transactions.len();
                if gap > 0 {
                    short_ids_iter
                        .take(gap)
                        .for_each(|short_id| block_transactions.push(txs_map.remove(&short_id)));
                }
                block_transactions.push(Some(pt.transaction().into_view()));
            });

        // append remain transactions
        short_ids_iter.for_each(|short_id| block_transactions.push(txs_map.remove(&short_id)));

        let missing = block_transactions.iter().any(Option::is_none);

        let mut missing_uncles = Vec::with_capacity(compact_block.uncles().len());
        let mut uncles = Vec::with_capacity(compact_block.uncles().len());

        let mut position = 0;
        for (i, uncle_hash) in compact_block.uncles().into_iter().enumerate() {
            if uncles_index.contains(&(i as u32)) {
                let Some(uncle) = received_uncles.get(position) else {
                    return ReconstructionResult::Error(
                        StatusCode::BlockUnclesLengthIsUnmatchedWithPendingCompactBlock
                            .with_context(format!("Missing received uncle at position {position}")),
                    );
                };
                uncles.push(uncle.clone().data());
                position += 1;
                continue;
            };
            let status = active_chain.get_block_status(&uncle_hash);
            match status {
                BlockStatus::UNKNOWN | BlockStatus::HEADER_VALID => missing_uncles.push(i),
                BlockStatus::BLOCK_STORED | BlockStatus::BLOCK_VALID => {
                    if let Some(uncle) = active_chain.get_block(&uncle_hash) {
                        uncles.push(uncle.as_uncle().data());
                    } else {
                        debug_target!(
                            crate::LOG_TARGET_RELAY,
                            "reconstruct_block could not find {:#?} uncle block: {:#?}",
                            status,
                            uncle_hash,
                        );
                        missing_uncles.push(i);
                    }
                }
                BlockStatus::BLOCK_RECEIVED => {
                    if let Some(uncle) = self
                        .chain
                        .get_orphan_block(self.shared().store(), &uncle_hash)
                    {
                        uncles.push(uncle.as_uncle().data());
                    } else {
                        debug_target!(
                            crate::LOG_TARGET_RELAY,
                            "reconstruct_block could not find {:#?} uncle block: {:#?}",
                            status,
                            uncle_hash,
                        );
                        missing_uncles.push(i);
                    }
                }
                BlockStatus::BLOCK_INVALID => {
                    return ReconstructionResult::Error(
                        StatusCode::CompactBlockHasInvalidUncle.with_context(uncle_hash),
                    );
                }
                _ => missing_uncles.push(i),
            }
        }

        if !missing && missing_uncles.is_empty() {
            let txs = block_transactions
                .into_iter()
                .collect::<Option<Vec<_>>>()
                .expect("missing checked, should not fail");
            let block = if let Some(extension) = compact_block.extension() {
                packed::BlockV1::new_builder()
                    .header(compact_block.header())
                    .uncles(uncles)
                    .transactions(txs.into_iter().map(|tx| tx.data()).collect::<Vec<_>>())
                    .proposals(compact_block.proposals())
                    .extension(extension)
                    .build()
                    .as_v0()
            } else {
                packed::Block::new_builder()
                    .header(compact_block.header())
                    .uncles(uncles)
                    .transactions(txs.into_iter().map(|tx| tx.data()).collect::<Vec<_>>())
                    .proposals(compact_block.proposals())
                    .build()
            }
            .into_view();

            debug_target!(
                crate::LOG_TARGET_RELAY,
                "finish block reconstruction, block hash: {}",
                compact_block.calc_header_hash(),
            );

            let compact_block_tx_root = compact_block.header().raw().transactions_root();
            let reconstruct_block_tx_root = block.transactions_root();
            if compact_block_tx_root != reconstruct_block_tx_root {
                if compact_block.short_ids().is_empty()
                    || compact_block.short_ids().len() == block_txs_len
                {
                    return ReconstructionResult::Error(
                        StatusCode::CompactBlockHasUnmatchedTransactionRootWithReconstructedBlock
                            .with_context(format!(
                                "Compact_block_tx_root({}) != reconstruct_block_tx_root({})",
                                compact_block.header().raw().transactions_root(),
                                block.transactions_root(),
                            )),
                    );
                } else {
                    if let Some(metrics) = ckb_metrics::handle() {
                        metrics.ckb_relay_transaction_short_id_collide.inc();
                    }
                    return ReconstructionResult::Collided;
                }
            }

            let authenticated_hash = compact_block.calc_header_hash();
            if block.hash() != authenticated_hash {
                return ReconstructionResult::Error(
                    StatusCode::CompactBlockHasInvalidHeader.with_context(format!(
                        "reconstructed block {} differs from PoW-authenticated header {}",
                        block.hash(),
                        authenticated_hash,
                    )),
                );
            }

            ReconstructionResult::Block(block)
        } else {
            let missing_indexes: Vec<usize> = block_transactions
                .iter()
                .enumerate()
                .filter_map(|(i, t)| if t.is_none() { Some(i) } else { None })
                .collect();

            debug_target!(
                crate::LOG_TARGET_RELAY,
                "block reconstruction failed, block hash: {}, missing: {}, total: {}",
                compact_block.calc_header_hash(),
                missing_indexes.len(),
                compact_block.short_ids().len(),
            );

            ReconstructionResult::Missing(missing_indexes, missing_uncles)
        }
    }

    // Requests and replies share the consensus limit for uncle proposals.
    fn proposal_limit(&self) -> Result<u64, Status> {
        let consensus = self.shared().consensus();
        consensus
            .max_block_proposals_limit()
            .checked_mul(consensus.max_uncles_num() as u64)
            .ok_or_else(|| {
                StatusCode::ProtocolMessageIsMalformed
                    .with_context("consensus proposal count limit overflows")
            })
    }

    async fn prune_tx_proposal_request(&self, nc: &Arc<dyn CKBProtocolContext + Sync>) {
        let pending = self.shared().state().drain_get_block_proposals();
        let tx_pool = self.shared.shared().tx_pool_controller();
        let Ok(limit) = self.proposal_limit() else {
            return;
        };
        let mut requests = pending.into_iter();
        loop {
            let batch: HashMap<_, _> = requests
                .by_ref()
                .take(MAX_RELAY_TXS_NUM_PER_BATCH)
                .collect();
            if batch.is_empty() {
                return;
            }
            let txs = match tx_pool.fetch_txs(batch.keys().cloned().collect()).await {
                Ok(txs) => txs,
                Err(err) => {
                    debug_target!(
                        crate::LOG_TARGET_RELAY,
                        "delayed proposal lookup failed: {:?}",
                        err
                    );
                    continue;
                }
            };
            let mut by_peer = HashMap::new();
            for (id, peers) in batch {
                if let Some(tx) = txs.get(&id) {
                    for peer in peers {
                        by_peer
                            .entry(peer)
                            .or_insert_with(Vec::new)
                            .push(tx.clone());
                    }
                }
            }
            for (peer, txs) in by_peer {
                let status = Self::send_proposals(nc, peer, txs, limit).await;
                if !status.is_ok() {
                    error!("send delayed proposals to {peer}: {status:?}");
                }
            }
        }
    }

    /// Both immediate and deferred replies must fit the receiver's count
    /// and byte limits. A transaction cannot be split across messages.
    async fn send_proposals(
        nc: &Arc<dyn CKBProtocolContext + Sync>,
        peer: PeerIndex,
        txs: impl IntoIterator<Item = core::TransactionView>,
        limit: u64,
    ) -> Status {
        if limit == 0 {
            return Status::ok();
        }
        let mut bytes = 0;
        let mut batch = Vec::new();
        for tx in txs {
            let data = tx.data();
            let size = data.total_size();
            if size > MAX_RELAY_TXS_BYTES_PER_BATCH {
                continue;
            }
            if batch.len() as u64 == limit || bytes + size > MAX_RELAY_TXS_BYTES_PER_BATCH {
                crate::attempt!(
                    crate::utils::send_block_proposals(nc, peer, std::mem::take(&mut batch)).await
                );
                bytes = 0;
            }
            bytes += size;
            batch.push(data);
        }
        if batch.is_empty() {
            return Status::ok();
        }
        crate::utils::send_block_proposals(nc, peer, batch).await
    }

    /// Ask for relay transaction by hash from all peers
    pub async fn ask_for_txs(&self, nc: &Arc<dyn CKBProtocolContext + Sync>) {
        for (peer, mut tx_hashes) in self.shared().state().pop_ask_for_txs() {
            if !tx_hashes.is_empty() {
                debug_target!(
                    crate::LOG_TARGET_RELAY,
                    "Send get transaction ({} hashes) to {}",
                    tx_hashes.len(),
                    peer,
                );
                tx_hashes.truncate(MAX_RELAY_TXS_NUM_PER_BATCH);
                let content = packed::GetRelayTransactions::new_builder()
                    .tx_hashes(tx_hashes)
                    .build();
                let message = packed::RelayMessage::new_builder().set(content).build();
                let status = async_send_message_to(nc, peer, &message).await;
                if !status.is_ok() {
                    ckb_logger::error!(
                        "interrupted request for transactions, status: {:?}",
                        status
                    );
                }
            }
        }
    }

    /// Consume committed tx-pool effects into the relayer projections.
    ///
    /// This prefix is deliberately synchronous. `CKBProtocolHandler::poll`
    /// is driven as a cancelable `select!` arm, so it must not remove pending
    /// announcements and then suspend in an async network send.
    fn drain_tx_verification_results(&self) {
        let tx_verify_results = self
            .shared
            .state()
            .take_relay_tx_verify_results(MAX_RELAY_TXS_NUM_PER_BATCH);
        for tx_verify_result in tx_verify_results {
            match tx_verify_result {
                TxVerificationResult::Ok {
                    original_peer,
                    tx_hash,
                } => {
                    self.shared
                        .state()
                        .record_accepted_tx(tx_hash, original_peer);
                }
                TxVerificationResult::Reject { tx_hash } => {
                    self.shared.state().reject_pending_relay_tx(&tx_hash);
                }
                TxVerificationResult::Withdraw { tx_hash } => {
                    self.shared.state().withdraw_pending_relay_tx(&tx_hash);
                }
                TxVerificationResult::GenerationReset => {
                    self.shared.state().reset_tx_pool_relay_projection();
                }
                TxVerificationResult::UnknownParents { peer, parents } => {
                    let tx_hashes: Vec<_> = {
                        let mut tx_filter = self.shared.state().tx_filter();
                        tx_filter.remove_expired();
                        parents
                            .into_iter()
                            .filter(|tx_hash| !tx_filter.contains(tx_hash))
                            .collect()
                    };
                    self.shared.state().add_ask_for_txs(peer, tx_hashes);
                }
            }
        }
    }

    /// Send bulk of tx hashes to selected peers.
    pub async fn send_bulk_of_tx_hashes(&self, nc: &Arc<dyn CKBProtocolContext + Sync>) {
        // Verification results are committed tx-pool effects, not merely a
        // network-broadcast queue. Their Reject/GenerationReset/parent-wait
        // projections must be consumed even while IBD or with no relay peer;
        // only the optional hash broadcast is gated by network readiness.
        let connected_peers = if self.shared.active_chain().is_initial_block_download() {
            Vec::new()
        } else {
            nc.full_relay_connected_peers()
        };

        self.drain_tx_verification_results();
        if connected_peers.is_empty() {
            return;
        }
        let pending = self
            .shared
            .state()
            .take_pending_relay_txs(MAX_RELAY_TXS_NUM_PER_BATCH);
        if pending.is_empty() {
            return;
        }
        let origins: HashSet<PeerIndex> = pending
            .iter()
            .filter_map(|(_, original_peer)| *original_peer)
            .collect();
        let (excluded_peers, full_peers): (Vec<PeerIndex>, Vec<PeerIndex>) = connected_peers
            .into_iter()
            .partition(|peer| origins.contains(peer));

        let encode_hashes = |hashes: Vec<Byte32>| {
            let content = packed::RelayTransactionHashes::new_builder()
                .tx_hashes(hashes)
                .build();
            packed::RelayMessage::new_builder()
                .set(content)
                .build()
                .as_bytes()
        };
        let send_to = |peer: PeerIndex, data| async move {
            if let Err(err) = nc
                .async_filter_broadcast(TargetSession::Single(peer), data)
                .await
            {
                debug_target!(
                    crate::LOG_TARGET_RELAY,
                    "relayer send TransactionHashes error: {:?}",
                    err,
                );
            }
        };

        // Serialize the full batch once and share its immutable `Bytes` across
        // all non-origin peers, keeping per-peer `TargetSession::Single` delivery
        // and failure semantics intact; serialize filtered lists only for origin peers.
        if excluded_peers.is_empty() {
            let data = encode_hashes(pending.into_iter().map(|(h, _)| h).collect());
            for peer in full_peers {
                send_to(peer, data.clone()).await;
            }
            return;
        }
        if !full_peers.is_empty() {
            let data = encode_hashes(pending.iter().map(|(h, _)| h.clone()).collect());
            for peer in full_peers {
                send_to(peer, data.clone()).await;
            }
        }
        for peer in excluded_peers {
            let hashes: Vec<Byte32> = pending
                .iter()
                .filter(|(_, original_peer)| *original_peer != Some(peer))
                .map(|(tx_hash, _)| tx_hash.clone())
                .collect();
            if !hashes.is_empty() {
                send_to(peer, encode_hashes(hashes)).await;
            }
        }
    }
}

fn build_and_broadcast_compact_block(
    nc: &dyn CKBProtocolContext,
    shared: &Shared,
    peer: PeerIndex,
    block: Arc<BlockView>,
) {
    debug_target!(
        crate::LOG_TARGET_RELAY,
        "[block_relay] relayer accept_block {} {}",
        block.header().hash(),
        unix_time_as_millis()
    );
    let block_hash = block.hash();
    shared.remove_header_view(&block_hash);
    let cb = packed::CompactBlock::build_from_block(&block, &HashSet::new());
    let message = packed::RelayMessage::new_builder().set(cb).build();

    let selected_peers: Vec<PeerIndex> = nc
        .connected_peers()
        .into_iter()
        .filter(|target_peer| peer != *target_peer)
        .take(MAX_RELAY_PEERS)
        .collect();
    let handle = shared.async_handle();
    if let Err(err) = handle.block_on(nc.async_quick_filter_broadcast(
        TargetSession::Multi(Box::new(selected_peers.into_iter())),
        message.as_bytes(),
    )) {
        debug_target!(
            crate::LOG_TARGET_RELAY,
            "relayer send block when accept block error: {:?}",
            err,
        );
    }

    let snapshot = shared.snapshot();
    let parent_chain_root = {
        let mmr = snapshot.chain_root_mmr(block.header().number() - 1);
        match mmr.get_root() {
            Ok(root) => root,
            Err(err) => {
                error_target!(
                    crate::LOG_TARGET_RELAY,
                    "Generate last state to light client failed: {:?}",
                    err
                );
                return;
            }
        }
    };

    let tip_header = packed::VerifiableHeader::new_builder()
        .header(block.header().data())
        .uncles_hash(block.calc_uncles_hash())
        .extension(Pack::pack(&block.extension()))
        .parent_chain_root(parent_chain_root)
        .build();
    let light_client_message = {
        let content = packed::SendLastState::new_builder()
            .last_header(tip_header)
            .build();
        packed::LightClientMessage::new_builder()
            .set(content)
            .build()
    };
    let light_client_peers: HashSet<PeerIndex> = nc
        .connected_peers()
        .into_iter()
        .filter_map(|index| nc.get_peer(index).map(|peer| (index, peer)))
        .filter(|(_id, peer)| peer.if_lightclient_subscribed)
        .map(|(id, _)| id)
        .collect();
    if let Err(err) = handle.block_on(nc.async_filter_broadcast_with_proto(
        SupportProtocols::LightClient.protocol_id(),
        TargetSession::Filter(Box::new(move |id| light_client_peers.contains(id))),
        light_client_message.as_bytes(),
    )) {
        debug_target!(
            crate::LOG_TARGET_RELAY,
            "relayer send last state to light client when accept block, error: {:?}",
            err,
        );
    }
}

#[async_trait]
impl CKBProtocolHandler for Relayer {
    async fn init(&mut self, nc: Arc<dyn CKBProtocolContext + Sync>) {
        nc.set_notify(Duration::from_millis(100), TX_PROPOSAL_TOKEN)
            .await
            .expect("set_notify at init is ok");
        nc.set_notify(Duration::from_millis(100), ASK_FOR_TXS_TOKEN)
            .await
            .expect("set_notify at init is ok");
        nc.set_notify(Duration::from_millis(300), TX_HASHES_TOKEN)
            .await
            .expect("set_notify at init is ok");
    }

    async fn received(
        &mut self,
        nc: Arc<dyn CKBProtocolContext + Sync>,
        peer_index: PeerIndex,
        data: Bytes,
    ) {
        // If self is in the IBD state, don't process any relayer message.
        if self.shared.active_chain().is_initial_block_download() {
            return;
        }

        let msg = match packed::RelayMessageReader::from_compatible_slice(&data) {
            Ok(msg) => {
                let item = msg.to_enum();
                if let packed::RelayMessageUnionReader::CompactBlock(ref reader) = item {
                    if reader.count_extra_fields() > 1 {
                        info_target!(
                            crate::LOG_TARGET_RELAY,
                            "Peer {} sends us a malformed message: \
                             too many fields in CompactBlock",
                            peer_index
                        );
                        nc.ban_peer(
                            peer_index,
                            BAD_MESSAGE_BAN_TIME,
                            String::from(
                                "send us a malformed message: \
                                 too many fields in CompactBlock",
                            ),
                        );
                        return;
                    } else {
                        item
                    }
                } else {
                    match packed::RelayMessageReader::from_slice(&data) {
                        Ok(msg) => msg.to_enum(),
                        _ => {
                            info_target!(
                                crate::LOG_TARGET_RELAY,
                                "Peer {} sends us a malformed message: \
                                 too many fields",
                                peer_index
                            );
                            nc.ban_peer(
                                peer_index,
                                BAD_MESSAGE_BAN_TIME,
                                String::from(
                                    "send us a malformed message \
                                     too many fields",
                                ),
                            );
                            return;
                        }
                    }
                }
            }
            _ => {
                info_target!(
                    crate::LOG_TARGET_RELAY,
                    "Peer {} sends us a malformed message",
                    peer_index
                );
                nc.ban_peer(
                    peer_index,
                    BAD_MESSAGE_BAN_TIME,
                    String::from("send us a malformed message"),
                );
                return;
            }
        };

        debug_target!(
            crate::LOG_TARGET_RELAY,
            "received msg {} from {}",
            msg.item_name(),
            peer_index
        );
        #[cfg(feature = "with_sentry")]
        {
            let sentry_hub = sentry::Hub::current();
            let _scope_guard = sentry_hub.push_scope();
            sentry_hub.configure_scope(|scope| {
                scope.set_tag("p2p.protocol", "relayer");
                scope.set_tag("p2p.message", msg.item_name());
            });
        }

        let start_time = Instant::now();
        self.process(nc, peer_index, msg).await;
        debug_target!(
            crate::LOG_TARGET_RELAY,
            "process message={}, peer={}, cost={:?}",
            msg.item_name(),
            peer_index,
            Instant::now().saturating_duration_since(start_time),
        );
    }

    async fn connected(
        &mut self,
        _nc: Arc<dyn CKBProtocolContext + Sync>,
        peer_index: PeerIndex,
        version: &str,
    ) {
        self.shared().state().peers().relay_connected(peer_index);
        info_target!(
            crate::LOG_TARGET_RELAY,
            "RelayProtocol({}).connected peer={}",
            version,
            peer_index
        );
    }

    async fn disconnected(
        &mut self,
        _nc: Arc<dyn CKBProtocolContext + Sync>,
        peer_index: PeerIndex,
    ) {
        info_target!(
            crate::LOG_TARGET_RELAY,
            "RelayProtocol.disconnected peer={}",
            peer_index
        );
        // Retains all keys in the rate limiter that were used recently enough.
        self.rate_limiter.retain_recent();
        self.shared.state().remove_peer_tx_requests(peer_index);
    }

    async fn notify(&mut self, nc: Arc<dyn CKBProtocolContext + Sync>, token: u64) {
        // During IBD network relay stays disabled, but the committed tx-pool
        // result stream must still update its local projections and drain its
        // bounded sink.
        if self.shared.active_chain().is_initial_block_download() && token != TX_HASHES_TOKEN {
            return;
        }

        let start_time = Instant::now();
        trace_target!(
            crate::LOG_TARGET_RELAY,
            "start notifas_ref()y token={}",
            token
        );
        match token {
            TX_PROPOSAL_TOKEN => self.prune_tx_proposal_request(&nc).await,
            ASK_FOR_TXS_TOKEN => self.ask_for_txs(&nc).await,
            TX_HASHES_TOKEN => self.send_bulk_of_tx_hashes(&nc).await,
            _ => unreachable!(),
        }
        trace_target!(
            crate::LOG_TARGET_RELAY,
            "finished notify token={} cost={:?}",
            token,
            Instant::now().saturating_duration_since(start_time)
        );
    }

    async fn poll(&mut self, _nc: Arc<dyn CKBProtocolContext + Sync>) -> Option<()> {
        self.shared.state().wait_relay_tx_verify_results().await;
        self.drain_tx_verification_results();
        Some(())
    }
}
