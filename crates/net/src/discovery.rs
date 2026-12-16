use crate::tls::TrustStore;
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::{Notify, mpsc};
use tracing::{debug, warn};
use windows::Win32::NetworkManagement::IpHelper::{GetIpAddrTable, MIB_IPADDRROW_XP, MIB_IPADDRTABLE};
use zapmouse_protocol::{
    CertFingerprint, DISCOVERY_MAGIC, DiscoveryBeacon, PROTOCOL_VERSION, PeerId,
};

#[derive(Debug, Clone)]
pub struct DiscoveredPeer {
    pub node_id: PeerId,
    pub hostname: String,
    pub quic_addr: SocketAddr,
    pub cert_fp_prefix: [u8; 8],
    pub pairing_open: bool,
}

pub struct DiscoveryConfig {
    pub local_node_id: PeerId,
    pub local_hostname: String,
    pub quic_port: u16,
    pub discovery_port: u16,
    pub cert_fp: CertFingerprint,
    pub trust: TrustStore,
}

pub fn spawn_lan_discovery(
    cfg: DiscoveryConfig,
    burst_notify: Arc<Notify>,
    out_tx: mpsc::Sender<DiscoveredPeer>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match bind_discovery_socket(cfg.discovery_port) {
                Ok(socket) => {
                    run_discovery_loop(&cfg, socket, Arc::clone(&burst_notify), &out_tx).await;
                }
                Err(e) => {
                    warn!(
                        "Failed to bind UDP discovery port {}: {} (retrying in 2s)",
                        cfg.discovery_port, e
                    );
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
        }
    })
}

fn bind_discovery_socket(port: u16) -> std::io::Result<UdpSocket> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_reuse_address(true)?;
    sock.set_broadcast(true)?;
    sock.set_nonblocking(true)?;
    let addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port);
    sock.bind(&addr.into())?;
    let std_sock: std::net::UdpSocket = sock.into();
    UdpSocket::from_std(std_sock)
}

async fn run_discovery_loop(
    cfg: &DiscoveryConfig,
    socket: UdpSocket,
    burst_notify: Arc<Notify>,
    out_tx: &mpsc::Sender<DiscoveredPeer>,
) {
    let broadcast_target = SocketAddrV4::new(Ipv4Addr::BROADCAST, cfg.discovery_port);
    let mut recv_buf = [0u8; 1500];
    let mut interval = tokio::time::interval(Duration::from_secs(2));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = interval.tick() => {
                send_beacon(cfg, &socket, broadcast_target).await;
            }
            _ = burst_notify.notified() => {
                // Burst 3 rapid beacons after startup, pairing open, or wake-from-standby.
                for _ in 0..3 {
                    send_beacon(cfg, &socket, broadcast_target).await;
                    tokio::time::sleep(Duration::from_millis(120)).await;
                }
            }
            recv = socket.recv_from(&mut recv_buf) => {
                match recv {
                    Ok((len, src_addr)) => {
                        if let Ok(beacon) = DiscoveryBeacon::decode(&recv_buf[..len]) {
                            if beacon.node_id == cfg.local_node_id || beacon.protocol_version != PROTOCOL_VERSION {
                                continue;
                            }
                            let quic_addr = SocketAddr::new(src_addr.ip(), beacon.quic_port);
                            let peer = DiscoveredPeer {
                                node_id: beacon.node_id,
                                hostname: beacon.hostname,
                                quic_addr,
                                cert_fp_prefix: beacon.cert_fp_prefix,
                                pairing_open: beacon.pairing_open,
                            };
                            let _ = out_tx.try_send(peer);
                        }
                    }
                    Err(e) => {
                        debug!("Discovery UDP recv error (will rebind): {e}");
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        return;
                    }
                }
            }
        }
    }
}

async fn send_beacon(
    cfg: &DiscoveryConfig,
    socket: &UdpSocket,
    global_broadcast: SocketAddrV4,
) {
    let beacon = DiscoveryBeacon {
        magic: DISCOVERY_MAGIC,
        protocol_version: PROTOCOL_VERSION,
        node_id: cfg.local_node_id,
        hostname: cfg.local_hostname.clone(),
        quic_port: cfg.quic_port,
        cert_fp_prefix: cfg.cert_fp.prefix8(),
        pairing_open: cfg.trust.is_host_pairing_open(),
    };
    let Ok(bytes) = beacon.encode() else {
        return;
    };

    // Send both to directed subnet broadcasts of EVERY active IPv4 NIC (fixes PCs with
    // VMware/Docker/WSL virtual adapters that hijack 255.255.255.255) AND global broadcast.
    let mut targets: HashSet<Ipv4Addr> = HashSet::new();
    targets.insert(*global_broadcast.ip());
    for bcast in enumerate_subnet_broadcasts() {
        targets.insert(bcast);
    }

    for ip in targets {
        let target = SocketAddrV4::new(ip, cfg.discovery_port);
        let _ = socket.send_to(&bytes, target).await;
    }
}

fn enumerate_subnet_broadcasts() -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    unsafe {
        let mut size: u32 = 0;
        let _ = GetIpAddrTable(None, &mut size, false);
        if size < std::mem::size_of::<MIB_IPADDRTABLE>() as u32 {
            return out;
        }
        let mut buf = vec![0u8; size as usize];
        let table_ptr = buf.as_mut_ptr() as *mut MIB_IPADDRTABLE;
        if GetIpAddrTable(Some(table_ptr), &mut size, false) != 0 {
            return out;
        }
        let count = (*table_ptr).dwNumEntries as usize;
        let rows_ptr = std::ptr::addr_of!((*table_ptr).table) as *const MIB_IPADDRROW_XP;
        let rows = std::slice::from_raw_parts(rows_ptr, count);
        for row in rows {
            let ip = Ipv4Addr::from(row.dwAddr.to_ne_bytes());
            let mask = Ipv4Addr::from(row.dwMask.to_ne_bytes());
            if ip.is_loopback() || ip.is_unspecified() || ip.is_link_local() {
                continue;
            }
            let bcast = Ipv4Addr::from(u32::from(ip) | !u32::from(mask));
            if !bcast.is_unspecified() && !bcast.is_loopback() {
                out.push(bcast);
            }
        }
    }
    out
}
