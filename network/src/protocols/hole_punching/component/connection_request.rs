use std::borrow::Cow;

use ckb_logger::debug;
use ckb_systemtime::unix_time_as_millis;
use ckb_types::{packed, prelude::*};
use p2p::{
    multiaddr::{Multiaddr, Protocol},
    service::{ServiceAsyncControl, TargetSession},
    utils::extract_peer_id,
};

use crate::{
    PeerId, PeerIndex,
    protocols::{
        SupportProtocols,
        hole_punching::{
            ADDRS_COUNT_LIMIT, HOLE_PUNCHING_INTERVAL, HolePunching, MAX_HOPS,
            component::{forward_request, init_delivered, is_traversal_addr_allowed},
            elapsed_millis,
            status::{Status, StatusCode},
        },
    },
};

struct RequestContent {
    from: PeerId,
    to: PeerId,
    listen_addrs: Vec<Multiaddr>,
    route: Vec<PeerId>,
    max_hops: u8,
}

impl TryFrom<&packed::ConnectionRequestReader<'_>> for RequestContent {
    type Error = Status;

    fn try_from(value: &packed::ConnectionRequestReader<'_>) -> Result<Self, Self::Error> {
        let from = PeerId::from_bytes(value.from().raw_data().to_vec()).map_err(|_| {
            StatusCode::InvalidFromPeerId.with_context("the from peer id is invalid")
        })?;
        let to = PeerId::from_bytes(value.to().raw_data().to_vec())
            .map_err(|_| StatusCode::InvalidToPeerId.with_context("the to peer id is invalid"))?;
        let listen_addrs: Vec<Multiaddr> = value
            .listen_addrs()
            .iter()
            .map(
                |raw| match Multiaddr::try_from(raw.bytes().raw_data().to_vec()) {
                    Ok(mut addr) => {
                        if let Some(peer_id) = extract_peer_id(&addr) {
                            if peer_id != from {
                                return Err(StatusCode::InvalidListenAddrLen
                                    .with_context("peer id in listen address is invalid"));
                            }
                        } else {
                            addr.push(Protocol::P2P(Cow::Borrowed(from.as_bytes())));
                        }
                        Ok(addr)
                    }
                    Err(_) => Err(StatusCode::InvalidListenAddrLen
                        .with_context("the listen address is invalid")),
                },
            )
            .collect::<Result<Vec<_>, _>>()?;

        let route: Vec<PeerId> = value
            .route()
            .iter()
            .map(|raw| {
                PeerId::from_bytes(raw.raw_data().to_vec()).map_err(|_| {
                    StatusCode::InvalidRoute.with_context("the route peer id is invalid")
                })
            })
            .collect::<Result<Vec<_>, _>>()?;

        let max_hops: u8 = value.max_hops().into();

        Ok(Self {
            from,
            to,
            listen_addrs,
            route,
            max_hops,
        })
    }
}

pub(crate) struct ConnectionRequestProcess<'a> {
    message: packed::ConnectionRequestReader<'a>,
    protocol: &'a mut HolePunching,
    peer: PeerIndex,
    p2p_control: &'a ServiceAsyncControl,
    msg_item_id: u32,
}

impl<'a> ConnectionRequestProcess<'a> {
    pub(crate) fn new(
        message: packed::ConnectionRequestReader<'a>,
        protocol: &'a mut HolePunching,
        peer: PeerIndex,
        p2p_control: &'a ServiceAsyncControl,
        msg_item_id: u32,
    ) -> Self {
        Self {
            message,
            protocol,
            peer,
            p2p_control,
            msg_item_id,
        }
    }

    pub(crate) async fn execute(mut self) -> Status {
        let content = match RequestContent::try_from(&self.message) {
            Ok(content) => content,
            Err(status) => return status,
        };
        let authenticated_peer_id = self
            .protocol
            .network_state
            .peer_registry
            .read()
            .get_peer(self.peer)
            .and_then(|peer| extract_peer_id(&peer.connected_addr));
        let expected_session_peer_id = content.route.last().unwrap_or(&content.from);
        let relay_peer_id = match authenticated_peer_id {
            Some(peer_id) if &peer_id == expected_session_peer_id => peer_id,
            _ => {
                return StatusCode::InvalidFromPeerId
                    .with_context("the message route does not match the session peer id");
            }
        };
        if content.listen_addrs.len() > ADDRS_COUNT_LIMIT || content.listen_addrs.is_empty() {
            return StatusCode::InvalidListenAddrLen
                .with_context("the listen address count is too large or empty");
        }

        if content.max_hops > MAX_HOPS {
            return StatusCode::InvalidMaxTTL.into();
        }
        if content.route.len() > MAX_HOPS as usize {
            return StatusCode::InvalidRoute.with_context("the route length is too long");
        }
        // route.len() + max_hops is invariant under forwarding: a request
        // starts with an empty route and at most MAX_HOPS remaining hops, and
        // each forward appends one route entry while decrementing max_hops.
        // A message violating this would make a forwarder append itself and
        // exceed MAX_HOPS downstream, so the downstream peer would ban the
        // forwarder instead of the original sender.
        if content.route.len() + content.max_hops as usize > MAX_HOPS as usize {
            return StatusCode::InvalidRoute
                .with_context("the route length plus remaining hops exceeds MAX_HOPS");
        }

        let self_peer_id = self.protocol.network_state.local_peer_id().clone();
        if content.route.contains(&self_peer_id) {
            return StatusCode::Ignore.with_context("the message is passed, ignore it");
        }

        if !self
            .protocol
            .check_forward_rate_limit(&content.from, &content.to, self.msg_item_id)
        {
            debug!(
                "from: {}, to {}, item_name: {}, rate limit is reached",
                content.from, content.to, "ConnectionRequest",
            );
            return StatusCode::TooManyRequests.with_context("ConnectionRequest");
        }

        if self_peer_id == content.to {
            self.respond_delivered(
                content.from,
                &content.to,
                content.listen_addrs,
                relay_peer_id,
            )
            .await
        } else if content.max_hops == 0u8 {
            StatusCode::ReachedMaxHops.into()
        } else if content.route.len() >= MAX_HOPS as usize {
            // Unreachable after the invariant check above; keep a forwarder
            // from emitting an over-limit route if that check regresses.
            // `ReachedMaxHops` is 5xx, so an upstream honest peer is not banned.
            StatusCode::ReachedMaxHops.into()
        } else {
            self.forward_message(&self_peer_id, &content.to).await
        }
    }

    async fn respond_delivered(
        &mut self,
        from_peer_id: PeerId,
        to_peer_id: &PeerId,
        remote_listens: Vec<Multiaddr>,
        relay_peer_id: PeerId,
    ) -> Status {
        if let Some((_, t)) = self.protocol.pending_delivered.get(&from_peer_id) {
            let now = unix_time_as_millis();
            if elapsed_millis(now, *t) < HOLE_PUNCHING_INTERVAL {
                return StatusCode::Ignore
                    .with_context("a same message is already replied in a moment ago");
            }
        }
        let listen_addrs = {
            let public_addr = self.protocol.network_state.public_addrs(ADDRS_COUNT_LIMIT);
            if public_addr.len() < ADDRS_COUNT_LIMIT {
                let observed_addrs = self
                    .protocol
                    .network_state
                    .observed_addrs(ADDRS_COUNT_LIMIT - public_addr.len());
                let iter = public_addr
                    .iter()
                    .chain(observed_addrs.iter())
                    .map(Multiaddr::to_vec)
                    .map(|v| packed::Address::new_builder().bytes(v).build());
                packed::AddressVec::new_builder().extend(iter).build()
            } else {
                let iter = public_addr
                    .iter()
                    .map(Multiaddr::to_vec)
                    .map(|v| packed::Address::new_builder().bytes(v).build());
                packed::AddressVec::new_builder().extend(iter).build()
            }
        };
        if listen_addrs.is_empty() {
            return StatusCode::Ignore.with_context("local listen address is empty");
        }
        let content = init_delivered(self.message, listen_addrs);
        let new_message = packed::HolePunchingMessage::new_builder()
            .set(content)
            .build()
            .as_bytes();
        if new_message.len() > SupportProtocols::HolePunching.max_frame_length() {
            return StatusCode::Ignore.with_context("delivered message exceeds frame limit");
        }
        let proto_id = SupportProtocols::HolePunching.protocol_id();

        let global_ip_only = self.protocol.global_ip_only;
        let remote_listens: Vec<Multiaddr> = remote_listens
            .into_iter()
            .filter(|addr| is_traversal_addr_allowed(addr, global_ip_only))
            .collect();

        if remote_listens.is_empty() {
            return StatusCode::Ignore.with_context("remote listen address is empty");
        }

        // Keep the state before acknowledging, the `ConnectionSync` that follows the
        // `Delivered` response needs it. It is charged to the authenticated peer id of the
        // relay, not to its session, so the share holds across reconnects.
        let now = unix_time_as_millis();
        if !self.protocol.pending_delivered.insert(
            from_peer_id.clone(),
            relay_peer_id,
            remote_listens,
            now,
        ) {
            return StatusCode::TooManyRequests
                .with_context("the pending delivery state is full, do not acknowledge");
        }

        debug!(
            "current peer is the target peer {}, send a response back",
            to_peer_id
        );

        if let Err(error) = self
            .p2p_control
            .send_message_to(self.peer, proto_id, new_message)
            .await
        {
            self.protocol.pending_delivered.remove(&from_peer_id);
            return StatusCode::ForwardError.with_context(error);
        }

        Status::ok()
    }

    async fn forward_message(&self, self_peer_id: &PeerId, to_peer_id: &PeerId) -> Status {
        let content = forward_request(self.message, self_peer_id);
        let new_message = packed::HolePunchingMessage::new_builder()
            .set(content)
            .build()
            .as_bytes();
        if new_message.len() > SupportProtocols::HolePunching.max_frame_length() {
            return StatusCode::Ignore.with_context("forwarded request exceeds frame limit");
        }
        let proto_id = SupportProtocols::HolePunching.protocol_id();

        let target_sid = self
            .protocol
            .network_state
            .peer_registry
            .read()
            .get_key_by_peer_id(to_peer_id);

        match target_sid {
            Some(to_peer) => {
                debug!(
                    "target peer {} is found, forward the request to it",
                    to_peer_id
                );
                if let Err(error) = self
                    .p2p_control
                    .send_message_to(to_peer, proto_id, new_message)
                    .await
                {
                    StatusCode::ForwardError.with_context(error)
                } else {
                    Status::ok()
                }
            }
            None => {
                debug!(
                    "target peer {} is not found, broadcast the request to more peers",
                    to_peer_id
                );

                // Broadcast to a number of nodes equal to the square root of the total connection count using gossip.
                let sid = self.peer;
                let mut total = self
                    .protocol
                    .network_state
                    .with_peer_registry(|p| p.peers().len())
                    .isqrt();
                if let Err(error) = self
                    .p2p_control
                    .filter_broadcast(
                        TargetSession::Filter(Box::new(move |id| {
                            if id == &sid {
                                return false;
                            }
                            total = total.saturating_sub(1);
                            total != 0
                        })),
                        proto_id,
                        new_message,
                    )
                    .await
                {
                    StatusCode::BroadcastError.with_context(error)
                } else {
                    Status::ok()
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{net::Ipv4Addr, sync::Arc};

    use ckb_app_config::NetworkConfig;
    use p2p::{
        builder::ServiceBuilder,
        multiaddr::{Multiaddr, Protocol},
        secio::NoopKeyProvider,
        service::{Service, SessionType},
    };

    use crate::{
        NetworkState,
        peer_store::PeerStore,
        protocols::hole_punching::{
            HolePunching,
            status::{BAD_MESSAGE_BAN_TIME, StatusCode},
        },
    };

    use super::*;

    struct TestContext {
        _tmp_dir: tempfile::TempDir,
        // Keep the service alive so that `p2p_control`'s channel receiver stays
        // open and `send_message_to` succeeds during the test.
        _service: Service<(), NoopKeyProvider>,
        network_state: Arc<NetworkState>,
        protocol: HolePunching,
        p2p_control: ServiceAsyncControl,
        session_id: PeerIndex,
    }

    fn build_test_context(authenticated_peer: &PeerId) -> TestContext {
        build_test_context_with_public_addrs(
            authenticated_peer,
            vec!["/ip4/8.8.4.4/tcp/8115".parse().unwrap()],
        )
    }

    fn build_test_context_with_public_addrs(
        authenticated_peer: &PeerId,
        public_addresses: Vec<Multiaddr>,
    ) -> TestContext {
        let session_id = 1.into();
        let tmp_dir = tempfile::tempdir().expect("create tempdir");
        let remote_addr: Multiaddr = format!(
            "/ip4/127.0.0.1/tcp/42/p2p/{}",
            authenticated_peer.to_base58()
        )
        .parse()
        .unwrap();

        let network_state = Arc::new(
            NetworkState::from_config(NetworkConfig {
                max_peers: 4,
                max_outbound_peers: 1,
                path: tmp_dir.path().to_path_buf(),
                listen_addresses: vec!["/ip4/127.0.0.1/tcp/0".parse().unwrap()],
                public_addresses,
                ..Default::default()
            })
            .expect("init network state"),
        );
        network_state
            .peer_registry
            .write()
            .accept_peer(
                remote_addr,
                session_id,
                SessionType::Inbound,
                &mut PeerStore::default(),
            )
            .expect("accept peer");

        let protocol = HolePunching::new(Arc::clone(&network_state));
        let service = ServiceBuilder::<NoopKeyProvider>::default().build(());
        let p2p_control = service.control().clone();

        TestContext {
            _tmp_dir: tmp_dir,
            _service: service,
            network_state,
            protocol,
            p2p_control,
            session_id,
        }
    }

    fn listen_addrs_without_peer_id() -> packed::AddressVec {
        let listen_addr: Multiaddr = "/ip4/8.8.8.8/tcp/8333".parse().unwrap();
        packed::AddressVec::new_builder()
            .push(
                packed::Address::new_builder()
                    .bytes(listen_addr.to_vec())
                    .build(),
            )
            .build()
    }

    #[tokio::test]
    async fn rejects_forged_from_for_listen_address_without_peer_id() {
        let forged_from = PeerId::random();
        let authenticated_peer = PeerId::random();
        let mut context = build_test_context(&authenticated_peer);

        let request = packed::ConnectionRequest::new_builder()
            .from(forged_from.as_bytes())
            .to(context.network_state.local_peer_id().as_bytes())
            .max_hops(MAX_HOPS)
            .listen_addrs(listen_addrs_without_peer_id())
            .build();

        let status = ConnectionRequestProcess::new(
            request.as_reader(),
            &mut context.protocol,
            context.session_id,
            &context.p2p_control,
            0,
        )
        .execute()
        .await;

        assert_eq!(status.code(), StatusCode::InvalidFromPeerId);
        assert_eq!(status.should_ban(), Some(BAD_MESSAGE_BAN_TIME));
        assert!(
            !context
                .protocol
                .pending_delivered
                .contains_key(&forged_from)
        );
    }

    #[tokio::test]
    async fn rejects_forged_from_with_unauthenticated_non_empty_route() {
        let forged_from = PeerId::random();
        let authenticated_peer = PeerId::random();
        let forged_previous_hop = PeerId::random();
        let mut context = build_test_context(&authenticated_peer);

        let route = packed::BytesVec::new_builder()
            .push(forged_previous_hop.as_bytes())
            .build();
        let request = packed::ConnectionRequest::new_builder()
            .from(forged_from.as_bytes())
            .to(context.network_state.local_peer_id().as_bytes())
            .max_hops(MAX_HOPS)
            .listen_addrs(listen_addrs_without_peer_id())
            .route(route)
            .build();

        let status = ConnectionRequestProcess::new(
            request.as_reader(),
            &mut context.protocol,
            context.session_id,
            &context.p2p_control,
            0,
        )
        .execute()
        .await;

        assert_eq!(status.code(), StatusCode::InvalidFromPeerId);
        assert_eq!(status.should_ban(), Some(BAD_MESSAGE_BAN_TIME));
        assert!(
            !context
                .protocol
                .pending_delivered
                .contains_key(&forged_from)
        );
    }

    fn route_ending_with(peer: &PeerId, len: usize) -> packed::BytesVec {
        assert!(len >= 1);
        let mut route = packed::BytesVec::new_builder();
        for _ in 0..(len - 1) {
            route = route.push(PeerId::random().as_bytes());
        }
        route.push(peer.as_bytes()).build()
    }

    fn request_with_route(
        from: &PeerId,
        to: &PeerId,
        max_hops: u8,
        route: packed::BytesVec,
    ) -> packed::ConnectionRequest {
        packed::ConnectionRequest::new_builder()
            .from(from.as_bytes())
            .to(to.as_bytes())
            .max_hops(max_hops)
            .listen_addrs(listen_addrs_without_peer_id())
            .route(route)
            .build()
    }

    async fn execute_request(
        context: &mut TestContext,
        request: &packed::ConnectionRequest,
    ) -> Status {
        ConnectionRequestProcess::new(
            request.as_reader(),
            &mut context.protocol,
            context.session_id,
            &context.p2p_control,
            0,
        )
        .execute()
        .await
    }

    // A 6-entry route plus 6 remaining hops would become 7 entries after the
    // forwarder appends itself, so the downstream peer would ban the forwarder
    // with InvalidRoute(413).
    #[tokio::test]
    async fn rejects_route_plus_remaining_hops_over_max() {
        let authenticated_peer = PeerId::random();
        let mut context = build_test_context(&authenticated_peer);

        let route = route_ending_with(&authenticated_peer, MAX_HOPS as usize);
        let request = request_with_route(&authenticated_peer, &PeerId::random(), MAX_HOPS, route);

        let status = execute_request(&mut context, &request).await;

        assert_eq!(status.code(), StatusCode::InvalidRoute);
        assert_eq!(status.should_ban(), Some(BAD_MESSAGE_BAN_TIME));
    }

    // A 5-entry route plus 6 remaining hops would only exceed MAX_HOPS after
    // two forwards; reject it at the first hop instead of letting the second
    // honest forwarder be banned.
    #[tokio::test]
    async fn rejects_route_that_would_exceed_max_after_forwarding() {
        let authenticated_peer = PeerId::random();
        let mut context = build_test_context(&authenticated_peer);

        let route = route_ending_with(&authenticated_peer, MAX_HOPS as usize - 1);
        let request = request_with_route(&authenticated_peer, &PeerId::random(), MAX_HOPS, route);

        let status = execute_request(&mut context, &request).await;

        assert_eq!(status.code(), StatusCode::InvalidRoute);
        assert_eq!(status.should_ban(), Some(BAD_MESSAGE_BAN_TIME));
    }

    #[tokio::test]
    async fn accepts_route_at_max_with_no_remaining_hops() {
        let authenticated_peer = PeerId::random();
        let mut context = build_test_context(&authenticated_peer);
        let local_peer = context.network_state.local_peer_id().clone();

        let route = route_ending_with(&authenticated_peer, MAX_HOPS as usize);
        let request = request_with_route(&authenticated_peer, &local_peer, 0, route);

        let status = execute_request(&mut context, &request).await;

        assert_ne!(status.code(), StatusCode::InvalidRoute);
        assert_eq!(status.should_ban(), None);
    }

    #[tokio::test]
    async fn accepts_valid_forward_route() {
        let authenticated_peer = PeerId::random();
        let mut context = build_test_context(&authenticated_peer);

        let route = route_ending_with(&authenticated_peer, MAX_HOPS as usize - 1);
        let request = request_with_route(&authenticated_peer, &PeerId::random(), 1, route);

        let status = execute_request(&mut context, &request).await;

        assert_ne!(status.code(), StatusCode::InvalidRoute);
        assert_eq!(status.should_ban(), None);
    }

    fn listen_addr_with_ip() -> packed::AddressVec {
        let listen_addr: Multiaddr = "/ip4/8.8.8.8/tcp/8333".parse().unwrap();
        packed::AddressVec::new_builder()
            .push(
                packed::Address::new_builder()
                    .bytes(listen_addr.to_vec())
                    .build(),
            )
            .build()
    }

    // A connected peer can authenticate with a non-empty route ending in its own peer id while
    // rotating the message-controlled `from` id. Each accepted request creates a distinct
    // `pending_delivered` entry; the global bound must keep that map from growing without limit.
    #[tokio::test]
    async fn rotating_from_pending_delivered_is_globally_bounded() {
        let authenticated_peer = PeerId::random();
        let mut context = build_test_context(&authenticated_peer);

        let route = packed::BytesVec::new_builder()
            .push(authenticated_peer.as_bytes())
            .build();

        let requests = 8;
        for _ in 0..requests {
            let request = packed::ConnectionRequest::new_builder()
                .from(PeerId::random().as_bytes())
                .to(context.network_state.local_peer_id().as_bytes())
                .max_hops(MAX_HOPS - 1)
                .listen_addrs(listen_addr_with_ip())
                .route(route.clone())
                .build();

            let status = ConnectionRequestProcess::new(
                request.as_reader(),
                &mut context.protocol,
                context.session_id,
                &context.p2p_control,
                0,
            )
            .execute()
            .await;

            assert!(status.is_ok(), "request should be accepted: {status}");
        }

        // Each rotated `from` is stored, which is the state-growth vector; the map is now capped
        // so the count never exceeds the configured global entry bound.
        assert_eq!(context.protocol.pending_delivered.len(), requests);
        assert!(
            context.protocol.pending_delivered.len()
                <= crate::protocols::hole_punching::MAX_PENDING_DELIVERED_ENTRIES
        );
    }

    fn add_session(context: &TestContext, peer_id: &PeerId, session_id: PeerIndex) {
        let remote_addr: Multiaddr = format!("/ip4/127.0.0.2/tcp/42/p2p/{}", peer_id.to_base58())
            .parse()
            .unwrap();
        context
            .network_state
            .peer_registry
            .write()
            .accept_peer(
                remote_addr,
                session_id,
                SessionType::Inbound,
                &mut PeerStore::default(),
            )
            .expect("accept peer");
    }

    // Sends a request for a fresh `from` id through the session of `session_peer`, and returns
    // the `from` id with the status
    async fn request_through(
        context: &mut TestContext,
        session_peer: &PeerId,
        session_id: PeerIndex,
    ) -> (PeerId, Status) {
        request_through_with_addrs(context, session_peer, session_id, listen_addr_with_ip()).await
    }

    async fn request_through_with_addrs(
        context: &mut TestContext,
        session_peer: &PeerId,
        session_id: PeerIndex,
        listen_addrs: packed::AddressVec,
    ) -> (PeerId, Status) {
        let from = PeerId::random();
        let route = packed::BytesVec::new_builder()
            .push(session_peer.as_bytes())
            .build();
        let request = packed::ConnectionRequest::new_builder()
            .from(from.as_bytes())
            .to(context.network_state.local_peer_id().as_bytes())
            .max_hops(MAX_HOPS - 1)
            .listen_addrs(listen_addrs)
            .route(route)
            .build();
        let status = ConnectionRequestProcess::new(
            request.as_reader(),
            &mut context.protocol,
            session_id,
            &context.p2p_control,
            0,
        )
        .execute()
        .await;
        (from, status)
    }

    // A request is acknowledged with `Delivered` only when its state is kept for the
    // `ConnectionSync` that follows, a session cannot take more than its share of the store, and
    // a full store rejects the request instead of acknowledging it.
    #[tokio::test]
    async fn pending_delivered_admission_at_full_capacity() {
        let (peer_a, peer_b) = (PeerId::random(), PeerId::random());
        let mut context = build_test_context(&peer_a);
        let session_a = context.session_id;
        let session_b: PeerIndex = 2.into();
        add_session(&context, &peer_b, session_b);
        context.protocol.pending_delivered =
            crate::protocols::hole_punching::PendingDelivered::new(3, usize::MAX, 2, usize::MAX);

        let mut acknowledged = Vec::new();
        for _ in 0..2 {
            let (from, status) = request_through(&mut context, &peer_a, session_a).await;
            assert!(status.is_ok(), "request should be accepted: {status}");
            acknowledged.push(from);
        }

        // Session A used up its share
        let (from, status) = request_through(&mut context, &peer_a, session_a).await;
        assert_eq!(status.code(), StatusCode::TooManyRequests);
        assert_eq!(status.should_ban(), None);
        assert!(context.protocol.pending_delivered.get(&from).is_none());

        // Session B is still admitted
        let (from, status) = request_through(&mut context, &peer_b, session_b).await;
        assert!(status.is_ok(), "request should be accepted: {status}");
        acknowledged.push(from);

        // The store is full
        let (from, status) = request_through(&mut context, &peer_b, session_b).await;
        assert_eq!(status.code(), StatusCode::TooManyRequests);
        assert!(context.protocol.pending_delivered.get(&from).is_none());

        // Every acknowledged request can be completed by its `ConnectionSync`
        for from in &acknowledged {
            assert!(context.protocol.pending_delivered.get(from).is_some());
        }
        assert_eq!(context.protocol.pending_delivered.len(), acknowledged.len());
    }

    // A batch of valid listen addresses within `ADDRS_COUNT_LIMIT`.
    fn batch_listen_addrs() -> packed::AddressVec {
        packed::AddressVec::new_builder()
            .extend((1..=ADDRS_COUNT_LIMIT as u8).map(|octet| {
                let mut listen_addr = Multiaddr::from(Ipv4Addr::new(8, 8, 8, octet));
                listen_addr.push(Protocol::Tcp(8333));
                packed::Address::new_builder()
                    .bytes(listen_addr.to_vec())
                    .build()
            }))
            .build()
    }

    // A relay sending requests with large address batches only retains up to its byte share,
    // leaving the shared byte budget available to requests relayed by other peers.
    #[tokio::test]
    async fn pending_delivered_bytes_are_bounded_per_relay() {
        let (peer_a, peer_b) = (PeerId::random(), PeerId::random());
        let mut context = build_test_context(&peer_a);
        let session_a = context.session_id;
        let session_b: PeerIndex = 2.into();
        add_session(&context, &peer_b, session_b);
        // Each stored addr includes the appended `/p2p/<from>` (~48 bytes * 24 ≈ 1152 bytes);
        // cap each relay at 1500 bytes so one full batch fits but a second exceeds the relay share.
        let per_relay_bytes = 1500;
        context.protocol.pending_delivered = crate::protocols::hole_punching::PendingDelivered::new(
            usize::MAX,
            per_relay_bytes * 4,
            usize::MAX,
            per_relay_bytes,
        );

        let (_, status) =
            request_through_with_addrs(&mut context, &peer_a, session_a, batch_listen_addrs())
                .await;
        assert!(status.is_ok(), "request should be accepted: {status}");
        let (from, status) =
            request_through_with_addrs(&mut context, &peer_a, session_a, batch_listen_addrs())
                .await;
        assert_eq!(status.code(), StatusCode::TooManyRequests);
        assert!(context.protocol.pending_delivered.get(&from).is_none());
        assert!(context.protocol.pending_delivered.retained_bytes() <= per_relay_bytes);

        // Requests through other relays are still admitted.
        let (_, status) =
            request_through_with_addrs(&mut context, &peer_b, session_b, batch_listen_addrs())
                .await;
        assert!(status.is_ok(), "request should be accepted: {status}");
        let (_, status) = request_through(&mut context, &peer_b, session_b).await;
        assert!(status.is_ok(), "request should be accepted: {status}");
    }

    #[tokio::test]
    async fn accepts_long_tls_listen_addr_and_skips_oversized_forward() {
        let authenticated_peer = PeerId::random();
        let mut context = build_test_context(&authenticated_peer);

        // A valid DNS-length TLS/WSS listen address (>256 bytes with /p2p) must not be banned.
        let domain = format!(
            "{}.{}.{}.{}.example",
            "a".repeat(63),
            "b".repeat(63),
            "c".repeat(63),
            "d".repeat(52)
        );
        let tls_addr: Multiaddr = format!(
            "/ip4/8.8.8.8/tcp/8333/tls/{domain}/wss/p2p/{}",
            authenticated_peer.to_base58()
        )
        .parse()
        .unwrap();
        assert!(tls_addr.as_ref().len() > 256);
        let addrs = packed::AddressVec::new_builder()
            .push(
                packed::Address::new_builder()
                    .bytes(tls_addr.to_vec())
                    .build(),
            )
            .build();
        let req = packed::ConnectionRequest::new_builder()
            .from(authenticated_peer.as_bytes())
            .to(context.network_state.local_peer_id().as_bytes())
            .max_hops(MAX_HOPS)
            .listen_addrs(addrs)
            .build();
        let status = execute_request(&mut context, &req).await;
        assert_eq!(status.should_ban(), None, "{status}");

        // Forwarding a frame that would exceed HolePunching max_frame_length is ignored, not sent.
        let mut big = Multiaddr::from(Ipv4Addr::new(8, 8, 8, 8));
        big.push(Protocol::Tcp(8333));
        while big.as_ref().len() * ADDRS_COUNT_LIMIT
            <= SupportProtocols::HolePunching.max_frame_length()
        {
            big.push(Protocol::Ip4(Ipv4Addr::new(8, 8, 8, 8)));
            big.push(Protocol::Tcp(8333));
        }
        let oversized_addrs = packed::AddressVec::new_builder()
            .extend(
                (0..ADDRS_COUNT_LIMIT)
                    .map(|_| packed::Address::new_builder().bytes(big.to_vec()).build()),
            )
            .build();
        let forward_req = packed::ConnectionRequest::new_builder()
            .from(authenticated_peer.as_bytes())
            .to(PeerId::random().as_bytes())
            .max_hops(1)
            .listen_addrs(oversized_addrs)
            .build();
        let status = execute_request(&mut context, &forward_req).await;
        assert_eq!(status.code(), StatusCode::Ignore);
        assert_eq!(status.should_ban(), None);
    }

    #[tokio::test]
    async fn ignores_request_when_local_listen_addrs_empty() {
        let authenticated_peer = PeerId::random();
        let mut context = build_test_context_with_public_addrs(&authenticated_peer, Vec::new());
        let session_id = context.session_id;
        let (from, status) = request_through(&mut context, &authenticated_peer, session_id).await;
        assert_eq!(status.code(), StatusCode::Ignore);
        assert_eq!(status.should_ban(), None);
        assert!(context.protocol.pending_delivered.get(&from).is_none());
    }

    #[tokio::test]
    async fn connection_sync_consumes_pending_delivered_once() {
        let peer_a = PeerId::random();
        let mut context = build_test_context(&peer_a);
        let session_id = context.session_id;
        let (from, status) = request_through(&mut context, &peer_a, session_id).await;
        assert!(status.is_ok(), "request should be accepted: {status}");

        let sync = packed::ConnectionSync::new_builder()
            .from(from.as_bytes())
            .to(context.network_state.local_peer_id().as_bytes())
            .build();
        let item_id = packed::HolePunchingMessage::new_builder()
            .set(sync.clone())
            .build()
            .to_enum()
            .item_id();

        // When all traversal permits are busy, the pending entry must be preserved.
        let held_permits = std::sync::Arc::clone(&context.protocol.nat_traversal_permits)
            .try_acquire_many_owned(
                crate::protocols::hole_punching::MAX_CONCURRENT_NAT_TRAVERSALS as u32,
            )
            .unwrap();
        let busy = crate::protocols::hole_punching::component::ConnectionSyncProcess::new(
            sync.as_reader(),
            &mut context.protocol,
            &context.p2p_control,
            None,
            item_id,
        )
        .execute()
        .await;
        assert_eq!(busy.code(), StatusCode::TooManyRequests);
        assert!(context.protocol.pending_delivered.get(&from).is_some());
        drop(held_permits);

        // Once a permit is available, the retry succeeds and consumes the pending entry.
        context.protocol.forward_rate_limiter.keys.clear();
        let first = crate::protocols::hole_punching::component::ConnectionSyncProcess::new(
            sync.as_reader(),
            &mut context.protocol,
            &context.p2p_control,
            None,
            item_id,
        )
        .execute()
        .await;
        assert!(first.is_ok(), "{first}");
        assert!(context.protocol.pending_delivered.get(&from).is_none());

        // Replaying the same ConnectionSync after advancing past the rate-limit window is ignored.
        context.protocol.forward_rate_limiter.keys.clear();
        let replay = crate::protocols::hole_punching::component::ConnectionSyncProcess::new(
            sync.as_reader(),
            &mut context.protocol,
            &context.p2p_control,
            None,
            item_id,
        )
        .execute()
        .await;
        assert_eq!(replay.code(), StatusCode::Ignore);
    }

    fn reconnect(context: &TestContext, peer: &PeerId, old: PeerIndex, new: PeerIndex) {
        context.network_state.peer_registry.write().remove_peer(old);
        add_session(context, peer, new);
    }

    // The share is charged to the authenticated peer id of the relay, so a relay that reconnects
    // under a new session keeps its old share instead of getting a fresh one, and repeated
    // reconnects cannot fill the store and keep the requests of other relays out.
    #[tokio::test]
    async fn pending_delivered_share_is_kept_across_relay_reconnects() {
        let (peer_a, peer_b) = (PeerId::random(), PeerId::random());
        let mut context = build_test_context(&peer_a);
        let session_b: PeerIndex = 100.into();
        add_session(&context, &peer_b, session_b);
        context.protocol.pending_delivered =
            crate::protocols::hole_punching::PendingDelivered::new(4, usize::MAX, 2, usize::MAX);

        let mut session_a = context.session_id;
        let mut acknowledged = Vec::new();
        for _ in 0..2 {
            let (from, status) = request_through(&mut context, &peer_a, session_a).await;
            assert!(status.is_ok(), "request should be accepted: {status}");
            acknowledged.push(from);
        }
        for reconnect_index in 0..3 {
            let new_session = (10 + reconnect_index).into();
            reconnect(&context, &peer_a, session_a, new_session);
            session_a = new_session;
            let (from, status) = request_through(&mut context, &peer_a, session_a).await;
            assert_eq!(status.code(), StatusCode::TooManyRequests);
            assert!(context.protocol.pending_delivered.get(&from).is_none());
        }
        // The entries delivered before the reconnects are kept.
        for from in &acknowledged {
            assert!(context.protocol.pending_delivered.get(from).is_some());
        }

        let (_, status) = request_through(&mut context, &peer_b, session_b).await;
        assert!(status.is_ok(), "request should be accepted: {status}");
    }

    // The relay can disconnect and reconnect under the same peer id after `Delivered` and before
    // `ConnectionSync`. The sync is forwarded by peer id, so it reaches this node through the new
    // session, and the delivery state must still be there to start the NAT traversal.
    #[tokio::test]
    async fn connection_sync_after_relay_reconnect_starts_traversal() {
        let peer_a = PeerId::random();
        let mut context = build_test_context(&peer_a);
        let session_a = context.session_id;
        let (from, status) = request_through(&mut context, &peer_a, session_a).await;
        assert!(status.is_ok(), "request should be accepted: {status}");

        reconnect(&context, &peer_a, session_a, 10.into());

        let sync = packed::ConnectionSync::new_builder()
            .from(from.as_bytes())
            .to(context.network_state.local_peer_id().as_bytes())
            .build();
        let status = crate::protocols::hole_punching::component::ConnectionSyncProcess::new(
            sync.as_reader(),
            &mut context.protocol,
            &context.p2p_control,
            None,
            packed::HolePunchingMessage::new_builder()
                .set(sync.clone())
                .build()
                .to_enum()
                .item_id(),
        )
        .execute()
        .await;
        assert!(
            status.is_ok(),
            "the sync should start NAT traversal: {status}"
        );
    }

    fn address_vec(addrs: &[&str]) -> packed::AddressVec {
        packed::AddressVec::new_builder()
            .extend(addrs.iter().map(|addr| {
                let addr: Multiaddr = addr.parse().unwrap();
                packed::Address::new_builder().bytes(addr.to_vec()).build()
            }))
            .build()
    }

    async fn request_to_local_peer(
        context: &mut TestContext,
        from: &PeerId,
        listen_addrs: packed::AddressVec,
    ) -> Status {
        let request = packed::ConnectionRequest::new_builder()
            .from(from.as_bytes())
            .to(context.network_state.local_peer_id().as_bytes())
            .max_hops(MAX_HOPS)
            .listen_addrs(listen_addrs)
            .build();
        ConnectionRequestProcess::new(
            request.as_reader(),
            &mut context.protocol,
            context.session_id,
            &context.p2p_control,
            0,
        )
        .execute()
        .await
    }

    #[tokio::test]
    async fn ignores_unreachable_listen_addrs() {
        let from = PeerId::random();
        let mut context = build_test_context(&from);
        let listen_addrs = address_vec(&[
            "/ip4/127.0.0.1/tcp/8115",
            "/ip4/10.0.0.1/tcp/8115",
            "/ip4/169.254.169.254/tcp/80",
        ]);

        let status = request_to_local_peer(&mut context, &from, listen_addrs).await;

        assert_eq!(status.code(), StatusCode::Ignore);
        assert_eq!(status.should_ban(), None);
        assert!(!context.protocol.pending_delivered.contains_key(&from));
    }

    #[tokio::test]
    async fn keeps_reachable_listen_addrs() {
        let from = PeerId::random();
        let mut context = build_test_context(&from);
        let listen_addrs = address_vec(&["/ip4/127.0.0.1/tcp/8115", "/ip4/8.8.8.8/tcp/8115"]);

        let status = request_to_local_peer(&mut context, &from, listen_addrs).await;

        // the global address passes the filter, so the request is not ignored for an empty
        // address list (sending the reply fails here because the test service is not running)
        assert_ne!(status.code(), StatusCode::Ignore, "{status}");
    }

    #[tokio::test]
    async fn allows_local_listen_addrs_without_global_ip_only() {
        let from = PeerId::random();
        let mut context = build_test_context(&from);
        context.protocol.set_global_ip_only(false);
        let listen_addrs = address_vec(&["/ip4/127.0.0.1/tcp/8115"]);

        let status = request_to_local_peer(&mut context, &from, listen_addrs).await;

        // the address passes the filter, so the request is not ignored for an empty address list
        assert_ne!(status.code(), StatusCode::Ignore, "{status}");
    }
}
