use super::helper::{MockProtocolContext, build_chain};
use crate::relayer::ASK_FOR_TXS_TOKEN;
use ckb_network::{CKBProtocolContext, CKBProtocolHandler, PeerIndex, SupportProtocols};
use ckb_types::{packed, prelude::*};
use std::{sync::Arc, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use turmoil::net::{TcpListener, TcpStream};

#[test]
fn relay_receives_transaction_announcement_over_simulated_tcp() {
    let (_chain, mut relayer, _) = build_chain(0);
    let context = Arc::new(MockProtocolContext::new(SupportProtocols::RelayV3));
    let protocol: Arc<dyn CKBProtocolContext + Sync> = Arc::clone(&context) as _;
    let hash = packed::Byte32::zero();
    let expected_hash = hash.clone();
    let message = packed::RelayMessage::new_builder()
        .set(
            packed::RelayTransactionHashes::new_builder()
                .tx_hashes(vec![hash])
                .build(),
        )
        .build();
    let bytes = message.as_bytes();
    let length = bytes.len();
    let expected_request = packed::RelayMessage::new_builder()
        .set(
            packed::GetRelayTransactions::new_builder()
                .tx_hashes(vec![expected_hash.clone()])
                .build(),
        )
        .build()
        .as_bytes();
    let request_length = expected_request.len();
    let mut sim = turmoil::Builder::new().rng_seed(7).build();

    sim.client("receiver", async move {
        let listener = TcpListener::bind("0.0.0.0:1234").await?;
        let (mut socket, _) = listener.accept().await?;
        let mut received = vec![0; length];
        socket.read_exact(&mut received).await?;
        let peer = PeerIndex::from(0);
        assert!(!relayer.shared().active_chain().is_initial_block_download());
        relayer
            .shared()
            .state()
            .peers()
            .sync_connected(peer, false, false, false);
        relayer
            .received(Arc::clone(&protocol), peer, received.into())
            .await;
        assert!(
            relayer
                .shared()
                .state()
                .unknown_tx_hashes()
                .get_priority(&expected_hash)
                .is_some()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        relayer.notify(protocol, ASK_FOR_TXS_TOKEN).await;
        let sent = context.take_sent_messages();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].1, peer);
        socket.write_all(&sent[0].2).await?;
        Ok(())
    });
    sim.client("sender", async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let mut socket = TcpStream::connect(("receiver", 1234)).await?;
        socket.write_all(&bytes).await?;
        let mut response = vec![0; request_length];
        socket.read_exact(&mut response).await?;
        assert_eq!(response.as_slice(), expected_request.as_ref());
        Ok(())
    });
    sim.run().unwrap();
}
