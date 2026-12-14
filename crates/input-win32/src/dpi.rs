use std::mem::size_of;
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, MONITORINFOF_PRIMARY, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};
use windows::core::BOOL;
use zapmouse_protocol::{MonitorRect, ScreenTopology};

/// Configures the process as `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2` so all monitor
/// rectangles, cursor positions, and DPI metrics are exact physical coordinates.
pub fn enable_per_monitor_dpi_v2() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

pub fn query_screen_topology() -> ScreenTopology {
    unsafe {
        let virtual_left = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let virtual_top = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let virtual_width = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let virtual_height = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);

        let mut monitors: Vec<MonitorRect> = Vec::new();
        let lparam = LPARAM((&mut monitors as *mut Vec<MonitorRect>) as isize);
        let _ = EnumDisplayMonitors(None, None, Some(enum_monitor_proc), lparam);

        if monitors.is_empty() {
            monitors.push(MonitorRect {
                left: virtual_left,
                top: virtual_top,
                right: virtual_left + virtual_width,
                bottom: virtual_top + virtual_height,
                dpi_x: 96,
                dpi_y: 96,
                is_primary: true,
            });
        }

        ScreenTopology {
            virtual_left,
            virtual_top,
            virtual_right: virtual_left + virtual_width,
            virtual_bottom: virtual_top + virtual_height,
            monitors,
        }
    }
}

unsafe extern "system" fn enum_monitor_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let monitors = unsafe { &mut *(lparam.0 as *mut Vec<MonitorRect>) };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };

    if unsafe { GetMonitorInfoW(hmonitor, &mut info) }.as_bool() {
        let mut dpi_x: u32 = 96;
        let mut dpi_y: u32 = 96;
        let _ = unsafe { GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };

        monitors.push(MonitorRect {
            left: info.rcMonitor.left,
            top: info.rcMonitor.top,
            right: info.rcMonitor.right,
            bottom: info.rcMonitor.bottom,
            dpi_x,
            dpi_y,
            is_primary: (info.dwFlags & MONITORINFOF_PRIMARY) != 0,
        });
    }

    BOOL(1)
}
