use crate::relayer::compact_block_process::CompactBlockProcess;
use crate::relayer::tests::helper::{
    MockProtocolContext, build_chain, gen_block, new_header_builder,
};
use crate::{Status, StatusCode};
use ckb_chain::ChainServiceScope;
use ckb_network::{CKBProtocolContext, PeerIndex, SupportProtocols};
use ckb_shared::ChainServicesBuilder;
use ckb_shared::block_status::BlockStatus;
use ckb_store::ChainStore;
use ckb_systemtime::unix_time_as_millis;
use ckb_tx_pool::{PlugTarget, TxEntry};
use ckb_types::core::{BlockView, HeaderView};
use ckb_types::prelude::*;
use ckb_types::{
    bytes::Bytes,
    core::{BlockBuilder, Capacity, EpochNumberWithFraction, HeaderBuilder, TransactionBuilder},
    packed::{self, CellInput, CellOutputBuilder, CompactBlock, OutPoint, ProposalShortId},
};
use ckb_verification_traits::Switch;
use std::collections::HashSet;
use std::sync::Arc;

fn new_non_tail_header_map_parent(relayer: &crate::relayer::Relayer) -> HeaderView {
    let shared = relayer.shared.shared();
    let tip_number = relayer.shared.active_chain().tip_header().number();

    for number in (0..=tip_number).rev() {
        let stored_parent = shared
            .store()
            .get_block_hash(number)
            .and_then(|block_hash| shared.store().get_block_header(&block_hash))
            .unwrap();
        let header = new_header_builder(shared, &stored_parent).build();
        let epoch = header.epoch();
        let epoch_ext_exists = shared
            .store()
            .get_epoch_index(epoch.number())
            .and_then(|index| shared.store().get_epoch_ext(&index))
            .is_some();

        if epoch_ext_exists && epoch.index() + 1 < epoch.length() {
            return header;
        }
    }

    panic!("failed to build a header-map parent with derivable next epoch");
}

fn new_tail_header_map_parent(relayer: &crate::relayer::Relayer) -> HeaderView {
    let shared = relayer.shared.shared();
    let tip_number = relayer.shared.active_chain().tip_header().number();

    for number in (0..=tip_number).rev() {
        let stored_parent = shared
            .store()
            .get_block_hash(number)
            .and_then(|block_hash| shared.store().get_block_header(&block_hash))
            .unwrap();
        let header = new_header_builder(shared, &stored_parent).build();
        let epoch = header.epoch();

        if epoch.index() + 1 == epoch.length() {
            return header;
        }
    }

    panic!("failed to build a header-map parent at epoch boundary");
}

fn child_epoch_after(parent_epoch: EpochNumberWithFraction) -> EpochNumberWithFraction {
    assert!(parent_epoch.index() + 1 < parent_epoch.length());
    EpochNumberWithFraction::new(
        parent_epoch.number(),
        parent_epoch.index() + 1,
        parent_epoch.length(),
    )
}

#[test]
fn test_in_block_status_map() {
    let (_chain, relayer, _) = build_chain(5);
    let header = {
        let shared = relayer.shared.shared();
        let parent = shared
            .store()
            .get_block_hash(4)
            .and_then(|block_hash| shared.store().get_block(&block_hash))
            .unwrap();
        new_header_builder(relayer.shared.shared(), &parent.header()).build()
    };
    let block = BlockBuilder::default()
        .transaction(TransactionBuilder::default().build())
        .header(header)
        .build();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let mut prefilled_transactions_indexes = HashSet::new();
    prefilled_transactions_indexes.insert(0);
    let compact_block = CompactBlock::build_from_block(&block, &prefilled_transactions_indexes);

    let mock_protocol_context = MockProtocolContext::new(SupportProtocols::RelayV3);
    let nc = Arc::new(mock_protocol_context);
    let peer_index: PeerIndex = 1.into();

    let compact_block_process = CompactBlockProcess::new(
        compact_block.as_reader(),
        &relayer,
        Arc::<MockProtocolContext>::clone(&nc),
        peer_index,
    );

    // BLOCK_INVALID in block_status_map
    {
        relayer
            .shared
            .shared()
            .insert_block_status(block.header().hash(), BlockStatus::BLOCK_INVALID);
    }

    assert_eq!(
        rt.block_on(compact_block_process.execute()),
        StatusCode::BlockIsInvalid.into(),
    );

    let compact_block_process = CompactBlockProcess::new(
        compact_block.as_reader(),
        &relayer,
        Arc::<MockProtocolContext>::clone(&nc),
        peer_index,
    );

    // BLOCK_STORED in block_status_map
    {
        relayer
            .shared
            .shared()
            .insert_block_status(block.header().hash(), BlockStatus::BLOCK_STORED);
    }

    assert_eq!(
        rt.block_on(compact_block_process.execute()),
        StatusCode::CompactBlockAlreadyStored.into(),
    );

    let compact_block_process = CompactBlockProcess::new(
        compact_block.as_reader(),
        &relayer,
        Arc::<MockProtocolContext>::clone(&nc),
        peer_index,
    );

    // BLOCK_RECEIVED in block_status_map
    {
        relayer
            .shared
            .shared()
            .insert_block_status(block.header().hash(), BlockStatus::BLOCK_RECEIVED);
    }

    assert_eq!(
        rt.block_on(compact_block_process.execute()),
        Status::ignored()
    );
}

// send_getheaders_to_peer when UnknownParent
#[test]
fn test_unknow_parent() {
    let (_chain, relayer, _) = build_chain(5);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // UnknownParent
    let block = BlockBuilder::default()
        .header(
            HeaderBuilder::default()
                .number(5)
                .epoch(EpochNumberWithFraction::new(1, 5, 1000))
                .timestamp(unix_time_as_millis())
                .build(),
        )
        .transaction(TransactionBuilder::default().build())
        .build();

    let mut prefilled_transactions_indexes = HashSet::new();
    prefilled_transactions_indexes.insert(0);
    let compact_block = CompactBlock::build_from_block(&block, &prefilled_transactions_indexes);

    let mock_protocol_context = MockProtocolContext::new(SupportProtocols::RelayV3);
    let nc = Arc::new(mock_protocol_context);
    let peer_index: PeerIndex = 1.into();

    let compact_block_process = CompactBlockProcess::new(
        compact_block.as_reader(),
        &relayer,
        Arc::<MockProtocolContext>::clone(&nc),
        peer_index,
    );
    assert_eq!(
        rt.block_on(compact_block_process.execute()),
        StatusCode::CompactBlockRequiresParent.into()
    );

    let active_chain = relayer.shared.active_chain();
    let header = active_chain.tip_header();
    let locator_hash = active_chain.get_locator((&header).into());

    let content = packed::GetHeaders::new_builder()
        .block_locator_hashes(locator_hash)
        .hash_stop(packed::Byte32::zero())
        .build();
    let message = packed::SyncMessage::new_builder().set(content).build();
    let data = message.as_bytes();

    std::thread::sleep(std::time::Duration::from_millis(100));
    // send_getheaders_to_peer
    assert!(nc.has_sent(SupportProtocols::Sync.protocol_id(), peer_index, data));
}

#[test]
fn test_accept_not_a_better_block() {
    let (_chain, relayer, _) = build_chain(5);
    let tip_header = {
        let active_chain = relayer.shared.active_chain();
        active_chain.tip_header()
    };
    let second_to_last_header: HeaderView = {
        let tip_header: HeaderView = relayer.shared().store().get_tip_header().unwrap();

        relayer
            .shared()
            .store()
            .get_block_header(&tip_header.data().raw().parent_hash())
            .unwrap()
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let uncle_block: BlockView = gen_block(
        &second_to_last_header,
        relayer.shared().shared(),
        0,
        1,
        None,
    );
    //uncle_block's block_hash must not equal to tip's block_hash
    assert_ne!(uncle_block.header().hash(), tip_header.hash());
    // uncle_block's difficulty is equal to tip's difficulty but it is not a better block
    assert_eq!(uncle_block.difficulty(), tip_header.difficulty());

    let mut prefilled_transactions_indexes = HashSet::new();
    prefilled_transactions_indexes.insert(0);
    let compact_block =
        CompactBlock::build_from_block(&uncle_block, &prefilled_transactions_indexes);

    let mock_protocol_context = MockProtocolContext::new(SupportProtocols::RelayV3);
    let nc = Arc::new(mock_protocol_context);
    let peer_index: PeerIndex = 1.into();

    let compact_block_process = CompactBlockProcess::new(
        compact_block.as_reader(),
        &relayer,
        Arc::<MockProtocolContext>::clone(&nc),
        peer_index,
    );
    assert_eq!(rt.block_on(compact_block_process.execute()), Status::ok());

    // wait chain_service processed the compact block, check block hash in snapshot
    {
        let now = std::time::Instant::now();
        loop {
            std::thread::sleep(std::time::Duration::from_millis(100));
            if now.elapsed().as_secs() > 5 {
                panic!("wait chain_service processed the compact block timeout");
            }
            let snapshot = relayer.shared.shared().snapshot();
            if snapshot.get_block(&uncle_block.header().hash()).is_some() {
                break;
            }
        }
    }
}

#[test]
fn test_header_invalid() {
    let (_chain, relayer, _) = build_chain(5);
    let parent = {
        let active_chain = relayer.shared.active_chain();
        active_chain.tip_header()
    };

    // Better block but block number is invalid
    let header = new_header_builder(relayer.shared.shared(), &parent)
        .number(4)
        .build();

    let block = BlockBuilder::default()
        .header(header)
        .transaction(TransactionBuilder::default().build())
        .build();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let mut prefilled_transactions_indexes = HashSet::new();
    prefilled_transactions_indexes.insert(0);
    let compact_block = CompactBlock::build_from_block(&block, &prefilled_transactions_indexes);

    let mock_protocol_context = MockProtocolContext::new(SupportProtocols::RelayV3);
    let nc = Arc::new(mock_protocol_context);
    let peer_index: PeerIndex = 1.into();

    let compact_block_process = CompactBlockProcess::new(
        compact_block.as_reader(),
        &relayer,
        Arc::<MockProtocolContext>::clone(&nc),
        peer_index,
    );
    assert_eq!(
        rt.block_on(compact_block_process.execute()),
        StatusCode::CompactBlockHasInvalidHeader.into(),
    );
    // Assert block_status_map update
    assert_eq!(
        relayer
            .shared()
            .active_chain()
            .get_block_status(&block.header().hash()),
        BlockStatus::BLOCK_INVALID
    );
}

#[test]
fn test_send_missing_indexes() {
    let (_chain, mut relayer, _) = build_chain(5);
    let parent = {
        let active_chain = relayer.shared.active_chain();
        active_chain.tip_header()
    };

    let header = new_header_builder(relayer.shared.shared(), &parent).build();

    let proposal_id = ProposalShortId::new([1u8; 10]);

    let uncle = BlockBuilder::default().build();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // Better block including one missing transaction
    let block = BlockBuilder::default()
        .header(header)
        .transaction(TransactionBuilder::default().build())
        .transaction(
            TransactionBuilder::default()
                .output(
                    CellOutputBuilder::default()
                        .capacity(Capacity::bytes(1).unwrap())
                        .build(),
                )
                .output_data(Bytes::new())
                .build(),
        )
        .uncle(uncle.as_uncle())
        .proposal(proposal_id.clone())
        .build();

    let mut prefilled_transactions_indexes = HashSet::new();
    prefilled_transactions_indexes.insert(0);
    let compact_block = CompactBlock::build_from_block(&block, &prefilled_transactions_indexes);

    let mock_protocol_context = MockProtocolContext::new(SupportProtocols::RelayV3);
    let nc = Arc::new(mock_protocol_context);
    let peer_index: PeerIndex = 100.into();

    let compact_block_process = CompactBlockProcess::new(
        compact_block.as_reader(),
        &relayer,
        Arc::<MockProtocolContext>::clone(&nc),
        peer_index,
    );

    assert!(
        !relayer
            .shared
            .state()
            .contains_inflight_proposal(&proposal_id)
    );
    assert_eq!(
        rt.block_on(compact_block_process.execute()),
        StatusCode::CompactBlockRequiresFreshTransactions.into()
    );

    let content = packed::GetBlockTransactions::new_builder()
        .block_hash(block.header().hash())
        .indexes([1u32])
        .uncle_indexes([0u32])
        .build();
    let message = packed::RelayMessage::new_builder().set(content).build();
    let data = message.as_bytes();

    std::thread::sleep(std::time::Duration::from_millis(100));
    // send missing indexes messages
    assert!(nc.has_sent(SupportProtocols::RelayV3.protocol_id(), peer_index, data));

    // insert inflight proposal
    assert!(
        relayer
            .shared
            .state()
            .contains_inflight_proposal(&proposal_id)
    );

    let content = packed::GetBlockProposal::new_builder()
        .block_hash(block.header().hash())
        .proposals(vec![proposal_id])
        .build();
    let message = packed::RelayMessage::new_builder().set(content).build();
    let data = message.as_bytes();

    std::thread::sleep(std::time::Duration::from_millis(100));
    // send proposal request
    assert!(nc.has_sent(SupportProtocols::RelayV3.protocol_id(), peer_index, data));

    let hash = block.hash();
    let since = rt.block_on(relayer.shared.state().pending_compact_blocks())[&hash].1;
    assert!(
        !relayer
            .shared
            .state()
            .compare_with_pending_compact(&hash, since)
    );
    assert!(
        relayer
            .shared
            .state()
            .compare_with_pending_compact(&hash, since + 2001)
    );
    // The second peer must get a full response window without restarting the full-block fallback.
    let expired = since - ckb_constant::sync::BLOCK_DOWNLOAD_TIMEOUT;
    {
        let mut pending = rt.block_on(relayer.shared.state().pending_compact_blocks());
        let (peers, first_seen) = pending.get_mut(&hash).unwrap();
        *first_seen = expired;
        Arc::get_mut(peers.get_mut(&peer_index).unwrap())
            .unwrap()
            .requested_at = expired;
    }
    let second_peer = 101.into();
    let status = rt.block_on(
        CompactBlockProcess::new(
            compact_block.as_reader(),
            &relayer,
            Arc::<MockProtocolContext>::clone(&nc),
            second_peer,
        )
        .execute(),
    );
    assert_eq!(
        status,
        StatusCode::CompactBlockRequiresFreshTransactions.into()
    );
    assert!(
        relayer
            .shared
            .state()
            .compare_with_pending_compact(&hash, since)
    );
    use ckb_network::CKBProtocolHandler;
    rt.block_on(relayer.notify(
        Arc::<MockProtocolContext>::clone(&nc),
        crate::relayer::EXPIRE_COMPACT_BLOCKS_TOKEN,
    ));
    {
        let pending = rt.block_on(relayer.shared.state().pending_compact_blocks());
        let (peers, _) = &pending[&hash];
        assert!(!peers.contains_key(&peer_index));
        assert!(peers.contains_key(&second_peer));
    }
    let response = packed::BlockTransactions::new_builder()
        .block_hash(hash.clone())
        .transactions(vec![block.transaction(1).unwrap().data()])
        .uncles(vec![uncle.as_uncle().data()])
        .build();
    let process = crate::relayer::block_transactions_process::BlockTransactionsProcess::new(
        response.as_reader(),
        &relayer,
        nc,
        second_peer,
    );
    assert_eq!(rt.block_on(process.execute()), Status::ok());
    assert!(
        !rt.block_on(relayer.shared.state().pending_compact_blocks())
            .contains_key(&hash)
    );
}

#[test]
fn test_compact_block_accepts_parent_from_header_map() {
    let (_chain, relayer, _) = build_chain(20);
    let header_map_parent = new_non_tail_header_map_parent(&relayer);
    let child_epoch = child_epoch_after(header_map_parent.epoch());
    let child_header = HeaderBuilder::default()
        .parent_hash(header_map_parent.hash())
        .number(header_map_parent.number() + 1)
        .timestamp(header_map_parent.timestamp() + 1)
        .epoch(child_epoch)
        .compact_target(header_map_parent.compact_target())
        .build();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let peer_index: PeerIndex = 100.into();
    relayer
        .shared()
        .insert_valid_header(peer_index, &header_map_parent)
        .unwrap();
    assert!(
        relayer
            .shared()
            .store()
            .get_block_header(&header_map_parent.hash())
            .is_none()
    );

    let block = BlockBuilder::default()
        .header(child_header)
        .transaction(TransactionBuilder::default().build())
        .transaction(
            TransactionBuilder::default()
                .output(
                    CellOutputBuilder::default()
                        .capacity(Capacity::bytes(1).unwrap())
                        .build(),
                )
                .output_data(Bytes::new())
                .build(),
        )
        .build();

    let mut prefilled_transactions_indexes = HashSet::new();
    prefilled_transactions_indexes.insert(0);
    let compact_block = CompactBlock::build_from_block(&block, &prefilled_transactions_indexes);

    let mock_protocol_context = MockProtocolContext::new(SupportProtocols::RelayV3);
    let nc = Arc::new(mock_protocol_context);
    let compact_block_process = CompactBlockProcess::new(
        compact_block.as_reader(),
        &relayer,
        Arc::<MockProtocolContext>::clone(&nc),
        peer_index,
    );

    assert_eq!(
        rt.block_on(compact_block_process.execute()),
        StatusCode::CompactBlockRequiresFreshTransactions.into()
    );
}

fn assert_child_requires_parent(relayer: &crate::Relayer, parent: &HeaderView) {
    let block = BlockBuilder::default()
        .number(parent.number() + 1)
        .parent_hash(parent.hash())
        .epoch(child_epoch_after(parent.epoch()))
        .timestamp(parent.timestamp() + 1)
        .compact_target(parent.compact_target())
        .transaction(TransactionBuilder::default().build())
        .build();
    let compact = CompactBlock::build_from_block(&block, &HashSet::default());
    let nc = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let status = rt
        .block_on(CompactBlockProcess::new(compact.as_reader(), relayer, nc, 100.into()).execute());
    assert_eq!(status, StatusCode::CompactBlockRequiresParent.into());
    assert!(status.should_ban().is_none());
    assert_eq!(
        relayer
            .shared()
            .active_chain()
            .get_block_status(&block.hash()),
        BlockStatus::UNKNOWN
    );
}

#[test]
fn header_only_fork_enters_the_epoch_before_the_canonical_branch() {
    let (_chain, relayer, _) = build_chain(20);
    let shared = relayer.shared();
    let store = shared.store();
    let epoch = shared.active_chain().epoch_ext();
    let previous = store
        .get_block_epoch(&epoch.last_block_hash_in_previous_epoch())
        .unwrap();
    let mut fork = store
        .get_block_header(&previous.last_block_hash_in_previous_epoch())
        .unwrap();
    // Both branches share the previous epoch's parent; the fork spends two fewer blocks in that epoch.
    let shorter = previous.length().checked_sub(2).unwrap();
    assert!(shorter > 0);
    let fractions = (0..shorter)
        .map(|index| EpochNumberWithFraction::new(previous.number(), index, shorter))
        .chain(std::iter::once(
            epoch.number_with_fraction(epoch.start_number()),
        ));
    for fraction in fractions {
        fork = HeaderBuilder::default()
            .number(fork.number() + 1)
            .parent_hash(fork.hash())
            .timestamp(fork.timestamp() + 1)
            .epoch(fraction)
            .compact_target(epoch.compact_target())
            .build();
        shared.insert_valid_header(100.into(), &fork).unwrap();
    }
    assert_eq!(fork.number() + 2, epoch.start_number());
    assert!(store.get_block_header(&fork.hash()).is_none());
    assert_child_requires_parent(&relayer, &fork);
}

#[test]
fn test_epoch_mismatch_with_parent_from_header_map_is_temporary() {
    let (_chain, relayer, _) = build_chain(20);
    let header_map_parent = new_non_tail_header_map_parent(&relayer);
    let child_epoch = child_epoch_after(header_map_parent.epoch());
    let invalid_compact_target = header_map_parent.compact_target().saturating_add(1);
    assert_ne!(invalid_compact_target, header_map_parent.compact_target());
    let child_header = HeaderBuilder::default()
        .parent_hash(header_map_parent.hash())
        .number(header_map_parent.number() + 1)
        .timestamp(header_map_parent.timestamp() + 1)
        .epoch(child_epoch)
        .compact_target(invalid_compact_target)
        .build();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let peer_index: PeerIndex = 100.into();
    relayer
        .shared()
        .insert_valid_header(peer_index, &header_map_parent)
        .unwrap();
    assert!(
        relayer
            .shared()
            .store()
            .get_block_header(&header_map_parent.hash())
            .is_none()
    );

    let block = BlockBuilder::default()
        .header(child_header)
        .transaction(TransactionBuilder::default().build())
        .transaction(
            TransactionBuilder::default()
                .output(
                    CellOutputBuilder::default()
                        .capacity(Capacity::bytes(1).unwrap())
                        .build(),
                )
                .output_data(Bytes::new())
                .build(),
        )
        .build();
    let block_hash = block.header().hash();

    let mut prefilled_transactions_indexes = HashSet::new();
    prefilled_transactions_indexes.insert(0);
    let compact_block = CompactBlock::build_from_block(&block, &prefilled_transactions_indexes);

    let mock_protocol_context = MockProtocolContext::new(SupportProtocols::RelayV3);
    let nc = Arc::new(mock_protocol_context);
    let compact_block_process = CompactBlockProcess::new(
        compact_block.as_reader(),
        &relayer,
        Arc::<MockProtocolContext>::clone(&nc),
        peer_index,
    );

    assert_eq!(
        rt.block_on(compact_block_process.execute()),
        StatusCode::CompactBlockRequiresParent.into()
    );
    assert_eq!(
        relayer
            .shared()
            .active_chain()
            .get_block_status(&block_hash),
        BlockStatus::UNKNOWN
    );

    let pending_compact_blocks = rt.block_on(relayer.shared.state().pending_compact_blocks());
    assert!(pending_compact_blocks.get(&block_hash).is_none());

    let content = packed::GetBlockTransactions::new_builder()
        .block_hash(block_hash)
        .indexes([1u32])
        .uncle_indexes(Vec::<u32>::new())
        .build();
    let message = packed::RelayMessage::new_builder().set(content).build();
    let data = message.as_bytes();

    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(!nc.has_sent(SupportProtocols::RelayV3.protocol_id(), peer_index, data));
}

#[test]
fn test_compact_block_with_unresolved_header_map_parent_epoch_is_temporary() {
    let (_chain, relayer, _) = build_chain(20);
    let header_map_parent = new_tail_header_map_parent(&relayer);
    let parent_epoch = header_map_parent.epoch();
    let child_header = HeaderBuilder::default()
        .parent_hash(header_map_parent.hash())
        .number(header_map_parent.number() + 1)
        .timestamp(header_map_parent.timestamp() + 1)
        .epoch(EpochNumberWithFraction::new(
            parent_epoch.number() + 1,
            0,
            parent_epoch.length(),
        ))
        .compact_target(header_map_parent.compact_target())
        .build();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let peer_index: PeerIndex = 100.into();
    relayer
        .shared()
        .insert_valid_header(peer_index, &header_map_parent)
        .unwrap();
    assert!(
        relayer
            .shared()
            .store()
            .get_block_header(&header_map_parent.hash())
            .is_none()
    );

    let block = BlockBuilder::default()
        .header(child_header)
        .transaction(TransactionBuilder::default().build())
        .transaction(
            TransactionBuilder::default()
                .output(
                    CellOutputBuilder::default()
                        .capacity(Capacity::bytes(1).unwrap())
                        .build(),
                )
                .output_data(Bytes::new())
                .build(),
        )
        .build();
    let block_hash = block.header().hash();

    let mut prefilled_transactions_indexes = HashSet::new();
    prefilled_transactions_indexes.insert(0);
    let compact_block = CompactBlock::build_from_block(&block, &prefilled_transactions_indexes);

    let mock_protocol_context = MockProtocolContext::new(SupportProtocols::RelayV3);
    let nc = Arc::new(mock_protocol_context);
    let compact_block_process = CompactBlockProcess::new(
        compact_block.as_reader(),
        &relayer,
        Arc::<MockProtocolContext>::clone(&nc),
        peer_index,
    );

    assert_eq!(
        rt.block_on(compact_block_process.execute()),
        StatusCode::CompactBlockRequiresParent.into()
    );
    assert_eq!(
        relayer
            .shared()
            .active_chain()
            .get_block_status(&block_hash),
        BlockStatus::UNKNOWN
    );

    let pending_compact_blocks = rt.block_on(relayer.shared.state().pending_compact_blocks());
    assert!(pending_compact_blocks.get(&block_hash).is_none());

    let content = packed::GetBlockTransactions::new_builder()
        .block_hash(block_hash)
        .indexes([1u32])
        .uncle_indexes(Vec::<u32>::new())
        .build();
    let message = packed::RelayMessage::new_builder().set(content).build();
    let data = message.as_bytes();

    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(!nc.has_sent(SupportProtocols::RelayV3.protocol_id(), peer_index, data));
}

#[test]
fn test_invalid_difficulty_compact_block_does_not_enter_pending() {
    let (_chain, relayer, _) = build_chain(5);
    let parent = {
        let active_chain = relayer.shared.active_chain();
        active_chain.tip_header()
    };

    let invalid_difficulty_block = gen_block(&parent, relayer.shared().shared(), 1, 1, None);
    let header = invalid_difficulty_block.header();
    let block = BlockBuilder::default()
        .header(header)
        .transaction(TransactionBuilder::default().build())
        .transaction(
            TransactionBuilder::default()
                .output(
                    CellOutputBuilder::default()
                        .capacity(Capacity::bytes(1).unwrap())
                        .build(),
                )
                .output_data(Bytes::new())
                .build(),
        )
        .build();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let mut prefilled_transactions_indexes = HashSet::new();
    prefilled_transactions_indexes.insert(0);
    let compact_block = CompactBlock::build_from_block(&block, &prefilled_transactions_indexes);

    let mock_protocol_context = MockProtocolContext::new(SupportProtocols::RelayV3);
    let nc = Arc::new(mock_protocol_context);
    let peer_index: PeerIndex = 100.into();
    let block_hash = block.header().hash();

    let compact_block_process = CompactBlockProcess::new(
        compact_block.as_reader(),
        &relayer,
        Arc::<MockProtocolContext>::clone(&nc),
        peer_index,
    );

    assert_eq!(
        rt.block_on(compact_block_process.execute()),
        StatusCode::CompactBlockHasInvalidHeader.into()
    );

    assert_eq!(
        relayer
            .shared()
            .active_chain()
            .get_block_status(&block_hash),
        BlockStatus::BLOCK_INVALID
    );
    let pending_compact_blocks = rt.block_on(relayer.shared.state().pending_compact_blocks());
    assert!(pending_compact_blocks.get(&block_hash).is_none());

    let content = packed::GetBlockTransactions::new_builder()
        .block_hash(block_hash)
        .indexes([1u32])
        .uncle_indexes(Vec::<u32>::new())
        .build();
    let message = packed::RelayMessage::new_builder().set(content).build();
    let data = message.as_bytes();

    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(!nc.has_sent(SupportProtocols::RelayV3.protocol_id(), peer_index, data));
}

#[test]
fn test_accept_block() {
    let _log_guard = ckb_logger_service::init_for_test("info,ckb-chain=debug").expect("init log");

    let (_chain, relayer, _) = build_chain(5);
    let parent = {
        let active_chain = relayer.shared.active_chain();
        active_chain.tip_header()
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let uncle = gen_block(&parent, relayer.shared().shared(), 0, 1, None);

    let block = gen_block(
        &parent,
        relayer.shared().shared(),
        0,
        1,
        Some(uncle.as_uncle()),
    );

    let mock_block_1 = BlockBuilder::default()
        .number(4)
        .epoch(EpochNumberWithFraction::new(1, 4, 1000))
        .build();
    let mock_compact_block_1 = CompactBlock::build_from_block(&mock_block_1, &Default::default());

    let mock_block_2 = block.as_advanced_builder().number(7).build();
    let mock_compact_block_2 = CompactBlock::build_from_block(&mock_block_2, &Default::default());
    rt.block_on(relayer.shared.track_pending_compact_block(
        &mock_block_1.header().hash(),
        1.into(),
        mock_compact_block_1,
        vec![1],
        vec![0],
    ))
    .unwrap();
    rt.block_on(relayer.shared.track_pending_compact_block(
        &mock_block_2.header().hash(),
        1.into(),
        mock_compact_block_2,
        vec![1],
        vec![0],
    ))
    .unwrap();

    {
        let proposal_table = ckb_proposal_table::ProposalTable::new(
            relayer.shared().shared().consensus().tx_proposal_window(),
        );
        let chain_service_builder = ChainServicesBuilder {
            shared: relayer.shared().shared().to_owned(),
            proposal_table,
        };

        let chain = ChainServiceScope::new(chain_service_builder);

        chain
            .chain_controller()
            .blocking_process_block_with_switch(Arc::new(uncle), Switch::DISABLE_EXTENSION)
            .unwrap();
    }

    let mut prefilled_transactions_indexes = HashSet::new();
    prefilled_transactions_indexes.insert(0);
    let compact_block = CompactBlock::build_from_block(&block, &prefilled_transactions_indexes);

    let mock_protocol_context = MockProtocolContext::new(SupportProtocols::RelayV3);
    let nc = Arc::new(mock_protocol_context);
    let peer_index: PeerIndex = 100.into();

    let compact_block_process = CompactBlockProcess::new(
        compact_block.as_reader(),
        &relayer,
        Arc::<MockProtocolContext>::clone(&nc),
        peer_index,
    );
    assert_eq!(rt.block_on(compact_block_process.execute()), Status::ok());

    let pending_compact_blocks = rt.block_on(relayer.shared.state().pending_compact_blocks());
    assert!(
        pending_compact_blocks
            .get(&mock_block_1.header().hash())
            .is_none()
    );
    assert!(
        pending_compact_blocks
            .get(&mock_block_2.header().hash())
            .is_some()
    );
}

#[test]
fn test_ignore_a_too_old_block() {
    let (_chain, relayer, _) = build_chain(1804);

    let snapshot = relayer.shared.shared().snapshot();
    let parent = snapshot.tip_header();
    let parent = snapshot.get_ancestor(&parent.hash(), 2).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let too_old_block = new_header_builder(relayer.shared.shared(), &parent).build();

    let block = BlockBuilder::default()
        .header(too_old_block)
        .transaction(TransactionBuilder::default().build())
        .build();

    let mut prefilled_transactions_indexes = HashSet::new();
    prefilled_transactions_indexes.insert(0);
    let compact_block = CompactBlock::build_from_block(&block, &prefilled_transactions_indexes);

    let mock_protocol_context = MockProtocolContext::new(SupportProtocols::RelayV3);
    let nc = Arc::new(mock_protocol_context);
    let peer_index: PeerIndex = 1.into();

    let compact_block_process = CompactBlockProcess::new(
        compact_block.as_reader(),
        &relayer,
        Arc::<MockProtocolContext>::clone(&nc),
        peer_index,
    );

    assert_eq!(
        rt.block_on(compact_block_process.execute()),
        StatusCode::CompactBlockIsStaled.into(),
    );
}

#[test]
fn test_invalid_transaction_root() {
    let (_chain, relayer, _) = build_chain(5);
    let parent = {
        let active_chain = relayer.shared.active_chain();
        active_chain.tip_header()
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let header = new_header_builder(relayer.shared.shared(), &parent).build();

    let block = BlockBuilder::default()
        .header(header)
        .transaction(TransactionBuilder::default().build())
        .build_unchecked();

    let mut prefilled_transactions_indexes = HashSet::new();
    prefilled_transactions_indexes.insert(0);
    let compact_block = CompactBlock::build_from_block(&block, &prefilled_transactions_indexes);

    let mock_protocol_context = MockProtocolContext::new(SupportProtocols::RelayV3);
    let nc = Arc::new(mock_protocol_context);
    let peer_index: PeerIndex = 100.into();

    let compact_block_process = CompactBlockProcess::new(
        compact_block.as_reader(),
        &relayer,
        Arc::<MockProtocolContext>::clone(&nc),
        peer_index,
    );
    assert_eq!(
        rt.block_on(compact_block_process.execute()),
        StatusCode::CompactBlockHasUnmatchedTransactionRootWithReconstructedBlock.into(),
    );
}

#[test]
fn test_collision() {
    let (_chain, relayer, _) = build_chain(5);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let last_block = relayer
        .shared
        .store()
        .get_block(&relayer.shared.active_chain().tip_hash())
        .unwrap();
    let last_cellbase = last_block.transactions().first().cloned().unwrap();

    let missing_tx = TransactionBuilder::default()
        .output(
            CellOutputBuilder::default()
                .capacity(Capacity::bytes(1000).unwrap())
                .build(),
        )
        .input(CellInput::new(OutPoint::new(last_cellbase.hash(), 0), 0))
        .output_data(Bytes::new())
        .build();

    let fake_hash = missing_tx
        .hash()
        .as_builder()
        .nth31(0u8)
        .nth30(0u8)
        .nth29(0u8)
        .nth28(0u8)
        .build();
    // Fake tx with the same ProposalShortId but different hash with missing_tx
    let fake_tx = missing_tx.clone().fake_hash(fake_hash);

    assert_eq!(missing_tx.proposal_short_id(), fake_tx.proposal_short_id());
    assert_ne!(missing_tx.hash(), fake_tx.hash());

    let parent = {
        let tx_pool = relayer.shared.shared().tx_pool_controller();
        let entry = TxEntry::dummy_resolve(missing_tx, 0, Capacity::shannons(0), 0);
        tx_pool
            .plug_entry(vec![entry], PlugTarget::Pending)
            .unwrap();
        relayer.shared.active_chain().tip_header()
    };

    let proposal_id = ProposalShortId::new([1u8; 10]);

    let header = new_header_builder(relayer.shared.shared(), &parent)
        .proposals_hash({
            let ids: packed::ProposalShortIdVec = vec![proposal_id.clone()].into();
            ids.as_reader().calc_proposals_hash()
        })
        .build();

    let block = BlockBuilder::default()
        .header(header)
        .transaction(TransactionBuilder::default().build())
        .transaction(fake_tx)
        .proposal(proposal_id.clone())
        .build_unchecked();

    let mut prefilled_transactions_indexes = HashSet::new();
    prefilled_transactions_indexes.insert(0);
    let compact_block = CompactBlock::build_from_block(&block, &prefilled_transactions_indexes);

    let mock_protocol_context = MockProtocolContext::new(SupportProtocols::RelayV3);
    let nc = Arc::new(mock_protocol_context);
    let peer_index: PeerIndex = 100.into();

    let compact_block_process = CompactBlockProcess::new(
        compact_block.as_reader(),
        &relayer,
        Arc::<MockProtocolContext>::clone(&nc),
        peer_index,
    );

    assert!(
        !relayer
            .shared
            .state()
            .contains_inflight_proposal(&proposal_id)
    );
    assert_eq!(
        rt.block_on(compact_block_process.execute()),
        StatusCode::CompactBlockMeetsShortIdsCollision.into(),
    );

    let content = packed::GetBlockTransactions::new_builder()
        .block_hash(block.header().hash())
        .indexes([1u32])
        .build();
    let message = packed::RelayMessage::new_builder().set(content).build();
    let data = message.as_bytes();
    std::thread::sleep(std::time::Duration::from_millis(100));
    // send missing indexes messages
    assert!(nc.has_sent(SupportProtocols::RelayV3.protocol_id(), peer_index, data));
}

// The compact-block path shares `HeaderVerifier` with header sync, so it can hit the same
// missing-ancestor condition: the compact block's parent is known (header map or store), but an
// earlier header inside the median-time window is gone - the state an expired orphan leaves
// behind. That is not proof the block is invalid, so the sender must not be punished with 402 and
// the block must stay recoverable.
#[test]
fn test_compact_block_with_missing_ancestor_is_recoverable() {
    let (_chain, relayer, _) = build_chain(20);
    let sync_shared = Arc::clone(&relayer.shared);
    let shared = sync_shared.shared();
    let tip = sync_shared.active_chain().tip_header();

    // A parent that only exists in the header map, built on a hash this node never knew.
    let orphaned_parent = HeaderBuilder::default()
        .parent_hash(packed::Byte32::from_slice(&[1u8; 32]).unwrap())
        .number(tip.number() + 1)
        .timestamp(tip.timestamp() + 1)
        .epoch(tip.epoch())
        .compact_target(tip.compact_target())
        .build();
    let total_difficulty = shared.snapshot().total_difficulty().clone();
    shared
        .header_map()
        .insert(ckb_shared::types::HeaderIndexView::new(
            orphaned_parent.hash(),
            orphaned_parent.number(),
            orphaned_parent.epoch(),
            orphaned_parent.timestamp(),
            orphaned_parent.parent_hash(),
            total_difficulty,
        ));
    shared.insert_block_status(orphaned_parent.hash(), BlockStatus::HEADER_VALID);

    let child_header = HeaderBuilder::default()
        .parent_hash(orphaned_parent.hash())
        .number(orphaned_parent.number() + 1)
        .timestamp(orphaned_parent.timestamp() + 1)
        .epoch(child_epoch_after(orphaned_parent.epoch()))
        .compact_target(orphaned_parent.compact_target())
        .build();

    let block = BlockBuilder::default()
        .header(child_header)
        .transaction(TransactionBuilder::default().build())
        .transaction(
            TransactionBuilder::default()
                .output(
                    CellOutputBuilder::default()
                        .capacity(Capacity::bytes(1).unwrap())
                        .build(),
                )
                .output_data(Bytes::new())
                .build(),
        )
        .build();

    let mut prefilled_transactions_indexes = HashSet::new();
    prefilled_transactions_indexes.insert(0);
    let compact_block = CompactBlock::build_from_block(&block, &prefilled_transactions_indexes);

    let nc = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    let peer_index: PeerIndex = 100.into();
    let active_chain = sync_shared.active_chain();
    let nc_trait = Arc::clone(&nc) as Arc<dyn CKBProtocolContext + Sync>;
    active_chain.send_getheaders_to_peer(&nc_trait, peer_index, (&tip).into());
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(nc.sent_messages_len(), 1);

    let compact_block_process = CompactBlockProcess::new(
        compact_block.as_reader(),
        &relayer,
        Arc::<MockProtocolContext>::clone(&nc),
        peer_index,
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    assert_eq!(
        rt.block_on(compact_block_process.execute()),
        StatusCode::CompactBlockRequiresParent.into()
    );
    assert!(
        !shared
            .get_block_status(&block.hash())
            .contains(BlockStatus::BLOCK_INVALID)
    );

    // The compact block itself is not kept. A previous GetHeaders request must not suppress the
    // recovery request for this missing ancestor.
    let locator_hash = active_chain.get_locator((&active_chain.tip_header()).into());
    let content = packed::GetHeaders::new_builder()
        .block_locator_hashes(locator_hash)
        .hash_stop(packed::Byte32::zero())
        .build();
    let data = packed::SyncMessage::new_builder()
        .set(content)
        .build()
        .as_bytes();
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(nc.has_sent(SupportProtocols::Sync.protocol_id(), peer_index, data));
    assert_eq!(nc.sent_messages_len(), 2);

    let repeated = CompactBlockProcess::new(
        compact_block.as_reader(),
        &relayer,
        Arc::<MockProtocolContext>::clone(&nc),
        peer_index,
    );
    assert_eq!(
        rt.block_on(repeated.execute()),
        StatusCode::CompactBlockRequiresParent.into()
    );
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(nc.sent_messages_len(), 2);
}

fn append_molecule_extra_field(entity: &[u8], field_count: usize, extra_field: &[u8]) -> Vec<u8> {
    let old_total_size = u32::from_le_bytes(entity[0..4].try_into().unwrap()) as usize;
    let new_offset_size = 4usize;
    let new_total_size = old_total_size + new_offset_size + extra_field.len();
    let extra_field_start = old_total_size + new_offset_size;

    let mut data = Vec::with_capacity(new_total_size);
    data.extend_from_slice(&(new_total_size as u32).to_le_bytes());
    for index in 0..field_count {
        let offset_index = 4 * (index + 1);
        let offset =
            u32::from_le_bytes(entity[offset_index..offset_index + 4].try_into().unwrap()) as usize;
        data.extend_from_slice(&((offset + new_offset_size) as u32).to_le_bytes());
    }
    data.extend_from_slice(&(extra_field_start as u32).to_le_bytes());
    data.extend_from_slice(&entity[4 * (field_count + 1)..]);
    data.extend_from_slice(extra_field);
    data
}

#[test]
fn test_compact_block_received_rejects_nested_molecule_extra_fields() {
    use ckb_network::CKBProtocolHandler;

    let (_chain, mut relayer, _) = build_chain(20);
    assert!(!relayer.shared.active_chain().is_initial_block_download());

    let tip = relayer.shared.active_chain().tip_header();
    let base_block = gen_block(&tip, relayer.shared.shared(), 0, 1, None);
    let cellbase = base_block.transactions()[0].data();

    let raw_with_extra = packed::RawTransaction::new_unchecked(
        append_molecule_extra_field(
            cellbase.raw().as_slice(),
            packed::RawTransaction::FIELD_COUNT,
            &[],
        )
        .into(),
    );
    let bad_tx = packed::Transaction::new_builder()
        .raw(raw_with_extra)
        .witnesses(cellbase.witnesses())
        .build();
    let bad_tx_prefilled = packed::IndexTransaction::new_builder()
        .index(0u32)
        .transaction(bad_tx)
        .build();

    let canonical_prefilled = packed::IndexTransaction::new_builder()
        .index(0u32)
        .transaction(cellbase)
        .build();
    let bad_index_tx = packed::IndexTransaction::new_unchecked(
        append_molecule_extra_field(
            canonical_prefilled.as_slice(),
            packed::IndexTransaction::FIELD_COUNT,
            &[],
        )
        .into(),
    );

    let cases: Vec<(&str, packed::CompactBlock)> = vec![
        (
            "V0 CompactBlock with RawTransaction extra field",
            packed::CompactBlock::new_builder()
                .header(base_block.header().data())
                .prefilled_transactions(vec![bad_tx_prefilled.clone()])
                .build(),
        ),
        (
            "V1 CompactBlock with RawTransaction extra field",
            packed::CompactBlockV1::new_builder()
                .header(base_block.header().data())
                .prefilled_transactions(vec![bad_tx_prefilled])
                .extension(packed::Bytes::default())
                .build()
                .as_v0(),
        ),
        (
            "V0 CompactBlock with IndexTransaction extra field",
            packed::CompactBlock::new_builder()
                .header(base_block.header().data())
                .prefilled_transactions(vec![bad_index_tx])
                .build(),
        ),
        (
            "V1 CompactBlock with malformed extension bytes",
            packed::CompactBlock::new_unchecked(
                append_molecule_extra_field(
                    packed::CompactBlock::new_builder()
                        .header(base_block.header().data())
                        .prefilled_transactions(vec![canonical_prefilled])
                        .build()
                        .as_slice(),
                    packed::CompactBlock::FIELD_COUNT,
                    &[2, 0, 0, 0, 0],
                )
                .into(),
            ),
        ),
    ];

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    for (idx, (label, cb)) in cases.into_iter().enumerate() {
        let nc = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
        let peer: PeerIndex = (200 + idx).into();
        let msg = packed::RelayMessage::new_builder().set(cb).build();
        rt.block_on(relayer.received(Arc::clone(&nc) as _, peer, msg.as_bytes()));
        assert_eq!(
            nc.banned_peers_len(),
            1,
            "Relayer::received must ban peer for {label}"
        );
    }

    // Positive control: canonical V1 CompactBlock passes ingress decoding (not banned)
    let valid_v1_block = base_block
        .as_advanced_builder()
        .extension(Some(packed::Bytes::default()))
        .build();
    let valid_v1_cb = CompactBlock::build_from_block(&valid_v1_block, &HashSet::from([0]));
    let nc = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    let peer: PeerIndex = 300.into();
    let msg = packed::RelayMessage::new_builder().set(valid_v1_cb).build();
    rt.block_on(relayer.received(Arc::clone(&nc) as _, peer, msg.as_bytes()));
    assert_eq!(
        nc.banned_peers_len(),
        0,
        "Canonical V1 CompactBlock must not be banned at ingress decoding"
    );
}

#[test]
fn test_compact_block_with_colliding_short_ids_passes_verifier_and_reconstructs() {
    use crate::relayer::compact_block_verifier::CompactBlockVerifier;

    let (_chain_scope, relayer, _) = build_chain(5);
    let tip = relayer.shared.active_chain().tip_header();

    let cellbase = TransactionBuilder::default()
        .input(CellInput::new_cellbase_input(tip.number() + 1))
        .witness(packed::Bytes::default())
        .build();
    let colliding_tx_a = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::new(packed::Byte32::zero(), 1), 0))
        .build();
    let colliding_tx_b = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::new(packed::Byte32::zero(), 2), 0))
        .build();
    let unique_tx = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::new(packed::Byte32::zero(), 3), 0))
        .build();

    // Build a valid block with distinct raw transactions so the header's transactions_root
    // matches the raw transactions during relayer reconstruction.
    let valid_block = BlockBuilder::default()
        .header(new_header_builder(relayer.shared.shared(), &tip).build())
        .transaction(cellbase.clone())
        .transaction(colliding_tx_a.clone())
        .transaction(colliding_tx_b.clone())
        .transaction(unique_tx.clone())
        .build();

    // Synthesize an 80-bit ProposalShortId collision between distinct transactions:
    // keep colliding_tx_b's raw data while assigning a distinct 256-bit cached hash that
    // shares colliding_tx_a's 10-byte ProposalShortId prefix.
    let mut colliding_hash_bytes = colliding_tx_a.hash().raw_data().to_vec();
    *colliding_hash_bytes.last_mut().unwrap() ^= 0x01;
    let colliding_tx_b_hash = packed::Byte32::from_slice(&colliding_hash_bytes).unwrap();
    assert_ne!(colliding_tx_a.hash(), colliding_tx_b_hash);
    assert_eq!(
        colliding_tx_a.proposal_short_id(),
        ProposalShortId::from_tx_hash(&colliding_tx_b_hash)
    );

    let block = BlockView::new_unchecked(
        valid_block.header(),
        valid_block.uncles(),
        vec![
            cellbase.clone(),
            colliding_tx_a.clone(),
            colliding_tx_b.clone().fake_hash(colliding_tx_b_hash),
            unique_tx.clone(),
        ],
        valid_block.data().proposals(),
    );

    for prefilled in [HashSet::new(), HashSet::from([1])] {
        let cb = CompactBlock::build_from_block(&block, &prefilled);

        // Must pass PrefilledVerifier, ShortIdsVerifier (neither 403 nor 405), and BodyCommitmentsVerifier.
        assert_eq!(CompactBlockVerifier::verify(&cb), Status::ok());

        let prefilled_indexes: Vec<usize> = cb
            .prefilled_transactions()
            .into_iter()
            .map(|pt| pt.index().into())
            .collect();
        assert_eq!(prefilled_indexes, vec![0, 1, 2]);
        assert_eq!(
            cb.short_ids().into_iter().collect::<Vec<_>>(),
            vec![unique_tx.proposal_short_id()]
        );

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let active_chain = relayer.shared.active_chain();
        let reconstructed = rt.block_on(relayer.reconstruct_block(
            &active_chain,
            &cb,
            vec![unique_tx.clone()],
            &[],
            &[],
        ));
        match reconstructed {
            crate::relayer::ReconstructionResult::Block(reconstructed_block) => {
                assert_eq!(
                    reconstructed_block
                        .transactions()
                        .into_iter()
                        .map(|tx| tx.hash())
                        .collect::<Vec<_>>(),
                    vec![
                        cellbase.hash(),
                        colliding_tx_a.hash(),
                        colliding_tx_b.hash(),
                        unique_tx.hash(),
                    ]
                );
            }
            other => panic!("expected full block reconstruction, got {other:?}"),
        }
    }
}
