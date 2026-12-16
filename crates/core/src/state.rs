use crate::config::{EdgeSettings, WatchdogSettings};
use crate::pressed::{PressedInputTracker, PressedKey};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use zapmouse_protocol::{
    ControlMessage, DatagramPacket, Edge, KeyFlags, MonitorRect, MouseButton, PeerId,
    ReleaseReason, ScreenTopology, WheelAxis,
};

/// Atomic mirror of the active KVM mode shared between the Win32 low-level hook thread
/// and the core state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum InputMode {
    Local = 0,
    Sending = 1,
    Receiving = 2,
}

impl InputMode {
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Sending,
            2 => Self::Receiving,
            _ => Self::Local,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KvmState {
    Local,
    Sending {
        peer: PeerId,
        edge: Edge,
        exit_monitor: Option<MonitorRect>,
        session_epoch: u16,
        entered_at: Instant,
        last_peer_activity: Instant,
    },
    Receiving {
        peer: PeerId,
        entry_edge: Edge,
        session_epoch: u16,
        entered_at: Instant,
        last_sender_activity: Instant,
    },
}

impl KvmState {
    pub fn input_mode(&self) -> InputMode {
        match self {
            Self::Local => InputMode::Local,
            Self::Sending { .. } => InputMode::Sending,
            Self::Receiving { .. } => InputMode::Receiving,
        }
    }
}

/// Side-effect commands produced deterministically by `KvmStateMachine`.
#[derive(Debug, Clone, PartialEq)]
pub enum KvmAction {
    SetAtomicMode(InputMode),
    ParkLocalCursor {
        x: i32,
        y: i32,
    },
    UnparkLocalCursor {
        x: i32,
        y: i32,
    },
    InjectMouseDelta {
        dx: i32,
        dy: i32,
    },
    /// Smooth absolute virtual desktop cursor positioning via
    /// `SendInput(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK)`.
    MoveCursorAbsolute {
        x: i32,
        y: i32,
    },
    InjectMouseButton {
        button: MouseButton,
        pressed: bool,
    },
    InjectMouseWheel {
        axis: WheelAxis,
        delta: i16,
    },
    InjectKey {
        scancode: u16,
        vk_code: u16,
        flags: KeyFlags,
        pressed: bool,
    },
    ReleaseLocalInputs {
        keys: Vec<PressedKey>,
        buttons: Vec<MouseButton>,
    },
    SendControl {
        peer: PeerId,
        msg: ControlMessage,
    },
    SendDatagram {
        peer: PeerId,
        pkt: DatagramPacket,
    },
    NotifyStatusChanged,
}

#[derive(Debug, Clone, Copy)]
struct EdgePressure {
    edge: Edge,
    accumulated_px: u32,
    last_push_at: Instant,
}

pub struct KvmStateMachine {
    state: KvmState,
    topology: ScreenTopology,
    edge_settings: EdgeSettings,
    watchdog_settings: WatchdogSettings,
    edge_to_peer: HashMap<Edge, PeerId>,
    peer_to_edge: HashMap<PeerId, Edge>,
    connected_peers: HashSet<PeerId>,
    locked_local: bool,
    fullscreen_locked: bool,
    drag_cushion_active: bool,
    cursor_parked: bool,
    last_local_cursor: (i32, i32),
    remote_cursor: (f64, f64),
    last_transition_at: Option<Instant>,
    edge_pressure: Option<EdgePressure>,
    next_session_epoch: u16,
    datagram_seq: u32,
    sent_tracker: PressedInputTracker,
    injected_tracker: PressedInputTracker,
}

impl KvmStateMachine {
    pub fn new(
        topology: ScreenTopology,
        edge_settings: EdgeSettings,
        watchdog_settings: WatchdogSettings,
    ) -> Self {
        let center = topology.center_position();
        Self {
            state: KvmState::Local,
            topology,
            edge_settings,
            watchdog_settings,
            edge_to_peer: HashMap::new(),
            peer_to_edge: HashMap::new(),
            connected_peers: HashSet::new(),
            locked_local: false,
            fullscreen_locked: false,
            drag_cushion_active: false,
            cursor_parked: false,
            last_local_cursor: center,
            remote_cursor: (center.0 as f64, center.1 as f64),
            last_transition_at: None,
            edge_pressure: None,
            next_session_epoch: 1,
            datagram_seq: 0,
            sent_tracker: PressedInputTracker::new(),
            injected_tracker: PressedInputTracker::new(),
        }
    }

    pub fn state(&self) -> &KvmState {
        &self.state
    }

    pub fn topology(&self) -> &ScreenTopology {
        &self.topology
    }

    pub fn set_topology(&mut self, topology: ScreenTopology) {
        self.topology = topology;
    }

    pub fn edge_settings(&self) -> &EdgeSettings {
        &self.edge_settings
    }

    pub fn set_edge_settings(&mut self, settings: EdgeSettings) {
        self.edge_settings = settings;
    }

    pub fn watchdog_settings(&self) -> &WatchdogSettings {
        &self.watchdog_settings
    }

    pub fn is_locked_local(&self) -> bool {
        self.locked_local
    }

    pub fn is_fullscreen_locked(&self) -> bool {
        self.fullscreen_locked
    }

    pub fn is_effectively_locked(&self) -> bool {
        self.locked_local || self.fullscreen_locked
    }

    pub fn set_fullscreen_locked(&mut self, locked: bool) -> bool {
        if self.fullscreen_locked != locked {
            self.fullscreen_locked = locked;
            self.edge_pressure = None;
            true
        } else {
            false
        }
    }

    /// Raises temporary edge resistance during active LMB drags so Windows OLE `IDropTarget`
    /// has time to intercept `CF_HDROP` before a fast mouse flick triggers a plain border switch.
    pub fn set_drag_cushion_active(&mut self, active: bool) {
        self.drag_cushion_active = active;
    }

    /// Cleanly exits a `Receiving` session back to the sender peer (used when dragging files
    /// from the receiving PC back across `entry_edge` onto the sender PC).
    pub fn force_leave_receiving(&mut self, normalized_pos: f32, now: Instant) -> Vec<KvmAction> {
        let KvmState::Receiving {
            peer,
            entry_edge,
            session_epoch,
            ..
        } = self.state
        else {
            return Vec::new();
        };
        self.leave_receiving_and_park(peer, session_epoch, entry_edge, normalized_pos, true, now)
    }

    pub fn force_switch_edge(
        &mut self,
        edge: Edge,
        normalized_pos: f32,
        now: Instant,
    ) -> Vec<KvmAction> {
        if !matches!(self.state, KvmState::Local) || self.is_effectively_locked() {
            return Vec::new();
        }
        let Some(&peer) = self.edge_to_peer.get(&edge) else {
            return Vec::new();
        };
        if !self.connected_peers.contains(&peer) {
            return Vec::new();
        }
        let exit_mon = self
            .topology
            .monitor_at_or_nearest(self.last_local_cursor.0, self.last_local_cursor.1);
        self.enter_sending(peer, edge, exit_mon, normalized_pos, now)
    }

    pub fn peer_for_edge(&self, edge: Edge) -> Option<PeerId> {
        self.edge_to_peer.get(&edge).copied()
    }

    pub fn is_cursor_parked(&self) -> bool {
        self.cursor_parked
    }

    pub fn set_locked_local(&mut self, locked: bool) {
        self.locked_local = locked;
        self.edge_pressure = None;
    }

    pub fn toggle_locked_local(&mut self) -> bool {
        self.locked_local = !self.locked_local;
        self.edge_pressure = None;
        self.locked_local
    }

    pub fn bind_peer_edge(&mut self, peer: PeerId, edge: Edge) {
        if let Some(old_edge) = self.peer_to_edge.insert(peer, edge) {
            if self.edge_to_peer.get(&old_edge) == Some(&peer) {
                self.edge_to_peer.remove(&old_edge);
            }
        }
        if let Some(prev_peer) = self.edge_to_peer.insert(edge, peer) {
            if prev_peer != peer {
                self.peer_to_edge.remove(&prev_peer);
            }
        }
    }

    pub fn peer_edge(&self, peer: PeerId) -> Option<Edge> {
        self.peer_to_edge.get(&peer).copied()
    }

    pub fn set_peer_connected(&mut self, peer: PeerId, connected: bool, now: Instant) -> Vec<KvmAction> {
        if connected {
            self.connected_peers.insert(peer);
            vec![KvmAction::NotifyStatusChanged]
        } else {
            self.on_peer_disconnected(peer, now)
        }
    }

    pub fn connected_peers(&self) -> &HashSet<PeerId> {
        &self.connected_peers
    }

    pub fn active_peer(&self) -> Option<PeerId> {
        match self.state {
            KvmState::Local => None,
            KvmState::Sending { peer, .. } | KvmState::Receiving { peer, .. } => Some(peer),
        }
    }

    /// Processes a physical local mouse movement (Raw Input delta + current Win32 cursor coordinate).
    pub fn on_local_mouse_move(
        &mut self,
        cursor_x: i32,
        cursor_y: i32,
        raw_dx: i32,
        raw_dy: i32,
        now: Instant,
    ) -> Vec<KvmAction> {
        match self.state {
            KvmState::Sending {
                peer,
                session_epoch,
                ..
            } => {
                if raw_dx == 0 && raw_dy == 0 {
                    return Vec::new();
                }
                self.datagram_seq = self.datagram_seq.wrapping_add(1);
                vec![KvmAction::SendDatagram {
                    peer,
                    pkt: DatagramPacket::MouseMoveDelta {
                        session_epoch,
                        seq: self.datagram_seq,
                        dx: raw_dx,
                        dy: raw_dy,
                    },
                }]
            }
            KvmState::Receiving { .. } => {
                // While receiving from a remote peer, NEVER initiate outgoing transitions or echo input back.
                Vec::new()
            }
            KvmState::Local => {
                // If cursor was parked after Leaving a Receiving session, wait until the user
                // physically moves off the parking corner before allowing edge triggers.
                if self.cursor_parked {
                    let (px, py) = self.topology.park_position();
                    if (cursor_x - px).abs() > 4 || (cursor_y - py).abs() > 4 {
                        self.cursor_parked = false;
                    } else {
                        self.edge_pressure = None;
                        return Vec::new();
                    }
                }

                self.last_local_cursor = (cursor_x, cursor_y);

                if self.is_effectively_locked() || self.in_debounce_window(now) {
                    self.edge_pressure = None;
                    return Vec::new();
                }

                if let Some((edge, peer, overshoot)) =
                    self.detect_local_edge_push(cursor_x, cursor_y, raw_dx, raw_dy)
                {
                    if self.accumulate_edge_pressure(edge, overshoot, now) {
                        let norm = self.topology.normalize_along_edge(edge, cursor_x, cursor_y);
                        let exit_mon = self.topology.monitor_at_or_nearest(cursor_x, cursor_y);
                        return self.enter_sending(peer, edge, exit_mon, norm, now);
                    }
                } else {
                    self.edge_pressure = None;
                }
                Vec::new()
            }
        }
    }

    pub fn on_local_mouse_button(
        &mut self,
        button: MouseButton,
        pressed: bool,
    ) -> Vec<KvmAction> {
        if let KvmState::Sending {
            peer,
            session_epoch,
            ..
        } = self.state
        {
            self.sent_tracker.record_mouse_button(button, pressed);
            return vec![KvmAction::SendControl {
                peer,
                msg: ControlMessage::MouseButtonEvent {
                    session_epoch,
                    button,
                    pressed,
                },
            }];
        }
        Vec::new()
    }

    pub fn on_local_mouse_wheel(&mut self, axis: WheelAxis, delta: i16) -> Vec<KvmAction> {
        if let KvmState::Sending {
            peer,
            session_epoch,
            ..
        } = self.state
        {
            return vec![KvmAction::SendControl {
                peer,
                msg: ControlMessage::MouseWheelEvent {
                    session_epoch,
                    axis,
                    delta,
                },
            }];
        }
        Vec::new()
    }

    pub fn on_local_key(
        &mut self,
        scancode: u16,
        vk_code: u16,
        flags: KeyFlags,
        pressed: bool,
    ) -> Vec<KvmAction> {
        if let KvmState::Sending {
            peer,
            session_epoch,
            ..
        } = self.state
        {
            self.sent_tracker
                .record_key(scancode, vk_code, flags, pressed);
            return vec![KvmAction::SendControl {
                peer,
                msg: ControlMessage::KeyEvent {
                    session_epoch,
                    scancode,
                    vk_code,
                    flags,
                    pressed,
                },
            }];
        }
        Vec::new()
    }

    /// Hotkey switch to a specific connected peer (e.g., Ctrl+Alt+2).
    pub fn on_hotkey_switch_to_peer(&mut self, peer: PeerId, now: Instant) -> Vec<KvmAction> {
        if !self.connected_peers.contains(&peer) {
            return Vec::new();
        }
        let edge = self.peer_to_edge.get(&peer).copied().unwrap_or(Edge::Right);
        let exit_mon = self
            .topology
            .monitor_at_or_nearest(self.last_local_cursor.0, self.last_local_cursor.1);
        match self.state {
            KvmState::Local => self.enter_sending(peer, edge, exit_mon, 0.5, now),
            KvmState::Sending { peer: current, .. } if current == peer => Vec::new(),
            KvmState::Sending { .. } => {
                let mut actions = self.leave_sending_to_local(ReleaseReason::Manual, None, now);
                actions.extend(self.enter_sending(peer, edge, exit_mon, 0.5, now));
                actions
            }
            KvmState::Receiving { .. } => Vec::new(),
        }
    }

    /// Hotkey switch back to local PC (e.g., Ctrl+Alt+1).
    pub fn on_hotkey_switch_local(&mut self, now: Instant) -> Vec<KvmAction> {
        match self.state {
            KvmState::Local => Vec::new(),
            KvmState::Sending { .. } => {
                self.leave_sending_to_local(ReleaseReason::Manual, None, now)
            }
            KvmState::Receiving {
                peer,
                entry_edge,
                session_epoch,
                ..
            } => {
                // Local user explicitly reclaimed this PC via local keyboard: release injected inputs
                // and notify sender, keeping cursor visible (not parked).
                let mut actions = self.release_injected_inputs();
                self.state = KvmState::Local;
                self.cursor_parked = false;
                self.last_transition_at = Some(now);
                self.edge_pressure = None;
                actions.push(KvmAction::SetAtomicMode(InputMode::Local));
                actions.push(KvmAction::SendControl {
                    peer,
                    msg: ControlMessage::Leave {
                        session_epoch,
                        exit_edge: entry_edge,
                        normalized_pos: 0.5,
                    },
                });
                actions.push(KvmAction::NotifyStatusChanged);
                actions
            }
        }
    }

    /// Emergency failsafe hotkey (e.g., Ctrl+Alt+Pause): unconditionally releases everything and
    /// restores local control immediately, even if the network is completely dead.
    pub fn on_emergency_failsafe(&mut self, now: Instant) -> Vec<KvmAction> {
        match self.state {
            KvmState::Local => {
                let mut actions = self.release_injected_inputs();
                self.cursor_parked = false;
                actions.push(KvmAction::SetAtomicMode(InputMode::Local));
                actions
            }
            KvmState::Sending { .. } => {
                self.leave_sending_to_local(ReleaseReason::EmergencyHotkey, None, now)
            }
            KvmState::Receiving {
                peer,
                entry_edge,
                session_epoch,
                ..
            } => {
                let mut actions = self.release_injected_inputs();
                self.state = KvmState::Local;
                self.cursor_parked = false;
                self.last_transition_at = Some(now);
                self.edge_pressure = None;
                actions.push(KvmAction::SetAtomicMode(InputMode::Local));
                actions.push(KvmAction::SendControl {
                    peer,
                    msg: ControlMessage::Leave {
                        session_epoch,
                        exit_edge: entry_edge,
                        normalized_pos: 0.5,
                    },
                });
                actions.push(KvmAction::NotifyStatusChanged);
                actions
            }
        }
    }

    pub fn on_remote_enter(
        &mut self,
        peer: PeerId,
        session_epoch: u16,
        entry_edge: Edge,
        normalized_pos: f32,
        now: Instant,
    ) -> Vec<KvmAction> {
        // Ignore Enter while already Sending to avoid simultaneous dual-Sending deadlocks.
        if matches!(self.state, KvmState::Sending { .. }) {
            return vec![KvmAction::SendControl {
                peer,
                msg: ControlMessage::Leave {
                    session_epoch,
                    exit_edge: entry_edge,
                    normalized_pos,
                },
            }];
        }

        let mut actions = Vec::new();
        if let KvmState::Receiving { peer: prev_peer, .. } = self.state {
            if prev_peer != peer {
                actions.extend(self.release_injected_inputs());
            }
        }

        // Remember reverse edge mapping automatically if not yet configured.
        self.edge_to_peer.entry(entry_edge).or_insert(peer);
        self.peer_to_edge.entry(peer).or_insert(entry_edge);

        let (x, y) = self.topology.map_entry_position(
            entry_edge,
            normalized_pos,
            self.edge_settings.inward_nudge_px,
        );

        self.state = KvmState::Receiving {
            peer,
            entry_edge,
            session_epoch,
            entered_at: now,
            last_sender_activity: now,
        };
        self.remote_cursor = (x as f64 + 0.5, y as f64 + 0.5);
        self.cursor_parked = false;
        self.last_transition_at = Some(now);
        self.edge_pressure = None;

        actions.push(KvmAction::UnparkLocalCursor { x, y });
        actions.push(KvmAction::SetAtomicMode(InputMode::Receiving));
        actions.push(KvmAction::SendControl {
            peer,
            msg: ControlMessage::EnterAck { session_epoch },
        });
        actions.push(KvmAction::NotifyStatusChanged);
        actions
    }

    pub fn sync_remote_cursor_if_drifted(&mut self, actual_x: i32, actual_y: i32) {
        if matches!(self.state, KvmState::Receiving { .. }) {
            let cur_x = self.remote_cursor.0.floor() as i32;
            let cur_y = self.remote_cursor.1.floor() as i32;
            if (cur_x - actual_x).abs() > 24 || (cur_y - actual_y).abs() > 24 {
                self.remote_cursor = (actual_x as f64 + 0.5, actual_y as f64 + 0.5);
            }
        }
    }

    pub fn on_remote_mouse_delta_smooth(
        &mut self,
        peer: PeerId,
        session_epoch: u16,
        dx: i32,
        dy: i32,
        scale: f64,
        now: Instant,
    ) -> Vec<KvmAction> {
        let (entry_edge, entered_at) = match &mut self.state {
            KvmState::Receiving {
                peer: active_peer,
                entry_edge,
                session_epoch: active_epoch,
                entered_at,
                last_sender_activity,
            } if *active_peer == peer && *active_epoch == session_epoch => {
                *last_sender_activity = now;
                (*entry_edge, *entered_at)
            }
            _ => return Vec::new(),
        };

        if dx == 0 && dy == 0 {
            return Vec::new();
        }

        let sdx = dx as f64 * scale;
        let sdy = dy as f64 * scale;
        let cur_x = self.remote_cursor.0.floor() as i32;
        let cur_y = self.remote_cursor.1.floor() as i32;
        let next_x = self.remote_cursor.0 + sdx;
        let next_y = self.remote_cursor.1 + sdy;

        let debounce = Duration::from_millis(self.edge_settings.switch_debounce_ms);
        if now.saturating_duration_since(entered_at) >= debounce {
            if let Some(overshoot) =
                self.compute_edge_overshoot_f64(entry_edge, cur_x, cur_y, next_x, next_y, sdx, sdy)
            {
                if !self.is_in_corner_deadzone(entry_edge, cur_x, cur_y)
                    && self.accumulate_edge_pressure(entry_edge, overshoot, now)
                {
                    let norm = self
                        .topology
                        .normalize_along_edge(entry_edge, cur_x, cur_y);
                    return self.leave_receiving_and_park(
                        peer,
                        session_epoch,
                        entry_edge,
                        norm,
                        true,
                        now,
                    );
                }
            } else {
                self.edge_pressure = None;
            }
        }

        self.remote_cursor = self.topology.clamp_to_monitors(next_x, next_y);
        let new_x = self.remote_cursor.0.floor() as i32;
        let new_y = self.remote_cursor.1.floor() as i32;
        if new_x == cur_x && new_y == cur_y {
            return Vec::new();
        }
        vec![KvmAction::MoveCursorAbsolute { x: new_x, y: new_y }]
    }

    fn compute_edge_overshoot_f64(
        &self,
        edge: Edge,
        cur_x: i32,
        cur_y: i32,
        next_x: f64,
        next_y: f64,
        sdx: f64,
        sdy: f64,
    ) -> Option<u32> {
        let m = self.topology.monitor_at_or_nearest(cur_x, cur_y)?;
        let (overshoot, border_x, border_y) = match edge {
            Edge::Left if sdx < 0.0 && next_x < m.left as f64 => (
                (m.left as f64 - next_x).ceil().max(1.0) as u32,
                m.left,
                cur_y,
            ),
            Edge::Right if sdx > 0.0 && next_x >= m.right as f64 => (
                (next_x - m.right as f64 + 1.0).floor().max(1.0) as u32,
                m.right - 1,
                cur_y,
            ),
            Edge::Top if sdy < 0.0 && next_y < m.top as f64 => (
                (m.top as f64 - next_y).ceil().max(1.0) as u32,
                cur_x,
                m.top,
            ),
            Edge::Bottom if sdy > 0.0 && next_y >= m.bottom as f64 => (
                (next_y - m.bottom as f64 + 1.0).floor().max(1.0) as u32,
                cur_x,
                m.bottom - 1,
            ),
            _ => return None,
        };
        if self.topology.is_outer_edge_at(edge, border_x, border_y) {
            Some(overshoot)
        } else {
            None
        }
    }

    pub fn on_remote_mouse_delta(
        &mut self,
        peer: PeerId,
        session_epoch: u16,
        dx: i32,
        dy: i32,
        current_cursor_x: i32,
        current_cursor_y: i32,
        now: Instant,
    ) -> Vec<KvmAction> {
        let (entry_edge, entered_at) = match &mut self.state {
            KvmState::Receiving {
                peer: active_peer,
                entry_edge,
                session_epoch: active_epoch,
                entered_at,
                last_sender_activity,
            } if *active_peer == peer && *active_epoch == session_epoch => {
                *last_sender_activity = now;
                (*entry_edge, *entered_at)
            }
            // Discard stale or mismatched datagrams (critical anti-jitter guarantee after Leave).
            _ => return Vec::new(),
        };

        let debounce = Duration::from_millis(self.edge_settings.switch_debounce_ms);
        if now.saturating_duration_since(entered_at) >= debounce {
            if let Some(overshoot) =
                self.compute_edge_overshoot(entry_edge, current_cursor_x, current_cursor_y, dx, dy)
            {
                if !self.is_in_corner_deadzone(entry_edge, current_cursor_x, current_cursor_y)
                    && self.accumulate_edge_pressure(entry_edge, overshoot, now)
                {
                    let norm = self.topology.normalize_along_edge(
                        entry_edge,
                        current_cursor_x,
                        current_cursor_y,
                    );
                    return self.leave_receiving_and_park(peer, session_epoch, entry_edge, norm, true, now);
                }
            } else {
                self.edge_pressure = None;
            }
        }

        if dx == 0 && dy == 0 {
            return Vec::new();
        }
        vec![KvmAction::InjectMouseDelta { dx, dy }]
    }

    pub fn on_remote_mouse_button(
        &mut self,
        peer: PeerId,
        session_epoch: u16,
        button: MouseButton,
        pressed: bool,
        now: Instant,
    ) -> Vec<KvmAction> {
        match &mut self.state {
            KvmState::Receiving {
                peer: active_peer,
                session_epoch: active_epoch,
                last_sender_activity,
                ..
            } if *active_peer == peer && *active_epoch == session_epoch => {
                *last_sender_activity = now;
                self.injected_tracker.record_mouse_button(button, pressed);
                vec![KvmAction::InjectMouseButton { button, pressed }]
            }
            _ => Vec::new(),
        }
    }

    pub fn on_remote_mouse_wheel(
        &mut self,
        peer: PeerId,
        session_epoch: u16,
        axis: WheelAxis,
        delta: i16,
        now: Instant,
    ) -> Vec<KvmAction> {
        match &mut self.state {
            KvmState::Receiving {
                peer: active_peer,
                session_epoch: active_epoch,
                last_sender_activity,
                ..
            } if *active_peer == peer && *active_epoch == session_epoch => {
                *last_sender_activity = now;
                vec![KvmAction::InjectMouseWheel { axis, delta }]
            }
            _ => Vec::new(),
        }
    }

    pub fn on_remote_key(
        &mut self,
        peer: PeerId,
        session_epoch: u16,
        scancode: u16,
        vk_code: u16,
        flags: KeyFlags,
        pressed: bool,
        now: Instant,
    ) -> Vec<KvmAction> {
        match &mut self.state {
            KvmState::Receiving {
                peer: active_peer,
                session_epoch: active_epoch,
                last_sender_activity,
                ..
            } if *active_peer == peer && *active_epoch == session_epoch => {
                *last_sender_activity = now;
                self.injected_tracker
                    .record_key(scancode, vk_code, flags, pressed);
                vec![KvmAction::InjectKey {
                    scancode,
                    vk_code,
                    flags,
                    pressed,
                }]
            }
            _ => Vec::new(),
        }
    }

    pub fn on_remote_leave(
        &mut self,
        peer: PeerId,
        session_epoch: u16,
        exit_edge: Edge,
        normalized_pos: f32,
        now: Instant,
    ) -> Vec<KvmAction> {
        match self.state {
            KvmState::Sending {
                peer: active_peer,
                edge: sent_edge,
                exit_monitor,
                session_epoch: active_epoch,
                ..
            } if active_peer == peer && active_epoch == session_epoch => {
                self.sent_tracker.clear();
                self.state = KvmState::Local;
                self.cursor_parked = false;
                self.last_transition_at = Some(now);
                self.edge_pressure = None;

                let return_edge = self
                    .peer_to_edge
                    .get(&peer)
                    .copied()
                    .unwrap_or(sent_edge);
                let _ = exit_edge;
                let (x, y) = self.topology.map_entry_position_on(
                    return_edge,
                    normalized_pos,
                    self.edge_settings.inward_nudge_px,
                    exit_monitor,
                );
                self.last_local_cursor = (x, y);

                vec![
                    KvmAction::UnparkLocalCursor { x, y },
                    KvmAction::SetAtomicMode(InputMode::Local),
                    KvmAction::NotifyStatusChanged,
                ]
            }
            KvmState::Receiving {
                peer: active_peer,
                entry_edge,
                session_epoch: active_epoch,
                ..
            } if active_peer == peer && active_epoch == session_epoch => {
                self.leave_receiving_and_park(peer, session_epoch, entry_edge, normalized_pos, false, now)
            }
            _ => Vec::new(),
        }
    }

    pub fn on_remote_release_all(
        &mut self,
        peer: PeerId,
        session_epoch: u16,
        _reason: ReleaseReason,
        now: Instant,
    ) -> Vec<KvmAction> {
        if let KvmState::Receiving {
            peer: active_peer,
            entry_edge,
            session_epoch: active_epoch,
            ..
        } = self.state
        {
            if active_peer == peer && active_epoch == session_epoch {
                return self.leave_receiving_and_park(peer, session_epoch, entry_edge, 0.5, false, now);
            }
        }
        Vec::new()
    }

    pub fn on_peer_activity(&mut self, peer: PeerId, now: Instant) {
        match &mut self.state {
            KvmState::Sending {
                peer: active_peer,
                last_peer_activity,
                ..
            } if *active_peer == peer => {
                *last_peer_activity = now;
            }
            KvmState::Receiving {
                peer: active_peer,
                last_sender_activity,
                ..
            } if *active_peer == peer => {
                *last_sender_activity = now;
            }
            _ => {}
        }
    }

    /// Periodic watchdog check enforcing the <= 150 ms failsafe timeout on both Sending and Receiving.
    pub fn on_watchdog_tick(&mut self, now: Instant) -> Vec<KvmAction> {
        let timeout = Duration::from_millis(self.watchdog_settings.heartbeat_timeout_ms);
        match self.state {
            KvmState::Local => Vec::new(),
            KvmState::Sending {
                last_peer_activity, ..
            } => {
                if now.saturating_duration_since(last_peer_activity) > timeout {
                    self.leave_sending_to_local(ReleaseReason::HeartbeatTimeout, None, now)
                } else {
                    Vec::new()
                }
            }
            KvmState::Receiving {
                peer,
                entry_edge,
                session_epoch,
                last_sender_activity,
                ..
            } => {
                if now.saturating_duration_since(last_sender_activity) > timeout {
                    self.leave_receiving_and_park(peer, session_epoch, entry_edge, 0.5, false, now)
                } else {
                    Vec::new()
                }
            }
        }
    }

    pub fn on_peer_disconnected(&mut self, peer: PeerId, now: Instant) -> Vec<KvmAction> {
        self.connected_peers.remove(&peer);
        match self.state {
            KvmState::Sending {
                peer: active_peer,
                edge,
                exit_monitor,
                ..
            } if active_peer == peer => {
                self.sent_tracker.clear();
                self.state = KvmState::Local;
                self.cursor_parked = false;
                self.last_transition_at = Some(now);
                self.edge_pressure = None;
                let (x, y) = self.safe_inward_restore_pos(edge, exit_monitor, None);
                self.last_local_cursor = (x, y);
                vec![
                    KvmAction::UnparkLocalCursor { x, y },
                    KvmAction::SetAtomicMode(InputMode::Local),
                    KvmAction::NotifyStatusChanged,
                ]
            }
            KvmState::Receiving {
                peer: active_peer,
                entry_edge,
                session_epoch,
                ..
            } if active_peer == peer => {
                self.leave_receiving_and_park(peer, session_epoch, entry_edge, 0.5, false, now)
            }
            _ => vec![KvmAction::NotifyStatusChanged],
        }
    }

    pub fn on_power_suspend(&mut self, now: Instant) -> Vec<KvmAction> {
        match self.state {
            KvmState::Local => Vec::new(),
            KvmState::Sending { .. } => {
                self.leave_sending_to_local(ReleaseReason::PowerSuspend, None, now)
            }
            KvmState::Receiving {
                peer,
                entry_edge,
                session_epoch,
                ..
            } => self.leave_receiving_and_park(peer, session_epoch, entry_edge, 0.5, false, now),
        }
    }

    fn enter_sending(
        &mut self,
        peer: PeerId,
        edge: Edge,
        exit_monitor: Option<MonitorRect>,
        normalized_pos: f32,
        now: Instant,
    ) -> Vec<KvmAction> {
        let session_epoch = self.next_session_epoch;
        self.next_session_epoch = self.next_session_epoch.wrapping_add(1).max(1);

        self.sent_tracker.clear();
        self.state = KvmState::Sending {
            peer,
            edge,
            exit_monitor,
            session_epoch,
            entered_at: now,
            last_peer_activity: now,
        };
        self.cursor_parked = true;
        self.last_transition_at = Some(now);
        self.edge_pressure = None;

        let (park_x, park_y) = self.topology.park_position();
        vec![
            KvmAction::SetAtomicMode(InputMode::Sending),
            KvmAction::ParkLocalCursor {
                x: park_x,
                y: park_y,
            },
            KvmAction::SendControl {
                peer,
                msg: ControlMessage::Enter {
                    session_epoch,
                    entry_edge: edge.opposite(),
                    normalized_pos,
                },
            },
            KvmAction::NotifyStatusChanged,
        ]
    }

    fn safe_inward_restore_pos(
        &self,
        edge: Edge,
        exit_monitor: Option<MonitorRect>,
        return_norm: Option<f32>,
    ) -> (i32, i32) {
        let safe_inset = self.edge_settings.inward_nudge_px.max(16);
        let norm = return_norm.unwrap_or_else(|| {
            self.topology
                .normalize_along_edge(edge, self.last_local_cursor.0, self.last_local_cursor.1)
        });
        self.topology
            .map_entry_position_on(edge, norm, safe_inset, exit_monitor)
    }

    fn leave_sending_to_local(
        &mut self,
        reason: ReleaseReason,
        return_norm: Option<f32>,
        now: Instant,
    ) -> Vec<KvmAction> {
        let KvmState::Sending {
            peer,
            edge,
            exit_monitor,
            session_epoch,
            ..
        } = self.state
        else {
            return Vec::new();
        };

        self.sent_tracker.clear();
        self.state = KvmState::Local;
        self.cursor_parked = false;
        self.last_transition_at = Some(now);
        self.edge_pressure = None;

        let (x, y) = self.safe_inward_restore_pos(edge, exit_monitor, return_norm);
        self.last_local_cursor = (x, y);

        vec![
            KvmAction::UnparkLocalCursor { x, y },
            KvmAction::SetAtomicMode(InputMode::Local),
            KvmAction::SendControl {
                peer,
                msg: ControlMessage::ReleaseAll {
                    session_epoch,
                    reason,
                },
            },
            KvmAction::SendControl {
                peer,
                msg: ControlMessage::Leave {
                    session_epoch,
                    exit_edge: edge.opposite(),
                    normalized_pos: return_norm.unwrap_or(0.5),
                },
            },
            KvmAction::NotifyStatusChanged,
        ]
    }

    fn leave_receiving_and_park(
        &mut self,
        peer: PeerId,
        session_epoch: u16,
        exit_edge: Edge,
        normalized_pos: f32,
        notify_peer: bool,
        now: Instant,
    ) -> Vec<KvmAction> {
        let mut actions = self.release_injected_inputs();
        self.state = KvmState::Local;
        self.cursor_parked = true;
        self.last_transition_at = Some(now);
        self.edge_pressure = None;

        let (park_x, park_y) = self.topology.park_position();
        actions.push(KvmAction::SetAtomicMode(InputMode::Local));
        actions.push(KvmAction::ParkLocalCursor {
            x: park_x,
            y: park_y,
        });
        if notify_peer {
            actions.push(KvmAction::SendControl {
                peer,
                msg: ControlMessage::Leave {
                    session_epoch,
                    exit_edge,
                    normalized_pos,
                },
            });
        }
        actions.push(KvmAction::NotifyStatusChanged);
        actions
    }

    fn release_injected_inputs(&mut self) -> Vec<KvmAction> {
        if self.injected_tracker.is_empty() {
            return Vec::new();
        }
        let (keys, buttons) = self.injected_tracker.drain_all();
        vec![KvmAction::ReleaseLocalInputs { keys, buttons }]
    }

    fn in_debounce_window(&self, now: Instant) -> bool {
        let Some(last) = self.last_transition_at else {
            return false;
        };
        now.saturating_duration_since(last)
            < Duration::from_millis(self.edge_settings.switch_debounce_ms)
    }

    fn detect_local_edge_push(
        &self,
        cursor_x: i32,
        cursor_y: i32,
        raw_dx: i32,
        raw_dy: i32,
    ) -> Option<(Edge, PeerId, u32)> {
        for edge in Edge::ALL {
            let Some(&peer) = self.edge_to_peer.get(&edge) else {
                continue;
            };
            if !self.connected_peers.contains(&peer) {
                continue;
            }
            if let Some(overshoot) =
                self.compute_edge_overshoot(edge, cursor_x, cursor_y, raw_dx, raw_dy)
            {
                if !self.is_in_corner_deadzone(edge, cursor_x, cursor_y) {
                    return Some((edge, peer, overshoot));
                }
            }
        }
        None
    }

    /// Returns the positive outward overshoot (in pixels) if the cursor is crossing or pushing past
    /// an outer desktop boundary for `edge`. Handles both slow edge pushing and fast flicks.
    fn compute_edge_overshoot(
        &self,
        edge: Edge,
        cursor_x: i32,
        cursor_y: i32,
        dx: i32,
        dy: i32,
    ) -> Option<u32> {
        let Some(m) = self.topology.monitor_at_or_nearest(cursor_x, cursor_y) else {
            return None;
        };

        let (overshoot, border_x, border_y) = match edge {
            Edge::Left if dx < 0 => {
                let next_x = cursor_x.saturating_add(dx);
                if next_x < m.left {
                    ((m.left - next_x) as u32, m.left, cursor_y)
                } else {
                    return None;
                }
            }
            Edge::Right if dx > 0 => {
                let next_x = cursor_x.saturating_add(dx);
                if next_x >= m.right {
                    ((next_x - (m.right - 1)) as u32, m.right - 1, cursor_y)
                } else {
                    return None;
                }
            }
            Edge::Top if dy < 0 => {
                let next_y = cursor_y.saturating_add(dy);
                if next_y < m.top {
                    ((m.top - next_y) as u32, cursor_x, m.top)
                } else {
                    return None;
                }
            }
            Edge::Bottom if dy > 0 => {
                let next_y = cursor_y.saturating_add(dy);
                if next_y >= m.bottom {
                    ((next_y - (m.bottom - 1)) as u32, cursor_x, m.bottom - 1)
                } else {
                    return None;
                }
            }
            _ => return None,
        };

        if self.topology.is_outer_edge_at(edge, border_x, border_y) {
            Some(overshoot)
        } else {
            None
        }
    }

    fn is_in_corner_deadzone(&self, edge: Edge, cursor_x: i32, cursor_y: i32) -> bool {
        if !self.edge_settings.ignore_corners || self.edge_settings.corner_deadzone_px == 0 {
            return false;
        }
        let dz = self.edge_settings.corner_deadzone_px as i32;
        let (start, end) = self.topology.edge_span_for(edge, cursor_x, cursor_y);
        let coord = if edge.is_vertical_border() {
            cursor_y
        } else {
            cursor_x
        };
        coord < start.saturating_add(dz) || coord >= end.saturating_sub(dz)
    }

    fn accumulate_edge_pressure(&mut self, edge: Edge, overshoot: u32, now: Instant) -> bool {
        let threshold = if self.drag_cushion_active {
            self.edge_settings.resistance_px.max(48)
        } else {
            self.edge_settings.resistance_px
        };
        if threshold == 0 {
            self.edge_pressure = None;
            return overshoot > 0;
        }

        let decay_window = Duration::from_millis(250);
        let acc = match self.edge_pressure {
            Some(prev)
                if prev.edge == edge
                    && now.saturating_duration_since(prev.last_push_at) <= decay_window =>
            {
                prev.accumulated_px.saturating_add(overshoot)
            }
            _ => overshoot,
        };

        if acc >= threshold {
            self.edge_pressure = None;
            true
        } else {
            self.edge_pressure = Some(EdgePressure {
                edge,
                accumulated_px: acc,
                last_push_at: now,
            });
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(byte: u8) -> PeerId {
        PeerId([byte; 16])
    }

    fn make_machine() -> KvmStateMachine {
        let topo = ScreenTopology::single_monitor(1920, 1080);
        let edge = EdgeSettings {
            resistance_px: 16,
            corner_deadzone_px: 32,
            switch_debounce_ms: 80,
            ignore_corners: true,
            inward_nudge_px: 3,
        };
        let wd = WatchdogSettings {
            heartbeat_interval_ms: 30,
            heartbeat_timeout_ms: 150,
            idle_heartbeat_ms: 1000,
        };
        let mut sm = KvmStateMachine::new(topo, edge, wd);
        let now = Instant::now();
        sm.bind_peer_edge(peer(2), Edge::Right);
        sm.set_peer_connected(peer(2), true, now);
        sm
    }

    #[test]
    fn corner_deadzone_blocks_switch_near_close_button() {
        let mut sm = make_machine();
        let now = Instant::now();
        // Top-right corner (x=1919, y=10) where a maximized window's close 'X' sits.
        let actions = sm.on_local_mouse_move(1919, 10, 50, 0, now);
        assert!(actions.is_empty());
        assert_eq!(sm.state().input_mode(), InputMode::Local);
    }

    #[test]
    fn edge_resistance_and_transition_to_sending_parks_cursor() {
        let mut sm = make_machine();
        let t0 = Instant::now();

        // Push 10px (< 16px threshold): stay Local.
        let a1 = sm.on_local_mouse_move(1919, 540, 10, 0, t0);
        assert!(a1.is_empty());
        assert_eq!(sm.state().input_mode(), InputMode::Local);

        // Push 8px more (18px >= 16px): transition to Sending, park at (1919, 1079), emit Enter.
        let a2 = sm.on_local_mouse_move(1919, 540, 8, 0, t0 + Duration::from_millis(10));
        assert_eq!(sm.state().input_mode(), InputMode::Sending);
        assert!(a2.contains(&KvmAction::SetAtomicMode(InputMode::Sending)));
        assert!(a2.contains(&KvmAction::ParkLocalCursor { x: 1919, y: 1079 }));
        assert!(a2.iter().any(|a| matches!(
            a,
            KvmAction::SendControl {
                peer: p,
                msg: ControlMessage::Enter {
                    entry_edge: Edge::Left,
                    ..
                }
            } if *p == peer(2)
        )));
    }

    #[test]
    fn receiving_rejects_stale_epoch_and_exits_only_via_entry_edge() {
        let mut sm = make_machine();
        let t0 = Instant::now();

        let enter_actions = sm.on_remote_enter(peer(2), 7, Edge::Left, 0.5, t0);
        assert_eq!(sm.state().input_mode(), InputMode::Receiving);
        assert!(enter_actions.contains(&KvmAction::UnparkLocalCursor { x: 3, y: 540 }));

        // Stale epoch datagram must be ignored completely.
        let stale = sm.on_remote_mouse_delta(peer(2), 6, 15, 0, 100, 540, t0 + Duration::from_millis(5));
        assert!(stale.is_empty());

        // Press Ctrl + A while receiving.
        sm.on_remote_key(peer(2), 7, 0x1D, 0xA2, KeyFlags::NONE, true, t0 + Duration::from_millis(20));
        sm.on_remote_key(peer(2), 7, 0x1E, 0x41, KeyFlags::NONE, true, t0 + Duration::from_millis(25));
        sm.on_remote_mouse_button(peer(2), 7, MouseButton::Left, true, t0 + Duration::from_millis(30));

        // Pushing the opposite right edge while Receiving must NEVER leave or trigger another peer!
        let right_push = sm.on_remote_mouse_delta(
            peer(2),
            7,
            40,
            0,
            1919,
            540,
            t0 + Duration::from_millis(120),
        );
        assert_eq!(sm.state().input_mode(), InputMode::Receiving);
        assert!(right_push.contains(&KvmAction::InjectMouseDelta { dx: 40, dy: 0 }));

        // Pushing Left (entry_edge) within debounce window (<80ms) must NOT bounce back.
        let early_left = sm.on_remote_mouse_delta(
            peer(2),
            7,
            -30,
            0,
            0,
            540,
            t0 + Duration::from_millis(40),
        );
        assert_eq!(sm.state().input_mode(), InputMode::Receiving);
        assert!(!early_left.iter().any(|a| matches!(a, KvmAction::ParkLocalCursor { .. })));

        // Pushing Left after debounce window releases all held keys/buttons, parks cursor, sends Leave.
        let exit_actions = sm.on_remote_mouse_delta(
            peer(2),
            7,
            -25,
            0,
            0,
            540,
            t0 + Duration::from_millis(150),
        );
        assert_eq!(sm.state().input_mode(), InputMode::Local);
        assert!(sm.is_cursor_parked());
        assert!(exit_actions.contains(&KvmAction::ParkLocalCursor { x: 1919, y: 1079 }));
        let release = exit_actions.iter().find_map(|a| match a {
            KvmAction::ReleaseLocalInputs { keys, buttons } => Some((keys, buttons)),
            _ => None,
        });
        let (released_keys, released_btns) = release.expect("must release stuck keys/buttons on Leave");
        assert_eq!(released_keys.len(), 2);
        // Non-modifier 'A' released before modifier 'LCtrl'.
        assert_eq!(released_keys[0].scancode, 0x1E);
        assert_eq!(released_keys[1].scancode, 0x1D);
        assert_eq!(released_btns, &vec![MouseButton::Left]);
        assert!(exit_actions.iter().any(|a| matches!(
            a,
            KvmAction::SendControl {
                msg: ControlMessage::Leave {
                    session_epoch: 7,
                    exit_edge: Edge::Left,
                    ..
                },
                ..
            }
        )));
    }

    #[test]
    fn watchdog_releases_after_150ms_timeout() {
        let mut sm = make_machine();
        let t0 = Instant::now();

        sm.on_remote_enter(peer(2), 1, Edge::Left, 0.25, t0);
        sm.on_remote_key(peer(2), 1, 0x2A, 0xA0, KeyFlags::NONE, true, t0 + Duration::from_millis(10));

        // At +140ms since last activity: still Receiving.
        let ok = sm.on_watchdog_tick(t0 + Duration::from_millis(150));
        assert!(ok.is_empty());
        assert_eq!(sm.state().input_mode(), InputMode::Receiving);

        // At +165ms since last activity (> 150ms): failsafe triggers!
        let fired = sm.on_watchdog_tick(t0 + Duration::from_millis(175));
        assert_eq!(sm.state().input_mode(), InputMode::Local);
        assert!(fired.iter().any(|a| matches!(a, KvmAction::ReleaseLocalInputs { .. })));
        assert!(fired.contains(&KvmAction::ParkLocalCursor { x: 1919, y: 1079 }));
    }

    #[test]
    fn emergency_failsafe_releases_sending_immediately() {
        let mut sm = make_machine();
        let t0 = Instant::now();

        sm.on_hotkey_switch_to_peer(peer(2), t0);
        assert_eq!(sm.state().input_mode(), InputMode::Sending);

        let actions = sm.on_emergency_failsafe(t0 + Duration::from_millis(20));
        assert_eq!(sm.state().input_mode(), InputMode::Local);
        assert!(actions.contains(&KvmAction::SetAtomicMode(InputMode::Local)));
        assert!(actions.iter().any(|a| matches!(a, KvmAction::UnparkLocalCursor { .. })));
        assert!(actions.iter().any(|a| matches!(
            a,
            KvmAction::SendControl {
                msg: ControlMessage::ReleaseAll {
                    reason: ReleaseReason::EmergencyHotkey,
                    ..
                },
                ..
            }
        )));
    }

    #[test]
    fn parked_cursor_does_not_retrigger_edge_on_leave() {
        let mut sm = make_machine();
        let t0 = Instant::now();
        // Enter Receiving and immediately exit back to Local -> cursor is parked at (1919, 1079).
        sm.on_remote_enter(peer(2), 3, Edge::Left, 0.5, t0);
        sm.on_remote_mouse_delta(peer(2), 3, -30, 0, 0, 540, t0 + Duration::from_millis(100));
        assert!(sm.is_cursor_parked());

        // Even after debounce expires, noise at the parked corner (1919, 1079) must NOT trigger Right edge.
        let noise = sm.on_local_mouse_move(1919, 1079, 25, 0, t0 + Duration::from_millis(300));
        assert!(noise.is_empty());
        assert_eq!(sm.state().input_mode(), InputMode::Local);
    }

    #[test]
    fn receiving_force_leave_supports_bidirectional_drag_drop() {
        let mut sm = make_machine();
        let t0 = Instant::now();
        sm.on_remote_enter(peer(2), 9, Edge::Left, 0.4, t0);
        sm.on_remote_mouse_button(peer(2), 9, MouseButton::Left, true, t0 + Duration::from_millis(5));

        let actions = sm.force_leave_receiving(0.4, t0 + Duration::from_millis(30));
        assert_eq!(sm.state().input_mode(), InputMode::Local);
        assert!(sm.is_cursor_parked());
        assert!(actions.iter().any(|a| matches!(
            a,
            KvmAction::ReleaseLocalInputs { buttons, .. } if buttons == &vec![MouseButton::Left]
        )));
        assert!(actions.iter().any(|a| matches!(
            a,
            KvmAction::SendControl {
                peer: p,
                msg: ControlMessage::Leave {
                    session_epoch: 9,
                    exit_edge: Edge::Left,
                    ..
                }
            } if *p == peer(2)
        )));
    }

    #[test]
    fn stacked_dual_monitor_returns_to_same_exit_monitor() {
        let topo = ScreenTopology {
            virtual_left: 0,
            virtual_top: -1080,
            virtual_right: 1920,
            virtual_bottom: 1080,
            monitors: vec![
                MonitorRect {
                    left: 0,
                    top: -1080,
                    right: 1920,
                    bottom: 0,
                    dpi_x: 96,
                    dpi_y: 96,
                    is_primary: false,
                },
                MonitorRect {
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 1080,
                    dpi_x: 96,
                    dpi_y: 96,
                    is_primary: true,
                },
            ],
        };
        let mut sm = KvmStateMachine::new(topo, EdgeSettings::default(), WatchdogSettings::default());
        let t0 = Instant::now();
        sm.bind_peer_edge(peer(2), Edge::Left);
        sm.set_peer_connected(peer(2), true, t0);

        // Exit from the BOTTOM primary monitor (y = 540) to the Left.
        let _ = sm.on_local_mouse_move(0, 540, -25, 0, t0);
        assert_eq!(sm.state().input_mode(), InputMode::Sending);

        // Returning from peer must land back on the BOTTOM monitor (y ~ 540, NOT top monitor -540)
        // and nudged safely inward (x >= 8).
        let ret = sm.on_remote_leave(peer(2), 1, Edge::Right, 0.5, t0 + Duration::from_millis(200));
        let unpark = ret.iter().find_map(|a| match a {
            KvmAction::UnparkLocalCursor { x, y } => Some((*x, *y)),
            _ => None,
        });
        let (rx, ry) = unpark.expect("must unpark cursor on return");
        assert!(rx >= 8, "return x should be nudged inward, got {rx}");
        assert!((ry - 540).abs() <= 2, "must return to bottom monitor y~540, got {ry}");
    }

    #[test]
    fn smooth_subpixel_remote_cursor_preserves_fractional_motion() {
        let mut sm = make_machine();
        let t0 = Instant::now();
        sm.on_remote_enter(peer(2), 5, Edge::Left, 0.5, t0);

        // Starts at center of pixel x=3 (3.5). Two +0.4px steps reach 4.3 (pixel 4);
        // third +0.4px reaches 4.7 (still pixel 4 -> no-op); fourth reaches 5.1 (pixel 5).
        let a1 = sm.on_remote_mouse_delta_smooth(peer(2), 5, 1, 0, 0.4, t0 + Duration::from_millis(5));
        let a2 = sm.on_remote_mouse_delta_smooth(peer(2), 5, 1, 0, 0.4, t0 + Duration::from_millis(10));
        let a3 = sm.on_remote_mouse_delta_smooth(peer(2), 5, 1, 0, 0.4, t0 + Duration::from_millis(15));
        let a4 = sm.on_remote_mouse_delta_smooth(peer(2), 5, 1, 0, 0.4, t0 + Duration::from_millis(20));
        assert!(a1.is_empty(), "3.5 + 0.4 = 3.9 stays in pixel 3");
        assert!(matches!(a2.as_slice(), [KvmAction::MoveCursorAbsolute { x: 4, .. }]));
        assert!(a3.is_empty(), "4.3 + 0.4 = 4.7 stays in pixel 4");
        assert!(matches!(a4.as_slice(), [KvmAction::MoveCursorAbsolute { x: 5, .. }]));
    }

    #[test]
    fn smooth_remote_cursor_crosses_stacked_monitor_seam_subpixel() {
        let topo = ScreenTopology {
            virtual_left: 0,
            virtual_top: -1080,
            virtual_right: 1920,
            virtual_bottom: 1080,
            monitors: vec![
                MonitorRect { left: 0, top: -1080, right: 1920, bottom: 0, dpi_x: 96, dpi_y: 96, is_primary: false },
                MonitorRect { left: 0, top: 0, right: 1920, bottom: 1080, dpi_x: 96, dpi_y: 96, is_primary: true },
            ],
        };
        let mut sm = KvmStateMachine::new(topo, EdgeSettings::default(), WatchdogSettings::default());
        let t0 = Instant::now();
        // Enter near top of primary monitor (y = 0) and crawl upward at 0.4 px per tick.
        sm.on_remote_enter(peer(2), 1, Edge::Left, 0.0, t0);
        let mut crossed_into_top_monitor = false;
        for step in 1..=10 {
            let actions = sm.on_remote_mouse_delta_smooth(
                peer(2),
                1,
                0,
                -1,
                0.4,
                t0 + Duration::from_millis(step * 4),
            );
            if actions.iter().any(|a| matches!(a, KvmAction::MoveCursorAbsolute { y, .. } if *y < 0)) {
                crossed_into_top_monitor = true;
                break;
            }
        }
        assert!(crossed_into_top_monitor, "sub-pixel move must cross seamlessly into top monitor (y < 0)");
    }

    #[test]
    fn unpark_always_precedes_local_mode_unlock() {
        let assert_order = |actions: &[KvmAction], label: &str| {
            let unpark_idx = actions
                .iter()
                .position(|a| matches!(a, KvmAction::UnparkLocalCursor { .. }))
                .unwrap_or_else(|| panic!("{label}: missing UnparkLocalCursor"));
            let unlock_idx = actions
                .iter()
                .position(|a| matches!(a, KvmAction::SetAtomicMode(InputMode::Local)))
                .unwrap_or_else(|| panic!("{label}: missing SetAtomicMode(Local)"));
            assert!(
                unpark_idx < unlock_idx,
                "{label}: UnparkLocalCursor ({unpark_idx}) must run before SetAtomicMode(Local) ({unlock_idx})"
            );
        };

        let t0 = Instant::now();
        // 1) Normal Leave return
        let mut sm = make_machine();
        sm.bind_peer_edge(peer(2), Edge::Left);
        sm.set_peer_connected(peer(2), true, t0);
        let _ = sm.on_local_mouse_move(0, 540, -25, 0, t0);
        let ret = sm.on_remote_leave(peer(2), 1, Edge::Right, 0.5, t0 + Duration::from_millis(200));
        assert_order(&ret, "on_remote_leave");

        // 2) Emergency failsafe
        let _ = sm.on_local_mouse_move(0, 540, -25, 0, t0 + Duration::from_millis(400));
        let fail = sm.on_emergency_failsafe(t0 + Duration::from_millis(500));
        assert_order(&fail, "on_emergency_failsafe");

        // 3) Peer disconnected
        let _ = sm.on_local_mouse_move(0, 540, -25, 0, t0 + Duration::from_millis(700));
        let disc = sm.on_peer_disconnected(peer(2), t0 + Duration::from_millis(800));
        assert_order(&disc, "on_peer_disconnected");
    }
}
