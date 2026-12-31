use crate::NetworkState;
use crate::network::async_disconnect_with_message;
use ckb_logger::{debug, error, trace, warn};
use ckb_types::{packed, prelude::*};
use futures::{
    channel::mpsc::{Receiver, Sender, channel},
    prelude::*,
};
use p2p::{
    SessionId, async_trait,
    bytes::Bytes,
    context::{ProtocolContext, ProtocolContextMutRef},
    service::TargetSession,
    traits::ServiceProtocol,
};
use std::{
    collections::{HashMap, HashSet},
    str,
    sync::Arc,
};

use ckb_systemtime::{Duration, Instant};

const SEND_PING_TOKEN: u64 = 0;
const CHECK_TIMEOUT_TOKEN: u64 = 1;
const CONTROL_CHANNEL_BUFFER_SIZE: usize = 2;

/// Ping protocol handler.
///
/// The interval means that we send ping to peers.
/// The timeout means that consider peer is timeout if during a timeout we still have not received pong from a peer
pub struct PingHandler {
    interval: Duration,
    timeout: Duration,
    connected_session_ids: HashMap<SessionId, PingStatus>,
    network_state: Arc<NetworkState>,
    control_receiver: Receiver<()>,
    next_nonce: u32,
}

impl PingHandler {
    pub fn new(
        interval: Duration,
        timeout: Duration,
        network_state: Arc<NetworkState>,
    ) -> (PingHandler, Sender<()>) {
        let (control_sender, control_receiver) = channel(CONTROL_CHANNEL_BUFFER_SIZE);
        (
            PingHandler {
                interval,
                timeout,
                connected_session_ids: Default::default(),
                network_state,
                control_receiver,
                next_nonce: 0,
            },
            control_sender,
        )
    }

    fn ping_received(&mut self, id: SessionId) {
        trace!("received ping from: {:?}", id);
        self.network_state.with_peer_registry_mut(|reg| {
            if let Some(peer) = reg.get_peer_mut(id) {
                peer.last_ping_protocol_message_received_at = Some(Instant::now());
            }
        });
    }

    fn pong_received(&mut self, id: SessionId, last_ping: Instant) {
        let now = Instant::now();
        self.network_state.with_peer_registry_mut(|reg| {
            if let Some(peer) = reg.get_peer_mut(id) {
                peer.ping_rtt = Some(now.saturating_duration_since(last_ping));
                peer.last_ping_protocol_message_received_at = Some(now);
            }
        });
    }

    async fn ping_peers(&mut self, context: &ProtocolContext) {
        if let Some((send_nonce, peers)) = prepare_ping_round(
            &mut self.connected_session_ids,
            &mut self.next_nonce,
            Instant::now(),
        ) {
            debug!("start ping peers: {:?}", peers);
            let ping_msg = PingMessage::build_ping(send_nonce);
            let proto_id = context.proto_id;
            if context
                .filter_broadcast(
                    TargetSession::Multi(Box::new(peers.into_iter())),
                    proto_id,
                    ping_msg,
                )
                .await
                .is_err()
            {
                debug!("Failed to send message");
            }
        }
    }
}

fn prepare_ping_round(
    sessions: &mut HashMap<SessionId, PingStatus>,
    next_nonce: &mut u32,
    now: Instant,
) -> Option<(u32, HashSet<SessionId>)> {
    let nonce = *next_nonce;
    let peers: HashSet<_> = sessions
        .iter_mut()
        .filter_map(|(id, status)| {
            if status.processing {
                return None;
            }
            status.processing = true;
            status.last_ping_sent_at = now;
            status.nonce = nonce;
            Some(*id)
        })
        .collect();
    if peers.is_empty() {
        return None;
    }
    *next_nonce = nonce.wrapping_add(1);
    Some((nonce, peers))
}

/// PingStatus of a peer
#[derive(Clone, Debug)]
struct PingStatus {
    /// Are we currently pinging this peer?
    processing: bool,
    /// The time we last send ping to this peer.
    last_ping_sent_at: Instant,
    nonce: u32,
}

impl PingStatus {
    fn accept_pong(&mut self, nonce: u32) -> Option<Instant> {
        if self.processing && self.nonce == nonce {
            self.processing = false;
            Some(self.last_ping_sent_at)
        } else {
            None
        }
    }

    /// Time duration since we last send ping.
    fn elapsed(&self) -> Duration {
        Instant::now().saturating_duration_since(self.last_ping_sent_at)
    }
}

#[async_trait]
impl ServiceProtocol for PingHandler {
    async fn init(&mut self, context: &mut ProtocolContext) {
        // periodicly send ping to peers
        let proto_id = context.proto_id;
        if context
            .set_service_notify(proto_id, self.interval, SEND_PING_TOKEN)
            .await
            .is_err()
        {
            warn!("Failed to start ping");
        }
        if context
            .set_service_notify(proto_id, self.timeout, CHECK_TIMEOUT_TOKEN)
            .await
            .is_err()
        {
            warn!("Failed to start ping");
        }
    }

    async fn connected(&mut self, context: ProtocolContextMutRef<'_>, version: &str) {
        let session = context.session;
        let is_registered = self.network_state.with_peer_registry_mut(|reg| {
            if let Some(peer) = reg.get_peer_mut(session.id) {
                peer.protocols.insert(context.proto_id, version.to_owned());
                true
            } else {
                false
            }
        });
        if !is_registered {
            debug!(
                "Disconnect unregistered session {:?} attempting to open ping protocol",
                session.id
            );
            let _ = context.disconnect(session.id).await;
            return;
        }
        self.connected_session_ids
            .entry(session.id)
            .or_insert_with(|| PingStatus {
                last_ping_sent_at: Instant::now(),
                processing: false,
                nonce: 0,
            });
        debug!(
            "proto id [{}] open on session [{}], address: [{}], type: [{:?}], version: {}",
            context.proto_id, session.id, session.address, session.ty, version
        );
        debug!("Connected sessions are: {:?}", self.connected_session_ids);
    }

    async fn disconnected(&mut self, context: ProtocolContextMutRef<'_>) {
        let session = context.session;
        self.connected_session_ids.remove(&session.id);
        // remove registered ping protocol
        self.network_state.with_peer_registry_mut(|reg| {
            let _ = reg.get_peer_mut(session.id).map(|peer| {
                peer.protocols.remove(&context.proto_id);
            });
        });
        debug!(
            "Proto id [{}] closed on session [{}]",
            context.proto_id, session.id
        );
    }

    async fn received(&mut self, context: ProtocolContextMutRef<'_>, data: Bytes) {
        let session = context.session;
        if !self.connected_session_ids.contains_key(&session.id)
            || self
                .network_state
                .with_peer_registry(|reg| reg.get_peer(session.id).is_none())
        {
            debug!(
                "Ignore ping message from unregistered session {:?}",
                session.id
            );
            let _ = context.disconnect(session.id).await;
            return;
        }
        match PingMessage::decode(data.as_ref()) {
            None => {
                error!("Message decode error");
                if let Err(err) =
                    async_disconnect_with_message(context.control(), session.id, "ping failed")
                        .await
                {
                    debug!("Disconnect failed {:?}, error: {:?}", session.id, err);
                }
            }
            Some(msg) => {
                match msg {
                    PingPayload::Ping(nonce) => {
                        self.ping_received(session.id);
                        if context
                            .send_message(PingMessage::build_pong(nonce))
                            .await
                            .is_err()
                        {
                            debug!("Failed to send message");
                        }
                    }
                    PingPayload::Pong(nonce) => {
                        // check pong
                        if let Some(status) = self.connected_session_ids.get_mut(&session.id)
                            && let Some(last_ping_sent_at) = status.accept_pong(nonce)
                        {
                            self.pong_received(session.id, last_ping_sent_at);
                            return;
                        }
                        // if nonce is incorrect or can't find ping info
                        if let Err(err) = async_disconnect_with_message(
                            context.control(),
                            session.id,
                            "ping failed",
                        )
                        .await
                        {
                            debug!("Disconnect failed {:?}, error: {:?}", session.id, err);
                        }
                    }
                }
            }
        }
    }

    async fn notify(&mut self, context: &mut ProtocolContext, token: u64) {
        match token {
            SEND_PING_TOKEN => self.ping_peers(context).await,
            CHECK_TIMEOUT_TOKEN => {
                let timeout = self.timeout;
                for (id, _ps) in self
                    .connected_session_ids
                    .iter()
                    .filter(|(_id, ps)| ps.processing && ps.elapsed() >= timeout)
                {
                    debug!("Ping timeout, {:?}", id);
                    if let Err(err) =
                        async_disconnect_with_message(context.control(), *id, "ping timeout").await
                    {
                        debug!("Disconnect failed {:?}, error: {:?}", id, err);
                    }
                }
            }
            _ => error!("ignore unknown ping token {token}"),
        }
    }

    async fn poll(&mut self, context: &mut ProtocolContext) -> Option<()> {
        if self.control_receiver.next().await.is_some() {
            self.ping_peers(context).await;
            Some(())
        } else {
            None
        }
    }
}

enum PingPayload {
    Ping(u32),
    Pong(u32),
}

struct PingMessage;

impl PingMessage {
    fn build_ping(nonce: u32) -> Bytes {
        let nonce_le = nonce.to_le_bytes();
        let nonce = packed::Uint32::new_builder()
            .nth0(nonce_le[0])
            .nth1(nonce_le[1])
            .nth2(nonce_le[2])
            .nth3(nonce_le[3])
            .build();
        let ping = packed::Ping::new_builder().nonce(nonce).build();
        let payload = packed::PingPayload::new_builder().set(ping).build();
        packed::PingMessage::new_builder()
            .payload(payload)
            .build()
            .as_bytes()
    }

    fn build_pong(nonce: u32) -> Bytes {
        let nonce_le = nonce.to_le_bytes();
        let nonce = packed::Uint32::new_builder()
            .nth0(nonce_le[0])
            .nth1(nonce_le[1])
            .nth2(nonce_le[2])
            .nth3(nonce_le[3])
            .build();
        let pong = packed::Pong::new_builder().nonce(nonce).build();
        let payload = packed::PingPayload::new_builder().set(pong).build();
        packed::PingMessage::new_builder()
            .payload(payload)
            .build()
            .as_bytes()
    }

    fn decode(data: &[u8]) -> Option<PingPayload> {
        let reader = packed::PingMessageReader::from_compatible_slice(data).ok()?;
        match reader.payload().to_enum() {
            packed::PingPayloadUnionReader::Ping(reader) => {
                let nonce = {
                    let mut b = [0u8; 4];
                    b.copy_from_slice(reader.nonce().raw_data());
                    u32::from_le_bytes(b)
                };
                Some(PingPayload::Ping(nonce))
            }
            packed::PingPayloadUnionReader::Pong(reader) => {
                let nonce = {
                    let mut b = [0u8; 4];
                    b.copy_from_slice(reader.nonce().raw_data());
                    u32::from_le_bytes(b)
                };
                Some(PingPayload::Pong(nonce))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_peer_waiting_for_pong_keeps_its_original_round() {
        let first_time = Instant::now();
        let second_time = first_time + Duration::from_millis(1);
        let fast = SessionId::new(1);
        let slow = SessionId::new(2);
        let idle = PingStatus {
            processing: false,
            last_ping_sent_at: first_time,
            nonce: 0,
        };
        let mut sessions = HashMap::from([(fast, idle.clone()), (slow, idle)]);
        let mut next_nonce = 0;
        let (first, peers) =
            prepare_ping_round(&mut sessions, &mut next_nonce, first_time).unwrap();
        assert_eq!(peers, HashSet::from([fast, slow]));
        assert_eq!(
            sessions.get_mut(&fast).unwrap().accept_pong(first),
            Some(first_time)
        );

        let (second, peers) =
            prepare_ping_round(&mut sessions, &mut next_nonce, second_time).unwrap();
        assert_eq!(peers, HashSet::from([fast]));
        assert_ne!(first, second);
        assert_eq!(
            sessions.get_mut(&slow).unwrap().accept_pong(first),
            Some(first_time)
        );
        assert_eq!(
            sessions.get_mut(&fast).unwrap().accept_pong(second),
            Some(second_time)
        );
    }

    #[test]
    fn consecutive_rounds_at_the_same_instant_have_distinct_nonces() {
        let now = Instant::now();
        let peer = SessionId::new(1);
        let mut sessions = HashMap::from([(
            peer,
            PingStatus {
                processing: false,
                last_ping_sent_at: now,
                nonce: 0,
            },
        )]);
        let mut next_nonce = u32::MAX;
        let (first, peers) = prepare_ping_round(&mut sessions, &mut next_nonce, now).unwrap();
        assert!(peers.contains(&peer));
        assert!(prepare_ping_round(&mut sessions, &mut next_nonce, now).is_none());
        assert_eq!(
            sessions.get_mut(&peer).unwrap().accept_pong(first),
            Some(now)
        );
        let (second, _) = prepare_ping_round(&mut sessions, &mut next_nonce, now).unwrap();
        assert_eq!((first, second), (u32::MAX, 0));
        let status = sessions.get_mut(&peer).unwrap();
        assert_eq!(status.accept_pong(first), None);
        assert_eq!(status.accept_pong(second), Some(now));
        assert_eq!(status.accept_pong(second), None);
    }
}
