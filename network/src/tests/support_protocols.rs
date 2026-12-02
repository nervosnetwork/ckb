use std::{io, sync::Arc};

use ckb_app_config::NetworkConfig;
use ckb_chain_spec::consensus::ConsensusBuilder;
use ckb_types::{packed, prelude::*};
use p2p::{
    SessionId,
    builder::ServiceBuilder,
    bytes::{Bytes, BytesMut},
    service::TargetSession,
    traits::ServiceHandle,
};
use tokio_util::codec::{Encoder, LengthDelimitedCodec};

use crate::{
    BoxedCKBProtocolContext, CKBProtocol, CKBProtocolContext, CKBProtocolHandler, Error,
    EventHandler, NetworkState, PeerId, RawSessionType, SupportProtocols, async_trait,
    compress::{LengthDelimitedCodecWithCompress, MAX_UNCOMPRESSED_LEN, compress},
    multiaddr::Multiaddr,
    protocols::DefaultCKBProtocolContext,
};

struct DummyHandler;

#[async_trait]
impl CKBProtocolHandler for DummyHandler {
    async fn init(&mut self, _nc: BoxedCKBProtocolContext) {}
}

struct DummyServiceHandle;

#[async_trait]
impl ServiceHandle for DummyServiceHandle {}

fn test_network_state() -> (tempfile::TempDir, Arc<NetworkState>) {
    let dir = tempfile::tempdir().unwrap();
    let config = NetworkConfig {
        path: dir.path().to_path_buf(),
        max_peers: 10,
        max_outbound_peers: 5,
        ..Default::default()
    };
    let state = Arc::new(NetworkState::from_config(config).unwrap());
    (dir, state)
}

#[test]
fn test_default_decoded_payload_limits() {
    assert_eq!(
        SupportProtocols::LightClient.default_decoded_payload_limit(),
        MAX_UNCOMPRESSED_LEN
    );
    assert_eq!(
        SupportProtocols::RelayV3.default_decoded_payload_limit(),
        MAX_UNCOMPRESSED_LEN
    );

    for protocol in [
        SupportProtocols::Ping,
        SupportProtocols::Discovery,
        SupportProtocols::Identify,
        SupportProtocols::Feeler,
        SupportProtocols::DisconnectMessage,
        SupportProtocols::Sync,
        SupportProtocols::Time,
        SupportProtocols::Filter,
        SupportProtocols::HolePunching,
    ] {
        assert_eq!(
            protocol.default_decoded_payload_limit(),
            protocol.max_frame_length() - 1
        );
    }
}

#[test]
fn test_new_with_support_protocol_light_client_defaults_to_8_mib() {
    let (_dir, network_state) = test_network_state();
    let meta = CKBProtocol::new_with_support_protocol(
        SupportProtocols::LightClient,
        Box::new(DummyHandler),
        Arc::clone(&network_state),
    )
    .build();

    assert_eq!(
        network_state
            .outbound_payload_limits(SupportProtocols::LightClient.protocol_id())
            .map(|l| l.decoded_payload_limit),
        Some(MAX_UNCOMPRESSED_LEN)
    );

    // A 2.35 MiB LightClient proof compressing under the 2 MiB wire limit
    // must decode with the default `new_with_support_protocol` constructor.
    let raw_len = 2_464_153;
    let compressed = compress(Bytes::from(vec![1; raw_len]));
    assert!(compressed.len() <= SupportProtocols::LightClient.max_frame_length());

    let mut wire = BytesMut::new();
    LengthDelimitedCodec::new()
        .encode(compressed, &mut wire)
        .unwrap();

    let mut codec = meta.codec();
    let decoded = codec.decode(&mut wire).unwrap().unwrap();
    assert_eq!(decoded.len(), raw_len);
}

#[test]
fn test_new_with_support_protocol_relay_v3_defaults_to_8_mib() {
    let (_dir, network_state) = test_network_state();
    let meta = CKBProtocol::new_with_support_protocol(
        SupportProtocols::RelayV3,
        Box::new(DummyHandler),
        Arc::clone(&network_state),
    )
    .build();

    assert_eq!(
        network_state
            .outbound_payload_limits(SupportProtocols::RelayV3.protocol_id())
            .map(|l| l.decoded_payload_limit),
        Some(MAX_UNCOMPRESSED_LEN)
    );

    // A batched RelayTransactions reply exceeding RelayV3's 4 MiB wire limit
    // before compression must decode with the default constructor.
    let raw_len = 4_736_608;
    let compressed = compress(Bytes::from(vec![1; raw_len]));
    assert!(compressed.len() <= SupportProtocols::RelayV3.max_frame_length());

    let mut wire = BytesMut::new();
    LengthDelimitedCodec::new()
        .encode(compressed, &mut wire)
        .unwrap();

    let mut codec = meta.codec();
    let decoded = codec.decode(&mut wire).unwrap().unwrap();
    assert_eq!(decoded.len(), raw_len);
}

#[test]
fn test_consensus_decoded_payload_limits_floor_and_cap() {
    let default_consensus = ConsensusBuilder::default().build();
    assert_eq!(
        SupportProtocols::Sync.decoded_payload_limit(&default_consensus),
        SupportProtocols::Sync.default_decoded_payload_limit()
    );
    assert_eq!(
        SupportProtocols::RelayV3.decoded_payload_limit(&default_consensus),
        SupportProtocols::RelayV3.default_decoded_payload_limit()
    );
    assert_eq!(
        SupportProtocols::LightClient.decoded_payload_limit(&default_consensus),
        MAX_UNCOMPRESSED_LEN
    );
    assert_eq!(
        SupportProtocols::Time.decoded_payload_limit(&default_consensus),
        SupportProtocols::Time.default_decoded_payload_limit()
    );

    let mut huge_consensus = ConsensusBuilder::default()
        .max_block_bytes(u64::MAX)
        .max_block_proposals_limit(u64::MAX)
        .build();
    huge_consensus.max_uncles_num = usize::MAX;
    assert_eq!(
        SupportProtocols::Sync.decoded_payload_limit(&huge_consensus),
        MAX_UNCOMPRESSED_LEN
    );
    assert_eq!(
        SupportProtocols::RelayV3.decoded_payload_limit(&huge_consensus),
        MAX_UNCOMPRESSED_LEN
    );
}

#[test]
fn test_sync_and_relay_consensus_limits_cover_uncle_proposals() {
    // Custom chain where max_block_bytes alone is below RelayV3's 4 MiB wire
    // limit, but full uncle proposal IDs push a valid block (and therefore a
    // RelayV3 BlockTransactions reply carrying full uncles) above 4 MiB.
    let max_uncles_num = 2usize;
    let max_block_proposals_limit = 1_500u64;
    let uncle_proposals_bytes = max_uncles_num
        * max_block_proposals_limit as usize
        * packed::ProposalShortId::serialized_size();
    let max_block_bytes = SupportProtocols::RelayV3.max_frame_length() as u64 - 4_096;

    let mut consensus = ConsensusBuilder::default()
        .max_block_bytes(max_block_bytes)
        .max_block_proposals_limit(max_block_proposals_limit)
        .build();
    consensus.max_uncles_num = max_uncles_num;

    let proposals: Vec<_> = (0..max_block_proposals_limit)
        .map(|_| packed::ProposalShortId::default())
        .collect();
    let uncle = packed::UncleBlock::new_builder()
        .proposals(proposals.pack())
        .build();
    let uncles: Vec<_> = (0..max_uncles_num).map(|_| uncle.clone()).collect();

    // Build a block whose `serialized_size_without_uncle_proposals` equals `max_block_bytes`.
    let base_block = packed::Block::new_builder()
        .uncles(uncles.clone().pack())
        .build();
    let padding_len =
        max_block_bytes as usize - base_block.serialized_size_without_uncle_proposals();
    let dummy_tx = packed::Transaction::new_builder()
        .raw(
            packed::RawTransaction::new_builder()
                .outputs_data(vec![packed::Bytes::default()].pack())
                .build(),
        )
        .build();
    let tx_overhead = dummy_tx.serialized_size_in_block();
    let payload_tx = packed::Transaction::new_builder()
        .raw(
            packed::RawTransaction::new_builder()
                .outputs_data(vec![vec![0u8; padding_len - tx_overhead].pack()].pack())
                .build(),
        )
        .build();
    let block = packed::Block::new_builder()
        .uncles(uncles.pack())
        .transactions(vec![payload_tx].pack())
        .build();
    assert_eq!(
        block.serialized_size_without_uncle_proposals() as u64,
        max_block_bytes
    );
    assert_eq!(
        block.as_slice().len(),
        max_block_bytes as usize + uncle_proposals_bytes
    );

    let send_block = packed::SyncMessage::new_builder()
        .set(
            packed::SendBlock::new_builder()
                .block(block.clone())
                .build(),
        )
        .build();
    let sync_limit = SupportProtocols::Sync.decoded_payload_limit(&consensus);
    assert_eq!(sync_limit, send_block.as_slice().len());

    let block_transactions = packed::RelayMessage::new_builder()
        .set(
            packed::BlockTransactions::new_builder()
                .transactions(block.transactions())
                .uncles(block.uncles())
                .build(),
        )
        .build();
    assert!(
        block_transactions.as_slice().len() > SupportProtocols::RelayV3.max_frame_length() - 1,
        "valid BlockTransactions with full uncles should exceed RelayV3's 4 MiB wire frame budget"
    );
    let relay_limit = SupportProtocols::RelayV3.decoded_payload_limit(&consensus);
    assert!(relay_limit >= block_transactions.as_slice().len());
    assert!(relay_limit <= MAX_UNCOMPRESSED_LEN);
}

#[test]
fn test_ckb_protocol_with_decoded_payload_limit_clamps_at_8_mib() {
    let (_dir, network_state) = test_network_state();
    let _meta = CKBProtocol::new_with_support_protocol(
        SupportProtocols::Sync,
        Box::new(DummyHandler),
        Arc::clone(&network_state),
    )
    .with_decoded_payload_limit(MAX_UNCOMPRESSED_LEN + 4096)
    .build();

    assert_eq!(
        network_state
            .outbound_payload_limits(SupportProtocols::Sync.protocol_id())
            .map(|l| l.decoded_payload_limit),
        Some(MAX_UNCOMPRESSED_LEN)
    );
}

#[test]
fn test_ckb_protocol_with_decoded_payload_limit_never_lowers_default() {
    let (_dir, network_state) = test_network_state();
    let meta = CKBProtocol::new_with_support_protocol(
        SupportProtocols::RelayV3,
        Box::new(DummyHandler),
        Arc::clone(&network_state),
    )
    .with_decoded_payload_limit(6 * 1024 * 1024)
    .build();

    assert_eq!(
        network_state
            .outbound_payload_limits(SupportProtocols::RelayV3.protocol_id())
            .map(|l| l.decoded_payload_limit),
        Some(MAX_UNCOMPRESSED_LEN)
    );

    let payload = Bytes::from(vec![1u8; 7 * 1024 * 1024]);
    let mut wire = BytesMut::new();
    let mut encoder = meta.codec();
    encoder.encode(payload.clone(), &mut wire).unwrap();

    let mut decoder = meta.codec();
    let decoded = decoder.decode(&mut wire).unwrap().unwrap();
    assert_eq!(decoded.len(), payload.len());
}

#[test]
fn test_outbound_send_path_allows_raw_frame_above_snappy_cap() {
    let (_dir, network_state) = test_network_state();
    let proto_id = crate::ProtocolId::new(200);
    let max_frame_len = 16 * 1024 * 1024;
    let meta = CKBProtocol::new(
        "custom_large".to_owned(),
        proto_id,
        &["1".to_owned()],
        max_frame_len,
        Box::new(DummyHandler),
        Arc::clone(&network_state),
    )
    .compress(false)
    .build();

    assert_eq!(
        network_state
            .outbound_payload_limits(proto_id)
            .map(|l| l.raw_payload_limit()),
        Some(max_frame_len - 1)
    );

    let service = ServiceBuilder::default()
        .handshake_type(network_state.local_private_key().clone().into())
        .build(DummyServiceHandle);
    let nc = DefaultCKBProtocolContext::new_for_test(
        proto_id,
        Arc::clone(&network_state),
        service.control().to_owned(),
    );
    let peer = SessionId::new(1);

    let payload = Bytes::from(vec![1u8; 9 * 1024 * 1024]);
    assert!(nc.send_message_to(peer, payload.clone()).is_ok());

    let mut wire = BytesMut::new();
    let mut encoder = meta.codec();
    encoder.encode(payload.clone(), &mut wire).unwrap();
    let mut decoder = meta.codec();
    let decoded = decoder.decode(&mut wire).unwrap().unwrap();
    assert_eq!(decoded.len(), payload.len());

    // Exceeding `max_frame_length - 1` is still rejected pre-queue.
    match nc
        .send_message_to(peer, Bytes::from(vec![1u8; max_frame_len]))
        .unwrap_err()
    {
        Error::Io(err) => assert_eq!(err.kind(), io::ErrorKind::InvalidInput),
        other => panic!("expected InvalidInput io error, got {other:?}"),
    }
}

#[test]
fn test_outbound_send_path_rejects_raw_sends_above_wire_limit() {
    let (_dir, network_state) = test_network_state();
    let service = ServiceBuilder::default()
        .handshake_type(network_state.local_private_key().clone().into())
        .build(DummyServiceHandle);
    let peer = SessionId::new(1);

    let assert_invalid_input = |res: Result<(), Error>| match res.unwrap_err() {
        Error::Io(err) => assert_eq!(err.kind(), io::ErrorKind::InvalidInput),
        other => panic!("expected InvalidInput io error, got {other:?}"),
    };

    // 1. Compression disabled: 4 KiB wire limit + 8 KiB decoded limit.
    // A 6 KiB send is known to go out raw, so it must fail pre-queue instead
    // of queueing and failing inside `encode()`.
    let raw_proto = crate::ProtocolId::new(201);
    let _raw_meta = CKBProtocol::new(
        "raw_only".to_owned(),
        raw_proto,
        &["1".to_owned()],
        4 * 1024,
        Box::new(DummyHandler),
        Arc::clone(&network_state),
    )
    .compress(false)
    .with_decoded_payload_limit(8 * 1024)
    .build();
    let nc_raw = DefaultCKBProtocolContext::new_for_test(
        raw_proto,
        Arc::clone(&network_state),
        service.control().to_owned(),
    );
    assert_invalid_input(nc_raw.send_message_to(peer, Bytes::from(vec![1u8; 6 * 1024])));
    assert_invalid_input(nc_raw.send_message_to(peer, Bytes::from(vec![1u8; 4 * 1024])));
    assert!(
        nc_raw
            .send_message_to(peer, Bytes::from(vec![1u8; 4 * 1024 - 1]))
            .is_ok()
    );

    // 2. Compression enabled, payload <= COMPRESSION_SIZE_THRESHOLD (1024 B):
    // 512 B wire limit + 2 KiB decoded limit. An 800 B payload will not be
    // compressed, so it must fail pre-queue against `max_frame_length - 1`.
    let small_proto = crate::ProtocolId::new(202);
    let _small_meta = CKBProtocol::new(
        "small_wire".to_owned(),
        small_proto,
        &["1".to_owned()],
        512,
        Box::new(DummyHandler),
        Arc::clone(&network_state),
    )
    .with_decoded_payload_limit(2 * 1024)
    .build();
    let nc_small = DefaultCKBProtocolContext::new_for_test(
        small_proto,
        Arc::clone(&network_state),
        service.control().to_owned(),
    );
    assert_invalid_input(nc_small.send_message_to(peer, Bytes::from(vec![1u8; 800])));
    assert_invalid_input(nc_small.send_message_to(peer, Bytes::from(vec![1u8; 1024])));
    assert!(
        nc_small
            .send_message_to(peer, Bytes::from(vec![1u8; 511]))
            .is_ok()
    );
    // Above the compression threshold (1500 B <= 2 KiB decoded limit), the
    // payload will be compressed and is allowed through the pre-queue check.
    assert!(
        nc_small
            .send_message_to(peer, Bytes::from(vec![1u8; 1500]))
            .is_ok()
    );
}

#[test]
fn test_outbound_send_path_enforces_decoded_payload_limit() {
    let (_dir, network_state) = test_network_state();
    let _time_meta = CKBProtocol::new_with_support_protocol(
        SupportProtocols::Time,
        Box::new(DummyHandler),
        Arc::clone(&network_state),
    )
    .build();
    let _light_meta = CKBProtocol::new_with_support_protocol(
        SupportProtocols::LightClient,
        Box::new(DummyHandler),
        Arc::clone(&network_state),
    )
    .build();

    let service = ServiceBuilder::default()
        .handshake_type(network_state.local_private_key().clone().into())
        .build(DummyServiceHandle);
    let nc = DefaultCKBProtocolContext::new_for_test(
        SupportProtocols::Time.protocol_id(),
        Arc::clone(&network_state),
        service.control().to_owned(),
    );
    let peer = SessionId::new(1);
    let time_limit = SupportProtocols::Time.default_decoded_payload_limit();

    let assert_invalid_input = |res: Result<(), Error>| match res.unwrap_err() {
        Error::Io(err) => assert_eq!(err.kind(), io::ErrorKind::InvalidInput),
        other => panic!("expected InvalidInput io error, got {other:?}"),
    };

    // Payloads exceeding Time's decoded limit are rejected locally across sync
    // and async send/broadcast methods before queueing.
    let oversized_time = Bytes::from(vec![0u8; time_limit + 1]);
    assert_invalid_input(nc.send_message_to(peer, oversized_time.clone()));
    assert_invalid_input(nc.quick_send_message_to(peer, oversized_time.clone()));
    assert_invalid_input(nc.filter_broadcast(TargetSession::All, oversized_time.clone()));
    assert_invalid_input(nc.quick_filter_broadcast(TargetSession::All, oversized_time.clone()));

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        assert_invalid_input(nc.async_send_message_to(peer, oversized_time.clone()).await);
        assert_invalid_input(
            nc.async_quick_send_message_to(peer, oversized_time.clone())
                .await,
        );
        assert_invalid_input(
            nc.async_filter_broadcast(TargetSession::All, oversized_time.clone())
                .await,
        );
        assert_invalid_input(
            nc.async_quick_filter_broadcast(TargetSession::All, oversized_time.clone())
                .await,
        );

        // Cross-protocol sends check the target protocol's limit (LightClient = 8 MiB).
        let light_id = SupportProtocols::LightClient.protocol_id();
        assert_invalid_input(
            nc.async_send_message(
                light_id,
                peer,
                Bytes::from(vec![0u8; MAX_UNCOMPRESSED_LEN + 1]),
            )
            .await,
        );
        assert!(
            nc.async_send_message(light_id, peer, Bytes::from(vec![0u8; MAX_UNCOMPRESSED_LEN]))
                .await
                .is_ok()
        );
    });

    // Exact boundary payload is accepted and queued.
    assert!(
        nc.send_message_to(peer, Bytes::from(vec![0u8; time_limit]))
            .is_ok()
    );
}

#[test]
fn test_handle_protocol_error_bans_only_on_invalid_data() {
    use tokio_util::codec::{Decoder, length_delimited};

    let (_dir, network_state) = test_network_state();
    let service = ServiceBuilder::default()
        .handshake_type(network_state.local_private_key().clone().into())
        .build(DummyServiceHandle);
    let control = service.control().to_owned().into();
    let event_handler = EventHandler::new(Arc::clone(&network_state));
    let proto_id = SupportProtocols::LightClient.protocol_id();

    let add_peer = |session_id: SessionId, ip_octet: u8| {
        let addr: Multiaddr = format!(
            "/ip4/127.0.0.{ip_octet}/tcp/8115/p2p/{}",
            PeerId::random().to_base58()
        )
        .parse()
        .unwrap();
        let mut peer_store = network_state.peer_store.lock();
        network_state
            .with_peer_registry_mut(|reg| {
                reg.accept_peer(
                    addr.clone(),
                    session_id,
                    RawSessionType::Inbound,
                    &mut peer_store,
                )
            })
            .expect("accept peer");
        addr
    };

    // 1. Tagged outbound size error from encode() (decoded limit exceeded) must NOT ban peer.
    let peer1 = SessionId::new(1);
    let addr1 = add_peer(peer1, 1);
    let mut codec = LengthDelimitedCodecWithCompress::new(
        true,
        length_delimited::Builder::new()
            .max_frame_length(2048)
            .new_codec(),
        proto_id,
    )
    .with_decoded_payload_limit(4096);
    let mut wire = BytesMut::new();
    let encode_err = codec
        .encode(Bytes::from(vec![1u8; 4097]), &mut wire)
        .unwrap_err();
    event_handler.handle_protocol_error(&control, peer1, proto_id, encode_err);
    assert!(network_state.with_peer_registry(|reg| reg.get_peer(peer1).is_some()));
    assert!(!network_state.peer_store.lock().is_addr_banned(&addr1));

    // 2. Tagged outbound size error from process() (passes decoded limit, exceeds wire limit)
    // must NOT ban peer.
    let mut state = 0x1234_5678_9abc_def0u64;
    let incompressible: Vec<u8> = (0..3000)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect();
    let process_err = codec
        .encode(Bytes::from(incompressible), &mut wire)
        .unwrap_err();
    event_handler.handle_protocol_error(&control, peer1, proto_id, process_err);
    assert!(network_state.with_peer_registry(|reg| reg.get_peer(peer1).is_some()));
    assert!(!network_state.peer_store.lock().is_addr_banned(&addr1));

    // 3. Untagged InvalidInput (e.g. raw LengthDelimitedCodec local encode error or
    // quinn::ReadError::IllegalOrderedRead) must NOT ban peer.
    event_handler.handle_protocol_error(
        &control,
        peer1,
        proto_id,
        io::Error::new(io::ErrorKind::InvalidInput, "untagged"),
    );
    assert!(network_state.with_peer_registry(|reg| reg.get_peer(peer1).is_some()));
    assert!(!network_state.peer_store.lock().is_addr_banned(&addr1));

    // 4. ErrorKind::Other (e.g. tokio-util Decoder::decode_eof "bytes remaining on stream"
    // when an innocent peer disconnects mid-frame) must NOT ban peer.
    event_handler.handle_protocol_error(
        &control,
        peer1,
        proto_id,
        io::Error::other("bytes remaining on stream"),
    );
    assert!(network_state.with_peer_registry(|reg| reg.get_peer(peer1).is_some()));
    assert!(!network_state.peer_store.lock().is_addr_banned(&addr1));

    // 5. Inbound InvalidData from decode() MUST ban peer.
    let compressed = compress(Bytes::from(vec![1u8; 4097]));
    let mut inbound_wire = BytesMut::new();
    LengthDelimitedCodec::new()
        .encode(compressed, &mut inbound_wire)
        .unwrap();
    let decode_err = codec.decode(&mut inbound_wire).unwrap_err();
    event_handler.handle_protocol_error(&control, peer1, proto_id, decode_err);
    assert!(network_state.with_peer_registry(|reg| reg.get_peer(peer1).is_none()));
    assert!(network_state.peer_store.lock().is_addr_banned(&addr1));
}

#[derive(Clone, Default)]
struct TrackingHandler {
    connected: Arc<std::sync::atomic::AtomicBool>,
    disconnected: Arc<std::sync::atomic::AtomicBool>,
    received: Arc<std::sync::atomic::AtomicUsize>,
}

impl TrackingHandler {
    fn is_connected(&self) -> bool {
        self.connected.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn is_disconnected(&self) -> bool {
        self.disconnected.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn received_count(&self) -> usize {
        self.received.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait]
impl CKBProtocolHandler for TrackingHandler {
    async fn init(&mut self, _nc: BoxedCKBProtocolContext) {}

    async fn connected(
        &mut self,
        _nc: BoxedCKBProtocolContext,
        _peer_index: crate::PeerIndex,
        _version: &str,
    ) {
        self.connected
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    async fn disconnected(&mut self, _nc: BoxedCKBProtocolContext, _peer_index: crate::PeerIndex) {
        self.disconnected
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    async fn received(
        &mut self,
        _nc: BoxedCKBProtocolContext,
        _peer_index: crate::PeerIndex,
        _data: Bytes,
    ) {
        self.received
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

fn has_banned_addrs(state: &NetworkState) -> bool {
    !state
        .peer_store
        .lock()
        .ban_list()
        .get_banned_addrs()
        .is_empty()
}

async fn wait_until<F: FnMut() -> bool>(
    timeout: std::time::Duration,
    mut condition: F,
    message: &str,
) {
    let deadline = std::time::Instant::now() + timeout;
    while !condition() {
        assert!(std::time::Instant::now() < deadline, "{message}");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

async fn listen_loopback(
    service: &mut p2p::service::Service<EventHandler, p2p::secio::SecioKeyPair>,
    state: &NetworkState,
) -> p2p::multiaddr::Multiaddr {
    let mut addr = service
        .listen("/ip4/127.0.0.1/tcp/0".parse().unwrap())
        .await
        .unwrap();
    addr.push(p2p::multiaddr::Protocol::P2P(std::borrow::Cow::Owned(
        state.local_peer_id().clone().into_bytes(),
    )));
    addr
}

fn loopback_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

#[test]
fn test_inbound_decoded_limit_error_bans_and_disconnects_peer() {
    use std::time::Duration;

    use p2p::service::TargetProtocol;

    use crate::{
        Flags, NetworkService, compress::MAX_SNAPPY_EXPANSION_RATIO, network::TransportType,
    };

    let (_victim_dir, victim_state) = test_network_state();
    let victim_tracker = TrackingHandler::default();
    let victim_time_proto = CKBProtocol::new_with_support_protocol(
        SupportProtocols::Time,
        Box::new(victim_tracker.clone()),
        Arc::clone(&victim_state),
    );
    let mut victim_service = NetworkService::new(
        Arc::clone(&victim_state),
        vec![victim_time_proto],
        vec![],
        ("victim".to_owned(), "0.1.0".to_owned(), Flags::all()),
        TransportType::Tcp,
    )
    .into_p2p_service();

    // Attacker uses a wider Time frame limit (4096 B) so its encoder can emit
    // a compressed 1500 B payload whose wire frame fits victim's 1024 B wire
    // limit and 22x Snappy ratio bound, while exceeding victim's 1023 B decoded
    // limit (reproducing ckb-private#58).
    let (_attacker_dir, attacker_state) = test_network_state();
    let attacker_tracker = TrackingHandler::default();
    let attacker_time_meta = CKBProtocol::new(
        "tim".to_owned(),
        SupportProtocols::Time.protocol_id(),
        &SupportProtocols::Time.support_versions(),
        4096,
        Box::new(attacker_tracker.clone()),
        Arc::clone(&attacker_state),
    )
    .build();
    let mut attacker_service = ServiceBuilder::default()
        .insert_protocol(attacker_time_meta)
        .handshake_type(attacker_state.local_private_key().clone().into())
        .forever(true)
        .build(EventHandler::new(Arc::clone(&attacker_state)));
    let attacker_control = attacker_service.control().to_owned();

    let payload_oversized = Bytes::from(vec![0x5a; 1500]);
    let compressed_check = compress(payload_oversized.clone());
    assert!(compressed_check.len() <= SupportProtocols::Time.max_frame_length());
    assert!(payload_oversized.len() <= (compressed_check.len() - 1) * MAX_SNAPPY_EXPANSION_RATIO);

    loopback_runtime().block_on(async {
        let victim_addr = listen_loopback(&mut victim_service, &victim_state).await;

        let victim_task = tokio::spawn(async move {
            victim_service.run().await;
        });
        let attacker_task = tokio::spawn(async move {
            attacker_service.run().await;
        });

        attacker_control
            .dial(
                victim_addr,
                TargetProtocol::Single(SupportProtocols::Time.protocol_id()),
            )
            .await
            .unwrap();

        let timeout = Duration::from_secs(5);
        wait_until(
            timeout,
            || {
                victim_tracker.is_connected()
                    && attacker_tracker.is_connected()
                    && !victim_state.with_peer_registry(|reg| reg.peers().is_empty())
            },
            "attacker failed to connect",
        )
        .await;

        // 1. Send a valid Time message and verify normal handling + empty ban list.
        let time_proto_id = SupportProtocols::Time.protocol_id();
        attacker_control
            .filter_broadcast(TargetSession::All, time_proto_id, Bytes::from_static(b"ok"))
            .await
            .unwrap();

        wait_until(
            timeout,
            || victim_tracker.received_count() >= 1,
            "victim did not receive valid Time message",
        )
        .await;
        assert!(!has_banned_addrs(&victim_state));

        // 2. Send the 1500 B compressed Time frame exceeding Time's 1023 B decoded budget.
        attacker_control
            .filter_broadcast(TargetSession::All, time_proto_id, payload_oversized)
            .await
            .unwrap();

        // 3. Victim must ban and disconnect the sender without delivering the oversized frame.
        wait_until(
            timeout,
            || {
                has_banned_addrs(&victim_state)
                    && victim_state.with_peer_registry(|reg| reg.peers().is_empty())
            },
            "inbound decoded-limit error must ban and disconnect peer",
        )
        .await;
        assert_eq!(
            victim_tracker.received_count(),
            1,
            "oversized compressed frame must never be delivered to protocol handler"
        );

        victim_task.abort();
        attacker_task.abort();
    });
}

#[test]
fn test_mid_frame_eof_does_not_ban_innocent_peer() {
    use std::sync::Mutex;
    use std::time::Duration;

    use p2p::{
        builder::MetaBuilder,
        context::{ProtocolContext, ProtocolContextMutRef},
        service::{ProtocolHandle, TargetProtocol},
        traits::ServiceProtocol,
    };
    use tokio_util::codec::Decoder;

    use crate::{Flags, NetworkService, compress::UNCOMPRESS_FLAG, network::TransportType};

    struct RawBytesCodec;

    impl Decoder for RawBytesCodec {
        type Item = BytesMut;
        type Error = io::Error;

        fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
            if src.is_empty() {
                Ok(None)
            } else {
                Ok(Some(src.split()))
            }
        }
    }

    impl Encoder<Bytes> for RawBytesCodec {
        type Error = io::Error;

        fn encode(&mut self, item: Bytes, dst: &mut BytesMut) -> Result<(), Self::Error> {
            dst.extend_from_slice(&item);
            Ok(())
        }
    }

    struct RawClientHandler {
        session_id: Arc<Mutex<Option<SessionId>>>,
    }

    #[async_trait]
    impl ServiceProtocol for RawClientHandler {
        async fn init(&mut self, _context: &mut ProtocolContext) {}

        async fn connected(&mut self, context: ProtocolContextMutRef<'_>, _version: &str) {
            *self.session_id.lock().unwrap() = Some(context.session.id);
        }
    }

    let (_victim_dir, victim_state) = test_network_state();
    let victim_time_tracker = TrackingHandler::default();
    let victim_time_proto = CKBProtocol::new_with_support_protocol(
        SupportProtocols::Time,
        Box::new(victim_time_tracker.clone()),
        Arc::clone(&victim_state),
    );
    let victim_filter_tracker = TrackingHandler::default();
    let victim_filter_proto = CKBProtocol::new_with_support_protocol(
        SupportProtocols::Filter,
        Box::new(victim_filter_tracker.clone()),
        Arc::clone(&victim_state),
    );
    let mut victim_service = NetworkService::new(
        Arc::clone(&victim_state),
        vec![victim_time_proto, victim_filter_proto],
        vec![],
        ("victim".to_owned(), "0.1.0".to_owned(), Flags::all()),
        TransportType::Tcp,
    )
    .into_p2p_service();

    let (_client_dir, client_state) = test_network_state();
    let client_session_id = Arc::new(Mutex::new(None));
    let client_session_id_handle = Arc::clone(&client_session_id);
    let client_raw_time_meta = MetaBuilder::default()
        .id(SupportProtocols::Time.protocol_id())
        .name(|_| SupportProtocols::Time.name())
        .support_versions(SupportProtocols::Time.support_versions())
        .codec(|| Box::new(RawBytesCodec))
        .service_handle(move || {
            ProtocolHandle::Callback(Box::new(RawClientHandler {
                session_id: Arc::clone(&client_session_id_handle),
            }))
        })
        .build();
    let client_filter_tracker = TrackingHandler::default();
    let client_filter_meta = CKBProtocol::new_with_support_protocol(
        SupportProtocols::Filter,
        Box::new(client_filter_tracker.clone()),
        Arc::clone(&client_state),
    )
    .build();
    let mut client_service = ServiceBuilder::default()
        .insert_protocol(client_raw_time_meta)
        .insert_protocol(client_filter_meta)
        .handshake_type(client_state.local_private_key().clone().into())
        .forever(true)
        .build(EventHandler::new(Arc::clone(&client_state)));
    let client_control = client_service.control().to_owned();

    loopback_runtime().block_on(async {
        let victim_addr = listen_loopback(&mut victim_service, &victim_state).await;

        let victim_task = tokio::spawn(async move {
            victim_service.run().await;
        });
        let client_task = tokio::spawn(async move {
            client_service.run().await;
        });

        client_control
            .dial(victim_addr, TargetProtocol::All)
            .await
            .unwrap();

        let timeout = Duration::from_secs(5);
        wait_until(
            timeout,
            || {
                victim_time_tracker.is_connected()
                    && victim_filter_tracker.is_connected()
                    && client_filter_tracker.is_connected()
                    && client_session_id.lock().unwrap().is_some()
            },
            "client failed to connect",
        )
        .await;
        let session_id = client_session_id.lock().unwrap().unwrap();
        let time_proto_id = SupportProtocols::Time.protocol_id();
        let filter_proto_id = SupportProtocols::Filter.protocol_id();

        // 1. Send a complete valid length-delimited uncompressed Time frame.
        let valid_raw_frame = Bytes::from_static(&[0, 0, 0, 3, UNCOMPRESS_FLAG, b'o', b'k']);
        client_control
            .send_message_to(session_id, time_proto_id, valid_raw_frame)
            .await
            .unwrap();

        wait_until(
            timeout,
            || victim_time_tracker.received_count() >= 1,
            "victim did not receive valid Time message",
        )
        .await;

        // 2. Send a partial/truncated frame (length prefix = 500, only 5 payload bytes)
        // and then close the Time substream, triggering `Decoder::decode_eof` with
        // leftover bytes on the victim (filtered to `UnexpectedEof` by tentacle and
        // guarded against non-`InvalidData` bans by `EventHandler::handle_protocol_error`).
        let truncated_raw_frame = Bytes::from_static(&[0, 0, 1, 244, UNCOMPRESS_FLAG, 1, 2, 3, 4]);
        client_control
            .send_message_to(session_id, time_proto_id, truncated_raw_frame)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        client_control
            .close_protocol(session_id, time_proto_id)
            .await
            .unwrap();

        // Wait for the victim's Time substream to observe EOF and close.
        wait_until(
            timeout,
            || victim_time_tracker.is_disconnected(),
            "victim Time protocol did not disconnect after mid-frame EOF",
        )
        .await;

        // 3. Send a message on the sibling Filter protocol on the same session to prove
        // the victim handled the mid-frame EOF without banning or disconnecting the peer.
        client_control
            .send_message_to(session_id, filter_proto_id, Bytes::from_static(b"alive"))
            .await
            .unwrap();
        wait_until(
            timeout,
            || victim_filter_tracker.received_count() >= 1,
            "innocent peer session was disrupted after mid-frame EOF",
        )
        .await;

        assert!(
            !has_banned_addrs(&victim_state),
            "mid-frame EOF must not ban an innocent peer"
        );
        assert!(
            !victim_state.with_peer_registry(|reg| reg.peers().is_empty()),
            "innocent peer must remain connected after mid-frame EOF on one substream"
        );
        assert_eq!(victim_time_tracker.received_count(), 1);

        victim_task.abort();
        client_task.abort();
    });
}
