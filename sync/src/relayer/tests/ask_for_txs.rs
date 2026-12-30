use super::helper::{MockProtocolContext, build_chain};
use ckb_network::{CKBProtocolContext, PeerIndex, SupportProtocols};
use ckb_types::{packed, prelude::*};
use std::{sync::Arc, time::Instant};

#[test]
fn asks_only_relay_connected_peer() {
    let (_chain, relayer, _out_point) = build_chain(0);
    let state = relayer.shared().state();
    let disconnected = PeerIndex::from(0);
    let connected = PeerIndex::from(1);
    let hash = packed::Byte32::zero();
    state
        .peers()
        .sync_connected(disconnected, false, false, false);
    state.peers().sync_connected(connected, false, false, false);
    assert!(
        state
            .add_ask_for_txs(disconnected, vec![hash.clone()])
            .is_ok()
    );
    assert!(state.add_ask_for_txs(connected, vec![hash.clone()]).is_ok());
    let before = Instant::now();
    while Instant::now() <= before {
        std::hint::spin_loop();
    }

    let context = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    // full_relay_connected_peers remains empty, as for a block-relay-only peer.
    context.set_connected_peers(vec![connected]);
    let nc: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&context) as _;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(relayer.ask_for_txs(&nc));

    let content = packed::GetRelayTransactions::new_builder()
        .tx_hashes(vec![hash])
        .build();
    let message = packed::RelayMessage::new_builder().set(content).build();
    assert_eq!(context.sent_messages_len(), 1);
    assert!(context.has_sent(
        SupportProtocols::RelayV3.protocol_id(),
        connected,
        message.as_bytes()
    ));
}
