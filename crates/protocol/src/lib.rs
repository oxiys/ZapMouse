use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use std::str::FromStr;
use thiserror::Error;

pub const PROTOCOL_VERSION: u16 = 1;
pub const DEFAULT_QUIC_PORT: u16 = 24800;
pub const DEFAULT_DISCOVERY_PORT: u16 = 24801;
pub const DISCOVERY_MAGIC: [u8; 4] = *b"ZPM1";
pub const MAX_CONTROL_FRAME_BYTES: usize = 64 * 1024;
pub const MAX_DATAGRAM_BYTES: usize = 1200;
pub const MAX_CLIPBOARD_FRAME_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("serialization error: {0}")]
    Codec(#[from] postcard::Error),
    #[error("payload exceeds maximum size ({size} > {max})")]
    FrameTooLarge { size: usize, max: usize },
    #[error("invalid hex encoding: {0}")]
    InvalidHex(#[from] hex::FromHexError),
    #[error("invalid length: expected {expected} bytes, got {actual}")]
    InvalidLength { expected: usize, actual: usize },
    #[error("unknown stream kind byte: {0}")]
    UnknownStreamKind(u8),
    #[error("invalid discovery beacon magic")]
    InvalidBeaconMagic,
    #[error("unexpected EOF while reading framed message")]
    UnexpectedEof,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PeerId(pub [u8; 16]);

impl PeerId {
    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    pub fn short_hex(&self) -> String {
        hex::encode(&self.0[..4])
    }
}

impl fmt::Display for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl fmt::Debug for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PeerId({})", self.short_hex())
    }
}

impl FromStr for PeerId {
    type Err = ProtocolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bytes = hex::decode(s.trim())?;
        if bytes.len() != 16 {
            return Err(ProtocolError::InvalidLength {
                expected: 16,
                actual: bytes.len(),
            });
        }
        let mut arr = [0u8; 16];
        arr.copy_from_slice(&bytes);
        Ok(Self(arr))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CertFingerprint(pub [u8; 32]);

impl CertFingerprint {
    pub fn from_der(der: &[u8]) -> Self {
        let hash = Sha256::digest(der);
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&hash);
        Self(arr)
    }

    pub fn prefix8(&self) -> [u8; 8] {
        let mut out = [0u8; 8];
        out.copy_from_slice(&self.0[..8]);
        out
    }

    pub fn short_display(&self) -> String {
        let h = hex::encode(&self.0[..8]);
        format!("{}:{}:{}:{}", &h[0..4], &h[4..8], &h[8..12], &h[12..16])
    }
}

impl fmt::Display for CertFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl fmt::Debug for CertFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CertFingerprint({})", self.short_display())
    }
}

impl FromStr for CertFingerprint {
    type Err = ProtocolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let cleaned: String = s.chars().filter(|c| *c != ':' && !c.is_whitespace()).collect();
        let bytes = hex::decode(cleaned)?;
        if bytes.len() != 32 {
            return Err(ProtocolError::InvalidLength {
                expected: 32,
                actual: bytes.len(),
            });
        }
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&bytes);
        Ok(Self(arr))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    pub const ALL: [Edge; 4] = [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom];

    pub const fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Top,
        }
    }

    /// True if crossing this edge happens horizontally (Left / Right), so Y is mapped proportionally.
    pub const fn is_vertical_border(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }

    pub const fn label_it(self) -> &'static str {
        match self {
            Self::Left => "Sinistra",
            Self::Right => "Destra",
            Self::Top => "Sopra",
            Self::Bottom => "Sotto",
        }
    }
}

impl fmt::Display for Edge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Left => f.write_str("left"),
            Self::Right => f.write_str("right"),
            Self::Top => f.write_str("top"),
            Self::Bottom => f.write_str("bottom"),
        }
    }
}

impl FromStr for Edge {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "left" | "sinistra" => Ok(Self::Left),
            "right" | "destra" => Ok(Self::Right),
            "top" | "sopra" => Ok(Self::Top),
            "bottom" | "sotto" => Ok(Self::Bottom),
            other => Err(format!("invalid edge: {other}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub dpi_x: u32,
    pub dpi_y: u32,
    pub is_primary: bool,
}

impl MonitorRect {
    pub const fn width(&self) -> i32 {
        self.right - self.left
    }

    pub const fn height(&self) -> i32 {
        self.bottom - self.top
    }

    pub const fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenTopology {
    pub virtual_left: i32,
    pub virtual_top: i32,
    pub virtual_right: i32,
    pub virtual_bottom: i32,
    pub monitors: Vec<MonitorRect>,
}

impl ScreenTopology {
    pub fn single_monitor(width: i32, height: i32) -> Self {
        Self {
            virtual_left: 0,
            virtual_top: 0,
            virtual_right: width,
            virtual_bottom: height,
            monitors: vec![MonitorRect {
                left: 0,
                top: 0,
                right: width,
                bottom: height,
                dpi_x: 96,
                dpi_y: 96,
                is_primary: true,
            }],
        }
    }

    /// Computes a safe off-screen-feeling parking coordinate at the extreme bottom-right pixel.
    /// Prefers `(virtual_right - 1, virtual_bottom - 1)` when inside a monitor, otherwise selects
    /// the bottom-right pixel of the rightmost (tie-break bottommost) physical monitor so
    /// L-shaped multi-monitor desktops never snap the cursor onto an unintended corner.
    pub fn park_position(&self) -> (i32, i32) {
        let candidate = (self.virtual_right.saturating_sub(1), self.virtual_bottom.saturating_sub(1));
        if self.monitors.iter().any(|m| m.contains(candidate.0, candidate.1)) {
            return candidate;
        }
        if let Some(m) = self
            .monitors
            .iter()
            .max_by_key(|m| (m.right, m.bottom))
        {
            return (m.right.saturating_sub(1), m.bottom.saturating_sub(1));
        }
        candidate
    }

    pub fn center_position(&self) -> (i32, i32) {
        if let Some(primary) = self.monitors.iter().find(|m| m.is_primary) {
            return (
                primary.left + primary.width() / 2,
                primary.top + primary.height() / 2,
            );
        }
        (
            self.virtual_left + (self.virtual_right - self.virtual_left) / 2,
            self.virtual_top + (self.virtual_bottom - self.virtual_top) / 2,
        )
    }

    /// Returns the monitor containing `(x, y)`, or the nearest monitor by clamped distance.
    pub fn monitor_at_or_nearest(&self, x: i32, y: i32) -> Option<MonitorRect> {
        if let Some(m) = self.monitors.iter().find(|m| m.contains(x, y)) {
            return Some(*m);
        }
        self.monitors
            .iter()
            .min_by_key(|m| {
                let cx = x.clamp(m.left, m.right.saturating_sub(1));
                let cy = y.clamp(m.top, m.bottom.saturating_sub(1));
                let dx = (x - cx) as i64;
                let dy = (y - cy) as i64;
                dx * dx + dy * dy
            })
            .copied()
    }

    /// Checks whether a monitor edge is an outer edge of the local desktop (no other local monitor
    /// touches that side at the current orthogonal coordinate).
    pub fn is_outer_edge_at(&self, edge: Edge, x: i32, y: i32) -> bool {
        let Some(m) = self.monitor_at_or_nearest(x, y) else {
            return match edge {
                Edge::Left => x <= self.virtual_left,
                Edge::Right => x >= self.virtual_right.saturating_sub(1),
                Edge::Top => y <= self.virtual_top,
                Edge::Bottom => y >= self.virtual_bottom.saturating_sub(1),
            };
        };

        let at_monitor_border = match edge {
            Edge::Left => x <= m.left,
            Edge::Right => x >= m.right.saturating_sub(1),
            Edge::Top => y <= m.top,
            Edge::Bottom => y >= m.bottom.saturating_sub(1),
        };
        if !at_monitor_border {
            return false;
        }

        // Probe 1 pixel past the monitor boundary: if another local monitor contains that pixel,
        // it is an internal multi-monitor seam rather than an external peer boundary.
        let (probe_x, probe_y) = match edge {
            Edge::Left => (m.left.saturating_sub(1), y),
            Edge::Right => (m.right, y),
            Edge::Top => (x, m.top.saturating_sub(1)),
            Edge::Bottom => (x, m.bottom),
        };
        !self.monitors.iter().any(|other| other.contains(probe_x, probe_y))
    }

    /// Returns the orthogonal coordinate span `[start, end)` along the outer edge segment containing `(x, y)`.
    pub fn edge_span_for(&self, edge: Edge, x: i32, y: i32) -> (i32, i32) {
        if let Some(m) = self.monitor_at_or_nearest(x, y) {
            if edge.is_vertical_border() {
                return (m.top, m.bottom);
            } else {
                return (m.left, m.right);
            }
        }
        if edge.is_vertical_border() {
            (self.virtual_top, self.virtual_bottom)
        } else {
            (self.virtual_left, self.virtual_right)
        }
    }

    /// Computes normalized `[0.0, 1.0]` position along `edge` for `(x, y)` (DPI/resolution agnostic).
    pub fn normalize_along_edge(&self, edge: Edge, x: i32, y: i32) -> f32 {
        let (start, end) = self.edge_span_for(edge, x, y);
        let span = (end - start).max(1) as f32;
        let coord = if edge.is_vertical_border() { y } else { x };
        ((coord - start) as f32 / span).clamp(0.0, 1.0)
    }

    /// Maps a normalized `[0.0, 1.0]` position onto an entry coordinate along `entry_edge` of a
    /// specific monitor rectangle (or the outermost monitor when `preferred_monitor` is `None`),
    /// nudged inward by `inward_px` pixels so returning never re-triggers the border immediately.
    pub fn map_entry_position_on(
        &self,
        entry_edge: Edge,
        normalized_pos: f32,
        inward_px: i32,
        preferred_monitor: Option<MonitorRect>,
    ) -> (i32, i32) {
        let norm = normalized_pos.clamp(0.0, 1.0);
        let target_monitor = preferred_monitor.or_else(|| {
            match entry_edge {
                Edge::Left => self.monitors.iter().min_by_key(|m| (m.left, !m.is_primary)),
                Edge::Right => self.monitors.iter().max_by_key(|m| (m.right, m.is_primary)),
                Edge::Top => self.monitors.iter().min_by_key(|m| (m.top, !m.is_primary)),
                Edge::Bottom => self.monitors.iter().max_by_key(|m| (m.bottom, m.is_primary)),
            }
            .copied()
        });

        let (left, top, right, bottom) = if let Some(m) = target_monitor {
            (m.left, m.top, m.right, m.bottom)
        } else {
            (
                self.virtual_left,
                self.virtual_top,
                self.virtual_right,
                self.virtual_bottom,
            )
        };

        let inset = inward_px.max(0);
        match entry_edge {
            Edge::Left => {
                let x = (left + inset).min(right.saturating_sub(1));
                let y = top + ((bottom - top).saturating_sub(1) as f32 * norm).round() as i32;
                (x, y.clamp(top, bottom.saturating_sub(1)))
            }
            Edge::Right => {
                let x = (right.saturating_sub(1) - inset).max(left);
                let y = top + ((bottom - top).saturating_sub(1) as f32 * norm).round() as i32;
                (x, y.clamp(top, bottom.saturating_sub(1)))
            }
            Edge::Top => {
                let x = left + ((right - left).saturating_sub(1) as f32 * norm).round() as i32;
                let y = (top + inset).min(bottom.saturating_sub(1));
                (x.clamp(left, right.saturating_sub(1)), y)
            }
            Edge::Bottom => {
                let x = left + ((right - left).saturating_sub(1) as f32 * norm).round() as i32;
                let y = (bottom.saturating_sub(1) - inset).max(top);
                (x.clamp(left, right.saturating_sub(1)), y)
            }
        }
    }

    pub fn map_entry_position(&self, entry_edge: Edge, normalized_pos: f32, inward_px: i32) -> (i32, i32) {
        self.map_entry_position_on(entry_edge, normalized_pos, inward_px, None)
    }

    /// Converts a virtual desktop pixel coordinate `(px, py)` into the `[0..=65535]` normalized
    /// coordinate space expected by Win32 `SendInput(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK)`.
    pub fn pixel_to_virtual_absolute(&self, px: i32, py: i32) -> (i32, i32) {
        let max_x = self.virtual_right.saturating_sub(1);
        let max_y = self.virtual_bottom.saturating_sub(1);
        let cx = px.clamp(self.virtual_left, max_x);
        let cy = py.clamp(self.virtual_top, max_y);
        let vw = (self.virtual_right - self.virtual_left).max(2) as f64;
        let vh = (self.virtual_bottom - self.virtual_top).max(2) as f64;

        let ax = if cx <= self.virtual_left {
            0
        } else if cx >= max_x {
            65535
        } else {
            (((cx - self.virtual_left) as f64 + 0.5) * 65536.0 / vw)
                .floor()
                .clamp(0.0, 65535.0) as i32
        };
        let ay = if cy <= self.virtual_top {
            0
        } else if cy >= max_y {
            65535
        } else {
            (((cy - self.virtual_top) as f64 + 0.5) * 65536.0 / vh)
                .floor()
                .clamp(0.0, 65535.0) as i32
        };
        (ax, ay)
    }

    /// Clamps continuous pixel coordinates `(x, y)` onto the valid union of local monitor rects
    /// `[m.left, m.right) x [m.top, m.bottom)`, allowing seamless sub-pixel crossings across internal
    /// multi-monitor seams while preventing drift into L-shaped dead zones.
    pub fn clamp_to_monitors(&self, x: f64, y: f64) -> (f64, f64) {
        let fx = x.floor() as i32;
        let fy = y.floor() as i32;
        if self.monitors.iter().any(|m| m.contains(fx, fy)) {
            return (x, y);
        }
        const EPS: f64 = 1e-4;
        if let Some(m) = self.monitor_at_or_nearest(fx, fy) {
            return (
                x.clamp(m.left as f64, m.right as f64 - EPS),
                y.clamp(m.top as f64, m.bottom as f64 - EPS),
            );
        }
        (
            x.clamp(self.virtual_left as f64, self.virtual_right as f64 - EPS),
            y.clamp(self.virtual_top as f64, self.virtual_bottom as f64 - EPS),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

impl MouseButton {
    pub const ALL: [MouseButton; 5] = [
        MouseButton::Left,
        MouseButton::Right,
        MouseButton::Middle,
        MouseButton::X1,
        MouseButton::X2,
    ];

    pub const fn bit(self) -> u8 {
        match self {
            Self::Left => 1 << 0,
            Self::Right => 1 << 1,
            Self::Middle => 1 << 2,
            Self::X1 => 1 << 3,
            Self::X2 => 1 << 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WheelAxis {
    Vertical,
    Horizontal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct KeyFlags(pub u8);

impl KeyFlags {
    pub const NONE: Self = Self(0);
    pub const EXTENDED_E0: Self = Self(1 << 0);
    pub const EXTENDED_E1_PAUSE: Self = Self(1 << 1);
    pub const ALT_DOWN: Self = Self(1 << 2);

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn is_extended_e0(self) -> bool {
        self.contains(Self::EXTENDED_E0)
    }

    pub const fn is_pause_e1(self) -> bool {
        self.contains(Self::EXTENDED_E1_PAUSE)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReleaseReason {
    Leave,
    EmergencyHotkey,
    HeartbeatTimeout,
    Disconnected,
    PowerSuspend,
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum StreamKind {
    Control = 0,
    Clipboard = 1,
    FileTransfer = 2,
}

impl TryFrom<u8> for StreamKind {
    type Error = ProtocolError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Control),
            1 => Ok(Self::Clipboard),
            2 => Ok(Self::FileTransfer),
            other => Err(ProtocolError::UnknownStreamKind(other)),
        }
    }
}

/// High-frequency unreliable QUIC datagram messages (zero head-of-line blocking).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DatagramPacket {
    MouseMoveDelta {
        session_epoch: u16,
        seq: u32,
        dx: i32,
        dy: i32,
    },
    Ping {
        seq: u32,
        sent_at_us: u64,
    },
    Pong {
        seq: u32,
        echo_sent_at_us: u64,
    },
}

/// Phase-2 ready quick control commands carried over reliable Stream 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QuickControlCommand {
    LockScreen,
    Sleep,
    MediaKey { vk_code: u16 },
}

/// Reliable ordered messages on QUIC Stream 0 (highest stream priority).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ControlMessage {
    Hello {
        protocol_version: u16,
        node_id: PeerId,
        hostname: String,
        topology: ScreenTopology,
    },
    HelloAck {
        protocol_version: u16,
        node_id: PeerId,
        hostname: String,
        topology: ScreenTopology,
        trusted: bool,
        pairing_required: bool,
    },
    PairChallenge {
        nonce: [u8; 32],
    },
    PairVerify {
        nonce: [u8; 32],
        proof: [u8; 32],
    },
    PairResult {
        accepted: bool,
        proof: Option<[u8; 32]>,
        reason: Option<String>,
    },
    TopologyUpdate {
        topology: ScreenTopology,
    },
    Enter {
        session_epoch: u16,
        entry_edge: Edge,
        normalized_pos: f32,
    },
    EnterAck {
        session_epoch: u16,
    },
    Leave {
        session_epoch: u16,
        exit_edge: Edge,
        normalized_pos: f32,
    },
    ReleaseAll {
        session_epoch: u16,
        reason: ReleaseReason,
    },
    KeyEvent {
        session_epoch: u16,
        scancode: u16,
        vk_code: u16,
        flags: KeyFlags,
        pressed: bool,
    },
    MouseButtonEvent {
        session_epoch: u16,
        button: MouseButton,
        pressed: bool,
    },
    MouseWheelEvent {
        session_epoch: u16,
        axis: WheelAxis,
        delta: i16,
    },
    Heartbeat {
        seq: u32,
        sent_at_us: u64,
    },
    HeartbeatAck {
        seq: u32,
        echo_sent_at_us: u64,
    },
    QuickControl(QuickControlCommand),
}

/// LAN auto-discovery UDP broadcast beacon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryBeacon {
    pub magic: [u8; 4],
    pub protocol_version: u16,
    pub node_id: PeerId,
    pub hostname: String,
    pub quic_port: u16,
    pub cert_fp_prefix: [u8; 8],
    pub pairing_open: bool,
}

impl DiscoveryBeacon {
    pub fn encode(&self) -> Result<Vec<u8>, ProtocolError> {
        let bytes = postcard::to_stdvec(self)?;
        if bytes.len() > MAX_DATAGRAM_BYTES {
            return Err(ProtocolError::FrameTooLarge {
                size: bytes.len(),
                max: MAX_DATAGRAM_BYTES,
            });
        }
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let beacon: Self = postcard::from_bytes(bytes)?;
        if beacon.magic != DISCOVERY_MAGIC {
            return Err(ProtocolError::InvalidBeaconMagic);
        }
        Ok(beacon)
    }
}

/// Clipboard payload synchronized over QUIC Stream 1 (medium priority).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardBundle {
    pub seq: u64,
    pub origin_peer: PeerId,
    pub content_hash: [u8; 32],
    pub utf8_text: Option<String>,
    pub html_format: Option<Vec<u8>>,
    pub png_image: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardMessage {
    Bundle(ClipboardBundle),
}

/// File transfer metadata for QUIC Stream 2+ (lowest priority, zero mouse lag).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferMode {
    ClipboardDrop,
    EdgeDragDrop,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntryMeta {
    pub relative_path: String,
    pub size_bytes: u64,
    pub is_dir: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferMessage {
    Header {
        transfer_id: u64,
        mode: TransferMode,
        total_bytes: u64,
        entries: Vec<FileEntryMeta>,
    },
    Chunk {
        transfer_id: u64,
        entry_index: u32,
        offset: u64,
        data: Vec<u8>,
    },
    Complete {
        transfer_id: u64,
        sha256: [u8; 32],
    },
    Cancel {
        transfer_id: u64,
        reason: String,
    },
}

pub fn encode_datagram(packet: &DatagramPacket) -> Result<Vec<u8>, ProtocolError> {
    let bytes = postcard::to_stdvec(packet)?;
    if bytes.len() > MAX_DATAGRAM_BYTES {
        return Err(ProtocolError::FrameTooLarge {
            size: bytes.len(),
            max: MAX_DATAGRAM_BYTES,
        });
    }
    Ok(bytes)
}

/// Zero-allocation stack serializer for high-frequency 1000Hz+ mouse datagrams.
pub fn encode_datagram_into<'a>(
    packet: &DatagramPacket,
    buf: &'a mut [u8],
) -> Result<&'a [u8], ProtocolError> {
    Ok(postcard::to_slice(packet, buf)?)
}

pub fn decode_datagram(bytes: &[u8]) -> Result<DatagramPacket, ProtocolError> {
    if bytes.len() > MAX_DATAGRAM_BYTES {
        return Err(ProtocolError::FrameTooLarge {
            size: bytes.len(),
            max: MAX_DATAGRAM_BYTES,
        });
    }
    Ok(postcard::from_bytes(bytes)?)
}

pub fn encode_framed<T: Serialize>(msg: &T, max_size: usize) -> Result<Vec<u8>, ProtocolError> {
    let payload = postcard::to_stdvec(msg)?;
    if payload.len() > max_size {
        return Err(ProtocolError::FrameTooLarge {
            size: payload.len(),
            max: max_size,
        });
    }
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

pub fn decode_payload<T: for<'de> Deserialize<'de>>(
    payload: &[u8],
    max_size: usize,
) -> Result<T, ProtocolError> {
    if payload.len() > max_size {
        return Err(ProtocolError::FrameTooLarge {
            size: payload.len(),
            max: max_size,
        });
    }
    Ok(postcard::from_bytes(payload)?)
}

/// Computes a MITM-resistant pairing proof binding the one-time 6-digit PIN, both mTLS
/// certificate fingerprints, both nonces, and the prover's role (`b"client"` or `b"server"`).
pub fn compute_pairing_proof(
    pin: &str,
    client_fp: &CertFingerprint,
    server_fp: &CertFingerprint,
    client_nonce: &[u8; 32],
    server_nonce: &[u8; 32],
    role_tag: &[u8],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"zapmouse-pair-v1:");
    hasher.update(role_tag);
    hasher.update(b":");
    hasher.update(pin.trim().as_bytes());
    hasher.update(client_fp.0);
    hasher.update(server_fp.0);
    hasher.update(client_nonce);
    hasher.update(server_nonce);
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn datagram_roundtrip_is_compact() {
        let pkt = DatagramPacket::MouseMoveDelta {
            session_epoch: 42,
            seq: 100_000,
            dx: -12,
            dy: 7,
        };
        let encoded = encode_datagram(&pkt).expect("encode datagram");
        assert!(encoded.len() <= 16, "datagram should be compact, got {} bytes", encoded.len());
        let decoded = decode_datagram(&encoded).expect("decode datagram");
        assert_eq!(pkt, decoded);
    }

    #[test]
    fn control_message_framed_roundtrip() {
        let msg = ControlMessage::KeyEvent {
            session_epoch: 3,
            scancode: 0x1D,
            vk_code: 0xA3,
            flags: KeyFlags::EXTENDED_E0,
            pressed: true,
        };
        let framed = encode_framed(&msg, MAX_CONTROL_FRAME_BYTES).expect("encode framed");
        let len = u32::from_le_bytes(framed[..4].try_into().unwrap()) as usize;
        assert_eq!(len, framed.len() - 4);
        let decoded: ControlMessage =
            decode_payload(&framed[4..], MAX_CONTROL_FRAME_BYTES).expect("decode payload");
        assert_eq!(msg, decoded);
    }

    #[test]
    fn pairing_proof_binds_pin_certs_and_role() {
        let c_fp = CertFingerprint::from_der(b"client-cert");
        let s_fp = CertFingerprint::from_der(b"server-cert");
        let cn = [1u8; 32];
        let sn = [2u8; 32];

        let p1 = compute_pairing_proof("123456", &c_fp, &s_fp, &cn, &sn, b"client");
        let p2 = compute_pairing_proof("123456", &c_fp, &s_fp, &cn, &sn, b"client");
        let p_wrong_pin = compute_pairing_proof("654321", &c_fp, &s_fp, &cn, &sn, b"client");
        let p_server = compute_pairing_proof("123456", &c_fp, &s_fp, &cn, &sn, b"server");

        assert_eq!(p1, p2);
        assert_ne!(p1, p_wrong_pin);
        assert_ne!(p1, p_server);
    }

    #[test]
    fn multi_monitor_l_shaped_park_and_outer_edge() {
        let topo = ScreenTopology {
            virtual_left: 0,
            virtual_top: 0,
            virtual_right: 3200,
            virtual_bottom: 1080,
            monitors: vec![
                MonitorRect {
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 1080,
                    dpi_x: 96,
                    dpi_y: 96,
                    is_primary: true,
                },
                MonitorRect {
                    left: 1920,
                    top: 0,
                    right: 3200,
                    bottom: 720,
                    dpi_x: 120,
                    dpi_y: 120,
                    is_primary: false,
                },
            ],
        };

        // (3199, 1079) is in dead space below Monitor 2; park_position falls back to Monitor 2 bottom-right.
        assert_eq!(topo.park_position(), (3199, 719));
        // Seam between Monitor 1 (right=1920) and Monitor 2 (left=1920) at y=500 is NOT an outer edge.
        assert!(!topo.is_outer_edge_at(Edge::Right, 1919, 500));
        // Below Monitor 2 (y=900), Monitor 1's right border IS an outer edge.
        assert!(topo.is_outer_edge_at(Edge::Right, 1919, 900));
        // Monitor 2's right border IS an outer edge.
        assert!(topo.is_outer_edge_at(Edge::Right, 3199, 360));
    }

    #[test]
    fn proportional_mapping_across_different_resolutions() {
        let topo_1080 = ScreenTopology::single_monitor(1920, 1080);
        let topo_1440 = ScreenTopology::single_monitor(2560, 1440);

        let norm = topo_1080.normalize_along_edge(Edge::Right, 1919, 540);
        assert!((norm - 0.5).abs() < 0.01);
        let (x, y) = topo_1440.map_entry_position(Edge::Left, norm, 2);
        assert_eq!(x, 2);
        assert!((y - 720).abs() <= 1);
    }

    #[test]
    fn virtual_absolute_mapping_handles_negative_stacked_bounds() {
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
        assert_eq!(topo.pixel_to_virtual_absolute(0, -1080), (0, 0));
        assert_eq!(topo.pixel_to_virtual_absolute(1919, 1079), (65535, 65535));
        let (_, mid_y) = topo.pixel_to_virtual_absolute(960, 0);
        assert!((mid_y - 32783).abs() <= 20, "seam y=0 maps to vertical midpoint, got {mid_y}");
    }
}
