#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use zapmouse_clipboard::{
    ClipboardLoopGuard, LocalClipboardContent, hash_file_list, read_local_clipboard,
    write_clipboard_bundle, write_clipboard_files,
};
use zapmouse_core::{AppConfig, KvmAction, KvmState, KvmStateMachine};
use zapmouse_input_win32::{
    TrayMenuAction, TrayStatusSnapshot, TrayVisualState, Win32Command, Win32CommandSender,
    Win32Engine, Win32Event, enable_per_monitor_dpi_v2, inject_key, inject_mouse_absolute_virtual,
    inject_mouse_button, inject_mouse_delta, inject_mouse_wheel, is_autostart_enabled,
    is_cursor_hidden_for_relative_mode, is_fullscreen_or_gaming_active,
    query_windows_mouse_speed_factor, release_inputs, resolve_peer_mac_arp, set_autostart,
    set_cursor_pos_verified,
};
use zapmouse_net::{
    FastDatagramTx, NetCommand, NetEvent, NetworkConfig, NodeIdentity, TrustStore,
    format_mac_address, generate_pairing_pin, parse_mac_address, send_wake_on_lan, start_network,
};
use zapmouse_protocol::{
    ClipboardMessage, ControlMessage, DEFAULT_QUIC_PORT, DatagramPacket, Edge, MouseButton, PeerId,
    QuickControlCommand, TransferMode,
};
use zapmouse_transfer::cleanup_old_staging_dirs;

struct CliArgs {
    config_path: Option<PathBuf>,
    pair_host: bool,
    pair_join: Option<(String, Option<SocketAddr>)>,
    force_console: bool,
}

impl CliArgs {
    fn parse() -> Self {
        let mut args = std::env::args().skip(1);
        let mut out = Self {
            config_path: None,
            pair_host: false,
            pair_join: None,
            force_console: false,
        };
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--config" => {
                    if let Some(p) = args.next() {
                        out.config_path = Some(PathBuf::from(p));
                    }
                }
                "--pair-host" => out.pair_host = true,
                "--pair-join" => {
                    if let Some(pin) = args.next() {
                        let addr = args.next().and_then(|s| parse_target_addr(&s));
                        out.pair_join = Some((pin, addr));
                    }
                }
                "--console" => out.force_console = true,
                _ => {}
            }
        }
        out
    }
}

fn parse_target_addr(input: &str) -> Option<SocketAddr> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(sock) = trimmed.parse::<SocketAddr>() {
        return Some(sock);
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Some(SocketAddr::new(ip, DEFAULT_QUIC_PORT));
    }
    None
}

fn init_logging(log_path: &PathBuf, also_stderr: bool) {
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .ok();

    match (file, also_stderr) {
        (Some(f), true) => {
            let file_layer = tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(Mutex::new(f));
            let stderr_layer = tracing_subscriber::fmt::layer().with_writer(std::io::stderr);
            let _ = tracing_subscriber::registry()
                .with(filter)
                .with(file_layer)
                .with(stderr_layer)
                .try_init();
        }
        (Some(f), false) => {
            let file_layer = tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(Mutex::new(f));
            let _ = tracing_subscriber::registry()
                .with(filter)
                .with(file_layer)
                .try_init();
        }
        (None, _) => {
            let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
        }
    }
}

fn main() {
    enable_per_monitor_dpi_v2();

    let cli = CliArgs::parse();
    let config_path = cli
        .config_path
        .unwrap_or_else(|| AppConfig::default_config_path().expect("APPDATA config dir"));
    let log_path = AppConfig::log_path_for(&config_path);
    init_logging(&log_path, cfg!(debug_assertions) || cli.force_console);

    let panic_log_path = log_path.clone();
    std::panic::set_hook(Box::new(move |info| {
        error!("FATAL PANIC: {info}");
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&panic_log_path)
        {
            use std::io::Write;
            let _ = writeln!(f, "FATAL PANIC: {info}");
        }
    }));

    cleanup_old_staging_dirs();
    info!("Starting ZapMouse (config: {})", config_path.display());

    let mut config = match AppConfig::load_or_create(&config_path) {
        Ok(cfg) => cfg,
        Err(e) => {
            error!("Failed to load config: {e}");
            return;
        }
    };

    let autostart_live = is_autostart_enabled();
    config.start_with_windows = autostart_live;

    let certs_dir = AppConfig::certs_dir_for(&config_path);
    let identity = match NodeIdentity::load_or_generate(&certs_dir) {
        Ok(id) => id,
        Err(e) => {
            error!("Failed to load/generate node certificate: {e}");
            return;
        }
    };

    let initial_tray = TrayStatusSnapshot {
        autostart_enabled: config.start_with_windows,
        edge_resistance_px: config.edge.resistance_px,
        ignore_corners: config.edge.ignore_corners,
        clipboard_sync: config.productivity.clipboard_sync,
        edge_drag_drop: config.productivity.edge_drag_drop,
        auto_lock_fullscreen: config.productivity.auto_lock_fullscreen,
        has_peer_mac: config
            .peers
            .first()
            .and_then(|p| p.mac_address.as_ref())
            .is_some(),
        peer_edge: config
            .peers
            .first()
            .map(|p| p.edge)
            .unwrap_or(Edge::Right),
        peer_name: config.peers.first().map(|p| p.name.clone()),
        ..Default::default()
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .thread_name("zapmouse-tokio")
        .build()
        .expect("build tokio runtime");

    // Zero-hop lock-free direct feed from the Win32 hook/RawInput thread straight into Tokio.
    let (async_win32_tx, async_win32_rx) = mpsc::channel::<Win32Event>(4096);
    let win32_tx_cb = async_win32_tx.clone();
    let engine = match Win32Engine::start(config.hotkeys.clone(), initial_tray, move |ev| {
        let _ = win32_tx_cb.try_send(ev);
    }) {
        Ok(eng) => eng,
        Err(e) => {
            error!("Failed to start Win32 input engine: {e}");
            return;
        }
    };

    let initial_topology = engine.initial_topology.clone();
    let win32_cmds = engine.commands.clone();

    rt.block_on(run_coordinator(
        config,
        config_path,
        log_path,
        identity,
        initial_topology,
        win32_cmds,
        async_win32_rx,
        cli.pair_host,
        cli.pair_join,
    ));

    engine.shutdown();
    info!("ZapMouse exited cleanly");
}

#[derive(Debug, Clone)]
struct PeerRuntimeInfo {
    name: String,
    connected: bool,
    rtt_ms: Option<f32>,
}

enum InternalAsyncEvent {
    LocalClipboardRead(LocalClipboardContent),
    RemoteClipboardWritten {
        content_hash: [u8; 32],
        win32_seq: u32,
    },
    PeerMacResolved {
        peer_id: PeerId,
        mac: String,
    },
}

#[allow(clippy::too_many_arguments)]
async fn run_coordinator(
    mut config: AppConfig,
    config_path: PathBuf,
    log_path: PathBuf,
    identity: NodeIdentity,
    initial_topology: zapmouse_protocol::ScreenTopology,
    win32_cmds: Win32CommandSender,
    mut win32_rx: mpsc::Receiver<Win32Event>,
    cli_pair_host: bool,
    cli_pair_join: Option<(String, Option<SocketAddr>)>,
) {
    let local_node_id = config.parsed_node_id();
    let drop_dir = config.productivity.resolved_drop_dir();
    let trusted_fps: Vec<_> = config
        .peers
        .iter()
        .filter_map(|p| p.cert_fingerprint())
        .collect();
    let trust_store = TrustStore::new(trusted_fps);

    let mut static_peers = HashMap::new();
    let mut sm = KvmStateMachine::new(
        initial_topology.clone(),
        config.edge.clone(),
        config.watchdog.clone(),
    );
    let mut peer_order: Vec<PeerId> = Vec::new();
    let mut peer_info: HashMap<PeerId, PeerRuntimeInfo> = HashMap::new();

    for p in &config.peers {
        if let Some(pid) = p.peer_id() {
            sm.bind_peer_edge(pid, p.edge);
            peer_order.push(pid);
            peer_info.insert(
                pid,
                PeerRuntimeInfo {
                    name: p.name.clone(),
                    connected: false,
                    rtt_ms: None,
                },
            );
            if let Some(addr) = p.static_addr.as_deref().and_then(parse_target_addr) {
                static_peers.insert(pid, addr);
            }
        }
    }

    let net_cfg = NetworkConfig {
        local_node_id,
        local_hostname: config.node_name.clone(),
        listen_port: config.listen_port,
        discovery_port: config.discovery_port,
        identity,
        trust: trust_store,
        initial_topology,
        static_peers,
        drop_directory: drop_dir,
    };

    let mut net = match start_network(net_cfg) {
        Ok(h) => h,
        Err(e) => {
            error!("Failed to start QUIC network: {e}");
            win32_cmds.send(Win32Command::ShowBalloon {
                title: "ZapMouse — Errore di rete".to_string(),
                body: format!("Impossibile aprire UDP porta {}: {e}", config.listen_port),
            });
            return;
        }
    };

    let mut clip_guard = ClipboardLoopGuard::new();
    let transfer_counter = AtomicU64::new(1);
    let (async_ev_tx, mut async_ev_rx) = mpsc::channel::<InternalAsyncEvent>(64);

    let mut active_pairing_pin: Option<(String, Instant)> = None;
    let mut discovered_pairing_addr: Option<String> = None;

    if cli_pair_host {
        let pin = generate_pairing_pin();
        let ttl = Duration::from_secs(120);
        active_pairing_pin = Some((pin.clone(), Instant::now() + ttl));
        let _ = net.commands.try_send(NetCommand::StartPairHost {
            pin: pin.clone(),
            ttl,
        });
        info!("Pairing HOST open (120s) — PIN: {pin}");
        win32_cmds.send(Win32Command::ShowBalloon {
            title: "ZapMouse — Pairing attivo (120s)".to_string(),
            body: format!("Inserisci questo PIN sull'altro PC: {pin}"),
        });
    } else if let Some((pin, addr)) = cli_pair_join {
        info!("Joining pairing host with PIN {pin} (addr: {addr:?})");
        let _ = net.commands.try_send(NetCommand::PairJoin {
            pin,
            target_addr: addr,
        });
    }

    let mut watchdog_tick = tokio::time::interval(Duration::from_millis(50));
    watchdog_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut mouse_flush_tick = tokio::time::interval(Duration::from_millis(3));
    mouse_flush_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut fullscreen_tick = tokio::time::interval(Duration::from_millis(500));
    fullscreen_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut tray_tick = tokio::time::interval(Duration::from_secs(2));
    tray_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    sync_edge_drop_zone(&win32_cmds, &config, &sm, &peer_order);
    push_tray_snapshot(
        &win32_cmds,
        &config,
        &sm,
        &peer_order,
        &peer_info,
        &active_pairing_pin,
        &discovered_pairing_addr,
    );

    let fast_dgram = net.fast_datagram.clone();
    let liveness = net.liveness.clone();
    let mut deferred_win32: Option<Win32Event> = None;
    let mut deferred_net: Option<NetEvent> = None;
    let mut remote_lmb_down = false;
    let mut remote_drag_travel: i32 = 0;
    let mut remote_strip_shown = false;

    // Sender adaptive Wi-Fi-friendly micro-pacing state (0 ms on first move, <=333 Hz steady cap,
    // instant flush before every click/wheel/key so clicks never miss a pixel).
    let mut pending_send_dx: i32 = 0;
    let mut pending_send_dy: i32 = 0;
    let mut last_send_at = Instant::now() - Duration::from_secs(1);
    let mut last_remote_move_at = Instant::now() - Duration::from_secs(1);
    let mut remote_relative_fallback = false;
    let base_mouse_speed = query_windows_mouse_speed_factor();

    loop {
        enum LoopTick {
            Win32(Win32Event),
            Async(InternalAsyncEvent),
            Net(NetEvent),
            MouseFlush,
            Watchdog,
            Fullscreen,
            Tray,
            Exit,
        }

        let tick = if let Some(ev) = deferred_win32.take() {
            LoopTick::Win32(ev)
        } else if let Some(ev) = deferred_net.take() {
            LoopTick::Net(ev)
        } else {
            // Fair select (NO `biased;`): prevents 1000Hz local mouse input from ever starving
            // incoming QUIC PeerRtt / Leave / ControlMessage events!
            tokio::select! {
                maybe_ev = win32_rx.recv() => match maybe_ev {
                    Some(ev) => LoopTick::Win32(ev),
                    None => LoopTick::Exit,
                },
                maybe_net = net.events.recv() => match maybe_net {
                    Some(ev) => LoopTick::Net(ev),
                    None => LoopTick::Exit,
                },
                maybe_async = async_ev_rx.recv() => match maybe_async {
                    Some(ev) => LoopTick::Async(ev),
                    None => LoopTick::Exit,
                },
                _ = mouse_flush_tick.tick(), if pending_send_dx != 0 || pending_send_dy != 0 => LoopTick::MouseFlush,
                _ = watchdog_tick.tick() => LoopTick::Watchdog,
                _ = fullscreen_tick.tick() => LoopTick::Fullscreen,
                _ = tray_tick.tick() => LoopTick::Tray,
            }
        };

        match tick {
            LoopTick::Exit => break,
            LoopTick::MouseFlush => {
                if matches!(sm.state(), KvmState::Sending { .. }) {
                    if pending_send_dx != 0 || pending_send_dy != 0 {
                        let dx = std::mem::take(&mut pending_send_dx);
                        let dy = std::mem::take(&mut pending_send_dy);
                        let now = Instant::now();
                        last_send_at = now;
                        let actions = sm.on_local_mouse_move(0, 0, dx, dy, now);
                        execute_actions(actions, sm.topology(), &win32_cmds, &net.commands, &fast_dgram);
                    }
                } else {
                    pending_send_dx = 0;
                    pending_send_dy = 0;
                }
            }
            LoopTick::Win32(ev) => {
                let now = Instant::now();
                match ev {
                    Win32Event::RawMouseDelta { cursor, mut dx, mut dy } => {
                        if matches!(sm.state(), KvmState::Sending { .. }) {
                            while let Ok(next) = win32_rx.try_recv() {
                                match next {
                                    Win32Event::RawMouseDelta { dx: ndx, dy: ndy, .. } => {
                                        dx = dx.saturating_add(ndx);
                                        dy = dy.saturating_add(ndy);
                                    }
                                    other => {
                                        deferred_win32 = Some(other);
                                        break;
                                    }
                                }
                            }
                            pending_send_dx = pending_send_dx.saturating_add(dx);
                            pending_send_dy = pending_send_dy.saturating_add(dy);
                            // Send immediately if >= 3 ms since previous datagram (0 ms first-move
                            // latency, max ~333 Hz on Wi-Fi so AP aggregation never chokes!).
                            if now.saturating_duration_since(last_send_at) >= Duration::from_millis(3) {
                                let send_dx = std::mem::take(&mut pending_send_dx);
                                let send_dy = std::mem::take(&mut pending_send_dy);
                                last_send_at = now;
                                let actions = sm.on_local_mouse_move(0, 0, send_dx, send_dy, now);
                                if execute_actions(actions, sm.topology(), &win32_cmds, &net.commands, &fast_dgram) {
                                    push_tray_snapshot(&win32_cmds, &config, &sm, &peer_order, &peer_info, &active_pairing_pin, &discovered_pairing_addr);
                                }
                            }
                        } else {
                            pending_send_dx = 0;
                            pending_send_dy = 0;
                            // Ignore stale in-flight RawMouseDelta captured while still in Sending mode.
                            let Some((mut cursor_x, mut cursor_y)) = cursor else {
                                continue;
                            };
                            while let Ok(next) = win32_rx.try_recv() {
                                match next {
                                    Win32Event::RawMouseDelta { cursor: Some((nx, ny)), dx: ndx, dy: ndy } => {
                                        cursor_x = nx;
                                        cursor_y = ny;
                                        dx = dx.saturating_add(ndx);
                                        dy = dy.saturating_add(ndy);
                                    }
                                    Win32Event::RawMouseDelta { cursor: None, .. } => {}
                                    other => {
                                        deferred_win32 = Some(other);
                                        break;
                                    }
                                }
                            }
                            let actions = sm.on_local_mouse_move(cursor_x, cursor_y, dx, dy, now);
                            if execute_actions(actions, sm.topology(), &win32_cmds, &net.commands, &fast_dgram) {
                                push_tray_snapshot(&win32_cmds, &config, &sm, &peer_order, &peer_info, &active_pairing_pin, &discovered_pairing_addr);
                            }
                        }
                    }
                    Win32Event::LocalMouseButton { button, pressed } => {
                        // Flush pending delta right before clicks so clicks land on the exact pixel.
                        if matches!(sm.state(), KvmState::Sending { .. }) && (pending_send_dx != 0 || pending_send_dy != 0) {
                            let sdx = std::mem::take(&mut pending_send_dx);
                            let sdy = std::mem::take(&mut pending_send_dy);
                            last_send_at = now;
                            let flush_a = sm.on_local_mouse_move(0, 0, sdx, sdy, now);
                            execute_actions(flush_a, sm.topology(), &win32_cmds, &net.commands, &fast_dgram);
                        } else {
                            pending_send_dx = 0;
                            pending_send_dy = 0;
                        }
                        let actions = sm.on_local_mouse_button(button, pressed);
                        execute_actions(actions, sm.topology(), &win32_cmds, &net.commands, &fast_dgram);
                    }
                    Win32Event::LocalMouseWheel { axis, delta } => {
                        if matches!(sm.state(), KvmState::Sending { .. }) && (pending_send_dx != 0 || pending_send_dy != 0) {
                            let sdx = std::mem::take(&mut pending_send_dx);
                            let sdy = std::mem::take(&mut pending_send_dy);
                            last_send_at = now;
                            let flush_a = sm.on_local_mouse_move(0, 0, sdx, sdy, now);
                            execute_actions(flush_a, sm.topology(), &win32_cmds, &net.commands, &fast_dgram);
                        } else {
                            pending_send_dx = 0;
                            pending_send_dy = 0;
                        }
                        let actions = sm.on_local_mouse_wheel(axis, delta);
                        execute_actions(actions, sm.topology(), &win32_cmds, &net.commands, &fast_dgram);
                    }
                    Win32Event::LocalKey { scancode, vk_code, flags, pressed } => {
                        let actions = sm.on_local_key(scancode, vk_code, flags, pressed);
                        execute_actions(actions, sm.topology(), &win32_cmds, &net.commands, &fast_dgram);
                    }
                    Win32Event::EmergencyFailsafe => {
                        warn!("Emergency failsafe hotkey triggered (Ctrl+Alt+Pause)");
                        pending_send_dx = 0;
                        pending_send_dy = 0;
                        let actions = sm.on_emergency_failsafe(now);
                        execute_actions(actions, sm.topology(), &win32_cmds, &net.commands, &fast_dgram);
                        push_tray_snapshot(&win32_cmds, &config, &sm, &peer_order, &peer_info, &active_pairing_pin, &discovered_pairing_addr);
                    }
                    Win32Event::HotkeySwitchLocal => {
                        pending_send_dx = 0;
                        pending_send_dy = 0;
                        let actions = sm.on_hotkey_switch_local(now);
                        if execute_actions(actions, sm.topology(), &win32_cmds, &net.commands, &fast_dgram) {
                            push_tray_snapshot(&win32_cmds, &config, &sm, &peer_order, &peer_info, &active_pairing_pin, &discovered_pairing_addr);
                        }
                    }
                    Win32Event::HotkeySwitchPeer(idx) => {
                        if let Some(&pid) = peer_order.get(idx).or_else(|| peer_order.first()) {
                            let actions = sm.on_hotkey_switch_to_peer(pid, now);
                            if execute_actions(actions, sm.topology(), &win32_cmds, &net.commands, &fast_dgram) {
                                push_tray_snapshot(&win32_cmds, &config, &sm, &peer_order, &peer_info, &active_pairing_pin, &discovered_pairing_addr);
                            }
                        }
                    }
                    Win32Event::HotkeyToggleLock => {
                        let locked = sm.toggle_locked_local();
                        info!("Local cursor lock toggled: {locked}");
                        push_tray_snapshot(&win32_cmds, &config, &sm, &peer_order, &peer_info, &active_pairing_pin, &discovered_pairing_addr);
                    }
                    Win32Event::DisplayChanged(topo) => {
                        info!("Display topology updated: {} monitor(s)", topo.monitors.len());
                        sm.set_topology(topo.clone());
                        sync_edge_drop_zone(&win32_cmds, &config, &sm, &peer_order);
                        let _ = net.commands.try_send(NetCommand::UpdateLocalTopology(topo));
                    }
                    Win32Event::PowerSuspend => {
                        warn!("System entering standby — releasing active KVM inputs");
                        pending_send_dx = 0;
                        pending_send_dy = 0;
                        let actions = sm.on_power_suspend(now);
                        execute_actions(actions, sm.topology(), &win32_cmds, &net.commands, &fast_dgram);
                        push_tray_snapshot(&win32_cmds, &config, &sm, &peer_order, &peer_info, &active_pairing_pin, &discovered_pairing_addr);
                    }
                    Win32Event::PowerResume => {
                        info!("System resumed from standby — triggering instant LAN reconnect burst");
                        let _ = net.commands.try_send(NetCommand::TriggerReconnectBurst);
                    }
                    Win32Event::ClipboardChanged { seq } => {
                        if config.productivity.clipboard_sync
                            && !sm.connected_peers().is_empty()
                            && !clip_guard.is_own_win32_sequence(seq)
                        {
                            let tx = async_ev_tx.clone();
                            tokio::task::spawn_blocking(move || {
                                match read_local_clipboard() {
                                    Ok(content) => {
                                        let _ = tx.blocking_send(InternalAsyncEvent::LocalClipboardRead(content));
                                    }
                                    Err(e) => {
                                        warn!("Clipboard read failed: {e}");
                                    }
                                }
                            });
                        }
                    }
                    Win32Event::LocalDragStateChanged(active) => {
                        sm.set_drag_cushion_active(active && config.productivity.edge_drag_drop);
                    }
                    Win32Event::EdgeFilesTransferred { edge, normalized_pos, paths, switch_to_peer } => {
                        sm.set_drag_cushion_active(false);
                        pending_send_dx = 0;
                        pending_send_dy = 0;
                        if remote_strip_shown {
                            remote_strip_shown = false;
                            win32_cmds.send(Win32Command::SetDropStripVisible(false));
                        }
                        remote_lmb_down = false;
                        remote_drag_travel = 0;

                        if config.productivity.edge_drag_drop && !paths.is_empty() {
                            let target_peer = match sm.state() {
                                KvmState::Receiving { peer, .. } => Some(*peer),
                                KvmState::Local => sm.peer_for_edge(edge),
                                KvmState::Sending { .. } => None,
                            };
                            if let Some(peer_id) = target_peer {
                                if sm.connected_peers().contains(&peer_id) {
                                    let tid = transfer_counter.fetch_add(1, Ordering::Relaxed);
                                    let count = paths.len();
                                    let peer_name = peer_info
                                        .get(&peer_id)
                                        .map(|i| i.name.clone())
                                        .unwrap_or_else(|| "peer".to_string());
                                    info!("Edge drag-drop #{tid}: sending {count} item(s) to {peer_name}");
                                    let _ = net.commands.try_send(NetCommand::SendFiles {
                                        peer_id,
                                        transfer_id: tid,
                                        mode: TransferMode::EdgeDragDrop,
                                        paths,
                                        max_total_bytes: None,
                                    });
                                    win32_cmds.send(Win32Command::ShowBalloon {
                                        title: "ZapMouse — Trasferimento file".to_string(),
                                        body: format!("Invio di {count} elemento/i verso {peer_name}..."),
                                    });
                                    if switch_to_peer {
                                        let actions = match sm.state() {
                                            KvmState::Receiving { .. } => {
                                                sm.force_leave_receiving(normalized_pos, now)
                                            }
                                            KvmState::Local => {
                                                sm.force_switch_edge(edge, normalized_pos, now)
                                            }
                                            KvmState::Sending { .. } => Vec::new(),
                                        };
                                        if execute_actions(actions, sm.topology(), &win32_cmds, &net.commands, &fast_dgram) {
                                            push_tray_snapshot(&win32_cmds, &config, &sm, &peer_order, &peer_info, &active_pairing_pin, &discovered_pairing_addr);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Win32Event::TrayAction(action) => {
                        let should_exit = handle_tray_action(
                            action,
                            &mut config,
                            &config_path,
                            &log_path,
                            &mut sm,
                            &peer_order,
                            &peer_info,
                            &win32_cmds,
                            &net.commands,
                            &fast_dgram,
                            &mut active_pairing_pin,
                            now,
                        );
                        sync_edge_drop_zone(&win32_cmds, &config, &sm, &peer_order);
                        push_tray_snapshot(&win32_cmds, &config, &sm, &peer_order, &peer_info, &active_pairing_pin, &discovered_pairing_addr);
                        if should_exit {
                            let actions = sm.on_emergency_failsafe(now);
                            execute_actions(actions, sm.topology(), &win32_cmds, &net.commands, &fast_dgram);
                            let _ = net.commands.send(NetCommand::Shutdown).await;
                            break;
                        }
                    }
                }
            }

            LoopTick::Async(internal) => {
                match internal {
                    InternalAsyncEvent::LocalClipboardRead(content) => {
                        if !config.productivity.clipboard_sync {
                            continue;
                        }
                        let targets: Vec<PeerId> = sm.connected_peers().iter().copied().collect();
                        if targets.is_empty() {
                            continue;
                        }
                        match content {
                            LocalClipboardContent::Bundle {
                                utf8_text,
                                html_format,
                                png_image,
                                content_hash,
                            } => {
                                if let Some(msg) = clip_guard.prepare_bundle_message(
                                    local_node_id,
                                    utf8_text,
                                    html_format,
                                    png_image,
                                    content_hash,
                                ) {
                                    for pid in targets {
                                        let _ = net.commands.try_send(NetCommand::SendClipboard {
                                            peer_id: pid,
                                            msg: msg.clone(),
                                        });
                                    }
                                }
                            }
                            LocalClipboardContent::Files { paths, content_hash } => {
                                if config.productivity.clipboard_sync_files
                                    && clip_guard.accept_local_hash(content_hash)
                                {
                                    let max_bytes = config
                                        .productivity
                                        .max_clipboard_file_mb
                                        .saturating_mul(1024 * 1024);
                                    for pid in targets {
                                        let tid = transfer_counter.fetch_add(1, Ordering::Relaxed);
                                        let _ = net.commands.try_send(NetCommand::SendFiles {
                                            peer_id: pid,
                                            transfer_id: tid,
                                            mode: TransferMode::ClipboardDrop,
                                            paths: paths.clone(),
                                            max_total_bytes: Some(max_bytes),
                                        });
                                    }
                                }
                            }
                            LocalClipboardContent::Empty => {}
                        }
                    }
                    InternalAsyncEvent::RemoteClipboardWritten { content_hash, win32_seq } => {
                        clip_guard.mark_remote_applied(content_hash, Some(win32_seq));
                    }
                    InternalAsyncEvent::PeerMacResolved { peer_id, mac } => {
                        if config.set_peer_mac(peer_id, mac.clone()) {
                            info!("Resolved LAN MAC for Wake-on-LAN ({peer_id:?}): {mac}");
                            let _ = config.save(&config_path);
                            push_tray_snapshot(&win32_cmds, &config, &sm, &peer_order, &peer_info, &active_pairing_pin, &discovered_pairing_addr);
                        }
                    }
                }
            }

            LoopTick::Net(net_ev) => {
                let now = Instant::now();
                match net_ev {
                    NetEvent::MouseMoveDelta { peer_id, session_epoch, mut dx, mut dy } => {
                        // Drain any burst-queued MouseMoveDeltas from Wi-Fi into one clean sub-pixel move!
                        while let Ok(next) = net.events.try_recv() {
                            match next {
                                NetEvent::MouseMoveDelta {
                                    peer_id: np,
                                    session_epoch: ne,
                                    dx: ndx,
                                    dy: ndy,
                                } if np == peer_id && ne == session_epoch => {
                                    dx = dx.saturating_add(ndx);
                                    dy = dy.saturating_add(ndy);
                                }
                                other => {
                                    deferred_net = Some(other);
                                    break;
                                }
                            }
                        }

                        // Enable bidirectional OLE edge drag strip while remote LMB is dragging files on this Receiving PC.
                        if remote_lmb_down
                            && !remote_strip_shown
                            && config.productivity.edge_drag_drop
                            && matches!(sm.state(), KvmState::Receiving { .. })
                        {
                            remote_drag_travel = remote_drag_travel
                                .saturating_add(dx.abs())
                                .saturating_add(dy.abs());
                            if remote_drag_travel >= 10 {
                                remote_strip_shown = true;
                                sm.set_drag_cushion_active(true);
                                win32_cmds.send(Win32Command::SetDropStripVisible(true));
                            }
                        }

                        // Resync virtual cursor ONLY after an idle pause (>= 250 ms) so we never
                        // race with in-flight SendInput updates mid-swipe, while still adapting if
                        // the user touched the client laptop's local touchpad.
                        if now.saturating_duration_since(last_remote_move_at) >= Duration::from_millis(250) {
                            let (cx, cy) = win32_cmds.query_cursor_pos();
                            sm.sync_remote_cursor_if_drifted(cx, cy);
                        }
                        last_remote_move_at = now;

                        let actions = if remote_relative_fallback {
                            let (cx, cy) = win32_cmds.query_cursor_pos();
                            sm.on_remote_mouse_delta(peer_id, session_epoch, dx, dy, cx, cy, now)
                        } else {
                            let scale = (base_mouse_speed * config.productivity.mouse_sensitivity as f64).clamp(0.1, 4.0);
                            sm.on_remote_mouse_delta_smooth(peer_id, session_epoch, dx, dy, scale, now)
                        };
                        let changed = execute_actions(actions, sm.topology(), &win32_cmds, &net.commands, &fast_dgram);
                        if changed {
                            if !matches!(sm.state(), KvmState::Receiving { .. }) && (remote_lmb_down || remote_strip_shown) {
                                remote_lmb_down = false;
                                remote_drag_travel = 0;
                                remote_strip_shown = false;
                                sm.set_drag_cushion_active(false);
                                win32_cmds.send(Win32Command::SetDropStripVisible(false));
                            }
                            push_tray_snapshot(&win32_cmds, &config, &sm, &peer_order, &peer_info, &active_pairing_pin, &discovered_pairing_addr);
                        }
                    }
                    NetEvent::ControlMessage { peer_id, msg } => {
                        let actions = match msg {
                            ControlMessage::Enter { session_epoch, entry_edge, normalized_pos } => {
                                pending_send_dx = 0;
                                pending_send_dy = 0;
                                remote_lmb_down = false;
                                remote_drag_travel = 0;
                                remote_strip_shown = false;
                                remote_relative_fallback = is_cursor_hidden_for_relative_mode();
                                last_remote_move_at = now;
                                sm.set_drag_cushion_active(false);
                                win32_cmds.send(Win32Command::SetEdgeDropZone {
                                    enabled: config.productivity.edge_drag_drop,
                                    topology: sm.topology().clone(),
                                    edge: entry_edge,
                                });
                                win32_cmds.send(Win32Command::SetDropStripVisible(false));
                                sm.on_remote_enter(peer_id, session_epoch, entry_edge, normalized_pos, now)
                            }
                            ControlMessage::EnterAck { .. } => {
                                sm.on_peer_activity(peer_id, now);
                                Vec::new()
                            }
                            ControlMessage::Leave { session_epoch, exit_edge, normalized_pos } => {
                                pending_send_dx = 0;
                                pending_send_dy = 0;
                                remote_lmb_down = false;
                                remote_drag_travel = 0;
                                remote_relative_fallback = false;
                                if remote_strip_shown {
                                    remote_strip_shown = false;
                                    win32_cmds.send(Win32Command::SetDropStripVisible(false));
                                }
                                sm.set_drag_cushion_active(false);
                                sm.on_remote_leave(peer_id, session_epoch, exit_edge, normalized_pos, now)
                            }
                            ControlMessage::ReleaseAll { session_epoch, reason } => {
                                pending_send_dx = 0;
                                pending_send_dy = 0;
                                remote_lmb_down = false;
                                remote_drag_travel = 0;
                                remote_relative_fallback = false;
                                if remote_strip_shown {
                                    remote_strip_shown = false;
                                    win32_cmds.send(Win32Command::SetDropStripVisible(false));
                                }
                                sm.set_drag_cushion_active(false);
                                sm.on_remote_release_all(peer_id, session_epoch, reason, now)
                            }
                            ControlMessage::KeyEvent { session_epoch, scancode, vk_code, flags, pressed } => {
                                sm.on_remote_key(peer_id, session_epoch, scancode, vk_code, flags, pressed, now)
                            }
                            ControlMessage::MouseButtonEvent { session_epoch, button, pressed } => {
                                if button == MouseButton::Left {
                                    if pressed {
                                        remote_lmb_down = true;
                                        remote_drag_travel = 0;
                                        remote_strip_shown = false;
                                    } else {
                                        remote_lmb_down = false;
                                        remote_drag_travel = 0;
                                        sm.set_drag_cushion_active(false);
                                        if remote_strip_shown {
                                            remote_strip_shown = false;
                                            win32_cmds.send(Win32Command::SetDropStripVisible(false));
                                        }
                                    }
                                }
                                sm.on_remote_mouse_button(peer_id, session_epoch, button, pressed, now)
                            }
                            ControlMessage::MouseWheelEvent { session_epoch, axis, delta } => {
                                sm.on_remote_mouse_wheel(peer_id, session_epoch, axis, delta, now)
                            }
                            ControlMessage::Heartbeat { seq, sent_at_us } => {
                                sm.on_peer_activity(peer_id, now);
                                vec![KvmAction::SendControl {
                                    peer: peer_id,
                                    msg: ControlMessage::HeartbeatAck { seq, echo_sent_at_us: sent_at_us },
                                }]
                            }
                            ControlMessage::HeartbeatAck { .. } => {
                                sm.on_peer_activity(peer_id, now);
                                Vec::new()
                            }
                            ControlMessage::TopologyUpdate { topology } => {
                                info!("Peer {peer_id:?} updated topology ({} monitors)", topology.monitors.len());
                                Vec::new()
                            }
                            ControlMessage::QuickControl(qcmd) => {
                                match qcmd {
                                    QuickControlCommand::LockScreen => {
                                        info!("Remote LockScreen command received from {peer_id:?}");
                                        let a = sm.on_power_suspend(now);
                                        execute_actions(a, sm.topology(), &win32_cmds, &net.commands, &fast_dgram);
                                        win32_cmds.send(Win32Command::LockWorkstation);
                                    }
                                    QuickControlCommand::Sleep => {
                                        info!("Remote Sleep command received from {peer_id:?}");
                                        let a = sm.on_power_suspend(now);
                                        execute_actions(a, sm.topology(), &win32_cmds, &net.commands, &fast_dgram);
                                        win32_cmds.send(Win32Command::SleepWorkstation);
                                    }
                                    QuickControlCommand::MediaKey { vk_code } => {
                                        win32_cmds.send(Win32Command::InjectMediaKey(vk_code));
                                    }
                                }
                                Vec::new()
                            }
                            _ => Vec::new(),
                        };
                        if execute_actions(actions, sm.topology(), &win32_cmds, &net.commands, &fast_dgram) {
                            push_tray_snapshot(&win32_cmds, &config, &sm, &peer_order, &peer_info, &active_pairing_pin, &discovered_pairing_addr);
                        }
                    }
                    NetEvent::ClipboardReceived { peer_id, msg } => {
                        if !config.productivity.clipboard_sync {
                            continue;
                        }
                        let ClipboardMessage::Bundle(bundle) = msg;
                        if bundle.origin_peer == local_node_id {
                            continue;
                        }
                        if !clip_guard.accept_local_hash(bundle.content_hash) {
                            continue;
                        }
                        info!("Applying remote clipboard bundle from {peer_id:?}");
                        let hash = bundle.content_hash;
                        let cmds_c = win32_cmds.clone();
                        let tx = async_ev_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            match write_clipboard_bundle(&bundle) {
                                Ok(new_seq) => {
                                    cmds_c.mark_applied_clipboard_seq(new_seq);
                                    let _ = tx.blocking_send(InternalAsyncEvent::RemoteClipboardWritten {
                                        content_hash: hash,
                                        win32_seq: new_seq,
                                    });
                                }
                                Err(e) => warn!("Failed to write remote clipboard bundle: {e}"),
                            }
                        });
                    }
                    NetEvent::FileTransferCompleted {
                        peer_id,
                        transfer_id,
                        mode,
                        root_paths,
                        total_bytes,
                    } => {
                        let peer_name = peer_info
                            .get(&peer_id)
                            .map(|i| i.name.clone())
                            .unwrap_or_else(|| "peer".to_string());
                        let size_str = format_human_bytes(total_bytes);
                        let count = root_paths.len();
                        let files_hash = hash_file_list(&root_paths);

                        match mode {
                            TransferMode::ClipboardDrop => {
                                clip_guard.mark_remote_applied(files_hash, None);
                                let paths_c = root_paths.clone();
                                let cmds_c = win32_cmds.clone();
                                let tx = async_ev_tx.clone();
                                tokio::task::spawn_blocking(move || {
                                    match write_clipboard_files(&paths_c) {
                                        Ok(new_seq) => {
                                            cmds_c.mark_applied_clipboard_seq(new_seq);
                                            let _ = tx.blocking_send(InternalAsyncEvent::RemoteClipboardWritten {
                                                content_hash: files_hash,
                                                win32_seq: new_seq,
                                            });
                                        }
                                        Err(e) => warn!("Failed to set CF_HDROP clipboard: {e}"),
                                    }
                                });
                                win32_cmds.send(Win32Command::ShowBalloon {
                                    title: "ZapMouse — File negli appunti".to_string(),
                                    body: format!(
                                        "Ricevuti {count} elemento/i ({size_str}) da {peer_name}: premi Ctrl+V per incollare."
                                    ),
                                });
                            }
                            TransferMode::EdgeDragDrop => {
                                if config.productivity.clipboard_sync {
                                    clip_guard.mark_remote_applied(files_hash, None);
                                    let paths_c = root_paths.clone();
                                    let cmds_c = win32_cmds.clone();
                                    let tx = async_ev_tx.clone();
                                    tokio::task::spawn_blocking(move || {
                                        if let Ok(new_seq) = write_clipboard_files(&paths_c) {
                                            cmds_c.mark_applied_clipboard_seq(new_seq);
                                            let _ = tx.blocking_send(InternalAsyncEvent::RemoteClipboardWritten {
                                                content_hash: files_hash,
                                                win32_seq: new_seq,
                                            });
                                        }
                                    });
                                }
                                let dest_label = config.productivity.resolved_drop_dir();
                                info!(
                                    "EdgeDragDrop #{transfer_id} saved {count} item(s) ({size_str}) into {}",
                                    dest_label.display()
                                );
                                win32_cmds.send(Win32Command::ShowBalloon {
                                    title: "ZapMouse — File ricevuti!".to_string(),
                                    body: format!(
                                        "Salvati {count} elemento/i ({size_str}) da {peer_name} in {} (anche pronti con Ctrl+V).",
                                        dest_label.display()
                                    ),
                                });
                            }
                        }
                    }
                    NetEvent::FileTransferFailed { transfer_id, reason, .. } => {
                        warn!("File transfer #{transfer_id} failed: {reason}");
                        win32_cmds.send(Win32Command::ShowBalloon {
                            title: "ZapMouse — Trasferimento file non riuscito".to_string(),
                            body: reason,
                        });
                    }
                    NetEvent::PeerConnected { peer_id, hostname, fingerprint, addr, .. } => {
                        info!("Peer connected: {hostname} ({peer_id:?}) at {addr}");
                        if !peer_order.contains(&peer_id) {
                            peer_order.push(peer_id);
                        }
                        let edge = sm.peer_edge(peer_id).unwrap_or_else(|| {
                            config
                                .find_peer_by_id(peer_id)
                                .map(|p| p.edge)
                                .unwrap_or(Edge::Right)
                        });
                        sm.bind_peer_edge(peer_id, edge);
                        peer_info.insert(
                            peer_id,
                            PeerRuntimeInfo {
                                name: hostname.clone(),
                                connected: true,
                                rtt_ms: None,
                            },
                        );
                        let addr_str = addr.to_string();
                        if config.find_peer_by_fingerprint(&fingerprint).is_none() {
                            config.upsert_trusted_peer(peer_id, hostname, fingerprint, edge, Some(addr_str));
                            let _ = config.save(&config_path);
                        } else if config.set_peer_last_addr(peer_id, addr_str) {
                            let _ = config.save(&config_path);
                        }
                        if let IpAddr::V4(ipv4) = addr.ip() {
                            let tx = async_ev_tx.clone();
                            tokio::task::spawn_blocking(move || {
                                if let Some(mac) = resolve_peer_mac_arp(ipv4) {
                                    let _ = tx.blocking_send(InternalAsyncEvent::PeerMacResolved {
                                        peer_id,
                                        mac: format_mac_address(mac),
                                    });
                                }
                            });
                        }
                        let actions = sm.set_peer_connected(peer_id, true, now);
                        execute_actions(actions, sm.topology(), &win32_cmds, &net.commands, &fast_dgram);
                        sync_edge_drop_zone(&win32_cmds, &config, &sm, &peer_order);
                        push_tray_snapshot(&win32_cmds, &config, &sm, &peer_order, &peer_info, &active_pairing_pin, &discovered_pairing_addr);
                    }
                    NetEvent::PeerDisconnected { peer_id, reason } => {
                        warn!("Peer disconnected ({peer_id:?}): {reason}");
                        pending_send_dx = 0;
                        pending_send_dy = 0;
                        remote_lmb_down = false;
                        remote_drag_travel = 0;
                        if remote_strip_shown {
                            remote_strip_shown = false;
                            win32_cmds.send(Win32Command::SetDropStripVisible(false));
                        }
                        sm.set_drag_cushion_active(false);
                        if let Some(info) = peer_info.get_mut(&peer_id) {
                            info.connected = false;
                            info.rtt_ms = None;
                        }
                        let actions = sm.on_peer_disconnected(peer_id, now);
                        execute_actions(actions, sm.topology(), &win32_cmds, &net.commands, &fast_dgram);
                        sync_edge_drop_zone(&win32_cmds, &config, &sm, &peer_order);
                        push_tray_snapshot(&win32_cmds, &config, &sm, &peer_order, &peer_info, &active_pairing_pin, &discovered_pairing_addr);
                    }
                    NetEvent::PeerPaired { peer_id, hostname, fingerprint, addr } => {
                        info!("Paired successfully with {hostname} ({addr})");
                        active_pairing_pin = None;
                        let default_edge = if peer_order.is_empty() { Edge::Right } else { Edge::Left };
                        config.upsert_trusted_peer(peer_id, hostname.clone(), fingerprint, default_edge, Some(addr.to_string()));
                        if let Err(e) = config.save(&config_path) {
                            error!("Failed to save config after pairing: {e}");
                        }
                        sm.bind_peer_edge(peer_id, default_edge);
                        sync_edge_drop_zone(&win32_cmds, &config, &sm, &peer_order);
                        win32_cmds.send(Win32Command::ShowBalloon {
                            title: "ZapMouse — Abbinamento riuscito!".to_string(),
                            body: format!("Connesso in sicurezza con {hostname} (bordo: {}).", default_edge.label_it()),
                        });
                        push_tray_snapshot(&win32_cmds, &config, &sm, &peer_order, &peer_info, &active_pairing_pin, &discovered_pairing_addr);
                    }
                    NetEvent::PairingFailed { reason } => {
                        warn!("Pairing failed: {reason}");
                        win32_cmds.send(Win32Command::ShowBalloon {
                            title: "ZapMouse — Abbinamento fallito".to_string(),
                            body: reason,
                        });
                    }
                    NetEvent::PeerDiscovered(peer) => {
                        if peer.pairing_open {
                            discovered_pairing_addr = Some(peer.quic_addr.to_string());
                        }
                    }
                    NetEvent::PeerRtt { peer_id, rtt_us } => {
                        sm.on_peer_activity(peer_id, now);
                        if let Some(info) = peer_info.get_mut(&peer_id) {
                            let sample_ms = (rtt_us as f32) / 1000.0;
                            info.rtt_ms = Some(match info.rtt_ms {
                                Some(prev) => prev * 0.7 + sample_ms * 0.3,
                                None => sample_ms,
                            });
                        }
                    }
                    NetEvent::PeerActivity { peer_id } => {
                        sm.on_peer_activity(peer_id, now);
                    }
                }
            }

            LoopTick::Watchdog => {
                let now = Instant::now();
                // Consult real unstarvable socket-level atomic liveness BEFORE firing watchdog.
                if let Some(active_peer) = sm.active_peer() {
                    if let Some(elapsed_ms) = liveness.millis_since_last_rx(active_peer) {
                        if elapsed_ms <= config.watchdog.heartbeat_timeout_ms {
                            sm.on_peer_activity(active_peer, now);
                        }
                    }
                }
                let actions = sm.on_watchdog_tick(now);
                if !actions.is_empty() {
                    pending_send_dx = 0;
                    pending_send_dy = 0;
                    remote_lmb_down = false;
                    remote_drag_travel = 0;
                    if remote_strip_shown {
                        remote_strip_shown = false;
                        win32_cmds.send(Win32Command::SetDropStripVisible(false));
                    }
                    sm.set_drag_cushion_active(false);
                    warn!("Watchdog timeout (> {} ms) — failsafe release executed", config.watchdog.heartbeat_timeout_ms);
                    execute_actions(actions, sm.topology(), &win32_cmds, &net.commands, &fast_dgram);
                    push_tray_snapshot(&win32_cmds, &config, &sm, &peer_order, &peer_info, &active_pairing_pin, &discovered_pairing_addr);
                }
            }

            LoopTick::Fullscreen => {
                if matches!(sm.state(), KvmState::Receiving { .. }) {
                    remote_relative_fallback = is_cursor_hidden_for_relative_mode();
                } else {
                    remote_relative_fallback = false;
                }
                let want_lock = if config.productivity.auto_lock_fullscreen
                    && matches!(sm.state(), KvmState::Local)
                {
                    is_fullscreen_or_gaming_active()
                } else {
                    false
                };
                if sm.set_fullscreen_locked(want_lock) {
                    info!("Auto fullscreen/gaming cursor lock: {want_lock}");
                    push_tray_snapshot(&win32_cmds, &config, &sm, &peer_order, &peer_info, &active_pairing_pin, &discovered_pairing_addr);
                }
            }

            LoopTick::Tray => {
                if let Some((_, exp)) = &active_pairing_pin {
                    if Instant::now() >= *exp {
                        active_pairing_pin = None;
                    }
                }
                // Avoid periodic Explorer tray IPC while actively controlling a remote PC.
                if matches!(sm.state(), KvmState::Local) {
                    push_tray_snapshot(&win32_cmds, &config, &sm, &peer_order, &peer_info, &active_pairing_pin, &discovered_pairing_addr);
                }
            }
        }
    }
}

fn sync_edge_drop_zone(
    win32_cmds: &Win32CommandSender,
    config: &AppConfig,
    sm: &KvmStateMachine,
    peer_order: &[PeerId],
) {
    let primary = peer_order.first().copied();
    let connected = primary.is_some_and(|p| sm.connected_peers().contains(&p));
    let edge = primary
        .and_then(|p| sm.peer_edge(p))
        .unwrap_or(Edge::Right);

    win32_cmds.send(Win32Command::SetEdgeDropZone {
        enabled: config.productivity.edge_drag_drop && connected,
        topology: sm.topology().clone(),
        edge,
    });
}

fn execute_actions(
    actions: Vec<KvmAction>,
    topology: &zapmouse_protocol::ScreenTopology,
    win32_cmds: &Win32CommandSender,
    net_cmds: &mpsc::Sender<NetCommand>,
    fast_dgram: &FastDatagramTx,
) -> bool {
    let mut status_changed = false;
    for action in actions {
        match action {
            KvmAction::SetAtomicMode(mode) => {
                win32_cmds.set_mode_immediate(mode);
            }
            KvmAction::ParkLocalCursor { x, y } => {
                win32_cmds.disarm_unpark_guard();
                set_cursor_pos_verified(topology, x, y, false);
            }
            KvmAction::UnparkLocalCursor { x, y } => {
                win32_cmds.arm_unpark_guard(topology.park_position(), (x, y));
                set_cursor_pos_verified(topology, x, y, true);
            }
            KvmAction::InjectMouseDelta { dx, dy } => {
                inject_mouse_delta(dx, dy);
            }
            KvmAction::MoveCursorAbsolute { x, y } => {
                inject_mouse_absolute_virtual(topology, x, y);
            }
            KvmAction::InjectMouseButton { button, pressed } => {
                inject_mouse_button(button, pressed);
            }
            KvmAction::InjectMouseWheel { axis, delta } => {
                inject_mouse_wheel(axis, delta);
            }
            KvmAction::InjectKey {
                scancode,
                vk_code,
                flags,
                pressed,
            } => {
                inject_key(scancode, vk_code, flags, pressed);
            }
            KvmAction::ReleaseLocalInputs { keys, buttons } => {
                release_inputs(&keys, &buttons);
            }
            KvmAction::SendControl { peer, msg } => {
                let _ = net_cmds.try_send(NetCommand::SendControl { peer_id: peer, msg });
            }
            KvmAction::SendDatagram { peer, pkt } => {
                if let DatagramPacket::MouseMoveDelta {
                    session_epoch,
                    seq,
                    dx,
                    dy,
                } = pkt
                {
                    // Zero-hop direct QUIC datagram transmission (bypasses supervisor & writer channels).
                    fast_dgram.send_mouse_delta(peer, session_epoch, seq, dx, dy);
                } else {
                    let _ = net_cmds.try_send(NetCommand::SendDatagram { peer_id: peer, pkt });
                }
            }
            KvmAction::NotifyStatusChanged => {
                status_changed = true;
            }
        }
    }
    status_changed
}

#[allow(clippy::too_many_arguments)]
fn handle_tray_action(
    action: TrayMenuAction,
    config: &mut AppConfig,
    config_path: &PathBuf,
    log_path: &PathBuf,
    sm: &mut KvmStateMachine,
    peer_order: &[PeerId],
    peer_info: &HashMap<PeerId, PeerRuntimeInfo>,
    win32_cmds: &Win32CommandSender,
    net_cmds: &mpsc::Sender<NetCommand>,
    fast_dgram: &FastDatagramTx,
    active_pairing_pin: &mut Option<(String, Instant)>,
    now: Instant,
) -> bool {
    match action {
        TrayMenuAction::SwitchToPeer => {
            if let Some(&pid) = peer_order.first() {
                let actions = sm.on_hotkey_switch_to_peer(pid, now);
                execute_actions(actions, sm.topology(), win32_cmds, net_cmds, fast_dgram);
            }
        }
        TrayMenuAction::SwitchToLocal => {
            let actions = sm.on_hotkey_switch_local(now);
            execute_actions(actions, sm.topology(), win32_cmds, net_cmds, fast_dgram);
        }
        TrayMenuAction::ToggleLock => {
            sm.toggle_locked_local();
        }
        TrayMenuAction::SetPeerEdge(edge) => {
            if let Some(&pid) = peer_order.first() {
                sm.bind_peer_edge(pid, edge);
                config.set_peer_edge(pid, edge);
                let _ = config.save(config_path);
            }
        }
        TrayMenuAction::SetEdgeResistance(px) => {
            config.edge.resistance_px = px;
            sm.set_edge_settings(config.edge.clone());
            let _ = config.save(config_path);
        }
        TrayMenuAction::ToggleIgnoreCorners => {
            config.edge.ignore_corners = !config.edge.ignore_corners;
            sm.set_edge_settings(config.edge.clone());
            let _ = config.save(config_path);
        }
        TrayMenuAction::ToggleClipboardSync => {
            config.productivity.clipboard_sync = !config.productivity.clipboard_sync;
            let _ = config.save(config_path);
        }
        TrayMenuAction::ToggleEdgeDragDrop => {
            config.productivity.edge_drag_drop = !config.productivity.edge_drag_drop;
            let _ = config.save(config_path);
        }
        TrayMenuAction::ToggleAutoFullscreen => {
            config.productivity.auto_lock_fullscreen = !config.productivity.auto_lock_fullscreen;
            if !config.productivity.auto_lock_fullscreen {
                sm.set_fullscreen_locked(false);
            }
            let _ = config.save(config_path);
        }
        TrayMenuAction::QuickLockBoth => {
            let actions = sm.on_power_suspend(now);
            execute_actions(actions, sm.topology(), win32_cmds, net_cmds, fast_dgram);
            for &pid in sm.connected_peers() {
                let _ = net_cmds.try_send(NetCommand::SendControl {
                    peer_id: pid,
                    msg: ControlMessage::QuickControl(QuickControlCommand::LockScreen),
                });
            }
            let cmds_c = win32_cmds.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(80)).await;
                cmds_c.send(Win32Command::LockWorkstation);
            });
        }
        TrayMenuAction::QuickLockPeer => {
            if let Some(&pid) = peer_order.first() {
                let _ = net_cmds.try_send(NetCommand::SendControl {
                    peer_id: pid,
                    msg: ControlMessage::QuickControl(QuickControlCommand::LockScreen),
                });
            }
        }
        TrayMenuAction::QuickSleepBoth => {
            let actions = sm.on_power_suspend(now);
            execute_actions(actions, sm.topology(), win32_cmds, net_cmds, fast_dgram);
            for &pid in sm.connected_peers() {
                let _ = net_cmds.try_send(NetCommand::SendControl {
                    peer_id: pid,
                    msg: ControlMessage::QuickControl(QuickControlCommand::Sleep),
                });
            }
            let cmds_c = win32_cmds.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(120)).await;
                cmds_c.send(Win32Command::SleepWorkstation);
            });
        }
        TrayMenuAction::QuickWakeOnLan => {
            let target_peer = peer_order.first().copied();
            let mac_str = target_peer
                .and_then(|pid| config.find_peer_by_id(pid))
                .and_then(|p| p.mac_address.clone());
            let peer_name = target_peer
                .and_then(|pid| peer_info.get(&pid).map(|i| i.name.clone()))
                .unwrap_or_else(|| "Peer".to_string());

            if let Some(mac_s) = mac_str {
                if let Some(mac) = parse_mac_address(&mac_s) {
                    match send_wake_on_lan(mac) {
                        Ok(()) => {
                            info!("Sent Wake-on-LAN Magic Packet to {peer_name} ({mac_s})");
                            win32_cmds.send(Win32Command::ShowBalloon {
                                title: "ZapMouse — Wake-on-LAN inviato".to_string(),
                                body: format!("Pacchetto WoL inviato a {peer_name} ({mac_s})."),
                            });
                        }
                        Err(e) => {
                            error!("Wake-on-LAN failed: {e}");
                            win32_cmds.send(Win32Command::ShowBalloon {
                                title: "ZapMouse — Errore Wake-on-LAN".to_string(),
                                body: e.to_string(),
                            });
                        }
                    }
                }
            }
        }
        TrayMenuAction::OpenDropDir => {
            win32_cmds.send(Win32Command::OpenPath(
                config.productivity.resolved_drop_dir(),
            ));
        }
        TrayMenuAction::StartPairHost => {
            let pin = generate_pairing_pin();
            let ttl = Duration::from_secs(120);
            *active_pairing_pin = Some((pin.clone(), Instant::now() + ttl));
            let _ = net_cmds.try_send(NetCommand::StartPairHost {
                pin: pin.clone(),
                ttl,
            });
            info!("Tray generated pairing PIN: {pin}");
            win32_cmds.send(Win32Command::ShowBalloon {
                title: "ZapMouse — PIN Abbinamento (120s)".to_string(),
                body: format!("Inserisci questo PIN sull'altro PC: {pin}"),
            });
        }
        TrayMenuAction::OpenPairJoinDialog => {}
        TrayMenuAction::SubmitPairJoin { pin, target_addr } => {
            let parsed_addr = target_addr.as_deref().and_then(parse_target_addr);
            info!("Tray submitted pairing join (addr: {parsed_addr:?})");
            let _ = net_cmds.try_send(NetCommand::PairJoin {
                pin,
                target_addr: parsed_addr,
            });
        }
        TrayMenuAction::ToggleAutostart => {
            let target = !config.start_with_windows;
            match set_autostart(target) {
                Ok(()) => {
                    config.start_with_windows = target;
                    let _ = config.save(config_path);
                }
                Err(e) => {
                    error!("Failed to toggle Windows autostart: {e}");
                }
            }
        }
        TrayMenuAction::OpenConfig => {
            win32_cmds.send(Win32Command::OpenPath(config_path.clone()));
        }
        TrayMenuAction::OpenLog => {
            win32_cmds.send(Win32Command::OpenPath(log_path.clone()));
        }
        TrayMenuAction::Exit => return true,
    }
    false
}

fn push_tray_snapshot(
    win32_cmds: &Win32CommandSender,
    config: &AppConfig,
    sm: &KvmStateMachine,
    peer_order: &[PeerId],
    peer_info: &HashMap<PeerId, PeerRuntimeInfo>,
    active_pairing_pin: &Option<(String, Instant)>,
    discovered_pairing_addr: &Option<String>,
) {
    let primary_peer = peer_order.first().copied();
    let info = primary_peer.and_then(|pid| peer_info.get(&pid));
    let peer_connected = info.is_some_and(|i| i.connected);
    let peer_name = info.map(|i| i.name.clone());
    let peer_edge = primary_peer
        .and_then(|pid| sm.peer_edge(pid))
        .unwrap_or(Edge::Right);
    let has_peer_mac = primary_peer
        .and_then(|pid| config.find_peer_by_id(pid))
        .and_then(|p| p.mac_address.as_ref())
        .is_some();

    let ping_str = info
        .and_then(|i| i.rtt_ms)
        .map(|ms| format!("{ms:.1} ms"))
        .unwrap_or_else(|| "-- ms".to_string());

    let (visual, status_line, tooltip) = if sm.is_locked_local() {
        (
            TrayVisualState::Locked,
            format!("Stato: BLOCCATO su questo PC ({ping_str})"),
            format!("ZapMouse — Bloccato locale ({ping_str})"),
        )
    } else if sm.is_fullscreen_locked() {
        (
            TrayVisualState::Locked,
            format!("Stato: Modalità Gaming/Fullscreen attiva ({ping_str})"),
            format!("ZapMouse — Auto-blocco Fullscreen ({ping_str})"),
        )
    } else {
        match sm.state() {
            KvmState::Sending { .. } => {
                let name = peer_name.as_deref().unwrap_or("Peer");
                (
                    TrayVisualState::ActiveRemote,
                    format!("Stato: Controllo attivo su {name} · {ping_str}"),
                    format!("ZapMouse — Invio verso {name} ({ping_str})"),
                )
            }
            KvmState::Receiving { .. } => {
                let name = peer_name.as_deref().unwrap_or("Peer");
                (
                    TrayVisualState::ActiveRemote,
                    format!("Stato: Controllato da {name} · {ping_str}"),
                    format!("ZapMouse — Controllato da {name} ({ping_str})"),
                )
            }
            KvmState::Local if peer_connected => {
                let name = peer_name.as_deref().unwrap_or("Peer");
                (
                    TrayVisualState::Connected,
                    format!("Stato: Connesso a {name} · {ping_str}"),
                    format!("ZapMouse — Connesso a {name} ({ping_str})"),
                )
            }
            KvmState::Local => (
                TrayVisualState::Idle,
                "Stato: In attesa di peer LAN...".to_string(),
                "ZapMouse — In attesa di peer LAN".to_string(),
            ),
        }
    };

    win32_cmds.send(Win32Command::UpdateTray(TrayStatusSnapshot {
        visual,
        status_line,
        ping_label: ping_str,
        tooltip,
        peer_name,
        peer_connected,
        peer_edge,
        locked_local: sm.is_locked_local(),
        fullscreen_locked: sm.is_fullscreen_locked(),
        edge_resistance_px: config.edge.resistance_px,
        ignore_corners: config.edge.ignore_corners,
        clipboard_sync: config.productivity.clipboard_sync,
        edge_drag_drop: config.productivity.edge_drag_drop,
        auto_lock_fullscreen: config.productivity.auto_lock_fullscreen,
        has_peer_mac,
        autostart_enabled: config.start_with_windows,
        active_pairing_pin: active_pairing_pin.as_ref().map(|(p, _)| p.clone()),
        discovered_pairing_addr: discovered_pairing_addr.clone(),
    }));
}

fn format_human_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}
