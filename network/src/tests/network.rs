use super::random_addr;
use crate::{
    NetworkState, RawSessionType, ServiceBuilder, SupportProtocols, secio::NoopKeyProvider,
};
use ckb_app_config::NetworkConfig;
use std::io::ErrorKind;

#[test]
fn broken_pipe_allows_reconnect_but_invalid_data_still_bans() {
    let dir = tempfile::tempdir().unwrap();
    let state = NetworkState::from_config(NetworkConfig {
        path: dir.path().to_owned(),
        max_peers: 1,
        ..Default::default()
    })
    .unwrap();
    let service = ServiceBuilder::<NoopKeyProvider>::default().build(());
    let control = service.control().clone().into();
    let proto = SupportProtocols::Sync.protocol_id();
    let addr = random_addr();
    let connect = |id| {
        let mut store = state.peer_store.lock();
        state.peer_registry.write().accept_peer(
            addr.clone(),
            id,
            RawSessionType::Inbound,
            &mut store,
        )
    };

    let first = 1.into();
    connect(first).unwrap();
    state.handle_protocol_error(&control, first, proto, ErrorKind::BrokenPipe.into());
    assert!(!state.peer_store.lock().is_addr_banned(&addr));

    // Simulate SessionClose before the peer reconnects.
    state.peer_registry.write().remove_peer(first);
    let second = 2.into();
    connect(second).expect("a broken pipe must not prevent reconnection");
    state.handle_protocol_error(&control, second, proto, ErrorKind::InvalidData.into());
    assert!(state.peer_store.lock().is_addr_banned(&addr));
}
