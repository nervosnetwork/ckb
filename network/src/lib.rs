//! ckb network module
//!
//! This module is based on the Tentacle library, once again abstract the context that protocols can use,
//! and providing a unified implementation of the peer storage and registration mechanism.
//!
//! And implemented several basic protocols: identify, discovery, ping, feeler, disconnect_message
//!

mod behaviour;
/// compress module
pub mod compress;
pub mod errors;
pub mod network;
mod network_group;
mod peer;
pub mod peer_registry;
pub mod peer_store;
mod protocols;

#[cfg(not(target_family = "wasm"))]
mod proxy;
mod services;

#[cfg(test)]
mod tests;

#[cfg(all(test, feature = "simulation", not(target_family = "wasm")))]
mod simulation_test_process;

pub use crate::{
    behaviour::Behaviour,
    errors::Error,
    network::{
        DefaultExitHandler, EventHandler, ExitHandler, NetworkController, NetworkService,
        NetworkState,
    },
    peer::{Peer, PeerIdentifyInfo, SessionType},
    peer_registry::PeerRegistry,
    peer_store::Score,
    protocols::{
        BoxedCKBProtocolContext, CKBProtocol, CKBProtocolContext, CKBProtocolHandler, PeerIndex,
        identify::Flags, support_protocols::SupportProtocols,
    },
};
#[cfg(all(feature = "simulation", not(target_family = "wasm")))]
pub use p2p::service::RawSessionInfo;
#[cfg(all(feature = "simulation", not(target_family = "wasm")))]
pub use p2p::utils::socketaddr_to_multiaddr;
pub use p2p::{
    ProtocolId, SessionId, async_trait,
    builder::ServiceBuilder,
    bytes, multiaddr, runtime,
    secio::{self, PeerId, PublicKey},
    service::{
        ServiceAsyncControl, ServiceControl, SessionType as RawSessionType, TargetProtocol,
        TargetSession,
    },
    traits::ServiceProtocol,
    utils::{extract_peer_id, multiaddr_to_socketaddr},
};
pub use tokio;

/// Virtual TCP adapters for the simulated network service.
#[cfg(all(feature = "turmoil-transport", not(target_family = "wasm")))]
pub mod simulation;

fn monotonic_now() -> ckb_systemtime::Instant {
    #[cfg(all(feature = "simulation", not(target_family = "wasm")))]
    if ckb_systemtime::simulation_clock_active() {
        return tokio::time::Instant::now().into_std();
    }
    ckb_systemtime::Instant::now()
}

#[cfg(feature = "simulation")]
thread_local! {
    static SIMULATION_RNG: std::cell::RefCell<Option<rand::rngs::StdRng>> = const { std::cell::RefCell::new(None) };
}

/// Scope seeded, non-cryptographic randomness to the current simulation thread.
#[cfg(feature = "simulation")]
pub fn with_simulation_seed<T>(seed: u64, run: impl FnOnce() -> T) -> T {
    use rand::SeedableRng;
    struct Restore(Option<rand::rngs::StdRng>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SIMULATION_RNG.with_borrow_mut(|rng| *rng = self.0.take());
        }
    }
    let previous =
        SIMULATION_RNG.with_borrow_mut(|rng| rng.replace(rand::rngs::StdRng::seed_from_u64(seed)));
    let _restore = Restore(previous);
    run()
}

fn with_network_rng<T>(f: impl FnOnce(&mut dyn rand::RngCore) -> T) -> T {
    let mut f = Some(f);
    #[cfg(feature = "simulation")]
    if let Some(value) = SIMULATION_RNG
        .with_borrow_mut(|rng| rng.as_mut().map(|rng| f.take().expect("rng callback")(rng)))
    {
        return value;
    }
    f.take().expect("rng callback")(&mut rand::thread_rng())
}

fn seeded_network_rng_active() -> bool {
    #[cfg(feature = "simulation")]
    return SIMULATION_RNG.with_borrow(|rng| rng.is_some());
    #[cfg(not(feature = "simulation"))]
    false
}

fn random_index(range: std::ops::Range<usize>) -> usize {
    use rand::Rng;
    with_network_rng(|rng| rng.gen_range(range))
}

#[cfg(all(test, feature = "simulation"))]
mod simulation_rng_tests {
    use super::{random_index, with_simulation_seed};

    #[test]
    fn seeded_choices_repeat_and_nested_scope_restores_after_panic() {
        let choices = |seed| {
            with_simulation_seed(seed, || {
                (0..16).map(|_| random_index(0..1000)).collect::<Vec<_>>()
            })
        };
        assert_eq!(choices(7), choices(7));
        assert_ne!(choices(7), choices(19));
        let expected = with_simulation_seed(7, || (random_index(0..1000), random_index(0..1000)));
        let actual = with_simulation_seed(7, || {
            let first = random_index(0..1000);
            let _ =
                std::panic::catch_unwind(|| with_simulation_seed(19, || panic!("restore seed")));
            (first, random_index(0..1000))
        });
        assert_eq!(actual, expected);
    }
}

/// Protocol version used by network protocol open
pub type ProtocolVersion = String;

/// Observe listen port occupancy
pub async fn observe_listen_port_occupancy(
    _addrs: &[multiaddr::Multiaddr],
) -> Result<(), std::io::Error> {
    #[cfg(target_os = "linux")]
    {
        use p2p::utils::dns::DnsResolver;
        use std::net::{SocketAddr, TcpListener};

        for raw_addr in _addrs {
            let ip_addr: Option<SocketAddr> = match DnsResolver::new(raw_addr.clone()) {
                Some(dns) => dns.await.ok().as_ref().and_then(multiaddr_to_socketaddr),
                None => multiaddr_to_socketaddr(raw_addr),
            };

            if let Some(addr) = ip_addr
                && let Err(e) = TcpListener::bind(addr)
            {
                ckb_logger::error!(
                    "addr {} can't use on your machines by error: {}, please check",
                    raw_addr,
                    e
                );
                return Err(e);
            }
        }
    }

    Ok(())
}
