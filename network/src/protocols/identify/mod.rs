use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use ckb_logger::{debug, error, trace, warn};
use ckb_systemtime::{Duration, Instant, SharedMonoClock, SystemMonoClock};
use p2p::{
    SessionId, async_trait,
    bytes::Bytes,
    context::{ProtocolContext, ProtocolContextMutRef, SessionContext},
    multiaddr::{Multiaddr, Protocol},
    service::TargetProtocol,
    traits::ServiceProtocol,
    utils::{extract_peer_id, is_reachable, multiaddr_to_socketaddr},
};

mod protocol;

use crate::{NetworkState, PeerIdentifyInfo, SupportProtocols, peer_store::required_flags_filter};
use ckb_types::{packed, prelude::*};

use protocol::IdentifyMessage;

const MAX_RETURN_LISTEN_ADDRS: usize = 10;
const BAN_ON_NOT_SAME_NET: Duration = Duration::from_secs(5 * 60);
const CHECK_TIMEOUT_TOKEN: u64 = 100;
// Check timeout interval (seconds)
const CHECK_TIMEOUT_INTERVAL: u64 = 1;
const DEFAULT_TIMEOUT: u64 = 8;
const MAX_ADDRS: usize = 10;

fn is_identify_timeout_due(
    has_received: bool,
    connected_at: Instant,
    timeout: Duration,
    now: Instant,
) -> bool {
    !has_received && (connected_at + timeout) <= now
}

pub(super) fn is_remote_listen_addr_allowed(addr: &Multiaddr, global_ip_only: bool) -> bool {
    if let Some(socket_addr) = multiaddr_to_socketaddr(addr) {
        !global_ip_only || is_reachable(socket_addr.ip())
    } else {
        addr.iter()
            .any(|protocol| matches!(protocol, Protocol::Onion3(_)))
    }
}

/// The misbehavior to report to underlying peer storage
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub enum Misbehavior {
    /// Repeat received message
    DuplicateReceived,
    /// Timeout reached
    Timeout,
    /// Remote peer send invalid data
    InvalidData,
    /// Send too many addresses in listen addresses
    TooManyAddresses(usize),
}

/// Misbehavior report result
pub enum MisbehaveResult {
    /// Continue to run
    Continue,
    /// Disconnect this peer
    Disconnect,
}

impl MisbehaveResult {
    pub fn is_disconnect(&self) -> bool {
        matches!(self, MisbehaveResult::Disconnect)
    }
}

/// The trait to communicate with underlying peer storage
#[async_trait]
pub trait Callback: Clone + Send {
    // Register open protocol
    fn register(&self, context: &ProtocolContextMutRef, version: &str) -> bool;
    // remove registered identify protocol
    fn unregister(&self, context: &ProtocolContextMutRef);
    /// Received custom message
    async fn received_identify(
        &mut self,
        context: &mut ProtocolContextMutRef<'_>,
        identify: &[u8],
    ) -> MisbehaveResult;
    /// Get custom identify message
    fn identify(&mut self) -> &[u8];
    /// Get local listen addresses
    fn local_listen_addrs(&mut self) -> Vec<Multiaddr>;
    /// Add remote peer's listen addresses
    fn add_remote_listen_addrs(&mut self, session: &SessionContext, addrs: Vec<Multiaddr>);
    /// Add our address observed by remote peer
    fn add_observed_addr(&mut self, addr: Multiaddr, session_id: SessionId) -> MisbehaveResult;
    /// Report misbehavior
    fn misbehave(&mut self, session: &SessionContext, kind: Misbehavior) -> MisbehaveResult;
}

/// Identify protocol
pub struct IdentifyProtocol<T> {
    callback: T,
    remote_infos: HashMap<SessionId, RemoteInfo>,
    global_ip_only: bool,
    mono_clock: SharedMonoClock,
}

impl<T: Callback> IdentifyProtocol<T> {
    pub fn new(callback: T) -> IdentifyProtocol<T> {
        IdentifyProtocol {
            callback,
            remote_infos: HashMap::default(),
            global_ip_only: true,
            mono_clock: Arc::new(SystemMonoClock),
        }
    }

    /// Use `mono_clock` for identify timeout bookkeeping.
    ///
    /// Production callers should use [`Self::new`]. This constructor seam is
    /// for deterministic tests and simulation.
    #[allow(dead_code)]
    pub(crate) fn with_mono_clock(mut self, mono_clock: SharedMonoClock) -> Self {
        self.mono_clock = mono_clock;
        self
    }

    #[cfg(test)]
    pub fn global_ip_only(mut self, only: bool) -> Self {
        self.global_ip_only = only;
        self
    }

    fn check_duplicate(&mut self, context: &mut ProtocolContextMutRef) -> MisbehaveResult {
        let session = context.session;
        let info = self
            .remote_infos
            .get_mut(&session.id)
            .expect("RemoteInfo must exists");

        if info.has_received {
            self.callback
                .misbehave(&info.session, Misbehavior::DuplicateReceived)
        } else {
            info.has_received = true;
            MisbehaveResult::Continue
        }
    }

    fn process_listens(
        &mut self,
        context: &mut ProtocolContextMutRef,
        listens: Vec<Multiaddr>,
    ) -> MisbehaveResult {
        let session = context.session;
        let info = self
            .remote_infos
            .get_mut(&session.id)
            .expect("RemoteInfo must exists");

        if listens.len() > MAX_ADDRS {
            self.callback
                .misbehave(&info.session, Misbehavior::TooManyAddresses(listens.len()))
        } else {
            let global_ip_only = self.global_ip_only;
            let reachable_addrs = listens
                .into_iter()
                .filter(|addr| is_remote_listen_addr_allowed(addr, global_ip_only))
                .collect::<Vec<_>>();
            self.callback
                .add_remote_listen_addrs(session, reachable_addrs);
            MisbehaveResult::Continue
        }
    }

    fn process_observed(
        &mut self,
        context: &mut ProtocolContextMutRef,
        observed: Multiaddr,
    ) -> MisbehaveResult {
        debug!(
            "IdentifyProtocol process observed address, session: {:?}, observed: {}",
            context.session, observed,
        );

        let session = context.session;
        let info = self
            .remote_infos
            .get_mut(&session.id)
            .expect("RemoteInfo must exists");
        self.callback.add_observed_addr(observed, info.session.id);
        MisbehaveResult::Continue
    }
}

pub(crate) struct RemoteInfo {
    session: SessionContext,
    connected_at: Instant,
    timeout: Duration,
    has_received: bool,
}

impl RemoteInfo {
    fn new(session: SessionContext, timeout: Duration, connected_at: Instant) -> RemoteInfo {
        RemoteInfo {
            session,
            connected_at,
            timeout,
            has_received: false,
        }
    }
}

#[async_trait]
impl<T: Callback> ServiceProtocol for IdentifyProtocol<T> {
    async fn init(&mut self, context: &mut ProtocolContext) {
        let proto_id = context.proto_id;
        if let Err(err) = context
            .set_service_notify(
                proto_id,
                Duration::from_secs(CHECK_TIMEOUT_INTERVAL),
                CHECK_TIMEOUT_TOKEN,
            )
            .await
        {
            error!("IdentifyProtocol init error: {:?}", err)
        }
    }

    async fn connected(&mut self, context: ProtocolContextMutRef<'_>, version: &str) {
        let session = context.session;
        debug!("IdentifyProtocol connected, session: {:?}", session);
        let remote_info = RemoteInfo::new(
            session.clone(),
            Duration::from_secs(DEFAULT_TIMEOUT),
            self.mono_clock.now(),
        );
        self.remote_infos.insert(session.id, remote_info);
        let listen_addrs = if self.callback.register(&context, version) {
            Vec::new()
        } else {
            self.callback
                .local_listen_addrs()
                .iter()
                .filter(|addr| {
                    if let Some(socket_addr) = multiaddr_to_socketaddr(addr) {
                        !self.global_ip_only || is_reachable(socket_addr.ip())
                    } else {
                        // allow /onion3 address
                        addr.iter()
                            .any(|protocol| matches!(protocol, Protocol::Onion3(_)))
                    }
                })
                .take(MAX_ADDRS)
                .cloned()
                .collect()
        };

        let identify = self.callback.identify();
        let data = IdentifyMessage::new(listen_addrs, session.address.clone(), identify).encode();
        let _ = context
            .quick_send_message(data)
            .await
            .map_err(|err| error!("IdentifyProtocol quick_send_message, error: {:?}", err));
    }

    async fn disconnected(&mut self, context: ProtocolContextMutRef<'_>) {
        self.remote_infos
            .remove(&context.session.id)
            .expect("RemoteInfo must exists");
        debug!(
            "IdentifyProtocol disconnected, session: {:?}",
            context.session
        );
        self.callback.unregister(&context);
    }

    async fn received(&mut self, mut context: ProtocolContextMutRef<'_>, data: Bytes) {
        let session = context.session;
        match IdentifyMessage::decode(&data) {
            Some(message) => {
                trace!(
                    "IdentifyProtocol received, session: {:?}, listen_addrs: {:?}, observed_addr: {}",
                    context.session, message.listen_addrs, message.observed_addr
                );

                // Interrupt processing if error, avoid pollution
                if let MisbehaveResult::Disconnect = self.check_duplicate(&mut context) {
                    error!(
                        "Disconnect IdentifyProtocol session {:?} due to duplication.",
                        session
                    );
                    let _ = context.disconnect(session.id).await;
                    return;
                }
                if let MisbehaveResult::Disconnect = self
                    .callback
                    .received_identify(&mut context, message.identify)
                    .await
                {
                    error!(
                        "Disconnect IdentifyProtocol session {:?} due to invalid identify message.",
                        session,
                    );
                    let _ = context.disconnect(session.id).await;
                    return;
                }
                if let MisbehaveResult::Disconnect =
                    self.process_listens(&mut context, message.listen_addrs.clone())
                {
                    error!(
                        "Disconnect IdentifyProtocol session {:?} due to invalid listen addrs: {:?}.",
                        session, message.listen_addrs,
                    );
                    let _ = context.disconnect(session.id).await;
                    return;
                }
                if let MisbehaveResult::Disconnect =
                    self.process_observed(&mut context, message.observed_addr.clone())
                {
                    error!(
                        "Disconnect IdentifyProtocol session {:?} due to invalid observed addr: {}.",
                        session, message.observed_addr,
                    );
                    let _ = context.disconnect(session.id).await;
                }
            }
            None => {
                let info = self
                    .remote_infos
                    .get(&session.id)
                    .expect("RemoteInfo must exists");
                if self
                    .callback
                    .misbehave(&info.session, Misbehavior::InvalidData)
                    .is_disconnect()
                {
                    let _ = context.disconnect(session.id).await;
                }
            }
        }
    }

    async fn notify(&mut self, context: &mut ProtocolContext, _token: u64) {
        // Check each peer's deadline against the same clock snapshot.
        let now = self.mono_clock.now();
        for (session_id, info) in &self.remote_infos {
            if is_identify_timeout_due(info.has_received, info.connected_at, info.timeout, now) {
                let misbehave_result = self.callback.misbehave(&info.session, Misbehavior::Timeout);
                if misbehave_result.is_disconnect() {
                    let _ = context.disconnect(*session_id).await;
                }
            }
        }
    }
}

#[derive(Clone)]
pub struct IdentifyCallback {
    network_state: Arc<NetworkState>,
    identify: Identify,
}

impl IdentifyCallback {
    pub(crate) fn new(
        network_state: Arc<NetworkState>,
        name: String,
        client_version: String,
        flags: Flags,
    ) -> IdentifyCallback {
        IdentifyCallback {
            network_state,
            identify: Identify::new(name, flags, client_version),
        }
    }

    fn listen_addrs(&self) -> Vec<Multiaddr> {
        let addrs = self.network_state.public_addrs(MAX_RETURN_LISTEN_ADDRS * 2);
        addrs
            .into_iter()
            .take(MAX_RETURN_LISTEN_ADDRS)
            .collect::<Vec<_>>()
    }
}

#[async_trait]
impl Callback for IdentifyCallback {
    fn register(&self, context: &ProtocolContextMutRef, version: &str) -> bool {
        let session_id = context.session.id;
        self.network_state.with_peer_registry_mut(|reg| {
            if let Some(peer) = reg.get_peer_mut(session_id) {
                peer.protocols.insert(context.proto_id, version.to_owned());
            }
            reg.is_anchor(session_id)
        })
    }

    fn unregister(&self, context: &ProtocolContextMutRef) {
        if context.session.ty.is_outbound() {
            // Due to the filtering strategy of the peer store, if the node is
            // disconnected after a long connection is maintained for more than seven days,
            // it is possible that the node will be accidentally evicted, so it is necessary
            // to reset the last_connected_time of the node when disconnected.
            self.network_state.with_peer_store_mut(|peer_store| {
                peer_store.update_outbound_addr_last_connected_ms(context.session.address.clone());
            });
        }
    }

    fn identify(&mut self) -> &[u8] {
        self.identify.encode()
    }

    async fn received_identify(
        &mut self,
        context: &mut ProtocolContextMutRef<'_>,
        identify: &[u8],
    ) -> MisbehaveResult {
        match self.identify.verify(identify) {
            None => {
                self.network_state.ban_session(
                    &context.control().clone().into(),
                    context.session.id,
                    BAN_ON_NOT_SAME_NET,
                    "The nodes are not on the same network".to_string(),
                );
                MisbehaveResult::Disconnect
            }
            Some((flags, client_version)) => {
                let registry_client_version = |version: String| {
                    self.network_state.with_peer_registry_mut(|registry| {
                        if let Some(peer) = registry.get_peer_mut(context.session.id) {
                            peer.identify_info = Some(PeerIdentifyInfo {
                                client_version: version,
                                flags,
                            })
                        }
                    });
                };

                registry_client_version(client_version);

                let required_flags = self.network_state.required_flags;

                if context.session.ty.is_outbound() {
                    // why don't set inbound here?
                    // because inbound address can't feeler during staying connected
                    // and if set it to peer store, it will be broadcast to the entire network,
                    // but this is an unverified address

                    self.network_state.with_peer_store_mut(|peer_store| {
                        peer_store.add_outbound_addr(context.session.address.clone(), flags);
                    });

                    if self.network_state.with_peer_registry_mut(|reg| {
                        reg.change_feeler_flags(&context.session.address, flags)
                    }) {
                        let _ = context
                            .open_protocols(
                                context.session.id,
                                TargetProtocol::Single(SupportProtocols::Feeler.protocol_id()),
                            )
                            .await;
                    } else if required_flags_filter(required_flags, flags) {
                        // The remote end can support all local protocols.
                        let _ = context
                            .open_protocols(
                                context.session.id,
                                TargetProtocol::Filter(Box::new(move |id| {
                                    id != &SupportProtocols::Feeler.protocol_id()
                                })),
                            )
                            .await;
                    } else {
                        // The remote end cannot support all local protocols.
                        warn!(
                            "Session closed from IdentifyProtocol due to peer's flag not meeting the requirements"
                        );
                        return MisbehaveResult::Disconnect;
                    }
                }
                MisbehaveResult::Continue
            }
        }
    }

    /// Get local listen addresses
    fn local_listen_addrs(&mut self) -> Vec<Multiaddr> {
        let mut listens = self.listen_addrs();

        if listens.len() < MAX_RETURN_LISTEN_ADDRS {
            let observe_addrs = self
                .network_state
                .observed_addrs(MAX_RETURN_LISTEN_ADDRS - listens.len());
            listens.extend(observe_addrs);
            listens
        } else {
            listens
        }
    }

    fn add_remote_listen_addrs(&mut self, session: &SessionContext, addrs: Vec<Multiaddr>) {
        trace!(
            "IdentifyProtocol add remote listening addresses, session: {:?}, addresses : {:?}",
            session, addrs,
        );
        let flags = self.network_state.with_peer_registry_mut(|reg| {
            if let Some(peer) = reg.get_peer_mut(session.id) {
                peer.listened_addrs = addrs.clone();
                peer.identify_info
                    .as_ref()
                    .map(|a| a.flags)
                    .unwrap_or(Flags::COMPATIBILITY)
            } else {
                Flags::COMPATIBILITY
            }
        });
        self.network_state.with_peer_store_mut(|peer_store| {
            for addr in addrs {
                if let Err(err) = peer_store.add_addr(addr.clone(), flags) {
                    error!("IdentifyProtocol failed to add address to peer store, address: {}, error: {:?}", addr, err);
                }
            }
        })
    }

    fn add_observed_addr(&mut self, mut addr: Multiaddr, session_id: SessionId) -> MisbehaveResult {
        if extract_peer_id(&addr).is_none() {
            addr.push(Protocol::P2P(Cow::Borrowed(
                self.network_state.local_peer_id().as_bytes(),
            )))
        }

        self.network_state.add_observed_addr(session_id, addr);
        // NOTE: for future usage
        MisbehaveResult::Continue
    }

    fn misbehave(&mut self, session: &SessionContext, reason: Misbehavior) -> MisbehaveResult {
        error!(
            "IdentifyProtocol detects abnormal behavior, session: {:?}, reason: {:?}",
            session, reason
        );
        MisbehaveResult::Disconnect
    }
}

#[derive(Clone)]
struct Identify {
    name: String,
    encode_data: ckb_types::bytes::Bytes,
}

impl Identify {
    fn new(name: String, flags: Flags, client_version: String) -> Self {
        Identify {
            encode_data: packed::Identify::new_builder()
                .name(name.as_str())
                .flag(flags.bits())
                .client_version(client_version.as_str())
                .build()
                .as_bytes(),
            name,
        }
    }

    fn encode(&mut self) -> &[u8] {
        &self.encode_data
    }

    fn verify(&self, data: &[u8]) -> Option<(Flags, String)> {
        let reader = packed::IdentifyReader::from_slice(data).ok()?;

        let name = reader.name().as_utf8().ok()?.to_owned();
        if self.name != name {
            warn!(
                "IdentifyProtocol detects peer has different network identifiers, local network id: {}, remote network id: {}",
                self.name, name,
            );
            return None;
        }

        let flag: u64 = reader.flag().into();
        if flag == 0 {
            return None;
        }

        let raw_client_version = reader.client_version().as_utf8().ok()?.to_owned();

        Some((Flags::from_bits_truncate(flag), raw_client_version))
    }
}

bitflags::bitflags! {
    /// Node Function Identification
    #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
    pub struct Flags: u64 {
        /// Compatibility reserved
        const COMPATIBILITY = 0b1;
        /// Discovery protocol, which can provide peers data service
        const DISCOVERY = 0b10;
        /// Sync protocol can provide Block and Header download service
        const SYNC = 0b100;
        /// Relay protocol, which can provide CompactBlock and Transaction broadcast/forwarding services
        const RELAY = 0b1000;
        /// Light client protocol, which can provide Block / Transaction data and existence-proof services
        const LIGHT_CLIENT = 0b10000;
        /// Client-side block filter protocol can provide BlockFilter download service
        const BLOCK_FILTER = 0b100000;
    }
}

#[cfg(test)]
mod tests {
    use super::{is_identify_timeout_due, is_remote_listen_addr_allowed};
    use ckb_systemtime::{Duration, ManualMonoClock, MonoClock};
    use p2p::multiaddr::Multiaddr;

    #[test]
    fn test_identify_timeout_boundary_uses_manual_clock() {
        let clock = ManualMonoClock::new();
        let connected_at = clock.now();
        let timeout = Duration::from_secs(8);

        assert!(!is_identify_timeout_due(
            false,
            connected_at,
            timeout,
            clock.now(),
        ));
        clock.advance(timeout - Duration::from_nanos(1));
        assert!(!is_identify_timeout_due(
            false,
            connected_at,
            timeout,
            clock.now(),
        ));
        clock.advance(Duration::from_nanos(1));
        assert!(is_identify_timeout_due(
            false,
            connected_at,
            timeout,
            clock.now(),
        ));
        assert!(!is_identify_timeout_due(
            true,
            connected_at,
            timeout,
            clock.now(),
        ));
    }

    #[test]
    fn test_identify_rejects_dns_loopback_listen_addr() {
        let addr: Multiaddr = format!(
            "/dns4/localhost/tcp/{}/p2p/{}",
            rand::random::<u16>(),
            crate::PeerId::random().to_base58()
        )
        .parse()
        .unwrap();

        assert!(!is_remote_listen_addr_allowed(&addr, true));
        assert!(!is_remote_listen_addr_allowed(&addr, false));
    }

    #[test]
    fn test_identify_remote_listen_addr_allows_socket_addrs_by_policy() {
        let global_addr: Multiaddr = format!(
            "/ip4/8.8.8.8/tcp/{}/p2p/{}",
            rand::random::<u16>(),
            crate::PeerId::random().to_base58()
        )
        .parse()
        .unwrap();
        let loopback_addr: Multiaddr = format!(
            "/ip4/127.0.0.1/tcp/{}/p2p/{}",
            rand::random::<u16>(),
            crate::PeerId::random().to_base58()
        )
        .parse()
        .unwrap();

        assert!(is_remote_listen_addr_allowed(&global_addr, true));
        assert!(!is_remote_listen_addr_allowed(&loopback_addr, true));
        assert!(is_remote_listen_addr_allowed(&loopback_addr, false));
    }

    #[test]
    fn test_identify_remote_listen_addr_allows_onion3() {
        let onion_addr: Multiaddr =
            "/onion3/vww6ybal4bd7szmgncyruucpgfkqahzddi37ktceo3ah7ngmcopnpyyd:1234"
                .parse()
                .unwrap();

        assert!(is_remote_listen_addr_allowed(&onion_addr, true));
        assert!(is_remote_listen_addr_allowed(&onion_addr, false));
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod clock_integration_tests {
    use super::{Callback, IdentifyProtocol, MisbehaveResult, Misbehavior};
    use ckb_systemtime::{Duration, Instant, ManualMonoClock, MonoClock};
    use p2p::{
        SessionId, async_trait,
        builder::{MetaBuilder, ServiceBuilder},
        context::{ProtocolContextMutRef, SessionContext},
        multiaddr::Multiaddr,
        secio::NoopKeyProvider,
        service::{ProtocolHandle, TargetProtocol},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };

    struct CountingClock {
        clock: ManualMonoClock,
        reads: Arc<AtomicUsize>,
    }

    impl MonoClock for CountingClock {
        fn now(&self) -> Instant {
            let now = self.clock.now();
            self.reads.fetch_add(1, Ordering::SeqCst);
            now
        }
    }

    #[derive(Clone)]
    struct TestCallback {
        connected: mpsc::Sender<()>,
        timed_out: mpsc::Sender<()>,
    }

    #[async_trait]
    impl Callback for TestCallback {
        fn register(&self, _: &ProtocolContextMutRef, _: &str) -> bool {
            self.connected.send(()).unwrap();
            true
        }
        fn unregister(&self, _: &ProtocolContextMutRef) {}
        async fn received_identify(
            &mut self,
            _: &mut ProtocolContextMutRef<'_>,
            _: &[u8],
        ) -> MisbehaveResult {
            MisbehaveResult::Continue
        }
        fn identify(&mut self) -> &[u8] {
            &[]
        }
        fn local_listen_addrs(&mut self) -> Vec<Multiaddr> {
            Vec::new()
        }
        fn add_remote_listen_addrs(&mut self, _: &SessionContext, _: Vec<Multiaddr>) {}
        fn add_observed_addr(&mut self, _: Multiaddr, _: SessionId) -> MisbehaveResult {
            MisbehaveResult::Continue
        }
        fn misbehave(&mut self, _: &SessionContext, kind: Misbehavior) -> MisbehaveResult {
            if matches!(kind, Misbehavior::Timeout) {
                self.timed_out.send(()).unwrap();
            }
            MisbehaveResult::Continue
        }
    }

    #[test]
    fn identify_connected_and_notify_use_injected_clock() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let clock = ManualMonoClock::new();
            let reads = Arc::new(AtomicUsize::new(0));
            clock.advance(Duration::from_secs(100));
            let (connected_tx, connected_rx) = mpsc::channel();
            let (timeout_tx, timeout_rx) = mpsc::channel();
            let callback = TestCallback {
                connected: connected_tx,
                timed_out: timeout_tx,
            };
            let meta = MetaBuilder::new()
                .service_handle(|| {
                    ProtocolHandle::Callback(Box::new(
                        IdentifyProtocol::new(callback).with_mono_clock(Arc::new(CountingClock {
                            clock: clock.clone(),
                            reads: Arc::clone(&reads),
                        })),
                    ))
                })
                .build();
            let mut server = ServiceBuilder::<NoopKeyProvider>::default()
                .insert_protocol(meta)
                .forever(true)
                .build(());
            let addr = server
                .listen("/ip4/127.0.0.1/tcp/0".parse().unwrap())
                .await
                .unwrap();
            let server_task = tokio::spawn(async move { server.run().await });
            let mut client = ServiceBuilder::<NoopKeyProvider>::default()
                .insert_protocol(MetaBuilder::new().build())
                .forever(true)
                .build(());
            client
                .control()
                .dial(addr, TargetProtocol::All)
                .await
                .unwrap();
            let client_task = tokio::spawn(async move { client.run().await });

            tokio::time::timeout(Duration::from_secs(10), async {
                while connected_rx.try_recv().is_err() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("identify protocol did not connect");
            let previous_reads = reads.load(Ordering::SeqCst);
            clock.advance(Duration::from_secs(8) - Duration::from_nanos(1));
            // A read can be in flight when the clock advances. Waiting for three
            // subsequent reads ensures a notify at the new time has completed:
            // protocol callbacks run serially, so the next read follows it.
            tokio::time::timeout(Duration::from_secs(10), async {
                while reads.load(Ordering::SeqCst) - previous_reads < 3 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("identify notify did not run");
            assert!(timeout_rx.try_recv().is_err());
            clock.advance(Duration::from_nanos(1));
            tokio::time::timeout(Duration::from_secs(5), async {
                while timeout_rx.try_recv().is_err() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("identify timeout was not reported");
            server_task.abort();
            client_task.abort();
        });
    }
}
