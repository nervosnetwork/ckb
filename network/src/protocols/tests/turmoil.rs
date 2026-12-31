use crate::{
    CKBProtocol, CKBProtocolContext, CKBProtocolHandler, NetworkState, PeerIndex, SupportProtocols,
    network::EventHandler,
};
use ckb_app_config::NetworkConfig;
use p2p::{
    async_trait,
    builder::ServiceBuilder,
    bytes::Bytes,
    service::{RawSessionInfo, TargetProtocol},
};
use std::{
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

struct RecordingStream {
    stream: turmoil::net::TcpStream,
    written: Arc<Mutex<Vec<u8>>>,
}

impl tokio::io::AsyncRead for RecordingStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for RecordingStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match Pin::new(&mut self.stream).poll_write(cx, bytes) {
            Poll::Ready(Ok(count)) => {
                self.written
                    .lock()
                    .unwrap()
                    .extend_from_slice(&bytes[..count]);
                Poll::Ready(Ok(count))
            }
            other => other,
        }
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        match Pin::new(&mut self.stream).poll_write_vectored(cx, bufs) {
            Poll::Ready(Ok(count)) => {
                let mut remaining = count;
                let mut written = self.written.lock().unwrap();
                for buf in bufs {
                    let len = remaining.min(buf.len());
                    written.extend_from_slice(&buf[..len]);
                    remaining -= len;
                    if remaining == 0 {
                        break;
                    }
                }
                Poll::Ready(Ok(count))
            }
            other => other,
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

struct Probe {
    events: tokio::sync::mpsc::UnboundedSender<&'static str>,
    connected: Arc<AtomicUsize>,
    disconnected: Arc<AtomicUsize>,
    peer: Arc<Mutex<Option<PeerIndex>>>,
}

#[async_trait]
impl CKBProtocolHandler for Probe {
    async fn init(&mut self, context: Arc<dyn CKBProtocolContext + Sync>) {
        context
            .set_notify(Duration::from_millis(100), 42)
            .await
            .unwrap();
    }

    async fn connected(
        &mut self,
        context: Arc<dyn CKBProtocolContext + Sync>,
        peer: PeerIndex,
        _version: &str,
    ) {
        assert!(
            context.get_peer(peer).is_some(),
            "session must be registered before protocol opens"
        );
        context
            .async_send_message_to(peer, Bytes::from_static(b"hello"))
            .await
            .unwrap();
        self.connected.fetch_add(1, Ordering::AcqRel);
        *self.peer.lock().unwrap() = Some(peer);
        self.events.send("connected").unwrap();
    }

    async fn disconnected(
        &mut self,
        _context: Arc<dyn CKBProtocolContext + Sync>,
        _peer: PeerIndex,
    ) {
        self.disconnected.fetch_add(1, Ordering::AcqRel);
        let _ = self.events.send("disconnected");
    }

    async fn received(
        &mut self,
        _context: Arc<dyn CKBProtocolContext + Sync>,
        _peer: PeerIndex,
        data: Bytes,
    ) {
        assert_eq!(data.as_ref(), b"hello");
        self.events.send("received").unwrap();
    }

    async fn notify(&mut self, _context: Arc<dyn CKBProtocolContext + Sync>, token: u64) {
        if token == 42 {
            let _ = self.events.send("timer");
        }
    }
}

async fn run_node(
    state: Arc<NetworkState>,
    listen: bool,
    connected_count: Arc<AtomicUsize>,
    disconnected_count: Arc<AtomicUsize>,
    barrier: Arc<tokio::sync::Barrier>,
    trace: Arc<Mutex<Vec<(&'static str, &'static str)>>>,
    written: Arc<Mutex<Vec<u8>>>,
) -> std::io::Result<()> {
    let (events, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let observed_state = Arc::clone(&state);
    let peer = Arc::new(Mutex::new(None));
    let meta = CKBProtocol::new_with_support_protocol(
        SupportProtocols::RelayV3,
        Box::new(Probe {
            events,
            connected: connected_count,
            disconnected: disconnected_count,
            peer: Arc::clone(&peer),
        }),
        Arc::clone(&state),
    )
    .build();
    let callback = crate::protocols::identify::IdentifyCallback::new(
        Arc::clone(&state),
        "dst".to_owned(),
        "dst-test".to_owned(),
        crate::protocols::identify::Flags::SYNC
            | crate::protocols::identify::Flags::DISCOVERY
            | crate::protocols::identify::Flags::RELAY,
    );
    let identify = SupportProtocols::Identify.build_meta_with_service_handle(move || {
        p2p::service::ProtocolHandle::Callback(Box::new(
            crate::protocols::identify::IdentifyProtocol::new(callback).global_ip_only(false),
        ))
    });
    let mut service = ServiceBuilder::default()
        .insert_protocol(meta)
        .insert_protocol(identify)
        .handshake_type(state.local_private_key().clone().into())
        .forever(true)
        .build(EventHandler {
            network_state: state,
        });
    let control = service.control().clone();
    let task = tokio::spawn(async move { service.run().await });
    let (socket, info) = if listen {
        let listener = turmoil::net::TcpListener::bind("0.0.0.0:7891").await?;
        let (socket, _) = listener.accept().await?;
        let listen_addr = p2p::utils::socketaddr_to_multiaddr(listener.local_addr()?);
        (socket, RawSessionInfo::inbound(listen_addr))
    } else {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let socket = turmoil::net::TcpStream::connect(("listener", 7891)).await?;
        (
            socket,
            RawSessionInfo::outbound(TargetProtocol::Single(
                SupportProtocols::Identify.protocol_id(),
            )),
        )
    };
    let remote_address = p2p::utils::socketaddr_to_multiaddr(socket.peer_addr()?);
    control
        .raw_session(
            RecordingStream {
                stream: socket,
                written,
            },
            remote_address,
            info,
        )
        .await
        .map_err(std::io::Error::other)?;
    let mut connected = false;
    let mut received = false;
    let mut timer = false;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !(connected
            && received
            && timer
            && observed_state.with_peer_registry(|registry| {
                registry.peers().values().any(|peer| {
                    peer.identify_info
                        .as_ref()
                        .is_some_and(|info| info.client_version == "dst-test")
                })
            }))
        {
            let event = receiver.recv().await.expect("protocol event channel");
            trace
                .lock()
                .unwrap()
                .push((if listen { "listener" } else { "dialer" }, event));
            match event {
                "connected" => connected = true,
                "received" => received = true,
                "timer" => timer = true,
                "disconnected" => panic!("peer disconnected before completing exchange"),
                _ => unreachable!(),
            }
        }
    })
    .await
    .map_err(|err| {
        std::io::Error::other(format!(
            "{err}: listen={listen}, connected={connected}, received={received}, timer={timer}"
        ))
    })?;
    barrier.wait().await;
    if !listen {
        let peer = peer.lock().unwrap().expect("connected peer");
        control
            .disconnect(peer)
            .await
            .map_err(std::io::Error::other)?;
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = receiver.recv().await.expect("protocol event channel");
            trace
                .lock()
                .unwrap()
                .push((if listen { "listener" } else { "dialer" }, event));
            match event {
                "disconnected" => break,
                _ => continue,
            }
        }
    })
    .await
    .map_err(std::io::Error::other)?;
    control.shutdown().await.map_err(std::io::Error::other)?;
    task.await.map_err(std::io::Error::other)?;
    assert!(observed_state.with_peer_registry(|registry| registry.peers().is_empty()));
    Ok(())
}

#[test]
fn tentacle_turmoil_tcp_drives_ckb_protocol() {
    for seed in [7, 19] {
        run_simulation(seed, false);
    }
}

#[test]
fn tentacle_turmoil_tcp_recovers_after_link_hold() {
    for seed in [7, 19] {
        run_simulation(seed, true);
    }
}

#[test]
fn turmoil_hold_releases_buffered_tcp_data() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (ready, mut connected) = tokio::sync::watch::channel(false);
    let (delivered, received) = tokio::sync::watch::channel(false);
    let mut sim = turmoil::Builder::new()
        .rng_seed(7)
        .simulation_duration(Duration::from_secs(10))
        .build();

    sim.host("listener", move || {
        let ready = ready.clone();
        let delivered = delivered.clone();
        async move {
            let listener = turmoil::net::TcpListener::bind("0.0.0.0:7896").await?;
            let (mut socket, _) = listener.accept().await?;
            ready.send(true)?;
            let mut buf = [0u8; 2];
            socket.read_exact(&mut buf).await?;
            assert_eq!(&buf, b"ab");
            delivered.send(true)?;
            socket.write_all(b"c").await?;
            Ok(())
        }
    });
    sim.client("dialer", async move {
        let mut socket = turmoil::net::TcpStream::connect(("listener", 7896)).await?;
        connected.changed().await?;
        turmoil::hold("listener", "dialer");
        socket.write_all(b"a").await?;
        socket.write_all(b"b").await?;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!*received.borrow(), "held data arrived before release");
        turmoil::release("listener", "dialer");
        let mut reply = [0u8; 1];
        tokio::time::timeout(Duration::from_secs(3), socket.read_exact(&mut reply)).await??;
        assert_eq!(&reply, b"c");
        assert!(*received.borrow(), "listener did not observe the held data");
        Ok(())
    });
    sim.run().unwrap();
}

// Turmoil drops a partitioned TCP segment without retransmitting it. Keep this
// transport limitation explicit so tests do not treat it as a CKB failure.
#[test]
fn turmoil_partition_does_not_retransmit_tcp_data() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (ready, mut connected) = tokio::sync::watch::channel(false);
    let (done, mut finished) = tokio::sync::watch::channel(false);
    let mut sim = turmoil::Builder::new()
        .rng_seed(7)
        .simulation_duration(Duration::from_secs(10))
        .build();
    sim.client("listener", async move {
        let listener = turmoil::net::TcpListener::bind("0.0.0.0:7896").await?;
        let (mut socket, _) = listener.accept().await?;
        ready.send(true)?;
        let mut buf = [0u8; 1];
        assert!(
            tokio::time::timeout(Duration::from_secs(3), socket.read_exact(&mut buf))
                .await
                .is_err()
        );
        done.send(true)?;
        Ok(())
    });
    sim.client("dialer", async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let mut socket = turmoil::net::TcpStream::connect(("listener", 7896)).await?;
        connected.changed().await?;
        turmoil::partition("listener", "dialer");
        socket.write_all(b"a").await?;
        turmoil::repair("listener", "dialer");
        socket.write_all(b"b").await?;
        finished.changed().await?;
        Ok(())
    });
    sim.run().unwrap();
}

#[test]
fn tentacle_reconnects_with_a_new_session() {
    for seed in [7, 19] {
        run_reconnect_simulation(seed);
    }
}

type ReconnectEvent = (usize, &'static str, &'static str, Option<PeerIndex>);
type ReconnectTrace = Arc<Mutex<Vec<ReconnectEvent>>>;

fn run_reconnect_simulation(seed: u64) -> Vec<ReconnectEvent> {
    let first_dir = tempfile::tempdir().unwrap();
    let second_dir = tempfile::tempdir().unwrap();
    ckb_app_config::write_secret_to_file(&[1; 32], first_dir.path().join("secret_key")).unwrap();
    ckb_app_config::write_secret_to_file(&[2; 32], second_dir.path().join("secret_key")).unwrap();
    let state = |path: &std::path::Path| {
        Arc::new(
            NetworkState::from_config(NetworkConfig {
                path: path.to_path_buf(),
                max_peers: 19,
                max_outbound_peers: 5,
                ..Default::default()
            })
            .unwrap(),
        )
    };
    let first = state(first_dir.path());
    let second = state(second_dir.path());
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let other_barrier = Arc::clone(&barrier);
    let trace = Arc::new(Mutex::new(Vec::new()));
    let listener_trace = Arc::clone(&trace);
    let dialer_trace = Arc::clone(&trace);
    let mut sim = turmoil::Builder::new()
        .rng_seed(seed)
        .simulation_duration(Duration::from_secs(20))
        .build();
    sim.client("listener", async move {
        reconnecting_node(first, true, barrier, listener_trace).await?;
        Ok(())
    });
    sim.client("dialer", async move {
        reconnecting_node(second, false, other_barrier, dialer_trace).await?;
        Ok(())
    });
    #[cfg(feature = "simulation")]
    crate::with_simulation_seed(seed, || {
        ckb_systemtime::with_simulation_clock(
            || turmoil::since_epoch().map(|time| u64::try_from(time.as_millis()).unwrap()),
            || sim.run(),
        )
    })
    .unwrap();
    #[cfg(not(feature = "simulation"))]
    sim.run().unwrap();
    trace.lock().unwrap().clone()
}

async fn reconnecting_node(
    state: Arc<NetworkState>,
    listen: bool,
    barrier: Arc<tokio::sync::Barrier>,
    trace: ReconnectTrace,
) -> std::io::Result<()> {
    let (events, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let peer = Arc::new(Mutex::new(None));
    let protocol = CKBProtocol::new_with_support_protocol(
        SupportProtocols::RelayV3,
        Box::new(Probe {
            events,
            connected: Arc::new(AtomicUsize::new(0)),
            disconnected: Arc::new(AtomicUsize::new(0)),
            peer: Arc::clone(&peer),
        }),
        Arc::clone(&state),
    );
    let callback = crate::protocols::identify::IdentifyCallback::new(
        Arc::clone(&state),
        "dst".into(),
        "dst-test".into(),
        crate::Flags::SYNC | crate::Flags::DISCOVERY | crate::Flags::RELAY,
    );
    let identify = SupportProtocols::Identify.build_meta_with_service_handle(move || {
        p2p::service::ProtocolHandle::Callback(Box::new(
            crate::protocols::identify::IdentifyProtocol::new(callback).global_ip_only(false),
        ))
    });
    let mut service = ServiceBuilder::default()
        .insert_protocol(protocol.build())
        .insert_protocol(identify)
        .handshake_type(state.local_private_key().clone().into())
        .forever(true)
        .build(EventHandler {
            network_state: Arc::clone(&state),
        });
    let control = service.control().clone();
    let task = tokio::spawn(async move { service.run().await });
    let listener = if listen {
        Some(turmoil::net::TcpListener::bind("0.0.0.0:7895").await?)
    } else {
        None
    };
    let mut previous = None;
    for round in 0..2 {
        barrier.wait().await;
        let (socket, info) = if let Some(listener) = &listener {
            let (socket, _) = listener.accept().await?;
            let local = p2p::utils::socketaddr_to_multiaddr(socket.local_addr()?);
            (socket, RawSessionInfo::inbound(local))
        } else {
            let socket = turmoil::net::TcpStream::connect(("listener", 7895)).await?;
            (
                socket,
                RawSessionInfo::outbound(TargetProtocol::Single(
                    SupportProtocols::Identify.protocol_id(),
                )),
            )
        };
        let remote = p2p::utils::socketaddr_to_multiaddr(socket.peer_addr()?);
        control
            .raw_session(socket, remote, info)
            .await
            .map_err(std::io::Error::other)?;
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut connected = false;
            let mut received = false;
            while !connected || !received {
                let event = receiver.recv().await.expect("protocol event channel");
                let session = (event == "connected")
                    .then(|| *peer.lock().unwrap())
                    .flatten();
                trace.lock().unwrap().push((
                    round,
                    if listen { "listener" } else { "dialer" },
                    event,
                    session,
                ));
                match event {
                    "connected" => connected = true,
                    "received" => received = true,
                    "disconnected" => panic!("disconnected before exchange"),
                    _ => {}
                }
            }
        })
        .await
        .map_err(std::io::Error::other)?;
        let current = peer.lock().unwrap().expect("connected peer");
        assert_ne!(previous, Some(current), "reconnect reused the old session");
        previous = Some(current);
        barrier.wait().await;
        if !listen {
            control
                .disconnect(current)
                .await
                .map_err(std::io::Error::other)?;
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = receiver.recv().await.expect("protocol event channel");
                trace.lock().unwrap().push((
                    round,
                    if listen { "listener" } else { "dialer" },
                    event,
                    None,
                ));
                if event == "disconnected" {
                    break;
                }
            }
        })
        .await
        .map_err(std::io::Error::other)?;
        assert!(state.with_peer_registry(|registry| registry.peers().is_empty()));
        barrier.wait().await;
    }
    control.shutdown().await.map_err(std::io::Error::other)?;
    task.await.map_err(std::io::Error::other)?;
    Ok(())
}

#[cfg(feature = "simulation")]
#[test]
fn tentacle_reconnect_trace_replays_across_processes() {
    const CHILD: &str = "CKB_DST_RECONNECT_TRACE";
    if let Ok(seed) = std::env::var(CHILD) {
        let trace = run_reconnect_simulation(seed.parse().unwrap());
        for round in 0..2 {
            for host in ["listener", "dialer"] {
                for event in ["connected", "received", "disconnected"] {
                    assert!(
                        trace.iter().any(|(r, h, e, session)| *r == round
                            && *h == host
                            && *e == event
                            && (event != "connected" || session.is_some())),
                        "missing {round} {host} {event}"
                    );
                }
            }
        }
        eprintln!("RECONNECT_TRACE={trace:?}");
        return;
    }
    let run = |seed: u64| {
        let output = crate::simulation_test_process::run_trace_child(
            "protocols::tests::turmoil::tentacle_reconnect_trace_replays_across_processes",
            CHILD,
            &seed.to_string(),
            Duration::from_secs(30),
        )
        .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8(output.stderr).unwrap();
        stderr
            .lines()
            .find(|line| line.starts_with("RECONNECT_TRACE="))
            .unwrap()
            .to_owned()
    };
    for seed in [7, 19] {
        assert_eq!(run(seed), run(seed), "seed {seed}");
    }
}

fn run_simulation(seed: u64, hold_link: bool) -> (Vec<(&'static str, &'static str)>, [u8; 32]) {
    let first_dir = tempfile::tempdir().unwrap();
    let second_dir = tempfile::tempdir().unwrap();
    ckb_app_config::write_secret_to_file(&[1; 32], first_dir.path().join("secret_key")).unwrap();
    ckb_app_config::write_secret_to_file(&[2; 32], second_dir.path().join("secret_key")).unwrap();
    let first = Arc::new(
        NetworkState::from_config(NetworkConfig {
            path: first_dir.path().to_path_buf(),
            max_peers: 19,
            max_outbound_peers: 5,
            ..Default::default()
        })
        .unwrap(),
    );
    let second = Arc::new(
        NetworkState::from_config(NetworkConfig {
            path: second_dir.path().to_path_buf(),
            max_peers: 19,
            max_outbound_peers: 5,
            ..Default::default()
        })
        .unwrap(),
    );
    let mut sim = turmoil::Builder::new()
        .rng_seed(seed)
        .simulation_duration(Duration::from_secs(15))
        .build();
    let connected = Arc::new(AtomicUsize::new(0));
    let disconnected = Arc::new(AtomicUsize::new(0));
    let first_connected = Arc::clone(&connected);
    let second_connected = Arc::clone(&connected);
    let first_disconnected = Arc::clone(&disconnected);
    let second_disconnected = Arc::clone(&disconnected);
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let other_barrier = Arc::clone(&barrier);
    let trace = Arc::new(Mutex::new(Vec::new()));
    let listener_trace = Arc::clone(&trace);
    let dialer_trace = Arc::clone(&trace);
    let written = Arc::new(Mutex::new(Vec::new()));
    let listener_written = Arc::new(Mutex::new(Vec::new()));
    let dialer_written = Arc::clone(&written);
    if hold_link {
        let observed = Arc::clone(&connected);
        sim.client("fault", async move {
            turmoil::hold("listener", "dialer");
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert_eq!(observed.load(Ordering::Acquire), 0);
            turmoil::release("listener", "dialer");
            Ok(())
        });
    }
    sim.client("listener", async move {
        run_node(
            first,
            true,
            first_connected,
            first_disconnected,
            barrier,
            listener_trace,
            listener_written,
        )
        .await?;
        Ok(())
    });
    sim.client("dialer", async move {
        run_node(
            second,
            false,
            second_connected,
            second_disconnected,
            other_barrier,
            dialer_trace,
            dialer_written,
        )
        .await?;
        Ok(())
    });
    #[cfg(feature = "simulation")]
    crate::with_simulation_seed(seed, || {
        ckb_systemtime::with_simulation_clock(
            || turmoil::since_epoch().map(|time| u64::try_from(time.as_millis()).unwrap()),
            || sim.run(),
        )
    })
    .unwrap();
    #[cfg(not(feature = "simulation"))]
    sim.run().unwrap();
    assert_eq!(connected.load(Ordering::Acquire), 2);
    assert_eq!(disconnected.load(Ordering::Acquire), 2);
    let events = trace.lock().unwrap().clone();
    let written = written.lock().unwrap();
    assert!(!written.is_empty(), "dialer wrote no network data");
    let digest = ckb_hash::blake2b_256(&*written);
    (events, digest)
}

#[cfg(feature = "simulation")]
#[test]
fn tentacle_event_trace_replays_across_processes() {
    const CHILD: &str = "CKB_DST_TENTACLE_TRACE";
    if let Ok(case) = std::env::var(CHILD) {
        let (seed, hold) = case.split_once(':').expect("seed and hold flag");
        let (trace, _) = run_simulation(seed.parse().unwrap(), hold == "hold");
        for host in ["listener", "dialer"] {
            for event in ["connected", "received", "disconnected"] {
                assert!(trace.contains(&(host, event)), "missing {host} {event}");
            }
        }
        eprintln!("TENTACLE_TRACE={:?}", trace);
        return;
    }
    let run = |seed: u64, hold: bool| {
        let output = crate::simulation_test_process::run_trace_child(
            "protocols::tests::turmoil::tentacle_event_trace_replays_across_processes",
            CHILD,
            &format!("{seed}:{}", if hold { "hold" } else { "none" }),
            Duration::from_secs(30),
        )
        .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8(output.stderr).unwrap();
        stderr
            .lines()
            .find(|line| line.starts_with("TENTACLE_TRACE="))
            .unwrap()
            .to_owned()
    };
    for seed in [7, 19] {
        for hold in [false, true] {
            assert_eq!(run(seed, hold), run(seed, hold), "seed {seed}, hold={hold}");
        }
    }
}

#[cfg(feature = "simulation")]
#[test]
fn tentacle_wire_bytes_are_not_seeded() {
    const CHILD: &str = "CKB_DST_TENTACLE_WIRE";
    if std::env::var_os(CHILD).is_some() {
        let (_, digest) = run_simulation(7, false);
        eprintln!("WIRE_DIGEST={digest:?}");
        return;
    }
    let run = || {
        let output = crate::simulation_test_process::run_trace_child(
            "protocols::tests::turmoil::tentacle_wire_bytes_are_not_seeded",
            CHILD,
            "1",
            Duration::from_secs(30),
        )
        .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8(output.stderr).unwrap();
        stderr
            .lines()
            .find(|line| line.starts_with("WIRE_DIGEST="))
            .unwrap()
            .to_owned()
    };
    assert_ne!(
        run(),
        run(),
        "same seed unexpectedly produced identical wire bytes"
    );
}

#[cfg(feature = "simulation")]
struct SilentIdentify;

#[cfg(feature = "simulation")]
#[async_trait]
impl p2p::traits::ServiceProtocol for SilentIdentify {
    async fn init(&mut self, _context: &mut p2p::context::ProtocolContext) {}
}

#[cfg(feature = "simulation")]
#[test]
fn identify_timeout_follows_turmoil_time() {
    use crate::protocols::identify::{Flags, IdentifyCallback, IdentifyProtocol};
    use p2p::service::ProtocolHandle;
    let first_dir = tempfile::tempdir().unwrap();
    let second_dir = tempfile::tempdir().unwrap();
    let healthy_dir = tempfile::tempdir().unwrap();
    ckb_app_config::write_secret_to_file(&[2; 32], second_dir.path().join("secret_key")).unwrap();
    ckb_app_config::write_secret_to_file(&[2; 32], healthy_dir.path().join("secret_key")).unwrap();
    let state = |path: &std::path::Path| {
        Arc::new(
            NetworkState::from_config(NetworkConfig {
                path: path.to_path_buf(),
                max_peers: 19,
                max_outbound_peers: 5,
                ..Default::default()
            })
            .unwrap(),
        )
    };
    let first = state(first_dir.path());
    let second = state(second_dir.path());
    let healthy = state(healthy_dir.path());
    let healthy_id = healthy.local_peer_id().clone();
    assert_eq!(second.local_peer_id(), &healthy_id);
    let (retry, mut retry_ready) = tokio::sync::watch::channel(false);
    let (finished, mut stopped) = tokio::sync::watch::channel(false);
    let mut stopped_healthy = finished.subscribe();
    let mut sim = turmoil::Builder::new()
        .rng_seed(7)
        .simulation_duration(Duration::from_secs(15))
        .build();
    sim.client("listener", async move {
        let callback = IdentifyCallback::new(
            Arc::clone(&first),
            "dst".into(),
            "test".into(),
            Flags::SYNC | Flags::DISCOVERY | Flags::RELAY,
        );
        let meta = SupportProtocols::Identify.build_meta_with_service_handle(move || {
            ProtocolHandle::Callback(Box::new(IdentifyProtocol::new(callback)))
        });
        let mut service = ServiceBuilder::default()
            .insert_protocol(meta)
            .handshake_type(first.local_private_key().clone().into())
            .forever(true)
            .build(EventHandler {
                network_state: Arc::clone(&first),
            });
        let control = service.control().clone();
        let task = tokio::spawn(async move { service.run().await });
        let listener = turmoil::net::TcpListener::bind("0.0.0.0:7892").await?;
        let (socket, _) = listener.accept().await?;
        let remote = p2p::utils::socketaddr_to_multiaddr(socket.peer_addr()?);
        let local = p2p::utils::socketaddr_to_multiaddr(socket.local_addr()?);
        control
            .raw_session(socket, remote, RawSessionInfo::inbound(local))
            .await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if first.with_peer_registry(|registry| {
                    registry.peers().values().any(|peer| {
                        peer.protocols
                            .contains_key(&SupportProtocols::Identify.protocol_id())
                    })
                }) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let old_session = first.with_peer_registry(|registry| {
            registry
                .get_key_by_peer_id(&healthy_id)
                .expect("silent peer registered")
        });
        tokio::time::sleep(Duration::from_secs(7)).await;
        assert!(
            first.with_peer_registry(|registry| !registry.peers().is_empty()),
            "peer timed out too early"
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while first.with_peer_registry(|registry| !registry.peers().is_empty()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        retry.send(true).unwrap();
        let (socket, _) = listener.accept().await?;
        let remote = p2p::utils::socketaddr_to_multiaddr(socket.peer_addr()?);
        let local = p2p::utils::socketaddr_to_multiaddr(socket.local_addr()?);
        control
            .raw_session(socket, remote, RawSessionInfo::inbound(local))
            .await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !first.with_peer_registry(|registry| {
                registry
                    .get_key_by_peer_id(&healthy_id)
                    .and_then(|key| registry.peers().get(&key))
                    .is_some_and(|peer| peer.identify_info.is_some())
            }) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let new_session = first.with_peer_registry(|registry| {
            registry
                .get_key_by_peer_id(&healthy_id)
                .expect("healthy peer registered")
        });
        assert_ne!(
            old_session, new_session,
            "reconnection must use a new session"
        );
        finished.send(true).unwrap();
        control.shutdown().await?;
        task.await?;
        Ok(())
    });
    sim.client("silent", async move {
        let meta = SupportProtocols::Identify
            .build_meta_with_service_handle(|| ProtocolHandle::Callback(Box::new(SilentIdentify)));
        let mut service = ServiceBuilder::default()
            .insert_protocol(meta)
            .handshake_type(second.local_private_key().clone().into())
            .forever(true)
            .build(EventHandler {
                network_state: second,
            });
        let control = service.control().clone();
        let task = tokio::spawn(async move { service.run().await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        let socket = turmoil::net::TcpStream::connect(("listener", 7892)).await?;
        let remote = p2p::utils::socketaddr_to_multiaddr(socket.peer_addr()?);
        control
            .raw_session(
                socket,
                remote,
                RawSessionInfo::outbound(TargetProtocol::Single(
                    SupportProtocols::Identify.protocol_id(),
                )),
            )
            .await?;
        stopped.changed().await?;
        control.shutdown().await?;
        task.await?;
        Ok(())
    });
    sim.client("healthy", async move {
        let flags = Flags::SYNC | Flags::DISCOVERY | Flags::RELAY;
        let service = crate::NetworkService::new(
            healthy,
            vec![],
            vec![],
            ("dst".into(), "test".into(), flags),
            crate::network::TransportType::Tcp,
        );
        let (_network, control, task) = service.start_simulation();
        retry_ready.changed().await?;
        let socket = turmoil::net::TcpStream::connect(("listener", 7892)).await?;
        let remote = p2p::utils::socketaddr_to_multiaddr(socket.peer_addr()?);
        control
            .raw_session(
                socket,
                remote,
                RawSessionInfo::outbound(TargetProtocol::Single(
                    SupportProtocols::Identify.protocol_id(),
                )),
            )
            .await?;
        // Stay online until the listener has observed the Identify response.
        stopped_healthy.changed().await?;
        control.shutdown().await.map_err(std::io::Error::other)?;
        task.await.map_err(std::io::Error::other)?;
        Ok(())
    });
    crate::with_simulation_seed(7, || {
        ckb_systemtime::with_simulation_clock(
            || turmoil::since_epoch().map(|time| u64::try_from(time.as_millis()).unwrap()),
            || sim.run(),
        )
        .unwrap();
    });
}

#[cfg(feature = "simulation")]
#[test]
fn protocol_checker_disconnects_incomplete_peer_on_simulated_time() {
    let first_dir = tempfile::tempdir().unwrap();
    let second_dir = tempfile::tempdir().unwrap();
    let state = |path: &std::path::Path| {
        Arc::new(
            NetworkState::from_config(NetworkConfig {
                path: path.to_path_buf(),
                max_peers: 19,
                max_outbound_peers: 5,
                ..Default::default()
            })
            .unwrap(),
        )
    };
    let first = state(first_dir.path());
    let second = state(second_dir.path());
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let other_barrier = Arc::clone(&barrier);
    let mut sim = turmoil::Builder::new()
        .rng_seed(7)
        .simulation_duration(Duration::from_secs(45))
        .build();
    sim.client("listener", async move {
        check_incomplete_peer(first, true, barrier).await?;
        Ok(())
    });
    sim.client("dialer", async move {
        check_incomplete_peer(second, false, other_barrier).await?;
        Ok(())
    });
    ckb_systemtime::with_simulation_clock(
        || turmoil::since_epoch().map(|time| u64::try_from(time.as_millis()).unwrap()),
        || sim.run(),
    )
    .unwrap();
}

#[cfg(feature = "simulation")]
async fn check_incomplete_peer(
    state: Arc<NetworkState>,
    listen: bool,
    barrier: Arc<tokio::sync::Barrier>,
) -> std::io::Result<()> {
    let (events, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let connected = Arc::new(AtomicUsize::new(0));
    let disconnected = Arc::new(AtomicUsize::new(0));
    let protocol = CKBProtocol::new_with_support_protocol(
        SupportProtocols::RelayV3,
        Box::new(Probe {
            events,
            connected: Arc::clone(&connected),
            disconnected: Arc::clone(&disconnected),
            peer: Arc::new(Mutex::new(None)),
        }),
        Arc::clone(&state),
    );
    let service = crate::NetworkService::new(
        Arc::clone(&state),
        vec![protocol],
        vec![SupportProtocols::Sync.protocol_id()],
        (
            "dst".into(),
            "dst-test".into(),
            crate::Flags::SYNC | crate::Flags::DISCOVERY | crate::Flags::RELAY,
        ),
        crate::network::TransportType::Tcp,
    );
    let (_network, control, task) = service.start_simulation();
    let (socket, info) = if listen {
        let listener = turmoil::net::TcpListener::bind("0.0.0.0:7893").await?;
        let (socket, _) = listener.accept().await?;
        let local = p2p::utils::socketaddr_to_multiaddr(socket.local_addr()?);
        (socket, RawSessionInfo::inbound(local))
    } else {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let socket = turmoil::net::TcpStream::connect(("listener", 7893)).await?;
        (
            socket,
            RawSessionInfo::outbound(TargetProtocol::Single(
                SupportProtocols::Identify.protocol_id(),
            )),
        )
    };
    let remote = p2p::utils::socketaddr_to_multiaddr(socket.peer_addr()?);
    control
        .raw_session(socket, remote, info)
        .await
        .map_err(std::io::Error::other)?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while connected.load(Ordering::Acquire) == 0 {
            receiver.recv().await.expect("protocol event channel");
        }
    })
    .await
    .map_err(std::io::Error::other)?;
    barrier.wait().await;
    tokio::time::sleep(Duration::from_secs(15)).await;
    assert_eq!(
        disconnected.load(Ordering::Acquire),
        0,
        "checker disconnected prematurely"
    );
    tokio::time::timeout(Duration::from_secs(25), async {
        while disconnected.load(Ordering::Acquire) == 0 {
            receiver.recv().await.expect("protocol event channel");
        }
    })
    .await
    .map_err(std::io::Error::other)?;
    control.shutdown().await.map_err(std::io::Error::other)?;
    task.await.map_err(std::io::Error::other)?;
    Ok(())
}

#[cfg(feature = "simulation")]
#[test]
fn discovery_exchanges_addresses_over_turmoil() {
    run_discovery_exchange(false, 7);
}

#[cfg(feature = "simulation")]
#[test]
fn discovery_exchanges_addresses_after_initial_link_hold() {
    for seed in [7, 19] {
        run_discovery_exchange(true, seed);
    }
}

#[cfg(feature = "simulation")]
fn run_discovery_exchange(hold_link: bool, seed: u64) {
    let first_dir = tempfile::tempdir().unwrap();
    let second_dir = tempfile::tempdir().unwrap();
    let state = |path: &std::path::Path| {
        Arc::new(
            NetworkState::from_config(NetworkConfig {
                path: path.to_path_buf(),
                max_peers: 19,
                max_outbound_peers: 5,
                support_protocols: vec![ckb_app_config::SupportProtocol::Discovery],
                ..Default::default()
            })
            .unwrap(),
        )
    };
    let first = state(first_dir.path());
    let second = state(second_dir.path());
    let mut advertised: p2p::multiaddr::Multiaddr = "/ip4/8.8.8.8/tcp/8114".parse().unwrap();
    let advertised_peer = p2p::secio::SecioKeyPair::secp256k1_raw_key([5; 32])
        .unwrap()
        .peer_id();
    advertised.push(p2p::multiaddr::Protocol::P2P(std::borrow::Cow::Owned(
        advertised_peer.as_bytes().to_vec(),
    )));
    let flags = crate::Flags::SYNC | crate::Flags::DISCOVERY | crate::Flags::RELAY;
    let source_advertised = advertised.clone();
    let (done, mut completed) = tokio::sync::watch::channel(false);
    let fault_observer = done.subscribe();
    let held_state = Arc::clone(&second);
    let held_advertised = advertised.clone();
    let mut sim = turmoil::Builder::new()
        .rng_seed(seed)
        .epoch(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        .simulation_duration(Duration::from_secs(20))
        .build();
    sim.client("listener", async move {
        first.with_peer_store_mut(|store| store.add_outbound_addr(source_advertised, flags));
        let service = crate::NetworkService::new(
            first,
            vec![],
            vec![],
            ("dst".into(), "dst-test".into(), flags),
            crate::network::TransportType::Tcp,
        );
        let (_network, control, task) = service.start_simulation();
        let listener = turmoil::net::TcpListener::bind("0.0.0.0:7894").await?;
        let (socket, _) = listener.accept().await?;
        let remote = p2p::utils::socketaddr_to_multiaddr(socket.peer_addr()?);
        let local = p2p::utils::socketaddr_to_multiaddr(socket.local_addr()?);
        control
            .raw_session(socket, remote, RawSessionInfo::inbound(local))
            .await
            .map_err(std::io::Error::other)?;
        completed.changed().await.map_err(std::io::Error::other)?;
        control.shutdown().await.map_err(std::io::Error::other)?;
        task.await.map_err(std::io::Error::other)?;
        Ok(())
    });
    sim.client("dialer", async move {
        let service = crate::NetworkService::new(
            Arc::clone(&second),
            vec![],
            vec![],
            ("dst".into(), "dst-test".into(), flags),
            crate::network::TransportType::Tcp,
        );
        let (_network, control, task) = service.start_simulation();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let socket = turmoil::net::TcpStream::connect(("listener", 7894)).await?;
        let remote = p2p::utils::socketaddr_to_multiaddr(socket.peer_addr()?);
        control
            .raw_session(
                socket,
                remote,
                RawSessionInfo::outbound(TargetProtocol::Single(
                    SupportProtocols::Identify.protocol_id(),
                )),
            )
            .await
            .map_err(std::io::Error::other)?;
        tokio::time::timeout(Duration::from_secs(10), async {
            while !second
                .with_peer_store_mut(|store| store.addr_manager().get(&advertised).is_some())
            {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .map_err(std::io::Error::other)?;
        second.with_peer_store_mut(|store| {
            let info = store.addr_manager().get(&advertised).unwrap();
            assert_eq!(info.flags, flags.bits());
            assert_eq!(info.last_connected_at_ms, 0);
            let eligible = store.fetch_addrs_to_feeler(100, |_| true);
            assert!(eligible.iter().any(|info| info.addr == advertised));
        });
        done.send(true).map_err(std::io::Error::other)?;
        control.shutdown().await.map_err(std::io::Error::other)?;
        task.await.map_err(std::io::Error::other)?;
        Ok(())
    });
    if hold_link {
        sim.client("fault", async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert!(
                !*fault_observer.borrow(),
                "discovery completed while the link was held"
            );
            assert!(
                !held_state.with_peer_store_mut(|store| store
                    .addr_manager()
                    .get(&held_advertised)
                    .is_some()),
                "advertised address arrived while the link was held"
            );
            turmoil::release("listener", "dialer");
            Ok(())
        });
        sim.hold("listener", "dialer");
    }
    crate::with_simulation_seed(seed, || {
        ckb_systemtime::with_simulation_clock(
            || turmoil::since_epoch().map(|time| u64::try_from(time.as_millis()).unwrap()),
            || sim.run(),
        )
        .unwrap();
    });
}

#[cfg(feature = "turmoil-transport")]
#[test]
fn discovery_address_is_probed_by_outbound_service() {
    for seed in [7, 19] {
        for fail_first in [false, true] {
            run_discovery_address_probe(seed, fail_first);
        }
    }
}

#[cfg(feature = "turmoil-transport")]
fn run_discovery_address_probe(seed: u64, fail_first: bool) {
    let source_dir = tempfile::tempdir().unwrap();
    let seeker_dir = tempfile::tempdir().unwrap();
    let target_dir = tempfile::tempdir().unwrap();
    let state = |path: &std::path::Path, outbound_interval| {
        Arc::new(
            NetworkState::from_config(NetworkConfig {
                path: path.to_path_buf(),
                max_peers: 19,
                max_outbound_peers: 5,
                discovery_local_address: true,
                connect_outbound_interval_secs: outbound_interval,
                support_protocols: vec![
                    ckb_app_config::SupportProtocol::Discovery,
                    ckb_app_config::SupportProtocol::Feeler,
                ],
                ..Default::default()
            })
            .unwrap(),
        )
    };
    let source = state(source_dir.path(), 0);
    let seeker = state(seeker_dir.path(), 1);
    let target = state(target_dir.path(), 0);
    let target_peer = target.local_peer_id().clone();
    let flags = crate::Flags::SYNC | crate::Flags::DISCOVERY | crate::Flags::RELAY;
    let mut sim = turmoil::Builder::new()
        .rng_seed(seed)
        .epoch(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        .simulation_duration(Duration::from_secs(110))
        .build();
    let mut target_addr =
        p2p::utils::socketaddr_to_multiaddr(std::net::SocketAddr::new(sim.lookup("target"), 7895));
    target_addr.push(p2p::multiaddr::Protocol::P2P(std::borrow::Cow::Owned(
        target.local_peer_id().as_bytes().to_vec(),
    )));
    let source_target = target_addr.clone();
    let (finished, mut source_done) = tokio::sync::watch::channel(false);
    let mut target_done = finished.subscribe();
    let (source_ready, mut source_listening) = tokio::sync::watch::channel(false);
    let (target_ready, mut target_listening) = tokio::sync::watch::channel(false);
    let (target_start, mut target_starting) = tokio::sync::watch::channel(false);
    sim.client("source", async move {
        source.with_peer_store_mut(|store| store.add_outbound_addr(source_target, flags));
        let service = crate::NetworkService::new(
            source,
            vec![],
            vec![],
            ("dst".into(), "dst-test".into(), flags),
            crate::network::TransportType::Tcp,
        );
        let (_, control, task) = service.start_simulation();
        let listener = turmoil::net::TcpListener::bind("0.0.0.0:7894").await?;
        source_ready.send(true)?;
        crate::simulation::accept(&listener, &control).await?;
        source_done.changed().await?;
        control.shutdown().await.map_err(std::io::Error::other)?;
        task.await.map_err(std::io::Error::other)?;
        Ok(())
    });
    sim.client("target", async move {
        if fail_first {
            target_starting.changed().await?;
        }
        let service = crate::NetworkService::new(
            target,
            vec![],
            vec![],
            ("dst".into(), "dst-test".into(), flags),
            crate::network::TransportType::Tcp,
        );
        let (_, control, task) = service.start_simulation();
        let listener = turmoil::net::TcpListener::bind("0.0.0.0:7895").await?;
        target_ready.send(true)?;
        crate::simulation::accept(&listener, &control).await?;
        crate::simulation::accept(&listener, &control).await?;
        target_done.changed().await?;
        control.shutdown().await.map_err(std::io::Error::other)?;
        task.await.map_err(std::io::Error::other)?;
        Ok(())
    });
    sim.client("seeker", async move {
        let service = crate::NetworkService::new(
            Arc::clone(&seeker),
            vec![],
            vec![],
            ("dst".into(), "dst-test".into(), flags),
            crate::network::TransportType::Tcp,
        );
        let (_, control, task) = service.start_simulation();
        let mut dials = crate::simulation::dial_requests(&seeker);
        source_listening.changed().await?;
        if !fail_first {
            target_listening.changed().await?;
        }
        let socket = turmoil::net::TcpStream::connect(("source", 7894)).await?;
        let remote = p2p::utils::socketaddr_to_multiaddr(socket.peer_addr()?);
        control
            .raw_session(
                socket,
                remote,
                RawSessionInfo::outbound(TargetProtocol::Single(
                    SupportProtocols::Identify.protocol_id(),
                )),
            )
            .await
            .map_err(std::io::Error::other)?;
        let (mut addr, mut protocol) = tokio::time::timeout(Duration::from_secs(10), dials.recv())
            .await?
            .expect("outbound service must select a discovered address");
        assert_eq!(addr, target_addr);
        assert!(seeker.with_peer_registry(|registry| registry.is_feeler(&target_addr)));
        assert!(seeker.with_peer_store_mut(|store| {
            store
                .addr_manager()
                .get(&target_addr)
                .is_some_and(|info| info.last_connected_at_ms == 0 && info.flags == flags.bits())
        }));
        if fail_first {
            assert!(
                crate::simulation::dial(&seeker, &control, addr, protocol)
                    .await
                    .is_err()
            );
            assert!(!seeker.with_peer_registry(|registry| registry.is_feeler(&target_addr)));
            assert!(seeker.can_dial(&target_addr));
            assert!(seeker.with_peer_store_mut(|store| {
                store
                    .addr_manager()
                    .get(&target_addr)
                    .is_some_and(|info| info.last_connected_at_ms == 0)
            }));
            target_start.send(true)?;
            target_listening.changed().await?;
            (addr, protocol) = tokio::time::timeout(Duration::from_secs(65), dials.recv())
                .await?
                .expect("outbound service must retry the discovered address");
            assert_eq!(addr, target_addr);
            assert!(seeker.with_peer_registry(|registry| registry.is_feeler(&target_addr)));
        }
        crate::simulation::dial(&seeker, &control, addr, protocol).await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let connected = seeker.with_peer_store_mut(|store| {
                    store
                        .addr_manager()
                        .get(&target_addr)
                        .is_some_and(|info| info.last_connected_at_ms > 0)
                });
                if connected
                    && !seeker.with_peer_registry(|registry| registry.is_feeler(&target_addr))
                    && seeker.can_dial(&target_addr)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let (addr, protocol) = tokio::time::timeout(Duration::from_secs(20), dials.recv())
            .await?
            .expect("outbound service must dial the verified address");
        assert_eq!(addr, target_addr);
        assert!(!seeker.with_peer_registry(|registry| registry.is_feeler(&target_addr)));
        crate::simulation::dial(&seeker, &control, addr, protocol).await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let ready = seeker.with_peer_registry(|registry| {
                    registry
                        .get_key_by_peer_id(&target_peer)
                        .and_then(|id| registry.peers().get(&id))
                        .is_some_and(|peer| {
                            peer.is_outbound()
                                && peer.identify_info.is_some()
                                && peer
                                    .protocols
                                    .contains_key(&SupportProtocols::Discovery.protocol_id())
                        })
                });
                if ready {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        finished.send(true)?;
        control.shutdown().await.map_err(std::io::Error::other)?;
        task.await.map_err(std::io::Error::other)?;
        Ok(())
    });
    crate::with_simulation_seed(seed, || {
        ckb_systemtime::with_simulation_clock(
            || turmoil::since_epoch().map(|time| u64::try_from(time.as_millis()).unwrap()),
            || sim.run(),
        )
    })
    .unwrap_or_else(|error| panic!("seed {seed}, fail_first={fail_first}: {error:?}"));
}

#[cfg(feature = "simulation")]
#[test]
fn hole_punching_protocol_negotiates_over_turmoil() {
    let first_dir = tempfile::tempdir().unwrap();
    let second_dir = tempfile::tempdir().unwrap();
    let state = |path: &std::path::Path| {
        Arc::new(
            NetworkState::from_config(NetworkConfig {
                path: path.to_path_buf(),
                max_peers: 19,
                max_outbound_peers: 5,
                support_protocols: vec![ckb_app_config::SupportProtocol::HolePunching],
                ..Default::default()
            })
            .unwrap(),
        )
    };
    let first = state(first_dir.path());
    let second = state(second_dir.path());
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let other_barrier = Arc::clone(&barrier);
    let mut sim = turmoil::Builder::new()
        .rng_seed(7)
        .simulation_duration(Duration::from_secs(15))
        .build();
    sim.client("listener", async move {
        run_hole_punching_node(first, true, barrier).await?;
        Ok(())
    });
    sim.client("dialer", async move {
        run_hole_punching_node(second, false, other_barrier).await?;
        Ok(())
    });
    crate::with_simulation_seed(7, || {
        ckb_systemtime::with_simulation_clock(
            || turmoil::since_epoch().map(|time| u64::try_from(time.as_millis()).unwrap()),
            || sim.run(),
        )
    })
    .unwrap();
}

#[cfg(feature = "simulation")]
async fn run_hole_punching_node(
    state: Arc<NetworkState>,
    listener: bool,
    barrier: Arc<tokio::sync::Barrier>,
) -> std::io::Result<()> {
    let service = crate::NetworkService::new(
        Arc::clone(&state),
        vec![],
        vec![],
        ("dst".into(), "dst-test".into(), crate::Flags::COMPATIBILITY),
        crate::network::TransportType::Tcp,
    );
    let (_network, control, task) = service.start_simulation();
    let socket = if listener {
        let listener = turmoil::net::TcpListener::bind("0.0.0.0:7895").await?;
        listener.accept().await?.0
    } else {
        tokio::time::sleep(Duration::from_millis(100)).await;
        turmoil::net::TcpStream::connect(("listener", 7895)).await?
    };
    let remote = p2p::utils::socketaddr_to_multiaddr(socket.peer_addr()?);
    let info = if listener {
        RawSessionInfo::inbound(p2p::utils::socketaddr_to_multiaddr(socket.local_addr()?))
    } else {
        RawSessionInfo::outbound(TargetProtocol::Single(
            SupportProtocols::Identify.protocol_id(),
        ))
    };
    control
        .raw_session(socket, remote, info)
        .await
        .map_err(std::io::Error::other)?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !state.with_peer_registry(|registry| {
            registry.peers().values().any(|peer| {
                peer.identify_info.is_some()
                    && peer
                        .protocols
                        .contains_key(&SupportProtocols::HolePunching.protocol_id())
            })
        }) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(std::io::Error::other)?;
    barrier.wait().await;
    control.shutdown().await.map_err(std::io::Error::other)?;
    task.await.map_err(std::io::Error::other)?;
    Ok(())
}

#[cfg(feature = "turmoil-transport")]
struct ObservedFeeler {
    inner: crate::protocols::feeler::Feeler,
    connected: Arc<AtomicUsize>,
    disconnected: Arc<AtomicUsize>,
}

#[cfg(feature = "turmoil-transport")]
#[async_trait]
impl p2p::traits::ServiceProtocol for ObservedFeeler {
    async fn init(&mut self, context: &mut p2p::context::ProtocolContext) {
        self.inner.init(context).await;
    }

    async fn connected(&mut self, context: p2p::context::ProtocolContextMutRef<'_>, version: &str) {
        self.inner.connected(context, version).await;
        self.connected.fetch_add(1, Ordering::AcqRel);
    }

    async fn disconnected(&mut self, context: p2p::context::ProtocolContextMutRef<'_>) {
        self.inner.disconnected(context).await;
        self.disconnected.fetch_add(1, Ordering::AcqRel);
    }
}

#[cfg(feature = "turmoil-transport")]
#[test]
fn feeler_connection_updates_store_and_cleans_up_over_turmoil() {
    let first_dir = tempfile::tempdir().unwrap();
    let second_dir = tempfile::tempdir().unwrap();
    let state = |path: &std::path::Path| {
        Arc::new(
            NetworkState::from_config(NetworkConfig {
                path: path.to_path_buf(),
                max_peers: 19,
                max_outbound_peers: 5,
                support_protocols: vec![ckb_app_config::SupportProtocol::Feeler],
                ..Default::default()
            })
            .unwrap(),
        )
    };
    let first = state(first_dir.path());
    let second = state(second_dir.path());
    let (done, mut completed) = tokio::sync::watch::channel(false);
    let (start_listener, mut listener_start) = tokio::sync::watch::channel(false);
    let (listener_ready, mut listening) = tokio::sync::watch::channel(false);
    let mut sim = turmoil::Builder::new()
        .rng_seed(7)
        .epoch(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        .simulation_duration(Duration::from_secs(80))
        .build();
    let mut address = p2p::utils::socketaddr_to_multiaddr(std::net::SocketAddr::new(
        sim.lookup("listener"),
        7896,
    ));
    address.push(p2p::multiaddr::Protocol::P2P(std::borrow::Cow::Owned(
        first.local_peer_id().as_bytes().to_vec(),
    )));
    sim.client("listener", async move {
        let service = crate::NetworkService::new(
            first,
            vec![],
            vec![],
            ("dst".into(), "dst-test".into(), crate::Flags::COMPATIBILITY),
            crate::network::TransportType::Tcp,
        );
        let (_network, control, task) = service.start_simulation();
        listener_start.changed().await?;
        let listener = turmoil::net::TcpListener::bind("0.0.0.0:7896").await?;
        listener_ready.send(true)?;
        crate::simulation::accept(&listener, &control).await?;
        completed.changed().await?;
        control.shutdown().await.map_err(std::io::Error::other)?;
        task.await.map_err(std::io::Error::other)?;
        Ok(())
    });
    sim.client("dialer", async move {
        use crate::protocols::identify::{IdentifyCallback, IdentifyProtocol};
        use p2p::service::ProtocolHandle;
        let connected = Arc::new(AtomicUsize::new(0));
        let disconnected = Arc::new(AtomicUsize::new(0));
        let callback = IdentifyCallback::new(
            Arc::clone(&second),
            "dst".into(),
            "dst-test".into(),
            crate::Flags::COMPATIBILITY,
        );
        let identify = SupportProtocols::Identify.build_meta_with_service_handle(move || {
            ProtocolHandle::Callback(Box::new(IdentifyProtocol::new(callback)))
        });
        let feeler_state = Arc::clone(&second);
        let observed_connected = Arc::clone(&connected);
        let observed_disconnected = Arc::clone(&disconnected);
        let feeler = SupportProtocols::Feeler.build_meta_with_service_handle(move || {
            ProtocolHandle::Callback(Box::new(ObservedFeeler {
                inner: crate::protocols::feeler::Feeler::new(feeler_state),
                connected: observed_connected,
                disconnected: observed_disconnected,
            }))
        });
        let mut service = ServiceBuilder::default()
            .insert_protocol(identify)
            .insert_protocol(feeler)
            .handshake_type(second.local_private_key().clone().into())
            .forever(true)
            .build(EventHandler {
                network_state: Arc::clone(&second),
            });
        let control = service.control().clone();
        let task = tokio::spawn(async move { service.run().await });
        let mut dials = crate::simulation::dial_requests(&second);
        let p2p_control: crate::ServiceControl = control.clone().into();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut unavailable = address.clone();
        let peer_id = unavailable.pop().expect("peer ID");
        unavailable.pop();
        unavailable.push(p2p::multiaddr::Protocol::Tcp(7898));
        unavailable.push(peer_id);
        second.dial_feeler(&p2p_control, unavailable.clone());
        let (dial_addr, target) = dials.recv().await.unwrap();
        assert!(
            crate::simulation::dial(&second, &control, dial_addr, target)
                .await
                .is_err()
        );
        assert!(!second.with_peer_registry(|registry| registry.is_feeler(&unavailable)));
        assert!(
            second.can_dial(&unavailable),
            "failed probe left a pending dial"
        );
        second
            .with_peer_store_mut(|store| {
                store.add_addr(address.clone(), crate::Flags::COMPATIBILITY)
            })
            .unwrap();
        let outbound = crate::services::outbound_peer::OutboundPeerService::new(
            Arc::clone(&second),
            control.clone().into(),
            Duration::from_secs(1),
            crate::network::TransportType::Tcp,
        );
        let outbound_task = tokio::spawn(outbound);
        let (dial_addr, target) = tokio::time::timeout(Duration::from_secs(5), dials.recv())
            .await?
            .expect("outbound service must schedule a feeler");
        assert_eq!(dial_addr, address);
        assert!(second.with_peer_registry(|registry| registry.is_feeler(&address)));
        let attempted_at = second
            .with_peer_store_mut(|store| {
                store
                    .addr_manager()
                    .get(&address)
                    .map(|info| info.last_tried_at_ms)
            })
            .expect("address must remain in the peer store");
        assert!(attempted_at > 0);
        assert!(
            crate::simulation::dial(&second, &control, dial_addr, target)
                .await
                .is_err()
        );
        assert!(!second.with_peer_registry(|registry| registry.is_feeler(&address)));
        start_listener.send(true)?;
        listening.changed().await?;
        let remaining_ms = attempted_at
            .saturating_add(60_000)
            .checked_sub(ckb_systemtime::unix_time_as_millis())
            .and_then(|remaining| remaining.checked_sub(1))
            .expect("listener must start before the retry deadline");
        assert!(remaining_ms > 0, "retry window must still be open");
        assert!(
            tokio::time::timeout(Duration::from_millis(remaining_ms), dials.recv())
                .await
                .is_err(),
            "feeler retried before its cooldown expired"
        );
        // The attempt is still recent at exactly 60 seconds; the outbound
        // service's next one-second tick is the first opportunity to retry.
        tokio::time::sleep(Duration::from_millis(2)).await;
        assert!(dials.try_recv().is_err(), "feeler retried at the deadline");
        let (dial_addr, target) = tokio::time::timeout(Duration::from_secs(5), dials.recv())
            .await?
            .expect("outbound service must retry the feeler");
        assert_eq!(dial_addr, address);
        assert!(second.with_peer_registry(|registry| registry.is_feeler(&address)));
        crate::simulation::dial(&second, &control, dial_addr, target).await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let refreshed = second.with_peer_store_mut(|store| {
                    store.addr_manager().get(&address).is_some_and(|info| {
                        info.last_connected_at_ms > attempted_at && info.attempts_count == 0
                    })
                });
                let cleaned = !second.with_peer_registry(|registry| registry.is_feeler(&address));
                if refreshed
                    && cleaned
                    && second.can_dial(&address)
                    && connected.load(Ordering::Acquire) == 1
                    && disconnected.load(Ordering::Acquire) == 1
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(std::io::Error::other)?;
        outbound_task.abort();
        let _ = outbound_task.await;
        done.send(true)?;
        control.shutdown().await.map_err(std::io::Error::other)?;
        task.await.map_err(std::io::Error::other)?;
        Ok(())
    });
    crate::with_simulation_seed(7, || {
        ckb_systemtime::with_simulation_clock(
            || turmoil::since_epoch().map(|time| u64::try_from(time.as_millis()).unwrap()),
            || sim.run(),
        )
    })
    .unwrap();
}

#[cfg(feature = "turmoil-transport")]
#[test]
fn outbound_service_dials_through_simulation_transport() {
    let first_dir = tempfile::tempdir().unwrap();
    let second_dir = tempfile::tempdir().unwrap();
    let first = Arc::new(
        NetworkState::from_config(NetworkConfig {
            path: first_dir.path().to_path_buf(),
            max_peers: 19,
            max_outbound_peers: 5,
            ..Default::default()
        })
        .unwrap(),
    );
    let mut sim = turmoil::Builder::new()
        .rng_seed(7)
        .simulation_duration(Duration::from_secs(15))
        .build();
    let listener_ip = sim.lookup("listener");
    let mut address =
        p2p::utils::socketaddr_to_multiaddr(std::net::SocketAddr::new(listener_ip, 7897));
    address.push(p2p::multiaddr::Protocol::P2P(std::borrow::Cow::Owned(
        first.local_peer_id().as_bytes().to_vec(),
    )));
    let second = Arc::new(
        NetworkState::from_config(NetworkConfig {
            path: second_dir.path().to_path_buf(),
            max_peers: 19,
            max_outbound_peers: 5,
            connect_outbound_interval_secs: 1,
            whitelist_peers: vec![address.clone()],
            ..Default::default()
        })
        .unwrap(),
    );
    let (finished, mut stopped) = tokio::sync::watch::channel(false);
    let (listening, mut listener_ready) = tokio::sync::watch::channel(false);
    sim.client("listener", async move {
        let flags = crate::Flags::SYNC | crate::Flags::DISCOVERY | crate::Flags::RELAY;
        let service = crate::NetworkService::new(
            first,
            vec![],
            vec![],
            ("dst".into(), "dst-test".into(), flags),
            crate::network::TransportType::Tcp,
        );
        let (_network, control, task) = service.start_simulation();
        let listener = turmoil::net::TcpListener::bind("0.0.0.0:7897").await?;
        let _blocked_listener = turmoil::net::TcpListener::bind("0.0.0.0:7899").await?;
        listening.send(true)?;
        crate::simulation::accept(&listener, &control).await?;
        stopped.changed().await?;
        control.shutdown().await.map_err(std::io::Error::other)?;
        task.await.map_err(std::io::Error::other)?;
        Ok(())
    });
    sim.client("dialer", async move {
        let flags = crate::Flags::SYNC | crate::Flags::DISCOVERY | crate::Flags::RELAY;
        let service = crate::NetworkService::new(
            Arc::clone(&second),
            vec![],
            vec![],
            ("dst".into(), "dst-test".into(), flags),
            crate::network::TransportType::Tcp,
        );
        let (_network, control, task) = service.start_simulation();
        let p2p_control: crate::ServiceControl = control.clone().into();
        second.dial_identify(&p2p_control, address.clone());
        assert!(second.can_dial(&address), "unexpected native dial");
        second.set_simulation_dialer(|_, _| Err("injected failure".into()));
        second.dial_identify(&p2p_control, address.clone());
        assert!(
            second.can_dial(&address),
            "failed enqueue left a pending dial"
        );
        let weak = Arc::downgrade(&second);
        second.set_simulation_dialer(move |addr, _| {
            weak.upgrade().unwrap().simulation_dial_failed(&addr);
            Ok(())
        });
        second.dial_identify(&p2p_control, address.clone());
        assert!(
            second.can_dial(&address),
            "immediate failure callback left a pending dial"
        );
        second.dial_feeler(&p2p_control, address.clone());
        assert!(!second.with_peer_registry(|reg| reg.is_feeler(&address)));
        assert!(second.can_dial(&address), "failed feeler blocked retry");
        let mut dial_rx = crate::simulation::dial_requests(&second);
        listener_ready.changed().await?;
        let mut failed_addr = address.clone();
        let peer_id = failed_addr.pop().unwrap();
        failed_addr.pop();
        failed_addr.push(p2p::multiaddr::Protocol::Tcp(7898));
        failed_addr.push(peer_id);
        second.dial_identify(&p2p_control, failed_addr.clone());
        let (addr, target) = dial_rx.recv().await.unwrap();
        assert_eq!(addr, failed_addr);
        assert!(
            crate::simulation::dial(&second, &control, addr, target)
                .await
                .is_err()
        );
        assert!(
            second.can_dial(&failed_addr),
            "failed virtual connect left a pending dial"
        );
        second.dial_identify(&p2p_control, failed_addr.clone());
        let (addr, target) = dial_rx.recv().await.unwrap();
        let unpolled = crate::simulation::dial(&second, &control, addr, target);
        drop(unpolled);
        assert!(
            second.can_dial(&failed_addr),
            "unpolled virtual connect left a pending dial"
        );
        let mut blocked_addr = address.clone();
        let peer_id = blocked_addr.pop().unwrap();
        blocked_addr.pop();
        blocked_addr.push(p2p::multiaddr::Protocol::Tcp(7899));
        blocked_addr.push(peer_id);
        second.dial_identify(&p2p_control, blocked_addr.clone());
        let (addr, target) = dial_rx.recv().await.unwrap();
        assert_eq!(addr, blocked_addr);
        let state = Arc::clone(&second);
        let dial_control = control.clone();
        let dial = tokio::spawn(async move {
            crate::simulation::dial(&state, &dial_control, addr, target).await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !dial.is_finished(),
            "unaccepted connect unexpectedly finished"
        );
        dial.abort();
        let _ = dial.await;
        assert!(
            second.can_dial(&blocked_addr),
            "cancelled virtual connect left a pending dial"
        );
        let (dial_addr, target) = tokio::time::timeout(Duration::from_secs(5), dial_rx.recv())
            .await?
            .unwrap();
        assert_eq!(dial_addr, address);
        assert!(
            !second.can_dial(&address),
            "pending dial was not registered"
        );
        crate::simulation::dial(&second, &control, dial_addr, target).await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !second.with_peer_registry(|registry| {
                registry
                    .peers()
                    .values()
                    .any(|peer| peer.identify_info.is_some())
            }) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await?;
        assert!(
            !second.can_dial(&address),
            "connected peer should not be dialed again"
        );
        finished.send(true)?;
        control.shutdown().await.map_err(std::io::Error::other)?;
        task.await.map_err(std::io::Error::other)?;
        Ok(())
    });
    ckb_systemtime::with_simulation_clock(
        || turmoil::since_epoch().map(|time| u64::try_from(time.as_millis()).unwrap()),
        || sim.run(),
    )
    .unwrap();
}
