pub mod autostart;
pub mod controls;
pub mod dpi;
pub mod dragdrop;
pub mod engine;
pub mod fullscreen;
pub mod hotkeys;
pub mod inject;
pub mod popup_menu;
pub mod tray;

pub use autostart::{is_autostart_enabled, set_autostart};
pub use controls::{inject_media_vk, lock_workstation, resolve_peer_mac_arp, sleep_workstation};
pub use dpi::{enable_per_monitor_dpi_v2, query_screen_topology};
pub use engine::{Win32Command, Win32CommandSender, Win32Engine, Win32Error, Win32Event};
pub use fullscreen::is_fullscreen_or_gaming_active;
pub use hotkeys::{HotkeyBinding, LocalHotkeyAction, LocalHotkeyTracker};
pub use inject::{
    ZAPMOUSE_INJECT_TAG, get_cursor_pos, inject_key, inject_mouse_absolute_virtual,
    inject_mouse_button, inject_mouse_delta, inject_mouse_wheel, is_cursor_hidden_for_relative_mode,
    query_windows_mouse_speed_factor, release_inputs, set_cursor_pos, set_cursor_pos_verified,
};
pub use tray::{TrayMenuAction, TrayStatusSnapshot, TrayVisualState};
