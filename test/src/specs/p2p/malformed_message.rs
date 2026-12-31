use crate::util::log_monitor::{monitor_log_until_expected_count, monitor_log_until_expected_show};
use crate::util::mining::out_ibd_mode;
use crate::utils::{find_available_port, sleep, wait_until};
use crate::{Net, Node, Spec};
use ckb_logger::info;
use ckb_network::{SupportProtocols, bytes::Bytes};
use ckb_types::{
    packed::{GetHeaders, SyncMessage, Time},
    prelude::*,
};
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

pub struct MalformedMessage;

impl Spec for MalformedMessage {
    fn run(&self, nodes: &mut Vec<Node>) {
        info!("Run malformed message");
        info!("Connect node0");
        let node0 = &nodes[0];
        out_ibd_mode(nodes);
        let mut net = Net::new(self.name(), node0.consensus(), vec![SupportProtocols::Sync]);
        net.connect(node0);

        info!("Test node should receive GetHeaders message from node0");
        let ret = net.should_receive(node0, |data: &Bytes| {
            SyncMessage::from_slice(data)
                .map(|message| message.to_enum().item_name() == GetHeaders::NAME)
                .unwrap_or(false)
        });
        assert!(
            ret,
            "Test node should receive GetHeaders message from node0"
        );

        info!("Send malformed message to node0 twice");
        net.send(node0, SupportProtocols::Sync, vec![0, 0, 0, 0].into());
        net.send(node0, SupportProtocols::Sync, vec![0, 1, 2, 3].into());
        let rpc_client = nodes[0].rpc_client();
        let ret = wait_until(10, || rpc_client.get_peers().is_empty());
        assert!(ret, "Node0 should disconnect test node");
        let ret = wait_until(10, || {
            rpc_client
                .get_banned_addresses()
                .iter()
                .any(|ban| ban.address == "127.0.0.1/32")
        });
        assert!(ret, "Node0 should ban test node");
    }
}

pub struct MalformedMessageWithWhitelist;

impl Spec for MalformedMessageWithWhitelist {
    crate::setup!(num_nodes: 2);

    fn run(&self, nodes: &mut Vec<Node>) {
        info!("Run malformed message with whitelist");
        let node1 = nodes.pop().unwrap();
        out_ibd_mode(nodes);
        let mut node0 = nodes.pop().unwrap();
        let mut net = Net::new(self.name(), node0.consensus(), vec![SupportProtocols::Sync]);
        net.connect(&node0);

        info!("Test node should receive GetHeaders message from node0");
        let ret = net.should_receive(&node0, |data: &Bytes| {
            SyncMessage::from_slice(data)
                .map(|message| message.to_enum().item_name() == GetHeaders::NAME)
                .unwrap_or(false)
        });
        assert!(
            ret,
            "Test node should receive GetHeaders message from node0"
        );

        node0.stop();
        let p2p_port = find_available_port();
        node0.modify_app_config(|config| {
            // Avoid rebinding the old P2P port while macOS still has the previous connection in TIME_WAIT.
            config.network.listen_addresses =
                vec![format!("/ip4/127.0.0.1/tcp/{p2p_port}").parse().unwrap()];
            config.network.whitelist_peers = vec![net.p2p_address().parse().unwrap()]
        });
        node0.start();
        sleep(5);
        net.connect(&node0);

        let rpc_client = node0.rpc_client();
        let ret = wait_until(10, || rpc_client.get_peers().len() == 1);
        assert!(ret, "Node0 should connect test node");

        info!("Send malformed message to node0 twice");
        net.send(&node0, SupportProtocols::Sync, vec![0, 0, 0, 0].into());
        net.send(&node0, SupportProtocols::Sync, vec![0, 1, 2, 3].into());
        assert!(
            monitor_log_until_expected_count(&node0, 0, 10, "A malformed message from peer", 2),
            "Node0 should process both malformed messages from whitelisted test node"
        );

        node1.connect(&node0);

        let rpc_client = node0.rpc_client();
        let ret = wait_until(10, || rpc_client.get_peers().len() == 2);
        assert!(ret, "Node0 should keep connection with test node");
        assert!(
            rpc_client.get_banned_addresses().is_empty(),
            "Node0 should not ban whitelisted test node"
        );
    }
}

pub struct InboundDecodedPayloadLimit;

impl Spec for InboundDecodedPayloadLimit {
    fn run(&self, nodes: &mut Vec<Node>) {
        info!("Run inbound decoded payload limit regression");
        let node0 = &nodes[0];
        let mut net = Net::new_with_max_frame_lengths(
            self.name(),
            node0.consensus(),
            vec![SupportProtocols::Time],
            HashMap::from([(SupportProtocols::Time.protocol_id(), 4096)]),
        );
        net.connect(node0);

        let rpc_client = node0.rpc_client();
        let ret = wait_until(10, || rpc_client.get_peers().len() == 1);
        assert!(ret, "Node0 should connect test node on Time protocol");

        // 1. Send a valid Time message and confirm normal handling with an empty ban list.
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let valid_time = Time::new_builder().timestamp(now_ms).build();
        net.send(node0, SupportProtocols::Time, valid_time.as_bytes());
        assert!(
            monitor_log_until_expected_show(node0, 0, 10, "New net time offset sample").is_some(),
            "Node0 should accept valid Time message"
        );
        assert!(
            rpc_client.get_banned_addresses().is_empty(),
            "Ban list must be empty after valid Time message"
        );

        // 2. Send a 1500 B payload compressed over Time: wire frame fits Time's 1024 B
        // limit and 22x Snappy ratio bound, while exceeding Time's 1023 B decoded budget.
        let oversized_payload = Bytes::from(vec![0x5a; 1500]);
        net.send(node0, SupportProtocols::Time, oversized_payload);

        // 3. Node0 must reject at the decoded-payload limit, disconnect, and ban via ProtocolError.
        assert!(
            monitor_log_until_expected_show(node0, 0, 10, "The decoded payload limit is exceeded")
                .is_some(),
            "Node0 should log decoded payload limit rejection"
        );
        let ret = wait_until(10, || rpc_client.get_peers().is_empty());
        assert!(
            ret,
            "Node0 should disconnect peer after decoded payload limit error"
        );
        let ret = wait_until(10, || {
            rpc_client.get_banned_addresses().iter().any(|ban| {
                ban.address == "127.0.0.1/32" && ban.ban_reason.contains("ProtocolError")
            })
        });
        assert!(
            ret,
            "Node0 should ban peer via ProtocolError after decoded payload limit error"
        );
    }
}
