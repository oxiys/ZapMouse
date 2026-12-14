use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;
use zapmouse_net::{
    NetCommand, NetEvent, NetworkConfig, NodeIdentity, TrustStore, generate_pairing_pin,
    start_network,
};
use zapmouse_protocol::{
    ClipboardBundle, ClipboardMessage, ControlMessage, DatagramPacket, Edge, KeyFlags, PeerId,
    ScreenTopology, TransferMode,
};

#[tokio::test]
async fn quic_mtls_pin_pairing_and_kvm_traffic_roundtrip() {
    let tmp_a = std::env::temp_dir().join(format!("zapmouse_test_a_{}", std::process::id()));
    let tmp_b = std::env::temp_dir().join(format!("zapmouse_test_b_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_a);
    let _ = std::fs::remove_dir_all(&tmp_b);

    let id_a = NodeIdentity::load_or_generate(&tmp_a).expect("cert A");
    let id_b = NodeIdentity::load_or_generate(&tmp_b).expect("cert B");

    let port_a = 34810;
    let port_b = 34811;
    let disc_port_a = 34910;
    let disc_port_b = 34911;

    let peer_a_id = PeerId([0x11; 16]);
    let peer_b_id = PeerId([0x22; 16]);

    let mut net_a = start_network(NetworkConfig {
        local_node_id: peer_a_id,
        local_hostname: "PC-A".to_string(),
        listen_port: port_a,
        discovery_port: disc_port_a,
        identity: id_a,
        trust: TrustStore::default(),
        initial_topology: ScreenTopology::single_monitor(1920, 1080),
        static_peers: HashMap::new(),
        drop_directory: tmp_a.join("drop"),
    })
    .expect("start net A");

    let mut net_b = start_network(NetworkConfig {
        local_node_id: peer_b_id,
        local_hostname: "PC-B".to_string(),
        listen_port: port_b,
        discovery_port: disc_port_b,
        identity: id_b,
        trust: TrustStore::default(),
        initial_topology: ScreenTopology::single_monitor(2560, 1440),
        static_peers: HashMap::new(),
        drop_directory: tmp_b.join("drop"),
    })
    .expect("start net B");

    // Open pairing on PC-A and join from PC-B using the generated 6-digit PIN.
    let pin = generate_pairing_pin();
    net_a
        .commands
        .send(NetCommand::StartPairHost {
            pin: pin.clone(),
            ttl: Duration::from_secs(30),
        })
        .await
        .unwrap();

    net_b
        .commands
        .send(NetCommand::PairJoin {
            pin,
            target_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port_a)),
        })
        .await
        .unwrap();

    let mut a_connected = false;
    let mut b_connected = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(a_connected && b_connected) && tokio::time::Instant::now() < deadline {
        tokio::select! {
            Some(ev) = net_a.events.recv() => {
                if matches!(ev, NetEvent::PeerConnected { peer_id, .. } if peer_id == peer_b_id) {
                    a_connected = true;
                }
            }
            Some(ev) = net_b.events.recv() => {
                if matches!(ev, NetEvent::PeerConnected { peer_id, .. } if peer_id == peer_a_id) {
                    b_connected = true;
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
    }
    assert!(a_connected && b_connected, "both peers must pair and connect over mTLS QUIC");

    // Send reliable Enter + KeyEvent and unreliable MouseMoveDelta from PC-A to PC-B.
    net_a
        .commands
        .send(NetCommand::SendControl {
            peer_id: peer_b_id,
            msg: ControlMessage::Enter {
                session_epoch: 1,
                entry_edge: Edge::Left,
                normalized_pos: 0.5,
            },
        })
        .await
        .unwrap();
    net_a
        .commands
        .send(NetCommand::SendControl {
            peer_id: peer_b_id,
            msg: ControlMessage::KeyEvent {
                session_epoch: 1,
                scancode: 0x1E,
                vk_code: 0x41,
                flags: KeyFlags::NONE,
                pressed: true,
            },
        })
        .await
        .unwrap();
    net_a
        .commands
        .send(NetCommand::SendDatagram {
            peer_id: peer_b_id,
            pkt: DatagramPacket::MouseMoveDelta {
                session_epoch: 1,
                seq: 1,
                dx: 14,
                dy: -6,
            },
        })
        .await
        .unwrap();

    let mut got_enter = false;
    let mut got_key = false;
    let mut got_delta = false;
    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(3);
    while !(got_enter && got_key && got_delta) && tokio::time::Instant::now() < deadline2 {
        if let Ok(Some(ev)) =
            tokio::time::timeout(Duration::from_millis(200), net_b.events.recv()).await
        {
            match ev {
                NetEvent::ControlMessage {
                    msg: ControlMessage::Enter { session_epoch: 1, .. },
                    ..
                } => got_enter = true,
                NetEvent::ControlMessage {
                    msg:
                        ControlMessage::KeyEvent {
                            scancode: 0x1E,
                            pressed: true,
                            ..
                        },
                    ..
                } => got_key = true,
                NetEvent::MouseMoveDelta {
                    session_epoch: 1,
                    dx: 14,
                    dy: -6,
                    ..
                } => got_delta = true,
                _ => {}
            }
        }
    }

    assert!(got_enter, "PC-B should receive reliable Enter");
    assert!(got_key, "PC-B should receive reliable KeyEvent");
    assert!(got_delta, "PC-B should receive QUIC datagram MouseMoveDelta");

    // Verify QUIC Stream 1 (Clipboard) + Stream 2+ (Low-priority File Transfer with SHA-256).
    let sample_file = tmp_a.join("demo.txt");
    std::fs::write(&sample_file, b"ZapMouse Phase 2 QUIC file streaming test!").unwrap();

    net_a
        .commands
        .send(NetCommand::SendClipboard {
            peer_id: peer_b_id,
            msg: ClipboardMessage::Bundle(ClipboardBundle {
                seq: 1,
                origin_peer: peer_a_id,
                content_hash: [0xAB; 32],
                utf8_text: Some("Ciao da PC A!".to_string()),
                html_format: None,
                png_image: None,
            }),
        })
        .await
        .unwrap();

    net_a
        .commands
        .send(NetCommand::SendFiles {
            peer_id: peer_b_id,
            transfer_id: 99,
            mode: TransferMode::EdgeDragDrop,
            paths: vec![sample_file],
            max_total_bytes: None,
        })
        .await
        .unwrap();

    let mut got_clip = false;
    let mut got_file = false;
    let deadline3 = tokio::time::Instant::now() + Duration::from_secs(4);
    while !(got_clip && got_file) && tokio::time::Instant::now() < deadline3 {
        if let Ok(Some(ev)) =
            tokio::time::timeout(Duration::from_millis(200), net_b.events.recv()).await
        {
            match ev {
                NetEvent::ClipboardReceived {
                    msg: ClipboardMessage::Bundle(b),
                    ..
                } if b.utf8_text.as_deref() == Some("Ciao da PC A!") => {
                    got_clip = true;
                }
                NetEvent::FileTransferCompleted {
                    transfer_id: 99,
                    mode: TransferMode::EdgeDragDrop,
                    root_paths,
                    ..
                } => {
                    assert_eq!(root_paths.len(), 1);
                    let content = std::fs::read(&root_paths[0]).expect("read dropped file");
                    assert_eq!(content, b"ZapMouse Phase 2 QUIC file streaming test!");
                    got_file = true;
                }
                _ => {}
            }
        }
    }
    assert!(got_clip, "PC-B must receive ClipboardBundle on QUIC Stream 1");
    assert!(got_file, "PC-B must receive streamed file on QUIC Stream 2+");

    let _ = net_a.commands.send(NetCommand::Shutdown).await;
    let _ = net_b.commands.send(NetCommand::Shutdown).await;
    let _ = std::fs::remove_dir_all(&tmp_a);
    let _ = std::fs::remove_dir_all(&tmp_b);
}

#[tokio::test]
async fn quic_mtls_rejects_wrong_pin_during_pairing() {
    let tmp_a = std::env::temp_dir().join(format!("zapmouse_rej_a_{}", std::process::id()));
    let tmp_b = std::env::temp_dir().join(format!("zapmouse_rej_b_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_a);
    let _ = std::fs::remove_dir_all(&tmp_b);

    let id_a = NodeIdentity::load_or_generate(&tmp_a).expect("cert A");
    let id_b = NodeIdentity::load_or_generate(&tmp_b).expect("cert B");

    let port_a = 34820;
    let port_b = 34821;

    let net_a = start_network(NetworkConfig {
        local_node_id: PeerId([0x31; 16]),
        local_hostname: "HOST-A".to_string(),
        listen_port: port_a,
        discovery_port: 34920,
        identity: id_a,
        trust: TrustStore::default(),
        initial_topology: ScreenTopology::single_monitor(1920, 1080),
        static_peers: HashMap::new(),
        drop_directory: tmp_a.join("drop"),
    })
    .expect("start net A");

    let mut net_b = start_network(NetworkConfig {
        local_node_id: PeerId([0x32; 16]),
        local_hostname: "CLIENT-B".to_string(),
        listen_port: port_b,
        discovery_port: 34921,
        identity: id_b,
        trust: TrustStore::default(),
        initial_topology: ScreenTopology::single_monitor(1920, 1080),
        static_peers: HashMap::new(),
        drop_directory: tmp_b.join("drop"),
    })
    .expect("start net B");

    net_a
        .commands
        .send(NetCommand::StartPairHost {
            pin: "123456".to_string(),
            ttl: Duration::from_secs(30),
        })
        .await
        .unwrap();

    net_b
        .commands
        .send(NetCommand::PairJoin {
            pin: "999999".to_string(),
            target_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port_a)),
        })
        .await
        .unwrap();

    let mut rejected = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !rejected && tokio::time::Instant::now() < deadline {
        if let Ok(Some(ev)) =
            tokio::time::timeout(Duration::from_millis(200), net_b.events.recv()).await
        {
            match ev {
                NetEvent::PairingFailed { .. } => rejected = true,
                NetEvent::PeerConnected { .. } => panic!("wrong PIN must never establish session"),
                _ => {}
            }
        }
    }
    assert!(rejected, "pairing with wrong PIN must emit PairingFailed");

    let _ = net_a.commands.send(NetCommand::Shutdown).await;
    let _ = net_b.commands.send(NetCommand::Shutdown).await;
    let _ = std::fs::remove_dir_all(&tmp_a);
    let _ = std::fs::remove_dir_all(&tmp_b);
}
