use std::mem::size_of;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
use windows::Win32::UI::Shell::{QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, GetClassNameW, GetClipCursor, GetForegroundWindow, GetWindowLongW, GetWindowRect,
    IsWindowVisible, WS_CAPTION, WS_MAXIMIZE, WS_THICKFRAME,
};

/// Returns `true` ONLY when an actual exclusive fullscreen game, true borderless fullscreen
/// app/game (stripped titlebar & frame), or FPS cursor-locking game is active.
/// Explicitly ignores normal maximized desktop windows on secondary monitors without a taskbar.
pub fn is_fullscreen_or_gaming_active() -> bool {
    unsafe {
        // 1) Official Shell API for exclusive Direct3D / Vulkan / OpenGL fullscreen games.
        //    (Deliberately ignores QUNS_BUSY, which triggers falsely on maximized windows on
        //    secondary monitors that have no taskbar.)
        if let Ok(state) = SHQueryUserNotificationState() {
            if state == QUNS_RUNNING_D3D_FULL_SCREEN {
                return true;
            }
        }

        let fg = GetForegroundWindow();
        if fg.0.is_null() || !IsWindowVisible(fg).as_bool() {
            return false;
        }

        // Ignore desktop shell / system overlay windows.
        let mut cls_buf = [0u16; 128];
        let cls_len = GetClassNameW(fg, &mut cls_buf);
        if cls_len > 0 {
            let class_name = String::from_utf16_lossy(&cls_buf[..cls_len as usize]);
            if matches!(
                class_name.as_str(),
                "Progman"
                    | "WorkerW"
                    | "Shell_TrayWnd"
                    | "Shell_SecondaryTrayWnd"
                    | "Windows.UI.Core.CoreWindow"
                    | "ZapMouseFluentTrayPopup"
            ) {
                return false;
            }
        }

        let hmon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        let mut mon_info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut mon_info).as_bool() {
            return false;
        }
        let m = mon_info.rcMonitor;

        let style = GetWindowLongW(fg, GWL_STYLE) as u32;
        let has_window_chrome =
            (style & (WS_CAPTION.0 | WS_THICKFRAME.0 | WS_MAXIMIZE.0)) != 0;

        // 2) True borderless fullscreen game/video: MUST NOT have caption/thickframe/maximized chrome,
        //    and its rect must match the full monitor bounds.
        if !has_window_chrome {
            let mut wrc = RECT::default();
            if GetWindowRect(fg, &mut wrc).is_ok() {
                let covers_monitor = wrc.left <= m.left
                    && wrc.top <= m.top
                    && wrc.right >= m.right
                    && wrc.bottom >= m.bottom;
                if covers_monitor {
                    return true;
                }
            }
        }

        // 3) Cursor confined inside a game viewport (e.g., windowed/borderless FPS locking the mouse)
        //    while LMB is NOT held (normal desktop apps only clip cursor temporarily during LMB drags).
        let lmb_down = (GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000) != 0;
        if !lmb_down {
            let mut clip = RECT::default();
            if GetClipCursor(&mut clip).is_ok() {
                let clip_w = clip.right - clip.left;
                let clip_h = clip.bottom - clip.top;
                let mon_w = m.right - m.left;
                let mon_h = m.bottom - m.top;
                if clip_w > 0 && clip_h > 0 && (clip_w < mon_w - 8 || clip_h < mon_h - 8) {
                    let mut wrc = RECT::default();
                    if GetWindowRect(fg, &mut wrc).is_ok()
                        && clip.left >= wrc.left - 4
                        && clip.right <= wrc.right + 4
                        && clip.top >= wrc.top - 4
                        && clip.bottom <= wrc.bottom + 4
                    {
                        return true;
                    }
                }
            }
        }

        false
    }
}
