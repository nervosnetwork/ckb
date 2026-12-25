use super::{insert_block, start_chain};
use crate::{
    Status, Synchronizer,
    synchronizer::{GetBlocksProcess, GetHeadersProcess},
};
use ckb_app_config::NetworkConfig;
use ckb_chain_spec::consensus::{Consensus, ConsensusBuilder};
use ckb_network::{
    BoxedCKBProtocolContext, CKBProtocol, CKBProtocolHandler, EventHandler, NetworkState,
    PeerIndex, ServiceBuilder, ServiceControl, SupportProtocols, TargetProtocol, async_trait,
    bytes::Bytes, multiaddr::Multiaddr,
};
use ckb_store::ChainStore;
use ckb_types::{packed, prelude::*};
use std::{
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(20);

struct Source {
    sync: Synchronizer,
    requests: mpsc::Sender<Vec<packed::Byte32>>,
    disconnect_on_request: bool,
}

#[async_trait]
impl CKBProtocolHandler for Source {
    async fn init(&mut self, _: BoxedCKBProtocolContext) {}

    async fn received(&mut self, nc: BoxedCKBProtocolContext, peer: PeerIndex, bytes: Bytes) {
        match packed::SyncMessageReader::from_slice(&bytes)
            .unwrap()
            .to_enum()
        {
            packed::SyncMessageUnionReader::GetHeaders(request) => {
                assert_eq!(
                    GetHeadersProcess::new(request, &self.sync, peer, &nc).execute(),
                    Status::ok()
                );
            }
            packed::SyncMessageUnionReader::GetBlocks(request) => {
                let hashes = request
                    .block_hashes()
                    .iter()
                    .map(|hash| hash.to_entity())
                    .collect();
                if self.disconnect_on_request {
                    nc.async_disconnect(peer, "primary offline").await.unwrap();
                } else {
                    assert_eq!(
                        GetBlocksProcess::new(request, &self.sync, peer, &nc).execute(),
                        Status::ok()
                    );
                }
                self.requests.send(hashes).unwrap();
            }
            _ => {}
        }
    }
}

struct Endpoint {
    addr: Multiaddr,
    control: ServiceControl,
}

impl Endpoint {
    fn start(
        rt: &tokio::runtime::Runtime,
        path: std::path::PathBuf,
        handler: Box<dyn CKBProtocolHandler>,
    ) -> Self {
        let state = Arc::new(
            NetworkState::from_config(NetworkConfig {
                max_peers: 8,
                max_outbound_peers: 4,
                path,
                ..Default::default()
            })
            .unwrap(),
        );
        let protocol = CKBProtocol::new_with_support_protocol(
            SupportProtocols::Sync,
            handler,
            Arc::clone(&state),
        );
        let peer_id = state.local_peer_id().clone();
        let mut service = ServiceBuilder::default()
            .insert_protocol(protocol.build())
            .handshake_type(state.local_private_key().clone().into())
            .forever(true)
            .build(EventHandler::new(state));
        let control = service.control().clone().into();
        let mut addr = rt
            .block_on(service.listen("/ip4/127.0.0.1/tcp/0".parse().unwrap()))
            .unwrap();
        addr.push(ckb_network::multiaddr::Protocol::P2P(
            peer_id.into_bytes().into(),
        ));
        rt.spawn(async move { service.run().await });
        Self { addr, control }
    }

    fn dial(&self, remote: &Self) {
        self.control
            .dial(
                remote.addr.clone(),
                TargetProtocol::Single(SupportProtocols::Sync.protocol_id()),
            )
            .unwrap();
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        let _ = self.control.shutdown();
    }
}

#[test]
fn late_backup_receives_getblocks_over_loopback() {
    let _clock_lock = crate::tests::SYNC_TEST_CLOCK.lock();
    let genesis = Consensus::default()
        .genesis_block()
        .as_advanced_builder()
        .timestamp(ckb_systemtime::unix_time_as_millis().saturating_sub(1_000))
        .build();
    let consensus = ConsensusBuilder::default().genesis_block(genesis).build();
    let (_chain, client_store, client) = start_chain(Some(consensus.clone()));
    let (chain_a, store_a, sync_a) = start_chain(Some(consensus.clone()));
    let (chain_b, store_b, sync_b) = start_chain(Some(consensus));
    for height in 1..=3 {
        insert_block(chain_a.chain_controller(), &store_a, height.into(), height);
        insert_block(chain_b.chain_controller(), &store_b, height.into(), height);
    }
    let expected: Vec<_> = (1..=3)
        .map(|n| store_b.store().get_block_hash(n).unwrap())
        .collect();
    assert_eq!(store_a.snapshot().tip_hash(), store_b.snapshot().tip_hash());
    // Keep peer stores alive until the runtime has stopped all service tasks.
    let network_dir = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let client_state = Arc::clone(client.shared());
    let client = Endpoint::start(&rt, network_dir.path().join("client"), Box::new(client));
    let (tx, primary_requests) = mpsc::channel();
    let primary = Endpoint::start(
        &rt,
        network_dir.path().join("primary"),
        Box::new(Source {
            sync: sync_a,
            requests: tx,
            disconnect_on_request: true,
        }),
    );
    client.dial(&primary);
    assert_eq!(primary_requests.recv_timeout(TIMEOUT).unwrap(), expected);
    let deadline = Instant::now() + TIMEOUT;
    while !client_state.state().peers().state.is_empty() {
        assert!(Instant::now() < deadline, "primary still connected");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(client_store.snapshot().tip_number(), 0);

    let (tx, backup_requests) = mpsc::channel();
    let backup = Endpoint::start(
        &rt,
        network_dir.path().join("backup"),
        Box::new(Source {
            sync: sync_b,
            requests: tx,
            disconnect_on_request: false,
        }),
    );
    backup.dial(&client);
    assert_eq!(backup_requests.recv_timeout(TIMEOUT).unwrap(), expected);
    let deadline = Instant::now() + TIMEOUT;
    while client_store.snapshot().tip_hash() != store_b.snapshot().tip_hash() {
        assert!(
            Instant::now() < deadline,
            "follower did not reach backup tip"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}
