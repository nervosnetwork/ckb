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
    requests: mpsc::Sender<(PeerIndex, Vec<packed::Byte32>)>,
    disconnect_on_request: Option<mpsc::Sender<()>>,
}

#[async_trait]
impl CKBProtocolHandler for Source {
    async fn init(&mut self, _: BoxedCKBProtocolContext) {}

    async fn disconnected(&mut self, _: BoxedCKBProtocolContext, _: PeerIndex) {
        if let Some(done) = self.disconnect_on_request.take() {
            done.send(()).unwrap();
        }
    }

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
                if self.disconnect_on_request.is_some() {
                    nc.async_disconnect(peer, "primary offline").await.unwrap();
                } else {
                    assert_eq!(
                        GetBlocksProcess::new(request, &self.sync, peer, &nc).execute(),
                        Status::ok()
                    );
                }
                self.requests.send((peer, hashes)).unwrap();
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
    check_recovery(Recovery::Backup);
}

#[test]
fn reconnecting_same_tip_peer_resumes_block_downloads() {
    check_recovery(Recovery::Reconnect);
}

enum Recovery {
    Backup,
    Reconnect,
}

fn check_recovery(recovery: Recovery) {
    let _clock_lock = crate::tests::SYNC_TEST_CLOCK.lock();
    let genesis = Consensus::default()
        .genesis_block()
        .as_advanced_builder()
        .timestamp(ckb_systemtime::unix_time_as_millis().saturating_sub(1_000))
        .build();
    let consensus = ConsensusBuilder::default().genesis_block(genesis).build();
    let (_chain, client_store, client) = start_chain(Some(consensus.clone()));
    let start_source = || {
        let (chain, store, sync) = start_chain(Some(consensus.clone()));
        for height in 1..=3 {
            insert_block(chain.chain_controller(), &store, height.into(), height);
        }
        (chain, store, sync)
    };
    let (_primary_chain, primary_store, primary_sync) = start_source();
    let expected: Vec<_> = (1..=3)
        .map(|n| primary_store.store().get_block_hash(n).unwrap())
        .collect();
    let tip = primary_store.snapshot().tip_hash();
    let backup = matches!(recovery, Recovery::Backup).then(start_source);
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
    let (done, disconnected) = mpsc::channel();
    let primary = Endpoint::start(
        &rt,
        network_dir.path().join("primary"),
        Box::new(Source {
            sync: primary_sync,
            requests: tx,
            disconnect_on_request: Some(done),
        }),
    );
    client.dial(&primary);
    let (first_session, hashes) = primary_requests.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(hashes, expected);
    disconnected.recv_timeout(TIMEOUT).unwrap();
    let deadline = Instant::now() + TIMEOUT;
    while !client_state.state().peers().state.is_empty() {
        assert!(Instant::now() < deadline, "primary still connected");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(client_store.snapshot().tip_number(), 0);

    let backup_endpoint;
    if let Some((_, ref store, sync)) = backup {
        assert_eq!(tip, store.snapshot().tip_hash());
        let (tx, backup_requests) = mpsc::channel();
        backup_endpoint = Endpoint::start(
            &rt,
            network_dir.path().join("backup"),
            Box::new(Source {
                sync,
                requests: tx,
                disconnect_on_request: None,
            }),
        );
        backup_endpoint.dial(&client);
        assert_eq!(backup_requests.recv_timeout(TIMEOUT).unwrap().1, expected);
    } else {
        // Reuse the same network identity and chain across the two sessions.
        client.dial(&primary);
        let (session, hashes) = primary_requests
            .recv_timeout(TIMEOUT)
            .expect("missing GetBlocks after reconnect");
        assert_ne!(session, first_session);
        assert_eq!(hashes, expected);
    }
    let deadline = Instant::now() + TIMEOUT;
    while client_store.snapshot().tip_hash() != tip {
        assert!(
            Instant::now() < deadline,
            "follower did not reach source tip"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}
