use crate::discovery::{DiscoveredPeer, DiscoveryConfig, spawn_lan_discovery};
use crate::framing::{
    read_clipboard_message, read_control_message, read_stream_kind, read_transfer_message,
    write_clipboard_message, write_control_message, write_stream_kind, write_transfer_message,
};
use crate::tls::{
    NodeIdentity, TlsError, TrustStore, build_quic_configs, extract_peer_fingerprint,
};
use quinn::{Connection, Endpoint};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Notify, mpsc};
use tracing::{debug, info, warn};
use zapmouse_protocol::{
    CertFingerprint, ClipboardMessage, ControlMessage, DatagramPacket, PROTOCOL_VERSION, PeerId,
    ScreenTopology, StreamKind, TransferMessage, TransferMode, compute_pairing_proof,
    decode_datagram, encode_datagram, encode_datagram_into,
};
use zapmouse_transfer::{
    DEFAULT_TRANSFER_CHUNK_BYTES, FILE_TRANSFER_STREAM_PRIORITY,
    allocate_non_colliding_top_levels, build_transfer_header, build_transfer_plan,
    clipboard_staging_dir, remap_relative_path, resolve_safe_destination,
};

const CONTROL_STREAM_PRIORITY: i32 = 100;
const CLIPBOARD_STREAM_PRIORITY: i32 = 0;

#[derive(Debug, Error)]
pub enum NetError {
    #[error("TLS configuration error: {0}")]
    Tls(#[from] TlsError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone)]
pub enum NetEvent {
    PeerConnected {
        peer_id: PeerId,
        hostname: String,
        fingerprint: CertFingerprint,
        addr: SocketAddr,
        topology: ScreenTopology,
    },
    PeerDisconnected {
        peer_id: PeerId,
        reason: String,
    },
    PeerPaired {
        peer_id: PeerId,
        hostname: String,
        fingerprint: CertFingerprint,
        addr: SocketAddr,
    },
    PairingFailed {
        reason: String,
    },
    PeerDiscovered(DiscoveredPeer),
    ControlMessage {
        peer_id: PeerId,
        msg: ControlMessage,
    },
    MouseMoveDelta {
        peer_id: PeerId,
        session_epoch: u16,
        dx: i32,
        dy: i32,
    },
    PeerRtt {
        peer_id: PeerId,
        rtt_us: u64,
    },
    PeerActivity {
        peer_id: PeerId,
    },
    ClipboardReceived {
        peer_id: PeerId,
        msg: ClipboardMessage,
    },
    FileTransferCompleted {
        peer_id: PeerId,
        transfer_id: u64,
        mode: TransferMode,
        root_paths: Vec<PathBuf>,
        total_bytes: u64,
    },
    FileTransferFailed {
        peer_id: PeerId,
        transfer_id: u64,
        reason: String,
    },
}

#[derive(Debug)]
pub enum NetCommand {
    SendControl {
        peer_id: PeerId,
        msg: ControlMessage,
    },
    SendDatagram {
        peer_id: PeerId,
        pkt: DatagramPacket,
    },
    SendClipboard {
        peer_id: PeerId,
        msg: ClipboardMessage,
    },
    SendFiles {
        peer_id: PeerId,
        transfer_id: u64,
        mode: TransferMode,
        paths: Vec<PathBuf>,
        max_total_bytes: Option<u64>,
    },
    SetDropDirectory(PathBuf),
    UpdateLocalTopology(ScreenTopology),
    StartPairHost {
        pin: String,
        ttl: Duration,
    },
    PairJoin {
        pin: String,
        target_addr: Option<SocketAddr>,
    },
    SetStaticPeerAddr {
        peer_id: PeerId,
        addr: SocketAddr,
    },
    TriggerReconnectBurst,
    Shutdown,
}

#[derive(Clone)]
struct PeerChannel {
    control_tx: mpsc::Sender<ControlMessage>,
    datagram_tx: mpsc::Sender<DatagramPacket>,
    connection: Connection,
}

#[derive(Clone)]
pub struct NetworkConfig {
    pub local_node_id: PeerId,
    pub local_hostname: String,
    pub listen_port: u16,
    pub discovery_port: u16,
    pub identity: NodeIdentity,
    pub trust: TrustStore,
    pub initial_topology: ScreenTopology,
    pub static_peers: HashMap<PeerId, SocketAddr>,
    pub drop_directory: PathBuf,
}

/// Direct zero-hop QUIC datagram transmitter shared with the coordinator so 1000Hz+
/// mouse deltas bypass channel queues and ship straight to the QUIC socket with zero heap allocs.
#[derive(Clone, Default)]
pub struct FastDatagramTx {
    conns: Arc<RwLock<HashMap<PeerId, Connection>>>,
}

impl FastDatagramTx {
    pub fn send_mouse_delta(&self, peer_id: PeerId, session_epoch: u16, seq: u32, dx: i32, dy: i32) {
        if dx == 0 && dy == 0 {
            return;
        }
        let Ok(guard) = self.conns.read() else {
            return;
        };
        let Some(conn) = guard.get(&peer_id) else {
            return;
        };
        let pkt = DatagramPacket::MouseMoveDelta {
            session_epoch,
            seq,
            dx,
            dy,
        };
        let mut stack_buf = [0u8; 32];
        if let Ok(slice) = encode_datagram_into(&pkt, &mut stack_buf) {
            let _ = conn.send_datagram(slice.to_vec().into());
        }
    }

    fn insert(&self, peer_id: PeerId, conn: Connection) {
        if let Ok(mut guard) = self.conns.write() {
            guard.insert(peer_id, conn);
        }
    }

    fn remove_if_stable(&self, peer_id: PeerId, stable_id: usize) {
        if let Ok(mut guard) = self.conns.write() {
            if guard
                .get(&peer_id)
                .is_some_and(|c| c.stable_id() == stable_id)
            {
                guard.remove(&peer_id);
            }
        }
    }
}

/// Lock-free atomic timestamp map updated directly inside QUIC socket readers on EVERY received
/// packet (Ping, Pong, MouseMoveDelta, ControlMessage) so watchdog checks can never be starved.
#[derive(Clone)]
pub struct PeerLiveness {
    epoch: Instant,
    last_rx_ms: Arc<RwLock<HashMap<PeerId, Arc<AtomicU64>>>>,
}

impl PeerLiveness {
    fn new(epoch: Instant) -> Self {
        Self {
            epoch,
            last_rx_ms: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    fn register(&self, peer_id: PeerId) -> Arc<AtomicU64> {
        let now = self.now_ms();
        if let Ok(mut guard) = self.last_rx_ms.write() {
            let entry = guard
                .entry(peer_id)
                .or_insert_with(|| Arc::new(AtomicU64::new(now)));
            entry.store(now, Ordering::Release);
            return Arc::clone(entry);
        }
        Arc::new(AtomicU64::new(now))
    }

    pub fn millis_since_last_rx(&self, peer_id: PeerId) -> Option<u64> {
        let guard = self.last_rx_ms.read().ok()?;
        let atom = guard.get(&peer_id)?;
        let last = atom.load(Ordering::Acquire);
        Some(self.now_ms().saturating_sub(last))
    }
}

pub struct NetworkHandle {
    pub commands: mpsc::Sender<NetCommand>,
    pub events: mpsc::Receiver<NetEvent>,
    pub fast_datagram: FastDatagramTx,
    pub liveness: PeerLiveness,
}

pub fn start_network(cfg: NetworkConfig) -> Result<NetworkHandle, NetError> {
    let (server_cfg, client_cfg) = build_quic_configs(&cfg.identity, cfg.trust.clone())?;
    let bind_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, cfg.listen_port));

    // Configure generous 512 KB OS UDP buffers to prevent micro-drops under 1000Hz-8000Hz mouse bursts.
    let sock = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )?;
    let _ = sock.set_send_buffer_size(512 * 1024);
    let _ = sock.set_recv_buffer_size(512 * 1024);
    sock.set_nonblocking(true)?;
    sock.bind(&bind_addr.into())?;
    let std_udp: std::net::UdpSocket = sock.into();

    let mut endpoint = Endpoint::new(
        quinn::EndpointConfig::default(),
        Some(server_cfg),
        std_udp,
        Arc::new(quinn::TokioRuntime),
    )?;
    endpoint.set_default_client_config(client_cfg);

    let (cmd_tx, cmd_rx) = mpsc::channel::<NetCommand>(4096);
    let (event_tx, event_rx) = mpsc::channel::<NetEvent>(4096);
    let fast_datagram = FastDatagramTx::default();
    let clock_epoch = Instant::now();
    let liveness = PeerLiveness::new(clock_epoch);

    tokio::spawn(run_network_supervisor(
        cfg,
        endpoint,
        cmd_rx,
        event_tx,
        fast_datagram.clone(),
        liveness.clone(),
        clock_epoch,
    ));

    Ok(NetworkHandle {
        commands: cmd_tx,
        events: event_rx,
        fast_datagram,
        liveness,
    })
}

struct SharedNetState {
    local_node_id: PeerId,
    local_hostname: String,
    local_fp: CertFingerprint,
    trust: TrustStore,
    topology: RwLock<ScreenTopology>,
    drop_directory: RwLock<PathBuf>,
    liveness: PeerLiveness,
    clock_epoch: Instant,
}

impl SharedNetState {
    fn now_us(&self) -> u64 {
        self.clock_epoch.elapsed().as_micros() as u64
    }

    fn now_ms(&self) -> u64 {
        self.clock_epoch.elapsed().as_millis() as u64
    }
}

enum InternalEvent {
    SessionEstablished {
        peer_id: PeerId,
        hostname: String,
        fingerprint: CertFingerprint,
        addr: SocketAddr,
        topology: ScreenTopology,
        channel: PeerChannel,
        newly_paired: bool,
    },
    SessionClosed {
        peer_id: PeerId,
        stable_id: usize,
        reason: String,
    },
}

async fn run_network_supervisor(
    cfg: NetworkConfig,
    endpoint: Endpoint,
    mut cmd_rx: mpsc::Receiver<NetCommand>,
    event_tx: mpsc::Sender<NetEvent>,
    fast_datagram: FastDatagramTx,
    liveness: PeerLiveness,
    clock_epoch: Instant,
) {
    info!(
        "QUIC server listening on UDP :{} (fingerprint {})",
        cfg.listen_port,
        cfg.identity.fingerprint.short_display()
    );

    let shared = Arc::new(SharedNetState {
        local_node_id: cfg.local_node_id,
        local_hostname: cfg.local_hostname.clone(),
        local_fp: cfg.identity.fingerprint,
        trust: cfg.trust.clone(),
        topology: RwLock::new(cfg.initial_topology.clone()),
        drop_directory: RwLock::new(cfg.drop_directory.clone()),
        liveness,
        clock_epoch,
    });

    let burst_notify = Arc::new(Notify::new());
    let (disc_tx, mut disc_rx) = mpsc::channel::<DiscoveredPeer>(64);
    let _discovery_task = spawn_lan_discovery(
        DiscoveryConfig {
            local_node_id: cfg.local_node_id,
            local_hostname: cfg.local_hostname.clone(),
            quic_port: cfg.listen_port,
            discovery_port: cfg.discovery_port,
            cert_fp: cfg.identity.fingerprint,
            trust: cfg.trust.clone(),
        },
        Arc::clone(&burst_notify),
        disc_tx,
    );

    // Fire an initial LAN discovery burst right away.
    burst_notify.notify_one();

    let (internal_tx, mut internal_rx) = mpsc::channel::<InternalEvent>(128);
    let mut active_peers: HashMap<PeerId, PeerChannel> = HashMap::new();
    let static_peer_ids: std::collections::HashSet<PeerId> = cfg.static_peers.keys().copied().collect();
    let mut known_addrs: HashMap<PeerId, SocketAddr> = cfg.static_peers;
    let mut pairing_hosts: HashMap<PeerId, SocketAddr> = HashMap::new();
    let mut dial_in_flight: HashMap<SocketAddr, Instant> = HashMap::new();
    let mut pending_join_pin: Option<String> = None;

    // Immediately attempt reconnecting to previously known trusted peers right at startup!
    for (&peer_id, &addr) in &known_addrs {
        if shared.local_node_id > peer_id || static_peer_ids.contains(&peer_id) {
            if can_dial(&mut dial_in_flight, addr) {
                spawn_client_dial(
                    endpoint.clone(),
                    addr,
                    None,
                    Arc::clone(&shared),
                    event_tx.clone(),
                    internal_tx.clone(),
                );
            }
        }
    }

    let mut reconnect_tick = tokio::time::interval(Duration::from_secs(2));
    reconnect_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut static_fallback_tick: u32 = 0;

    loop {
        tokio::select! {
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else {
                    break;
                };
                let shared_c = Arc::clone(&shared);
                let ev_tx = event_tx.clone();
                let int_tx = internal_tx.clone();
                tokio::spawn(async move {
                    match incoming.await {
                        Ok(conn) => {
                            handle_server_connection(conn, shared_c, ev_tx, int_tx).await;
                        }
                        Err(e) => {
                            debug!("Incoming QUIC handshake rejected/failed: {e}");
                        }
                    }
                });
            }

            Some(peer) = disc_rx.recv() => {
                let _ = event_tx.try_send(NetEvent::PeerDiscovered(peer.clone()));
                known_addrs.insert(peer.node_id, peer.quic_addr);

                if peer.pairing_open {
                    pairing_hosts.insert(peer.node_id, peer.quic_addr);
                    if let Some(pin) = pending_join_pin.take() {
                        spawn_client_dial(
                            endpoint.clone(),
                            peer.quic_addr,
                            Some(pin),
                            Arc::clone(&shared),
                            event_tx.clone(),
                            internal_tx.clone(),
                        );
                        continue;
                    }
                } else {
                    pairing_hosts.remove(&peer.node_id);
                }

                // Deterministic connection tie-breaking: higher PeerId initiates outbound QUIC.
                if !active_peers.contains_key(&peer.node_id)
                    && shared.local_node_id > peer.node_id
                    && can_dial(&mut dial_in_flight, peer.quic_addr)
                {
                    spawn_client_dial(
                        endpoint.clone(),
                        peer.quic_addr,
                        None,
                        Arc::clone(&shared),
                        event_tx.clone(),
                        internal_tx.clone(),
                    );
                }
            }

            _ = reconnect_tick.tick() => {
                // Retry static or previously discovered trusted peers if disconnected.
                let now = Instant::now();
                dial_in_flight.retain(|_, ts| now.saturating_duration_since(*ts) < Duration::from_secs(3));
                static_fallback_tick = static_fallback_tick.wrapping_add(1);

                for (&peer_id, &addr) in &known_addrs {
                    if active_peers.contains_key(&peer_id) {
                        continue;
                    }
                    let should_dial = shared.local_node_id > peer_id
                        || (static_peer_ids.contains(&peer_id) && static_fallback_tick % 3 == 0);
                    if should_dial && can_dial(&mut dial_in_flight, addr) {
                        spawn_client_dial(
                            endpoint.clone(),
                            addr,
                            None,
                            Arc::clone(&shared),
                            event_tx.clone(),
                            internal_tx.clone(),
                        );
                    }
                }
            }

            Some(ev) = internal_rx.recv() => {
                match ev {
                    InternalEvent::SessionEstablished {
                        peer_id,
                        hostname,
                        fingerprint,
                        addr,
                        topology,
                        channel,
                        newly_paired,
                    } => {
                        fast_datagram.insert(peer_id, channel.connection.clone());
                        if let Some(old) = active_peers.insert(peer_id, channel) {
                            old.connection.close(0u32.into(), b"replaced");
                        }
                        known_addrs.insert(peer_id, addr);
                        if newly_paired {
                            shared.trust.close_pairing();
                            let _ = event_tx.try_send(NetEvent::PeerPaired {
                                peer_id,
                                hostname: hostname.clone(),
                                fingerprint,
                                addr,
                            });
                        }
                        let _ = event_tx.try_send(NetEvent::PeerConnected {
                            peer_id,
                            hostname,
                            fingerprint,
                            addr,
                            topology,
                        });
                    }
                    InternalEvent::SessionClosed { peer_id, stable_id, reason } => {
                        fast_datagram.remove_if_stable(peer_id, stable_id);
                        let should_remove = active_peers
                            .get(&peer_id)
                            .is_some_and(|ch| ch.connection.stable_id() == stable_id);
                        if should_remove {
                            active_peers.remove(&peer_id);
                            let _ = event_tx.try_send(NetEvent::PeerDisconnected { peer_id, reason });
                        }
                    }
                }
            }

            Some(cmd) = cmd_rx.recv() => {
                match cmd {
                    NetCommand::SendControl { peer_id, msg } => {
                        if let Some(ch) = active_peers.get(&peer_id) {
                            let _ = ch.control_tx.try_send(msg);
                        }
                    }
                    NetCommand::SendDatagram { peer_id, pkt } => {
                        if let Some(ch) = active_peers.get(&peer_id) {
                            let _ = ch.datagram_tx.try_send(pkt);
                        }
                    }
                    NetCommand::SendClipboard { peer_id, msg } => {
                        if let Some(ch) = active_peers.get(&peer_id) {
                            let conn = ch.connection.clone();
                            tokio::spawn(async move {
                                if let Err(e) = send_clipboard_stream(conn, msg).await {
                                    warn!("Failed to send clipboard stream to {peer_id:?}: {e}");
                                }
                            });
                        }
                    }
                    NetCommand::SendFiles {
                        peer_id,
                        transfer_id,
                        mode,
                        paths,
                        max_total_bytes,
                    } => {
                        if let Some(ch) = active_peers.get(&peer_id) {
                            let conn = ch.connection.clone();
                            let ev_tx = event_tx.clone();
                            tokio::spawn(async move {
                                if let Err(reason) =
                                    send_files_stream(conn, transfer_id, mode, paths, max_total_bytes).await
                                {
                                    warn!("File transfer #{transfer_id} to {peer_id:?} failed: {reason}");
                                    let _ = ev_tx.try_send(NetEvent::FileTransferFailed {
                                        peer_id,
                                        transfer_id,
                                        reason,
                                    });
                                }
                            });
                        }
                    }
                    NetCommand::SetDropDirectory(dir) => {
                        if let Ok(mut w) = shared.drop_directory.write() {
                            *w = dir;
                        }
                    }
                    NetCommand::UpdateLocalTopology(topo) => {
                        if let Ok(mut w) = shared.topology.write() {
                            *w = topo.clone();
                        }
                        for ch in active_peers.values() {
                            let _ = ch.control_tx.try_send(ControlMessage::TopologyUpdate {
                                topology: topo.clone(),
                            });
                        }
                    }
                    NetCommand::StartPairHost { pin, ttl } => {
                        shared.trust.open_pairing(pin, ttl, true);
                        burst_notify.notify_one();
                    }
                    NetCommand::PairJoin { pin, target_addr } => {
                        shared.trust.open_pairing(pin.clone(), Duration::from_secs(120), false);
                        if let Some(addr) = target_addr {
                            spawn_client_dial(
                                endpoint.clone(),
                                addr,
                                Some(pin),
                                Arc::clone(&shared),
                                event_tx.clone(),
                                internal_tx.clone(),
                            );
                        } else if let Some(&addr) = pairing_hosts.values().next() {
                            spawn_client_dial(
                                endpoint.clone(),
                                addr,
                                Some(pin),
                                Arc::clone(&shared),
                                event_tx.clone(),
                                internal_tx.clone(),
                            );
                        } else {
                            // Wait for a LAN peer advertising pairing_open=true and auto-connect immediately.
                            pending_join_pin = Some(pin);
                            burst_notify.notify_one();
                        }
                    }
                    NetCommand::SetStaticPeerAddr { peer_id, addr } => {
                        known_addrs.insert(peer_id, addr);
                        if !active_peers.contains_key(&peer_id) {
                            spawn_client_dial(
                                endpoint.clone(),
                                addr,
                                None,
                                Arc::clone(&shared),
                                event_tx.clone(),
                                internal_tx.clone(),
                            );
                        }
                    }
                    NetCommand::TriggerReconnectBurst => {
                        dial_in_flight.clear();
                        burst_notify.notify_one();
                        for (&peer_id, &addr) in &known_addrs {
                            if !active_peers.contains_key(&peer_id) && shared.local_node_id > peer_id {
                                spawn_client_dial(
                                    endpoint.clone(),
                                    addr,
                                    None,
                                    Arc::clone(&shared),
                                    event_tx.clone(),
                                    internal_tx.clone(),
                                );
                            }
                        }
                    }
                    NetCommand::Shutdown => {
                        for ch in active_peers.values() {
                            ch.connection.close(0u32.into(), b"shutdown");
                        }
                        endpoint.close(0u32.into(), b"shutdown");
                        break;
                    }
                }
            }
        }
    }
}

fn can_dial(map: &mut HashMap<SocketAddr, Instant>, addr: SocketAddr) -> bool {
    let now = Instant::now();
    if let Some(prev) = map.get(&addr) {
        if now.saturating_duration_since(*prev) < Duration::from_secs(2) {
            return false;
        }
    }
    map.insert(addr, now);
    true
}

fn spawn_client_dial(
    endpoint: Endpoint,
    addr: SocketAddr,
    pair_pin: Option<String>,
    shared: Arc<SharedNetState>,
    event_tx: mpsc::Sender<NetEvent>,
    internal_tx: mpsc::Sender<InternalEvent>,
) {
    tokio::spawn(async move {
        let connecting = match endpoint.connect(addr, "zapmouse.local") {
            Ok(c) => c,
            Err(e) => {
                warn!("QUIC connect setup to {addr} failed: {e}");
                if pair_pin.is_some() {
                    let _ = event_tx.try_send(NetEvent::PairingFailed {
                        reason: format!("Connessione a {addr} fallita: {e}"),
                    });
                }
                return;
            }
        };

        let conn = match tokio::time::timeout(Duration::from_secs(5), connecting).await {
            Ok(Ok(conn)) => conn,
            Ok(Err(e)) => {
                debug!("QUIC connect to {addr} failed: {e}");
                if pair_pin.is_some() {
                    let _ = event_tx.try_send(NetEvent::PairingFailed {
                        reason: format!("Handshake TLS/QUIC verso {addr} fallito: {e}"),
                    });
                }
                return;
            }
            Err(_) => {
                debug!("QUIC connect to {addr} timed out");
                if pair_pin.is_some() {
                    let _ = event_tx.try_send(NetEvent::PairingFailed {
                        reason: format!("Timeout connessione verso {addr}"),
                    });
                }
                return;
            }
        };

        handle_client_connection(conn, pair_pin, shared, event_tx, internal_tx).await;
    });
}

async fn handle_server_connection(
    conn: Connection,
    shared: Arc<SharedNetState>,
    event_tx: mpsc::Sender<NetEvent>,
    internal_tx: mpsc::Sender<InternalEvent>,
) {
    let Some(peer_fp) = extract_peer_fingerprint(&conn) else {
        conn.close(1u32.into(), b"missing-cert");
        return;
    };

    let (mut send, mut recv) = match conn.accept_bi().await {
        Ok(pair) => pair,
        Err(_) => return,
    };
    let _ = send.set_priority(CONTROL_STREAM_PRIORITY);

    if read_stream_kind(&mut recv).await.ok() != Some(StreamKind::Control) {
        conn.close(1u32.into(), b"bad-stream-kind");
        return;
    }

    let (peer_id, peer_hostname, peer_topology) = match read_control_message(&mut recv).await {
        Ok(ControlMessage::Hello {
            protocol_version,
            node_id,
            hostname,
            topology,
        }) if protocol_version == PROTOCOL_VERSION => (node_id, hostname, topology),
        _ => {
            conn.close(1u32.into(), b"bad-hello");
            return;
        }
    };

    let already_trusted = shared.trust.is_trusted(&peer_fp);
    let pairing_active = shared.trust.active_pairing();
    let local_topo = shared.topology.read().map(|t| t.clone()).unwrap_or_else(|_| {
        ScreenTopology::single_monitor(1920, 1080)
    });

    if !already_trusted && pairing_active.is_none() {
        let _ = write_control_message(
            &mut send,
            &ControlMessage::HelloAck {
                protocol_version: PROTOCOL_VERSION,
                node_id: shared.local_node_id,
                hostname: shared.local_hostname.clone(),
                topology: local_topo,
                trusted: false,
                pairing_required: false,
            },
        )
        .await;
        conn.close(2u32.into(), b"untrusted");
        return;
    }

    if write_control_message(
        &mut send,
        &ControlMessage::HelloAck {
            protocol_version: PROTOCOL_VERSION,
            node_id: shared.local_node_id,
            hostname: shared.local_hostname.clone(),
            topology: local_topo,
            trusted: already_trusted,
            pairing_required: !already_trusted,
        },
    )
    .await
    .is_err()
    {
        return;
    }

    let mut newly_paired = false;
    if !already_trusted {
        let Some(pairing) = pairing_active else {
            conn.close(2u32.into(), b"pairing-closed");
            return;
        };
        let mut server_nonce = [0u8; 32];
        rand::fill(&mut server_nonce);

        if write_control_message(&mut send, &ControlMessage::PairChallenge { nonce: server_nonce })
            .await
            .is_err()
        {
            return;
        }

        let (client_nonce, client_proof) = match read_control_message(&mut recv).await {
            Ok(ControlMessage::PairVerify { nonce, proof }) => (nonce, proof),
            _ => {
                conn.close(3u32.into(), b"bad-pair-verify");
                return;
            }
        };

        let expected_client = compute_pairing_proof(
            &pairing.pin,
            &peer_fp,
            &shared.local_fp,
            &client_nonce,
            &server_nonce,
            b"client",
        );

        if client_proof != expected_client {
            let _ = write_control_message(
                &mut send,
                &ControlMessage::PairResult {
                    accepted: false,
                    proof: None,
                    reason: Some("PIN non valido".to_string()),
                },
            )
            .await;
            let _ = event_tx.try_send(NetEvent::PairingFailed {
                reason: format!("Tentativo pairing rifiutato da {peer_hostname}: PIN errato"),
            });
            conn.close(3u32.into(), b"wrong-pin");
            return;
        }

        let server_proof = compute_pairing_proof(
            &pairing.pin,
            &peer_fp,
            &shared.local_fp,
            &client_nonce,
            &server_nonce,
            b"server",
        );
        if write_control_message(
            &mut send,
            &ControlMessage::PairResult {
                accepted: true,
                proof: Some(server_proof),
                reason: None,
            },
        )
        .await
        .is_err()
        {
            return;
        }

        shared.trust.add_trusted(peer_fp);
        newly_paired = true;
    }

    promote_active_session(
        conn,
        send,
        recv,
        peer_id,
        peer_hostname,
        peer_fp,
        peer_topology,
        newly_paired,
        shared,
        event_tx,
        internal_tx,
    )
    .await;
}

async fn handle_client_connection(
    conn: Connection,
    pair_pin: Option<String>,
    shared: Arc<SharedNetState>,
    event_tx: mpsc::Sender<NetEvent>,
    internal_tx: mpsc::Sender<InternalEvent>,
) {
    let Some(peer_fp) = extract_peer_fingerprint(&conn) else {
        conn.close(1u32.into(), b"missing-cert");
        return;
    };

    let (mut send, mut recv) = match conn.open_bi().await {
        Ok(pair) => pair,
        Err(_) => return,
    };
    let _ = send.set_priority(CONTROL_STREAM_PRIORITY);

    if write_stream_kind(&mut send, StreamKind::Control)
        .await
        .is_err()
    {
        return;
    }

    let local_topo = shared.topology.read().map(|t| t.clone()).unwrap_or_else(|_| {
        ScreenTopology::single_monitor(1920, 1080)
    });

    if write_control_message(
        &mut send,
        &ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            node_id: shared.local_node_id,
            hostname: shared.local_hostname.clone(),
            topology: local_topo,
        },
    )
    .await
    .is_err()
    {
        return;
    }

    let (peer_id, peer_hostname, peer_topology, trusted, pairing_required) =
        match read_control_message(&mut recv).await {
            Ok(ControlMessage::HelloAck {
                protocol_version,
                node_id,
                hostname,
                topology,
                trusted,
                pairing_required,
            }) if protocol_version == PROTOCOL_VERSION => {
                (node_id, hostname, topology, trusted, pairing_required)
            }
            _ => {
                conn.close(1u32.into(), b"bad-hello-ack");
                return;
            }
        };

    let mut newly_paired = false;
    if pairing_required || (!trusted && pair_pin.is_some()) {
        let Some(pin) = pair_pin else {
            conn.close(2u32.into(), b"pin-required");
            return;
        };

        let server_nonce = match read_control_message(&mut recv).await {
            Ok(ControlMessage::PairChallenge { nonce }) => nonce,
            _ => {
                let _ = event_tx.try_send(NetEvent::PairingFailed {
                    reason: "Il peer remoto non ha accettato la sessione di pairing".to_string(),
                });
                conn.close(3u32.into(), b"no-challenge");
                return;
            }
        };

        let mut client_nonce = [0u8; 32];
        rand::fill(&mut client_nonce);
        let client_proof = compute_pairing_proof(
            &pin,
            &shared.local_fp,
            &peer_fp,
            &client_nonce,
            &server_nonce,
            b"client",
        );

        if write_control_message(
            &mut send,
            &ControlMessage::PairVerify {
                nonce: client_nonce,
                proof: client_proof,
            },
        )
        .await
        .is_err()
        {
            return;
        }

        match read_control_message(&mut recv).await {
            Ok(ControlMessage::PairResult {
                accepted: true,
                proof: Some(server_proof),
                ..
            }) => {
                let expected_server = compute_pairing_proof(
                    &pin,
                    &shared.local_fp,
                    &peer_fp,
                    &client_nonce,
                    &server_nonce,
                    b"server",
                );
                if server_proof != expected_server {
                    let _ = event_tx.try_send(NetEvent::PairingFailed {
                        reason: "Verifica mutua del certificato peer fallita".to_string(),
                    });
                    conn.close(3u32.into(), b"bad-server-proof");
                    return;
                }
                shared.trust.add_trusted(peer_fp);
                newly_paired = true;
            }
            Ok(ControlMessage::PairResult { reason, .. }) => {
                let _ = event_tx.try_send(NetEvent::PairingFailed {
                    reason: reason.unwrap_or_else(|| "PIN rifiutato dal peer".to_string()),
                });
                conn.close(3u32.into(), b"pair-rejected");
                return;
            }
            _ => {
                let _ = event_tx.try_send(NetEvent::PairingFailed {
                    reason: "Risposta pairing inattesa".to_string(),
                });
                conn.close(3u32.into(), b"bad-pair-result");
                return;
            }
        }
    } else if !trusted {
        conn.close(2u32.into(), b"untrusted");
        return;
    }

    promote_active_session(
        conn,
        send,
        recv,
        peer_id,
        peer_hostname,
        peer_fp,
        peer_topology,
        newly_paired,
        shared,
        event_tx,
        internal_tx,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn promote_active_session(
    conn: Connection,
    mut control_send: quinn::SendStream,
    mut control_recv: quinn::RecvStream,
    peer_id: PeerId,
    hostname: String,
    fingerprint: CertFingerprint,
    topology: ScreenTopology,
    newly_paired: bool,
    shared: Arc<SharedNetState>,
    event_tx: mpsc::Sender<NetEvent>,
    internal_tx: mpsc::Sender<InternalEvent>,
) {
    let addr = conn.remote_address();
    let stable_id = conn.stable_id();
    let rx_stamp = shared.liveness.register(peer_id);
    let (control_tx, mut control_rx) = mpsc::channel::<ControlMessage>(1024);
    let (datagram_tx, mut datagram_rx) = mpsc::channel::<DatagramPacket>(2048);

    let channel = PeerChannel {
        control_tx: control_tx.clone(),
        datagram_tx,
        connection: conn.clone(),
    };

    if internal_tx
        .send(InternalEvent::SessionEstablished {
            peer_id,
            hostname: hostname.clone(),
            fingerprint,
            addr,
            topology,
            channel,
            newly_paired,
        })
        .await
        .is_err()
    {
        return;
    }

    info!("QUIC KVM session active with {hostname} ({peer_id:?}) at {addr}");

    // 1) Reliable Control/Input Writer (Stream 0, priority +100)
    let ctrl_writer = tokio::spawn(async move {
        while let Some(msg) = control_rx.recv().await {
            if write_control_message(&mut control_send, &msg).await.is_err() {
                break;
            }
        }
    });

    // 2) Reliable Control/Input Reader (also updates atomic rx_stamp directly!)
    let ev_ctrl = event_tx.clone();
    let rx_stamp_ctrl = Arc::clone(&rx_stamp);
    let shared_ctrl = Arc::clone(&shared);
    let ctrl_reader = tokio::spawn(async move {
        loop {
            match read_control_message(&mut control_recv).await {
                Ok(msg) => {
                    rx_stamp_ctrl.store(shared_ctrl.now_ms(), Ordering::Release);
                    let _ = ev_ctrl.try_send(NetEvent::ControlMessage { peer_id, msg });
                }
                Err(_) => break,
            }
        }
    });

    // 3) Unreliable QUIC Datagram Writer with Smart 1000Hz+ Mouse Coalescing
    let conn_dgram_tx = conn.clone();
    let dgram_writer = tokio::spawn(async move {
        while let Some(first) = datagram_rx.recv().await {
            match first {
                DatagramPacket::MouseMoveDelta {
                    session_epoch,
                    mut seq,
                    mut dx,
                    mut dy,
                } => {
                    let mut extra: Vec<DatagramPacket> = Vec::new();
                    while let Ok(next) = datagram_rx.try_recv() {
                        match next {
                            DatagramPacket::MouseMoveDelta {
                                session_epoch: next_epoch,
                                seq: next_seq,
                                dx: ndx,
                                dy: ndy,
                            } if next_epoch == session_epoch => {
                                dx = dx.saturating_add(ndx);
                                dy = dy.saturating_add(ndy);
                                seq = next_seq;
                            }
                            other => extra.push(other),
                        }
                    }

                    if dx != 0 || dy != 0 {
                        let coalesced = DatagramPacket::MouseMoveDelta {
                            session_epoch,
                            seq,
                            dx,
                            dy,
                        };
                        if let Ok(bytes) = encode_datagram(&coalesced) {
                            let _ = conn_dgram_tx.send_datagram(bytes.into());
                        }
                    }

                    for pkt in extra {
                        if let Ok(bytes) = encode_datagram(&pkt) {
                            let _ = conn_dgram_tx.send_datagram(bytes.into());
                        }
                    }
                }
                other => {
                    if let Ok(bytes) = encode_datagram(&other) {
                        let _ = conn_dgram_tx.send_datagram(bytes.into());
                    }
                }
            }
        }
    });

    // 4) Unreliable QUIC Datagram Reader (instant Pong reply + unstarvable atomic liveness + mouse delta dispatch)
    let conn_dgram_rx = conn.clone();
    let ev_dgram = event_tx.clone();
    let shared_rx = Arc::clone(&shared);
    let rx_stamp_dgram = Arc::clone(&rx_stamp);
    let dgram_reader = tokio::spawn(async move {
        while let Ok(raw) = conn_dgram_rx.read_datagram().await {
            rx_stamp_dgram.store(shared_rx.now_ms(), Ordering::Release);
            if let Ok(pkt) = decode_datagram(&raw) {
                match pkt {
                    DatagramPacket::MouseMoveDelta {
                        session_epoch,
                        dx,
                        dy,
                        ..
                    } => {
                        let _ = ev_dgram.try_send(NetEvent::MouseMoveDelta {
                            peer_id,
                            session_epoch,
                            dx,
                            dy,
                        });
                    }
                    DatagramPacket::Ping { seq, sent_at_us } => {
                        let pong = DatagramPacket::Pong {
                            seq,
                            echo_sent_at_us: sent_at_us,
                        };
                        let mut buf = [0u8; 32];
                        if let Ok(slice) = encode_datagram_into(&pong, &mut buf) {
                            let _ = conn_dgram_rx.send_datagram(slice.to_vec().into());
                        }
                        let _ = ev_dgram.try_send(NetEvent::PeerActivity { peer_id });
                    }
                    DatagramPacket::Pong {
                        echo_sent_at_us, ..
                    } => {
                        let rtt_us = shared_rx.now_us().saturating_sub(echo_sent_at_us);
                        let _ = ev_dgram.try_send(NetEvent::PeerRtt { peer_id, rtt_us });
                    }
                }
            }
        }
    });

    // 5) Periodic Ping (every 40 ms datagram + every 240 ms reliable Stream 0 fallback) keeps live RTT
    //    fresh and prevents transient Wi-Fi UDP packet drops from ever tripping false watchdog kicks.
    let conn_ping = conn.clone();
    let shared_ping = Arc::clone(&shared);
    let ctrl_ping_tx = control_tx.clone();
    let ping_task = tokio::spawn(async move {
        let mut seq: u32 = 0;
        let mut ticker = tokio::time::interval(Duration::from_millis(40));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            seq = seq.wrapping_add(1);
            let now_us = shared_ping.now_us();
            let ping = DatagramPacket::Ping {
                seq,
                sent_at_us: now_us,
            };
            let mut buf = [0u8; 32];
            if let Ok(slice) = encode_datagram_into(&ping, &mut buf) {
                if conn_ping.send_datagram(slice.to_vec().into()).is_err() {
                    break;
                }
            }
            if seq % 6 == 0 {
                let _ = ctrl_ping_tx.try_send(ControlMessage::Heartbeat {
                    seq,
                    sent_at_us: now_us,
                });
            }
        }
    });

    // 6) Incoming Unidirectional Streams Reader: Stream 1 (Clipboard, prio 0) + Stream 2+ (Files, prio -100)
    let conn_uni = conn.clone();
    let ev_uni = event_tx.clone();
    let shared_uni = Arc::clone(&shared);
    let uni_reader = tokio::spawn(async move {
        while let Ok(recv) = conn_uni.accept_uni().await {
            let ev_c = ev_uni.clone();
            let sh_c = Arc::clone(&shared_uni);
            tokio::spawn(async move {
                handle_incoming_uni_stream(peer_id, recv, sh_c, ev_c).await;
            });
        }
    });

    // Wait for connection closure or control stream termination.
    let close_reason = tokio::select! {
        err = conn.closed() => format!("connection closed: {err}"),
        _ = ctrl_reader => "control stream ended".to_string(),
    };

    ctrl_writer.abort();
    dgram_writer.abort();
    dgram_reader.abort();
    ping_task.abort();
    uni_reader.abort();

    let _ = internal_tx
        .send(InternalEvent::SessionClosed {
            peer_id,
            stable_id,
            reason: close_reason,
        })
        .await;
}

async fn send_clipboard_stream(
    conn: Connection,
    msg: ClipboardMessage,
) -> Result<(), String> {
    let mut send = conn
        .open_uni()
        .await
        .map_err(|e| format!("open_uni clipboard failed: {e}"))?;
    let _ = send.set_priority(CLIPBOARD_STREAM_PRIORITY);
    write_stream_kind(&mut send, StreamKind::Clipboard)
        .await
        .map_err(|e| e.to_string())?;
    write_clipboard_message(&mut send, &msg)
        .await
        .map_err(|e| e.to_string())?;
    send.finish().map_err(|e| e.to_string())?;
    Ok(())
}

async fn send_files_stream(
    conn: Connection,
    transfer_id: u64,
    mode: TransferMode,
    paths: Vec<PathBuf>,
    max_total_bytes: Option<u64>,
) -> Result<(), String> {
    let plan = tokio::task::spawn_blocking(move || build_transfer_plan(&paths, max_total_bytes))
        .await
        .map_err(|e| format!("transfer planner panicked: {e}"))?
        .map_err(|e| e.to_string())?;

    let mut send = conn
        .open_uni()
        .await
        .map_err(|e| format!("open_uni file transfer failed: {e}"))?;
    // Lowest QUIC priority so bulk transfers NEVER introduce mouse latency!
    let _ = send.set_priority(FILE_TRANSFER_STREAM_PRIORITY);
    write_stream_kind(&mut send, StreamKind::FileTransfer)
        .await
        .map_err(|e| e.to_string())?;

    let header = build_transfer_header(
        transfer_id,
        mode,
        plan.total_bytes,
        plan.entries.iter().map(|e| e.meta.clone()).collect(),
    );
    write_transfer_message(&mut send, &header)
        .await
        .map_err(|e| e.to_string())?;

    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; DEFAULT_TRANSFER_CHUNK_BYTES];

    for (idx, entry) in plan.entries.iter().enumerate() {
        if entry.meta.is_dir {
            continue;
        }
        let mut file = tokio::fs::File::open(&entry.source_path)
            .await
            .map_err(|e| format!("open {:?}: {e}", entry.source_path))?;
        let mut offset: u64 = 0;
        loop {
            let n = file
                .read(&mut buf)
                .await
                .map_err(|e| format!("read {:?}: {e}", entry.source_path))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            let chunk = TransferMessage::Chunk {
                transfer_id,
                entry_index: idx as u32,
                offset,
                data: buf[..n].to_vec(),
            };
            write_transfer_message(&mut send, &chunk)
                .await
                .map_err(|e| e.to_string())?;
            offset += n as u64;
        }
    }

    let digest = hasher.finalize();
    let mut sha256 = [0u8; 32];
    sha256.copy_from_slice(&digest);
    write_transfer_message(
        &mut send,
        &TransferMessage::Complete {
            transfer_id,
            sha256,
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    send.finish().map_err(|e| e.to_string())?;
    info!(
        "Sent file transfer #{transfer_id} ({:?}, {} entry/ies, {} bytes)",
        mode,
        plan.entries.len(),
        plan.total_bytes
    );
    Ok(())
}

async fn handle_incoming_uni_stream(
    peer_id: PeerId,
    mut recv: quinn::RecvStream,
    shared: Arc<SharedNetState>,
    event_tx: mpsc::Sender<NetEvent>,
) {
    let Ok(kind) = read_stream_kind(&mut recv).await else {
        return;
    };
    match kind {
        StreamKind::Clipboard => match read_clipboard_message(&mut recv).await {
            Ok(msg) => {
                let _ = event_tx.try_send(NetEvent::ClipboardReceived { peer_id, msg });
            }
            Err(e) => warn!("Failed to read clipboard stream from {peer_id:?}: {e}"),
        },
        StreamKind::FileTransfer => {
            receive_files_stream(peer_id, &mut recv, shared, event_tx).await;
        }
        StreamKind::Control => {}
    }
}

async fn receive_files_stream(
    peer_id: PeerId,
    recv: &mut quinn::RecvStream,
    shared: Arc<SharedNetState>,
    event_tx: mpsc::Sender<NetEvent>,
) {
    let (transfer_id, mode, total_bytes, entries) = match read_transfer_message(recv).await {
        Ok(TransferMessage::Header {
            transfer_id,
            mode,
            total_bytes,
            entries,
        }) => (transfer_id, mode, total_bytes, entries),
        Ok(_) => return,
        Err(e) => {
            warn!("Failed to read file transfer header from {peer_id:?}: {e}");
            return;
        }
    };

    let dest_root = match mode {
        TransferMode::ClipboardDrop => clipboard_staging_dir(transfer_id),
        TransferMode::EdgeDragDrop => shared
            .drop_directory
            .read()
            .map(|p| p.clone())
            .unwrap_or_else(|_| std::env::temp_dir()),
    };

    if let Err(e) = tokio::fs::create_dir_all(&dest_root).await {
        let _ = event_tx.try_send(NetEvent::FileTransferFailed {
            peer_id,
            transfer_id,
            reason: format!("Impossibile creare cartella destinazione: {e}"),
        });
        return;
    }

    let top_map = match mode {
        TransferMode::EdgeDragDrop => allocate_non_colliding_top_levels(&dest_root, &entries),
        TransferMode::ClipboardDrop => HashMap::new(),
    };

    let mut entry_paths: Vec<PathBuf> = Vec::with_capacity(entries.len());
    let mut top_level_roots: Vec<PathBuf> = Vec::new();

    for entry in &entries {
        let mapped_rel = if top_map.is_empty() {
            entry.relative_path.clone()
        } else {
            remap_relative_path(&entry.relative_path, &top_map)
        };
        let dest = match resolve_safe_destination(&dest_root, &mapped_rel) {
            Ok(p) => p,
            Err(e) => {
                let _ = event_tx.try_send(NetEvent::FileTransferFailed {
                    peer_id,
                    transfer_id,
                    reason: e.to_string(),
                });
                return;
            }
        };
        if entry.is_dir {
            if let Err(e) = tokio::fs::create_dir_all(&dest).await {
                let _ = event_tx.try_send(NetEvent::FileTransferFailed {
                    peer_id,
                    transfer_id,
                    reason: format!("create_dir_all failed: {e}"),
                });
                return;
            }
        } else if let Some(parent) = dest.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }

        // Collect unique top-level paths (e.g. files or root folders) for CF_HDROP / notification.
        if let Some(first_comp) = mapped_rel.replace('\\', "/").split('/').next() {
            if let Ok(top_path) = resolve_safe_destination(&dest_root, first_comp) {
                if !top_level_roots.contains(&top_path) {
                    top_level_roots.push(top_path);
                }
            }
        }
        entry_paths.push(dest);
    }

    // Ensure zero-byte files are created even if no Chunk frames arrive for them.
    for (idx, entry) in entries.iter().enumerate() {
        if !entry.is_dir && entry.size_bytes == 0 {
            let _ = tokio::fs::File::create(&entry_paths[idx]).await;
        }
    }

    let mut hasher = Sha256::new();
    let mut open_idx: Option<usize> = None;
    let mut open_file: Option<tokio::fs::File> = None;

    loop {
        match read_transfer_message(recv).await {
            Ok(TransferMessage::Chunk {
                transfer_id: tid,
                entry_index,
                data,
                ..
            }) if tid == transfer_id => {
                let idx = entry_index as usize;
                let Some(dest_path) = entry_paths.get(idx) else {
                    let _ = event_tx.try_send(NetEvent::FileTransferFailed {
                        peer_id,
                        transfer_id,
                        reason: "Indice file fuori intervallo".to_string(),
                    });
                    return;
                };
                if open_idx != Some(idx) {
                    if let Some(mut prev) = open_file.take() {
                        let _ = prev.flush().await;
                    }
                    match tokio::fs::File::create(dest_path).await {
                        Ok(f) => {
                            open_file = Some(f);
                            open_idx = Some(idx);
                        }
                        Err(e) => {
                            let _ = event_tx.try_send(NetEvent::FileTransferFailed {
                                peer_id,
                                transfer_id,
                                reason: format!("Impossibile creare {:?}: {e}", dest_path),
                            });
                            return;
                        }
                    }
                }
                hasher.update(&data);
                if let Some(f) = open_file.as_mut() {
                    if let Err(e) = f.write_all(&data).await {
                        let _ = event_tx.try_send(NetEvent::FileTransferFailed {
                            peer_id,
                            transfer_id,
                            reason: format!("Errore scrittura file: {e}"),
                        });
                        return;
                    }
                }
            }
            Ok(TransferMessage::Complete {
                transfer_id: tid,
                sha256: expected_sha,
            }) if tid == transfer_id => {
                if let Some(mut prev) = open_file.take() {
                    let _ = prev.flush().await;
                }
                let digest = hasher.finalize();
                if digest.as_slice() != expected_sha.as_slice() {
                    let _ = event_tx.try_send(NetEvent::FileTransferFailed {
                        peer_id,
                        transfer_id,
                        reason: "Verifica checksum SHA-256 fallita".to_string(),
                    });
                    return;
                }
                info!(
                    "Received file transfer #{transfer_id} ({:?}, {} root item(s), {} bytes)",
                    mode,
                    top_level_roots.len(),
                    total_bytes
                );
                let _ = event_tx.try_send(NetEvent::FileTransferCompleted {
                    peer_id,
                    transfer_id,
                    mode,
                    root_paths: top_level_roots,
                    total_bytes,
                });
                return;
            }
            Ok(TransferMessage::Cancel { reason, .. }) => {
                let _ = event_tx.try_send(NetEvent::FileTransferFailed {
                    peer_id,
                    transfer_id,
                    reason,
                });
                return;
            }
            Ok(_) => {}
            Err(e) => {
                let _ = event_tx.try_send(NetEvent::FileTransferFailed {
                    peer_id,
                    transfer_id,
                    reason: format!("Stream file interrotto: {e}"),
                });
                return;
            }
        }
    }
}

pub fn generate_pairing_pin() -> String {
    let n: u32 = rand::random_range(0..1_000_000);
    format!("{n:06}")
}
