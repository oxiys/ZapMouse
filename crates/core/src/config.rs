use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;
use zapmouse_protocol::{
    CertFingerprint, DEFAULT_DISCOVERY_PORT, DEFAULT_QUIC_PORT, Edge, PeerId,
};

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("unable to determine application data directory")]
    NoAppDataDir,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("TOML parse error: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("TOML serialize error: {0}")]
    Serialize(#[from] toml::ser::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EdgeSettings {
    /// Outward mouse push in pixels required at the border before switching PCs.
    #[serde(default = "default_resistance_px")]
    pub resistance_px: u32,
    /// Corner exclusion zone in pixels (prevents accidental switch when clicking window close X or Start).
    #[serde(default = "default_corner_deadzone_px")]
    pub corner_deadzone_px: u32,
    /// Post-transition cooldown in milliseconds to prevent bounce-back loops.
    #[serde(default = "default_switch_debounce_ms")]
    pub switch_debounce_ms: u64,
    /// Enable/disable corner deadzone protection.
    #[serde(default = "default_true")]
    pub ignore_corners: bool,
    /// Pixels to nudge the cursor inward when entering a PC so it does not sit on the border pixel.
    #[serde(default = "default_inward_nudge_px")]
    pub inward_nudge_px: i32,
}

impl Default for EdgeSettings {
    fn default() -> Self {
        Self {
            resistance_px: default_resistance_px(),
            corner_deadzone_px: default_corner_deadzone_px(),
            switch_debounce_ms: default_switch_debounce_ms(),
            ignore_corners: true,
            inward_nudge_px: default_inward_nudge_px(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchdogSettings {
    /// Active session ping interval in milliseconds.
    #[serde(default = "default_heartbeat_interval_ms")]
    pub heartbeat_interval_ms: u64,
    /// Maximum tolerated silence during Sending/Receiving before failsafe release.
    /// Defaults to 750 ms so Wi-Fi background scans (~150-300 ms) on laptops never trigger false kicks.
    #[serde(default = "default_heartbeat_timeout_ms")]
    pub heartbeat_timeout_ms: u64,
    /// Idle keepalive ping interval in milliseconds while Local.
    #[serde(default = "default_idle_heartbeat_ms")]
    pub idle_heartbeat_ms: u64,
}

impl Default for WatchdogSettings {
    fn default() -> Self {
        Self {
            heartbeat_interval_ms: default_heartbeat_interval_ms(),
            heartbeat_timeout_ms: default_heartbeat_timeout_ms(),
            idle_heartbeat_ms: default_idle_heartbeat_ms(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HotkeySettings {
    #[serde(default = "default_emergency_hotkey")]
    pub emergency_release: String,
    #[serde(default = "default_switch_local_hotkey")]
    pub switch_local: String,
    #[serde(default = "default_switch_peer_hotkey")]
    pub switch_peer_1: String,
    #[serde(default = "default_toggle_lock_hotkey")]
    pub toggle_lock: String,
    #[serde(default = "default_gaming_lock_hotkey")]
    pub gaming_lock: String,
}

impl Default for HotkeySettings {
    fn default() -> Self {
        Self {
            emergency_release: default_emergency_hotkey(),
            switch_local: default_switch_local_hotkey(),
            switch_peer_1: default_switch_peer_hotkey(),
            toggle_lock: default_toggle_lock_hotkey(),
            gaming_lock: default_gaming_lock_hotkey(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProductivitySettings {
    /// Automatically synchronize text, HTML, and screenshots/images across peers.
    #[serde(default = "default_true")]
    pub clipboard_sync: bool,
    /// Automatically stream copied files/folders (CF_HDROP) over low-priority QUIC stream.
    #[serde(default = "default_true")]
    pub clipboard_sync_files: bool,
    /// Maximum automatic size (MiB) for clipboard file sync (prevents accidentally syncing 50 GB folders on Ctrl+C).
    #[serde(default = "default_max_clipboard_file_mb")]
    pub max_clipboard_file_mb: u64,
    /// Enable dragging files across the shared border onto the remote PC.
    #[serde(default = "default_true")]
    pub edge_drag_drop: bool,
    /// Destination directory for edge drag-and-drop (defaults to user Desktop when None).
    #[serde(default)]
    pub drop_directory: Option<String>,
    /// Automatically lock cursor onto this PC while a fullscreen game or exclusive fullscreen app is active.
    #[serde(default = "default_true")]
    pub auto_lock_fullscreen: bool,
    /// Mouse pointer speed multiplier when controlling remote PCs (1.0 = calibrated to host speed).
    #[serde(default = "default_mouse_sensitivity")]
    pub mouse_sensitivity: f32,
}

impl Default for ProductivitySettings {
    fn default() -> Self {
        Self {
            clipboard_sync: true,
            clipboard_sync_files: true,
            max_clipboard_file_mb: default_max_clipboard_file_mb(),
            edge_drag_drop: true,
            drop_directory: None,
            auto_lock_fullscreen: true,
            mouse_sensitivity: default_mouse_sensitivity(),
        }
    }
}

impl ProductivitySettings {
    pub fn resolved_drop_dir(&self) -> PathBuf {
        if let Some(custom) = &self.drop_directory {
            let trimmed = custom.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        dirs::desktop_dir()
            .or_else(dirs::download_dir)
            .unwrap_or_else(|| PathBuf::from("."))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerConfig {
    pub id: String,
    pub name: String,
    pub fingerprint: String,
    pub edge: Edge,
    #[serde(default)]
    pub static_addr: Option<String>,
    #[serde(default)]
    pub mac_address: Option<String>,
    #[serde(default = "default_true")]
    pub auto_connect: bool,
}

impl PeerConfig {
    pub fn peer_id(&self) -> Option<PeerId> {
        self.id.parse().ok()
    }

    pub fn cert_fingerprint(&self) -> Option<CertFingerprint> {
        self.fingerprint.parse().ok()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub config_version: u32,
    pub node_id: String,
    pub node_name: String,
    #[serde(default = "default_quic_port")]
    pub listen_port: u16,
    #[serde(default = "default_discovery_port")]
    pub discovery_port: u16,
    #[serde(default)]
    pub start_with_windows: bool,
    #[serde(default)]
    pub edge: EdgeSettings,
    #[serde(default)]
    pub watchdog: WatchdogSettings,
    #[serde(default)]
    pub hotkeys: HotkeySettings,
    #[serde(default)]
    pub productivity: ProductivitySettings,
    #[serde(default)]
    pub peers: Vec<PeerConfig>,
}

impl AppConfig {
    pub fn default_data_dir() -> Result<PathBuf, ConfigError> {
        let base = dirs::config_dir().ok_or(ConfigError::NoAppDataDir)?;
        Ok(base.join("ZapMouse"))
    }

    pub fn default_config_path() -> Result<PathBuf, ConfigError> {
        Ok(Self::default_data_dir()?.join("config.toml"))
    }

    pub fn certs_dir_for(config_path: &Path) -> PathBuf {
        config_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("certs")
    }

    pub fn log_path_for(config_path: &Path) -> PathBuf {
        config_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("zapmouse.log")
    }

    pub fn new_default() -> Self {
        let mut id_bytes = [0u8; 16];
        rand::fill(&mut id_bytes);
        let node_id = PeerId(id_bytes).to_string();
        let node_name = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| "Windows-PC".to_string());

        Self {
            config_version: CURRENT_CONFIG_VERSION,
            node_id,
            node_name,
            listen_port: DEFAULT_QUIC_PORT,
            discovery_port: DEFAULT_DISCOVERY_PORT,
            start_with_windows: false,
            edge: EdgeSettings::default(),
            watchdog: WatchdogSettings::default(),
            hotkeys: HotkeySettings::default(),
            productivity: ProductivitySettings::default(),
            peers: Vec::new(),
        }
    }

    pub fn load_or_create(path: &Path) -> Result<Self, ConfigError> {
        if path.exists() {
            let content = fs::read_to_string(path)?;
            let mut cfg: Self = toml::from_str(&content)?;
            // Auto-migrate v0/v1 configs whose 150ms watchdog caused false kicks on Wi-Fi laptops.
            if cfg.config_version < CURRENT_CONFIG_VERSION {
                if cfg.watchdog.heartbeat_timeout_ms <= 200 {
                    cfg.watchdog.heartbeat_timeout_ms = default_heartbeat_timeout_ms();
                }
                if cfg.edge.inward_nudge_px < 8 {
                    cfg.edge.inward_nudge_px = default_inward_nudge_px();
                }
                cfg.config_version = CURRENT_CONFIG_VERSION;
                let _ = cfg.save(path);
            }
            return Ok(cfg);
        }
        let cfg = Self::new_default();
        cfg.save(path)?;
        Ok(cfg)
    }

    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let serialized = toml::to_string_pretty(self)?;
        let tmp_path = path.with_extension("toml.tmp");
        fs::write(&tmp_path, serialized)?;
        if path.exists() {
            let _ = fs::remove_file(path);
        }
        fs::rename(&tmp_path, path)?;
        Ok(())
    }

    pub fn parsed_node_id(&self) -> PeerId {
        self.node_id.parse().unwrap_or_else(|_| {
            let mut bytes = [0u8; 16];
            rand::fill(&mut bytes);
            PeerId(bytes)
        })
    }

    pub fn upsert_trusted_peer(
        &mut self,
        id: PeerId,
        name: String,
        fingerprint: CertFingerprint,
        default_edge: Edge,
        static_addr: Option<String>,
    ) {
        let id_str = id.to_string();
        let fp_str = fingerprint.to_string();
        if let Some(existing) = self.peers.iter_mut().find(|p| p.id == id_str || p.fingerprint == fp_str) {
            existing.id = id_str;
            existing.name = name;
            existing.fingerprint = fp_str;
            if static_addr.is_some() {
                existing.static_addr = static_addr;
            }
            existing.auto_connect = true;
        } else {
            self.peers.push(PeerConfig {
                id: id_str,
                name,
                fingerprint: fp_str,
                edge: default_edge,
                static_addr,
                mac_address: None,
                auto_connect: true,
            });
        }
    }

    pub fn set_peer_last_addr(&mut self, peer_id: PeerId, addr: String) -> bool {
        let id_str = peer_id.to_string();
        if let Some(peer) = self.peers.iter_mut().find(|p| p.id == id_str) {
            if peer.static_addr.as_deref() != Some(addr.as_str()) {
                peer.static_addr = Some(addr);
                return true;
            }
        }
        false
    }

    pub fn set_peer_mac(&mut self, peer_id: PeerId, mac: String) -> bool {
        let id_str = peer_id.to_string();
        if let Some(peer) = self.peers.iter_mut().find(|p| p.id == id_str) {
            if peer.mac_address.as_deref() != Some(mac.as_str()) {
                peer.mac_address = Some(mac);
                return true;
            }
        }
        false
    }

    pub fn set_peer_edge(&mut self, peer_id: PeerId, edge: Edge) -> bool {
        let id_str = peer_id.to_string();
        if let Some(peer) = self.peers.iter_mut().find(|p| p.id == id_str) {
            peer.edge = edge;
            true
        } else {
            false
        }
    }

    pub fn find_peer_by_fingerprint(&self, fp: &CertFingerprint) -> Option<&PeerConfig> {
        let fp_str = fp.to_string();
        self.peers.iter().find(|p| p.fingerprint.eq_ignore_ascii_case(&fp_str))
    }

    pub fn find_peer_by_id(&self, id: PeerId) -> Option<&PeerConfig> {
        let id_str = id.to_string();
        self.peers.iter().find(|p| p.id.eq_ignore_ascii_case(&id_str))
    }
}

const CURRENT_CONFIG_VERSION: u32 = 2;

const fn default_quic_port() -> u16 {
    DEFAULT_QUIC_PORT
}

const fn default_discovery_port() -> u16 {
    DEFAULT_DISCOVERY_PORT
}

const fn default_resistance_px() -> u32 {
    16
}

const fn default_corner_deadzone_px() -> u32 {
    32
}

const fn default_switch_debounce_ms() -> u64 {
    120
}

const fn default_inward_nudge_px() -> i32 {
    8
}

const fn default_heartbeat_interval_ms() -> u64 {
    30
}

const fn default_heartbeat_timeout_ms() -> u64 {
    750
}

const fn default_idle_heartbeat_ms() -> u64 {
    1000
}

const fn default_mouse_sensitivity() -> f32 {
    1.0
}

const fn default_true() -> bool {
    true
}

fn default_emergency_hotkey() -> String {
    "Ctrl+Alt+Pause".to_string()
}

fn default_switch_local_hotkey() -> String {
    "Ctrl+Alt+1".to_string()
}

fn default_switch_peer_hotkey() -> String {
    "Ctrl+Alt+2".to_string()
}

fn default_toggle_lock_hotkey() -> String {
    "Ctrl+Alt+L".to_string()
}

fn default_gaming_lock_hotkey() -> String {
    "ScrollLock".to_string()
}

const fn default_max_clipboard_file_mb() -> u64 {
    512
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v1_config_auto_migrates_wifi_watchdog_and_inward_nudge() {
        let path = std::env::temp_dir().join(format!(
            "zapmouse_migrate_test_{}.toml",
            std::process::id()
        ));
        let v1_toml = r#"
node_id = "0123456789abcdef0123456789abcdef"
node_name = "LUIGIFISSO"

[edge]
inward_nudge_px = 3

[watchdog]
heartbeat_timeout_ms = 150
"#;
        fs::write(&path, v1_toml).expect("write v1 config");
        let loaded = AppConfig::load_or_create(&path).expect("migrate v1 config");
        let _ = fs::remove_file(&path);

        assert_eq!(loaded.config_version, CURRENT_CONFIG_VERSION);
        assert_eq!(loaded.watchdog.heartbeat_timeout_ms, 750);
        assert_eq!(loaded.edge.inward_nudge_px, 8);
        assert!((loaded.productivity.mouse_sensitivity - 1.0).abs() < 1e-6);
    }
}
