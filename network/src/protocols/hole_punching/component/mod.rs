mod connection_request;
mod connection_request_delivered;
mod connection_sync;

pub(crate) use connection_request::ConnectionRequestProcess;
pub(crate) use connection_request_delivered::ConnectionRequestDeliveredProcess;
pub(crate) use connection_sync::ConnectionSyncProcess;

use std::{
    collections::HashSet,
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use ckb_logger::debug;
use ckb_systemtime::Instant;
use ckb_types::{packed, prelude::*};
use p2p::{
    multiaddr::{Multiaddr, Protocol},
    runtime,
    utils::{TransportType, find_type, multiaddr_to_socketaddr},
};
use tokio::net::{TcpSocket, TcpStream};

use crate::{
    PeerId,
    protocols::{
        hole_punching::{MAX_HOPS, MAX_TRAVERSAL_TARGETS},
        is_allowed_remote_addr,
    },
};

/// Whether a listen address received from a remote peer may be used as a NAT traversal target.
///
/// Only plain TCP over IPv4/IPv6 is supported. The address must also pass
/// `is_allowed_remote_addr`, the rule Identify and Discovery apply to remote listen addresses:
/// it must not contain a DNS component, and when `global_ip_only` is set its IP must be
/// globally reachable (an IPv4-mapped IPv6 address is checked as the IPv4 address it maps to).
/// After a successful traversal the original multiaddr, not the extracted socket address, is
/// stored by Identify for redial, so a DNS component after the literal socket pair would let a
/// peer steer that redial into this node's local network.
pub(crate) fn is_traversal_addr_allowed(addr: &Multiaddr, global_ip_only: bool) -> bool {
    matches!(find_type(addr), TransportType::Tcp)
        && addr
            .iter()
            .any(|p| matches!(p, Protocol::Ip4(_) | Protocol::Ip6(_)))
        && multiaddr_to_socketaddr(addr).is_some()
        && is_allowed_remote_addr(addr, global_ip_only)
}

/// Filter, deduplicate by socket address, and cap NAT traversal target addresses.
pub(crate) fn select_traversal_addrs(
    addrs: Vec<Multiaddr>,
    global_ip_only: bool,
) -> Vec<Multiaddr> {
    let mut seen = HashSet::with_capacity(MAX_TRAVERSAL_TARGETS);
    addrs
        .into_iter()
        .filter(|addr| {
            is_traversal_addr_allowed(addr, global_ip_only)
                && multiaddr_to_socketaddr(addr).is_some_and(|socket| seen.insert(socket))
        })
        .take(MAX_TRAVERSAL_TARGETS)
        .collect()
}

// Attempt to establish a TCP connection with NAT traversal
//
// Why is random jitter time added in NAT traversal?
//
// 1. Prevents synchronization problems
//    - Without jitter, both parties might always send connection requests simultaneously
//    - When requests collide rather than complement each other, connection establishment fails
//
// 2. Avoids NAT filtering
//    - NAT devices often restrict or block perfectly regular connection attempts
//    - Random intervals make connection attempts appear more natural, avoiding detection
//    - Helps bypass NAT devices that might interpret regular patterns as scanning or attacks
//
// 3. Compensates for network uncertainties
//    - Real networks have inherent variations in packet delivery times
//    - System scheduling and network congestion create unpredictable delays
//    - Jitter accounts for these natural timing variations
//
// 4. Increases connection success probability
//    - Different system clocks and startup times can cause connection attempts to miss each other
//    - Random jitter expands the time window when connection attempts might overlap
//    - This "window expansion" strategy improves connection success rates
//
// 5. Breaks repetitive failure patterns
//    - If a specific timing pattern causes connection failure
//    - Using the same fixed interval would repeat the same failure
//    - Randomness helps break out of these failure modes
pub(crate) async fn try_nat_traversal(
    bind_addr: Option<SocketAddr>,
    addr: Multiaddr,
) -> Result<(TcpStream, Multiaddr), std::io::Error> {
    let net_addr = match multiaddr_to_socketaddr(&addr) {
        Some(addr) => addr,
        None => {
            debug!("Failed to convert multiaddr to socketaddr");
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
    };

    // Use a fixed interval but add a small amount of randomness
    let base_retry_interval = Duration::from_millis(200);

    // total time
    let timeout_duration = Duration::from_secs(30);
    let start_time = Instant::now();
    let mut retry_count = 0u32;
    while start_time.elapsed() < timeout_duration {
        retry_count += 1;

        // Add a small amount of random jitter (±25ms) to avoid conflicts
        // caused by continuous precise synchronization
        let jitter = Duration::from_millis(rand::random::<u64>() % 50);
        let actual_interval = if rand::random::<bool>() {
            base_retry_interval + jitter
        } else {
            base_retry_interval.saturating_sub(jitter)
        };

        let socket = create_socket(bind_addr, net_addr)?;

        match runtime::timeout(
            std::time::Duration::from_millis(200),
            socket.connect(net_addr),
        )
        .await
        {
            Ok(Ok(stream)) => {
                // try get the stored error in the underlying socket
                // if the socket is not connected, it will return an error
                if let Err(err) = check_connection(&stream) {
                    debug!("Failed to connect to NAT(base check): {}", err);
                }
                return Ok((stream, addr));
            }
            Err(err) => {
                debug!("Failed to connect to NAT(timeout): {}", err);
            }
            Ok(Err(err)) => {
                if err.kind() == std::io::ErrorKind::AddrNotAvailable {
                    return Err(err);
                }
                debug!(
                    "Failed to connect to NAT(other error): {}, {}",
                    err.kind(),
                    err
                );
            }
        }
        runtime::delay_for(actual_interval).await;
    }

    debug!("Failed to connect to NAT after {} retries", retry_count);
    Err(std::io::ErrorKind::TimedOut.into())
}

fn create_socket(
    bind_addr: Option<SocketAddr>,
    target_addr: SocketAddr,
) -> Result<TcpSocket, std::io::Error> {
    let socket = match bind_addr {
        Some(listen_addr) => match (listen_addr.ip(), target_addr.ip()) {
            (IpAddr::V4(_), IpAddr::V4(_)) => {
                let socket = TcpSocket::new_v4()?;
                socket.set_reuseaddr(true)?;
                #[cfg(all(unix, not(target_os = "solaris"), not(target_os = "illumos")))]
                socket.set_reuseport(true)?;
                socket.bind(listen_addr)?;
                socket
            }
            (IpAddr::V6(_), IpAddr::V6(_)) => {
                let socket = TcpSocket::new_v6()?;
                socket.set_reuseaddr(true)?;
                #[cfg(all(unix, not(target_os = "solaris"), not(target_os = "illumos")))]
                socket.set_reuseport(true)?;
                socket.bind(listen_addr)?;
                socket
            }
            (IpAddr::V4(_), IpAddr::V6(_)) => TcpSocket::new_v6()?,
            (IpAddr::V6(_), IpAddr::V4(_)) => TcpSocket::new_v4()?,
        },
        None => match target_addr.ip() {
            IpAddr::V4(_) => TcpSocket::new_v4()?,
            IpAddr::V6(_) => TcpSocket::new_v6()?,
        },
    };
    Ok(socket)
}

fn check_connection(stream: &TcpStream) -> Result<(), std::io::Error> {
    match stream.take_error() {
        Ok(Some(err)) => Err(err),
        Ok(None) => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) fn init_request(
    from: &PeerId,
    to: &PeerId,
    listen_addrs: packed::AddressVec,
) -> packed::ConnectionRequest {
    packed::ConnectionRequest::new_builder()
        .from(from.as_bytes())
        .to(to.as_bytes())
        .max_hops(MAX_HOPS)
        .listen_addrs(listen_addrs)
        .build()
}

pub(crate) fn forward_request(
    request: packed::ConnectionRequestReader<'_>,
    current_id: &PeerId,
) -> packed::ConnectionRequest {
    let max_hops: u8 = request.max_hops().into();
    let message = request.to_entity();
    let new_route = message
        .route()
        .as_builder()
        .push(current_id.as_bytes())
        .build();
    message
        .as_builder()
        .max_hops(max_hops.saturating_sub(1))
        .route(new_route)
        .build()
}

pub(crate) fn init_delivered(
    request: packed::ConnectionRequestReader<'_>,
    listen_addrs: packed::AddressVec,
) -> packed::ConnectionRequestDelivered {
    let route = request.route();
    let message = request.to_entity();
    let new_route = packed::BytesVec::new_builder()
        .extend(
            message
                .route()
                .into_iter()
                .take(route.len().saturating_sub(1)),
        )
        .build();
    let sync_route = packed::BytesVec::new_builder()
        .extend(
            message
                .route()
                .into_iter()
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>(),
        )
        .build();
    packed::ConnectionRequestDelivered::new_builder()
        .from(message.from())
        .to(message.to())
        .route(new_route)
        .sync_route(sync_route)
        .listen_addrs(listen_addrs)
        .build()
}

pub(crate) fn forward_delivered(
    delivered: packed::ConnectionRequestDeliveredReader<'_>,
) -> packed::ConnectionRequestDelivered {
    let route = delivered.route();
    let message = delivered.to_entity();
    let new_route = if route.is_empty() {
        packed::BytesVec::new_builder().build()
    } else {
        packed::BytesVec::new_builder()
            .extend(
                message
                    .route()
                    .into_iter()
                    .take(route.len().saturating_sub(1)),
            )
            .build()
    };
    message.as_builder().route(new_route).build()
}

pub(crate) fn init_sync(
    delivered: packed::ConnectionRequestDeliveredReader<'_>,
) -> packed::ConnectionSync {
    let sync_route = delivered.sync_route();
    let message = delivered.to_entity();
    let new_route = packed::BytesVec::new_builder()
        .extend(
            message
                .sync_route()
                .into_iter()
                .take(sync_route.len().saturating_sub(1)),
        )
        .build();
    packed::ConnectionSync::new_builder()
        .from(message.from())
        .to(message.to())
        .route(new_route)
        .build()
}

pub(crate) fn forward_sync(sync: packed::ConnectionSyncReader<'_>) -> packed::ConnectionSync {
    let route = sync.route();
    let message = sync.to_entity();
    let new_route = if route.is_empty() {
        packed::BytesVec::new_builder().build()
    } else {
        packed::BytesVec::new_builder()
            .extend(
                message
                    .route()
                    .into_iter()
                    .take(route.len().saturating_sub(1)),
            )
            .build()
    };
    message.as_builder().route(new_route).build()
}

#[cfg(test)]
mod test;
