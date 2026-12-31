use crate::Node;
use crate::utils::{TempPathBuf, find_available_port, message_name, tweaked_duration};
use ckb_app_config::NetworkConfig;
use ckb_async_runtime::{Runtime, new_global_runtime};
use ckb_chain_spec::consensus::Consensus;
use ckb_channel::{self as channel, Receiver, RecvTimeoutError, Sender, unbounded};
use ckb_logger::debug;
use ckb_network::{
    CKBProtocol, CKBProtocolContext, CKBProtocolHandler, Flags, NetworkController, NetworkService,
    NetworkState, PeerIndex, ProtocolId, SupportProtocols, async_trait, bytes::Bytes,
    extract_peer_id, network::TransportType,
};
use ckb_util::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub type NetMessage = (PeerIndex, ProtocolId, Bytes);

pub struct Net {
    p2p_port: u16,
    protocols: Vec<SupportProtocols>,
    controller: NetworkController,
    register_rx: Receiver<(String, PeerIndex, Receiver<NetMessage>)>,
    receivers: HashMap<String, (PeerIndex, Receiver<NetMessage>)>,
    // _async_runtime MUST be declared before _working_dir
    // to ensure the runtime stops and releases file handles
    // before the TempDir attempts to clean up.
    _async_runtime: Runtime,
    _working_dir: TempPathBuf,
}

impl Net {
    pub fn new(spec_name: &str, consensus: &Consensus, protocols: Vec<SupportProtocols>) -> Self {
        Self::new_with_max_frame_lengths(spec_name, consensus, protocols, HashMap::new())
    }

    pub fn new_with_max_frame_lengths(
        spec_name: &str,
        consensus: &Consensus,
        protocols: Vec<SupportProtocols>,
        max_frame_lengths: HashMap<ProtocolId, usize>,
    ) -> Self {
        assert!(
            !protocols.is_empty(),
            "Net cannot initialize with empty protocols"
        );
        let p2p_port = find_available_port();
        let working_dir = TempPathBuf::new(spec_name, "net");

        let p2p_listen = format!("/ip4/127.0.0.1/tcp/{p2p_port}").parse().unwrap();
        let network_state = Arc::new(
            NetworkState::from_config(NetworkConfig {
                listen_addresses: vec![p2p_listen],
                path: working_dir.to_path_buf(),
                max_peers: 128,
                max_outbound_peers: 128,
                discovery_local_address: true,
                ping_interval_secs: 15,
                ping_timeout_secs: 20,
                ..Default::default()
            })
            .unwrap(),
        );
        let (register_tx, register_rx) = channel::unbounded();
        let protocol_handler = DummyProtocolHandler::new(register_tx);
        let ckb_protocols = protocols
            .iter()
            .map(|protocol| {
                if let Some(&max_frame_length) = max_frame_lengths.get(&protocol.protocol_id()) {
                    let protocol_name = protocol
                        .name()
                        .strip_prefix("/ckb/")
                        .expect("SupportProtocols name starts with /ckb/")
                        .to_owned();
                    CKBProtocol::new(
                        protocol_name,
                        protocol.protocol_id(),
                        &protocol.support_versions(),
                        max_frame_length,
                        Box::new(protocol_handler.clone()),
                        Arc::clone(&network_state),
                    )
                } else {
                    CKBProtocol::new_with_support_protocol(
                        protocol.to_owned(),
                        Box::new(protocol_handler.clone()),
                        Arc::clone(&network_state),
                    )
                    .with_decoded_payload_limit(protocol.decoded_payload_limit(consensus))
                }
            })
            .collect();
        let (async_handle, _handle_recv, async_runtime) = new_global_runtime(Some(2));
        let controller = NetworkService::new(
            Arc::clone(&network_state),
            ckb_protocols,
            Vec::new(),
            (
                consensus.identify_name(),
                "0.1.0".to_string(),
                Flags::COMPATIBILITY,
            ),
            TransportType::Tcp,
        )
        .start(&async_handle)
        .unwrap();
        Self {
            p2p_port,
            protocols,
            controller,
            register_rx,
            receivers: Default::default(),
            _async_runtime: async_runtime,
            _working_dir: working_dir,
        }
    }

    pub fn p2p_listen(&self) -> String {
        format!("/ip4/127.0.0.1/tcp/{}", self.p2p_port)
    }

    pub fn p2p_address(&self) -> String {
        format!(
            "/ip4/127.0.0.1/tcp/{}/p2p/{}",
            self.p2p_port,
            self.node_id()
        )
    }

    pub fn node_id(&self) -> String {
        self.controller().node_id()
    }

    pub fn controller(&self) -> &NetworkController {
        &self.controller
    }

    pub fn connect(&mut self, node: &Node) {
        self.controller()
            .add_node(node.p2p_address().parse().unwrap());

        let mut n_protocols_connected = 0;
        while let Ok(connected) = self.register_rx.recv_timeout(Duration::from_secs(60)) {
            let (node_id, peer_index, receiver) = connected;
            n_protocols_connected += 1;
            if n_protocols_connected == 1 {
                self.receivers
                    .insert(node_id.clone(), (peer_index, receiver));
            }
            if node_id == node.node_id() && n_protocols_connected == self.protocols.len() {
                return;
            }
        }
        panic!(
            "timeout to connect to {} (connected {}/{} protocols)",
            node.p2p_address(),
            n_protocols_connected,
            self.protocols.len()
        );
    }

    pub fn connect_uncheck(&self, node: &Node) {
        self.controller()
            .add_node(node.p2p_address().parse().unwrap());
    }

    pub fn send(&self, node: &Node, protocol: SupportProtocols, data: Bytes) {
        let node_id = node.node_id();
        let protocol_id = protocol.protocol_id();
        let peer_index = self
            .receivers
            .get(&node_id)
            .map(|(peer_index, _)| *peer_index)
            .unwrap_or_else(|| panic!("not connected peer {}", node.p2p_address()));
        self.controller()
            .send_message_to(peer_index, protocol_id, data)
            .expect("Send message to p2p network failed");
    }

    pub fn receive_timeout(
        &self,
        node: &Node,
        timeout: Duration,
    ) -> Result<NetMessage, RecvTimeoutError> {
        let node_id = node.node_id();
        let (peer_index, receiver) = self
            .receivers
            .get(&node_id)
            .unwrap_or_else(|| panic!("not connected peer {}", node.p2p_address()));
        let net_message = receiver.recv_timeout(timeout)?;
        debug!(
            "Net received from peer-{}, message_name: {}",
            peer_index,
            message_name(&net_message.2)
        );
        Ok(net_message)
    }

    pub fn should_receive<Predicate>(&self, node: &Node, predicate: Predicate) -> bool
    where
        Predicate: Fn(&Bytes) -> bool,
    {
        self.should_receive_within(node, tweaked_duration(30), predicate)
    }

    pub fn should_receive_within<Predicate>(
        &self,
        node: &Node,
        timeout: Duration,
        predicate: Predicate,
    ) -> bool
    where
        Predicate: Fn(&Bytes) -> bool,
    {
        self.wait_for_message_within(node, timeout, predicate) == ReceiveOutcome::Matched
    }

    pub fn wait_for_message_within<Predicate>(
        &self,
        node: &Node,
        timeout: Duration,
        predicate: Predicate,
    ) -> ReceiveOutcome
    where
        Predicate: Fn(&Bytes) -> bool,
    {
        let node_id = node.node_id();
        let (_, receiver) = self
            .receivers
            .get(&node_id)
            .unwrap_or_else(|| panic!("not connected peer {}", node.p2p_address()));
        wait_for_message_on_receiver(receiver, &node.p2p_address(), timeout, predicate)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiveOutcome {
    Matched,
    Timeout,
    Disconnected,
}

fn wait_for_message_on_receiver<Predicate>(
    receiver: &Receiver<NetMessage>,
    peer_desc: &str,
    timeout: Duration,
    predicate: Predicate,
) -> ReceiveOutcome
where
    Predicate: Fn(&Bytes) -> bool,
{
    let deadline = Instant::now() + timeout;
    let mut seen = Vec::new();
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            debug!(
                "Net::wait_for_message_within timed out after {:?} waiting for peer {}; received {} non-matching message(s): {:?}",
                timeout,
                peer_desc,
                seen.len(),
                seen
            );
            return ReceiveOutcome::Timeout;
        };
        match receiver.recv_timeout(remaining) {
            Ok((peer_index, _, data)) => {
                debug!(
                    "Net received from peer-{}, message_name: {}",
                    peer_index,
                    message_name(&data)
                );
                if predicate(&data) {
                    return ReceiveOutcome::Matched;
                }
                seen.push(message_name(&data));
            }
            Err(RecvTimeoutError::Timeout) => {
                debug!(
                    "Net::wait_for_message_within timed out after {:?} waiting for peer {}; received {} non-matching message(s): {:?}",
                    timeout,
                    peer_desc,
                    seen.len(),
                    seen
                );
                return ReceiveOutcome::Timeout;
            }
            Err(RecvTimeoutError::Disconnected) => {
                debug!(
                    "Net::wait_for_message_within disconnected while waiting for peer {}; received {} non-matching message(s): {:?}",
                    peer_desc,
                    seen.len(),
                    seen
                );
                return ReceiveOutcome::Disconnected;
            }
        }
    }
}

pub struct DummyProtocolHandler {
    // When a new peer connects, register to notice outside controller.
    register_tx: Sender<(String, PeerIndex, Receiver<NetMessage>)>,

    // #{peer_id => receiver}
    // It is shared between multiple protocol handlers.
    senders: Arc<Mutex<HashMap<PeerIndex, Sender<NetMessage>>>>,
}

impl Clone for DummyProtocolHandler {
    fn clone(&self) -> Self {
        DummyProtocolHandler {
            register_tx: self.register_tx.clone(),
            senders: Arc::clone(&self.senders),
        }
    }
}

impl DummyProtocolHandler {
    fn new(register_tx: Sender<(String, PeerIndex, Receiver<NetMessage>)>) -> Self {
        Self {
            register_tx,
            senders: Arc::new(Mutex::new(Default::default())),
        }
    }
}

#[async_trait]
impl CKBProtocolHandler for DummyProtocolHandler {
    async fn init(&mut self, _nc: Arc<dyn CKBProtocolContext + Sync>) {}

    async fn connected(
        &mut self,
        nc: Arc<dyn CKBProtocolContext + Sync>,
        peer_index: PeerIndex,
        _version: &str,
    ) {
        let peer = nc.get_peer(peer_index).unwrap();
        let node_id = extract_peer_id(&peer.connected_addr)
            .map(|peer_id| peer_id.to_base58())
            .unwrap_or_default();
        let (sender, receiver) = unbounded();
        let mut senders = self.senders.lock();
        senders.entry(peer_index).or_insert(sender);
        let _ = self.register_tx.send((node_id, peer_index, receiver));
    }

    async fn disconnected(
        &mut self,
        _nc: Arc<dyn CKBProtocolContext + Sync>,
        peer_index: PeerIndex,
    ) {
        self.senders.lock().remove(&peer_index);
    }

    async fn received(
        &mut self,
        nc: Arc<dyn CKBProtocolContext + Sync>,
        peer_index: PeerIndex,
        data: Bytes,
    ) {
        if let Some(sender) = self.senders.lock().get(&peer_index) {
            let _ = sender.send((peer_index, nc.protocol_id(), data)).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::build_relay_tx_hashes;
    use ckb_types::packed::Byte32;

    #[test]
    fn wait_for_message_distinguishes_timeout_disconnect_and_match() {
        // 1. Disconnected sender must return Disconnected immediately, not Timeout.
        let (tx, rx) = unbounded::<NetMessage>();
        drop(tx);
        let started = Instant::now();
        let outcome = wait_for_message_on_receiver(&rx, "peer", Duration::from_secs(5), |_| true);
        assert_eq!(outcome, ReceiveOutcome::Disconnected);
        assert!(started.elapsed() < Duration::from_secs(1));

        // 2. Open channel with no matching messages returns Timeout after window elapses.
        let (_tx, rx) = unbounded::<NetMessage>();
        let started = Instant::now();
        let outcome =
            wait_for_message_on_receiver(&rx, "peer", Duration::from_millis(60), |_| true);
        assert_eq!(outcome, ReceiveOutcome::Timeout);
        assert!(started.elapsed() >= Duration::from_millis(50));

        // 3. Matching message returns Matched.
        let (tx, rx) = unbounded::<NetMessage>();
        let payload = build_relay_tx_hashes(&[Byte32::default()]);
        tx.send((PeerIndex::new(1), ProtocolId::new(1), payload.clone()))
            .unwrap();
        let outcome =
            wait_for_message_on_receiver(&rx, "peer", Duration::from_secs(1), |d| d == &payload);
        assert_eq!(outcome, ReceiveOutcome::Matched);
    }
}
