//! Turmoil TCP adapters for the real Tentacle service.
//!
//! The caller owns the listener and dial receiver, and must continue polling both
//! until shutdown. A rejected or failed dial releases the network dial state.
use std::{future::Future, io, sync::Arc};

use crate::{
    NetworkState, RawSessionInfo, ServiceAsyncControl, TargetProtocol, multiaddr::Multiaddr,
    multiaddr_to_socketaddr, socketaddr_to_multiaddr,
};
use tokio::sync::mpsc;
use turmoil::net::{TcpListener, TcpStream};

/// Seed a simulated source with a known outbound address for Discovery.
pub fn seed_discovery_address(state: &NetworkState, address: Multiaddr, flags: crate::Flags) {
    state.with_peer_store_mut(|store| store.add_outbound_addr(address, flags));
}

/// Route the node's outgoing peer-service decisions to a simulated host.
pub fn dial_requests(state: &NetworkState) -> mpsc::UnboundedReceiver<(Multiaddr, TargetProtocol)> {
    let (sender, receiver) = mpsc::unbounded_channel();
    state.set_simulation_dialer(move |addr, target| {
        sender.send((addr, target)).map_err(|err| err.to_string())
    });
    receiver
}

/// Connect an outbound request using Turmoil TCP and hand it to Tentacle.
pub fn dial<'a>(
    state: &Arc<NetworkState>,
    control: &'a ServiceAsyncControl,
    addr: Multiaddr,
    target: TargetProtocol,
) -> impl Future<Output = io::Result<()>> + 'a {
    struct PendingDial {
        state: Arc<NetworkState>,
        addr: Multiaddr,
        armed: bool,
    }
    impl Drop for PendingDial {
        fn drop(&mut self) {
            if self.armed {
                self.state.simulation_dial_failed(&self.addr);
            }
        }
    }
    let mut pending = PendingDial {
        state: Arc::clone(state),
        addr,
        armed: true,
    };
    async move {
        let result = async {
            let socket_addr = multiaddr_to_socketaddr(&pending.addr).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "expected TCP socket address")
            })?;
            let socket = TcpStream::connect(socket_addr).await?;
            control
                .raw_session(
                    socket,
                    pending.addr.clone(),
                    RawSessionInfo::outbound(target),
                )
                .await
                .map_err(io::Error::other)
        }
        .await;
        pending.armed = result.is_err();
        drop(pending);
        result
    }
}

/// Accept one Turmoil TCP connection and hand it to Tentacle.
pub async fn accept(listener: &TcpListener, control: &ServiceAsyncControl) -> io::Result<()> {
    let (socket, _) = listener.accept().await?;
    let remote = socketaddr_to_multiaddr(socket.peer_addr()?);
    let local = socketaddr_to_multiaddr(socket.local_addr()?);
    control
        .raw_session(socket, remote, RawSessionInfo::inbound(local))
        .await
        .map_err(io::Error::other)
}
